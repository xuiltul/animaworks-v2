//! File-system messaging compatible with v1 `core/messaging/messenger.py`.
//!
//! Messages live in `shared/inbox/<anima>/<id>.json`. Sending is atomic and
//! idempotent for durable `delivery_id`s; receiving quarantines malformed
//! files and archives processed messages under `processed/`.
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::config::load_config;
use crate::rt::locks::locked_path;
use crate::rt::model::Message;
use crate::rt::state::{atomic_write_text, format_iso, now_local, parse_iso_aware, serialize_json};

pub const EXTERNAL_PLATFORM_SOURCES: [&str; 5] =
    ["slack", "chatwork", "googlechat", "discord", "zoom"];
pub const PROTECTED_DEPTH_WINDOW_SECONDS: i64 = 600;
pub const PROTECTED_DEPTH_THRESHOLD: usize = 6;

/// v1 `_EXTERNAL_DEDUP_TTL` (seconds).
const EXTERNAL_DEDUP_TTL: f64 = 30.0;
const REPLY_GRANTS_MAX: usize = 200;

fn external_seen() -> &'static Mutex<IndexMap<String, f64>> {
    static SEEN: OnceLock<Mutex<IndexMap<String, f64>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(IndexMap::new()))
}

fn monotonic_seconds() -> f64 {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
}

/// Reset the process-wide external `(source, source_message_id)` dedupe cache.
pub fn reset_external_dedupe() {
    external_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Snapshot of the process-wide external dedupe keys (for parity tests).
pub fn external_dedupe_keys() -> Vec<String> {
    let now = monotonic_seconds();
    let mut keys: Vec<String> = external_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, seen_at)| **seen_at >= now - EXTERNAL_DEDUP_TTL)
        .map(|(key, _)| key.clone())
        .collect();
    keys.sort();
    keys
}

/// v1 `_is_duplicate_external`: empty source_message_id is never a duplicate.
fn is_duplicate_external(source: &str, source_message_id: &str) -> bool {
    if source_message_id.is_empty() {
        return false;
    }
    let key = format!("{source}:{source_message_id}");
    let now = monotonic_seconds();
    let mut seen = external_seen().lock().unwrap_or_else(|e| e.into_inner());
    while let Some((_, seen_at)) = seen.first() {
        if *seen_at < now - EXTERNAL_DEDUP_TTL {
            seen.shift_remove_index(0);
        } else {
            break;
        }
    }
    if seen.contains_key(&key) {
        return true;
    }
    seen.insert(key, now);
    false
}

fn utc_iso(dt: &chrono::DateTime<chrono::Utc>) -> String {
    let offset = chrono::FixedOffset::east_opt(0).expect("utc offset");
    format_iso(&dt.with_timezone(&offset))
}

fn parse_utc(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let raw = value.as_str()?;
    let normalized = raw.replace('Z', "+00:00");
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

fn write_reply_grant(
    anima_dir: &Path,
    platform: &str,
    channel_id: &str,
    thread_ts: &str,
    now_utc: chrono::DateTime<chrono::Utc>,
) {
    if platform.is_empty() || channel_id.is_empty() || thread_ts.is_empty() {
        return;
    }
    let expires_utc = now_utc + chrono::Duration::hours(24);
    let path = anima_dir.join("state").join("external_reply_grants.json");
    let lock_path = anima_dir
        .join("state")
        .join("external_reply_grants.json.lock");
    let Ok(_guard) = locked_path(&lock_path, true, true, true, false) else {
        return;
    };
    let mut entries: Vec<(chrono::DateTime<chrono::Utc>, Map<String, Value>)> = Vec::new();
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&raw)
        && let Some(Value::Array(items)) = payload.remove("grants")
    {
        for item in items {
            let Value::Object(map) = item else {
                continue;
            };
            let (Some(platform_v), Some(channel_v), Some(thread_v)) = (
                map.get("platform").and_then(Value::as_str),
                map.get("channel_id").and_then(Value::as_str),
                map.get("thread_ts").and_then(Value::as_str),
            ) else {
                continue;
            };
            if platform_v.is_empty() || channel_v.is_empty() || thread_v.is_empty() {
                continue;
            }
            let Some(granted) = parse_utc(map.get("granted_at").unwrap_or(&Value::Null)) else {
                continue;
            };
            let Some(expires) = parse_utc(map.get("expires_at").unwrap_or(&Value::Null)) else {
                continue;
            };
            if expires <= now_utc {
                continue;
            }
            let mut normalized = Map::new();
            normalized.insert("platform".into(), Value::String(platform_v.to_string()));
            normalized.insert("channel_id".into(), Value::String(channel_v.to_string()));
            normalized.insert("thread_ts".into(), Value::String(thread_v.to_string()));
            normalized.insert("granted_at".into(), Value::String(utc_iso(&granted)));
            normalized.insert("expires_at".into(), Value::String(utc_iso(&expires)));
            entries.push((granted, normalized));
        }
    }
    let key = (platform, channel_id, thread_ts);
    entries.retain(|(_, map)| {
        let p = map.get("platform").and_then(Value::as_str).unwrap_or("");
        let c = map.get("channel_id").and_then(Value::as_str).unwrap_or("");
        let t = map.get("thread_ts").and_then(Value::as_str).unwrap_or("");
        (p, c, t) != key
    });
    let mut entry = Map::new();
    entry.insert("platform".into(), Value::String(platform.to_string()));
    entry.insert("channel_id".into(), Value::String(channel_id.to_string()));
    entry.insert("thread_ts".into(), Value::String(thread_ts.to_string()));
    entry.insert("granted_at".into(), Value::String(utc_iso(&now_utc)));
    entry.insert("expires_at".into(), Value::String(utc_iso(&expires_utc)));
    entries.push((now_utc, entry));
    entries.sort_by_key(|(granted, _)| *granted);
    if entries.len() > REPLY_GRANTS_MAX {
        entries = entries[entries.len() - REPLY_GRANTS_MAX..].to_vec();
    }
    let grants: Vec<Value> = entries
        .into_iter()
        .map(|(_, map)| Value::Object(map))
        .collect();
    let mut payload = Map::new();
    payload.insert("grants".into(), Value::Array(grants));
    let text = format!(
        "{}
",
        serialize_json(&Value::Object(payload), Some(2), false)
    );
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = atomic_write_text(&path, &text, None, false);
}

/// Optional parameters for `Messenger::send_with`.
#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    pub msg_type: String,
    pub thread_id: String,
    pub reply_to: String,
    pub skip_logging: bool,
    pub intent: String,
    pub origin_chain: Vec<String>,
    pub meta: Map<String, Value>,
    pub source: String,
    pub delivery_id: String,
    pub from_person: Option<String>,
}

impl SendOptions {
    fn normalized_msg_type(&self) -> &str {
        if self.msg_type.is_empty() {
            "message"
        } else {
            &self.msg_type
        }
    }
    fn normalized_source(&self) -> &str {
        if self.source.is_empty() {
            "anima"
        } else {
            &self.source
        }
    }
}

#[derive(Debug, Clone)]
pub struct InboxItem {
    pub msg: Message,
    pub path: PathBuf,
}

/// Input for [`Messenger::receive_external`] (v1 keyword arguments).
#[derive(Debug, Clone, Copy, Default)]
pub struct ExternalReceive<'a> {
    pub content: &'a str,
    pub source: &'a str,
    pub source_message_id: &'a str,
    pub external_user_id: &'a str,
    pub external_channel_id: &'a str,
    pub external_thread_ts: &'a str,
    pub intent: &'a str,
}

#[derive(Clone)]
pub struct Messenger {
    shared_dir: PathBuf,
    anima_name: String,
    inbox_dir: PathBuf,
    clock: Clock,
}

impl Messenger {
    /// Create a messenger for `anima_name`, creating `shared/inbox/<name>`
    /// with v1's 0700 permissions.
    pub fn new(shared_dir: impl AsRef<Path>, anima_name: impl Into<String>) -> Result<Self> {
        Self::new_with_clock(shared_dir, anima_name, None)
    }

    pub fn with_clock<F>(
        shared_dir: impl AsRef<Path>,
        anima_name: impl Into<String>,
        clock: F,
    ) -> Result<Self>
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        Self::new_with_clock(shared_dir, anima_name, Some(std::sync::Arc::new(clock)))
    }

    pub fn with_clock_arc(
        shared_dir: impl AsRef<Path>,
        anima_name: impl Into<String>,
        clock: Clock,
    ) -> Result<Self> {
        Self::new_with_clock(shared_dir, anima_name, Some(clock))
    }

    fn new_with_clock(
        shared_dir: impl AsRef<Path>,
        anima_name: impl Into<String>,
        clock: Option<Clock>,
    ) -> Result<Self> {
        let shared_dir = shared_dir.as_ref().to_path_buf();
        let anima_name = anima_name.into();
        let inbox_dir = shared_dir.join("inbox").join(&anima_name);
        fs::create_dir_all(&inbox_dir)
            .with_context(|| format!("create inbox {}", inbox_dir.display()))?;
        let _ = fs::set_permissions(&inbox_dir, fs::Permissions::from_mode(0o700));
        Ok(Self {
            shared_dir,
            anima_name,
            inbox_dir,
            clock: clock.unwrap_or_else(|| std::sync::Arc::new(now_local)),
        })
    }

    pub fn shared_dir(&self) -> &Path {
        &self.shared_dir
    }
    pub fn anima_name(&self) -> &str {
        &self.anima_name
    }
    pub fn inbox_dir(&self) -> &Path {
        &self.inbox_dir
    }

    fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    fn generate_id(&self) -> String {
        let now = self.now();
        format!(
            "{}_{:06}",
            now.format("%Y%m%d_%H%M%S"),
            now.timestamp_subsec_micros()
        )
    }

    fn now_iso(&self) -> String {
        format_iso(&self.now())
    }

    /// Port of v1 `Messenger.receive_external`: dedup, write inbox message and reply grant.
    pub fn receive_external(&self, incoming: ExternalReceive<'_>) -> Result<Option<Message>> {
        let ExternalReceive {
            content,
            source,
            source_message_id,
            external_user_id,
            external_channel_id,
            external_thread_ts,
            intent,
        } = incoming;
        if is_duplicate_external(source, source_message_id) {
            return Ok(None);
        }
        let id = self.generate_id();
        let mut msg = Message {
            id: id.clone(),
            thread_id: id,
            reply_to: String::new(),
            from_person: if external_user_id.is_empty() {
                source.to_string()
            } else {
                format!("{source}:{external_user_id}")
            },
            to_person: self.anima_name.clone(),
            kind: "message".to_string(),
            content: content.to_string(),
            attachments: Vec::new(),
            intent: intent.to_string(),
            timestamp: self.now_iso(),
            source: source.to_string(),
            source_message_id: source_message_id.to_string(),
            external_user_id: external_user_id.to_string(),
            external_channel_id: external_channel_id.to_string(),
            external_thread_ts: external_thread_ts.to_string(),
            origin_chain: vec!["external_platform".to_string()],
            meta: Map::new(),
        };
        if msg.thread_id.is_empty() {
            msg.thread_id = msg.id.clone();
        }
        let filepath = self.inbox_dir.join(format!("{}.json", msg.id));
        let value = serde_json::to_value(&msg).context("serialize external message")?;
        let text = serialize_json(&value, Some(2), false);
        atomic_write_text(&filepath, &text, None, false)
            .with_context(|| format!("write external message {}", filepath.display()))?;
        if source == "slack" && intent != "observe" {
            let thread_ts = if external_thread_ts.is_empty() {
                source_message_id
            } else {
                external_thread_ts
            };
            if !external_channel_id.is_empty() && !thread_ts.is_empty() {
                let anima_dir = self
                    .shared_dir
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("animas")
                    .join(&self.anima_name);
                let now_utc = self.now().with_timezone(&chrono::Utc);
                write_reply_grant(&anima_dir, "slack", external_channel_id, thread_ts, now_utc);
            }
        }
        Ok(Some(msg))
    }

    /// Send with all-default options (equivalent to v1 `Messenger.send(to, content)`).
    pub fn send(&self, to: &str, content: &str) -> Result<Message> {
        self.send_with(to, content, SendOptions::default())
    }

    /// Port of v1 `Messenger.send` with full optional parameters.
    pub fn send_with(&self, to: &str, content: &str, opts: SendOptions) -> Result<Message> {
        if !opts.delivery_id.is_empty() {
            validate_delivery_id(&opts.delivery_id)?;
            let target_dir = self.shared_dir.join("inbox").join(to);
            for previous in [
                target_dir.join(format!("{}.json", opts.delivery_id)),
                target_dir
                    .join("processed")
                    .join(format!("{}.json", opts.delivery_id)),
            ] {
                if previous.exists() {
                    return parse_message_file(&previous, &self.clock);
                }
            }
        }
        let from_person = opts
            .from_person
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.anima_name)
            .to_string();
        let msg_type = opts.normalized_msg_type().to_string();
        let source = opts.normalized_source().to_string();
        let mut msg = Message {
            id: self.generate_id(),
            thread_id: opts.thread_id.clone(),
            reply_to: opts.reply_to.clone(),
            from_person,
            to_person: to.to_string(),
            kind: msg_type,
            content: content.to_string(),
            attachments: Vec::new(),
            intent: opts.intent.clone(),
            timestamp: self.now_iso(),
            source,
            source_message_id: String::new(),
            external_user_id: String::new(),
            external_channel_id: String::new(),
            external_thread_ts: String::new(),
            origin_chain: opts.origin_chain.clone(),
            meta: opts.meta.clone(),
        };
        if !opts.delivery_id.is_empty() {
            msg.id = opts.delivery_id.clone();
        }
        if msg.thread_id.is_empty() {
            msg.thread_id = msg.id.clone();
        }
        let target_dir = self.shared_dir.join("inbox").join(to);
        let filepath = target_dir.join(format!("{}.json", msg.id));
        let value = serde_json::to_value(&msg).context("serialize message")?;
        let text = serialize_json(&value, Some(2), false);
        let local = fs::create_dir_all(&target_dir)
            .with_context(|| format!("create inbox dir {}", target_dir.display()))
            .and_then(|()| {
                atomic_write_text(&filepath, &text, None, false)
                    .with_context(|| format!("write message {}", filepath.display()))
            });
        match local {
            Ok(()) => {
                if !filepath.exists() {
                    bail!(
                        "Message delivery failed: file not created at {} ({} -> {})",
                        filepath.display(),
                        self.anima_name,
                        to
                    );
                }
            }
            // Sandboxed processes cannot write shared/inbox (write-access
            // charter: only company shared + work dirs are writable).
            // Deliver via the host server instead, like delegate_task.
            Err(cause) => self.deliver_via_server(&value, &cause, to)?,
        }
        if !opts.skip_logging {
            self.log_message_sent(&msg, content, to);
        }
        Ok(msg)
    }

    /// Persist the message through the internal server API (v1
    /// `Messenger._deliver_via_server`, the sandbox EROFS path).
    fn deliver_via_server(&self, message: &Value, cause: &anyhow::Error, to: &str) -> Result<()> {
        let data_dir = self.shared_dir.parent().unwrap_or(&self.shared_dir);
        let payload = serde_json::json!({ "message": message });
        let fallback =
            crate::rt::mcp::tasks_host::post_internal_json(data_dir, "send-message", &payload)
                .and_then(|(status, body)| {
                    if (200..300).contains(&status) {
                        Ok(())
                    } else {
                        Err(anyhow!("HTTP {status}: {body}"))
                    }
                });
        fallback.map_err(|fb| {
            anyhow!(
                "Message delivery failed: local write ({cause:#}); server fallback ({fb:#}) ({} -> {to})",
                self.anima_name
            )
        })
    }

    fn log_message_sent(&self, msg: &Message, content: &str, to: &str) {
        let mut anima_dir = self.shared_dir.clone();
        if let Some(parent) = anima_dir.parent() {
            anima_dir = parent.join("animas").join(&self.anima_name);
        } else {
            anima_dir = anima_dir.join("animas").join(&self.anima_name);
        }
        if !anima_dir.exists() {
            return;
        }
        let activity = ActivityLogger::with_clock_arc(anima_dir, self.clock.clone());
        let mut meta = Map::new();
        meta.insert("from_type".into(), Value::String("anima".into()));
        meta.insert("message_id".into(), Value::String(msg.id.clone()));
        if !msg.intent.is_empty() {
            meta.insert("intent".into(), Value::String(msg.intent.clone()));
        }
        if !msg.reply_to.is_empty() {
            meta.insert("reply_to".into(), Value::String(msg.reply_to.clone()));
        }
        if let Some(Value::String(trigger_id)) = msg.meta.get("trigger_id")
            && !trigger_id.is_empty()
        {
            meta.insert("trigger_id".into(), Value::String(trigger_id.clone()));
        }
        let summary_snippet: String = content.chars().take(80).collect();
        let _ = activity.log(
            "message_sent",
            ActivityFields {
                content: content.to_string(),
                to_person: to.to_string(),
                summary: format!("→ {to}: {summary_snippet}"),
                meta,
                ..Default::default()
            },
        );
    }

    /// Reply inheriting the original thread, matching v1 `Messenger.reply`.
    pub fn reply(&self, original: &Message, content: &str, intent: &str) -> Result<Message> {
        self.send_with(
            &original.from_person,
            content,
            SendOptions {
                thread_id: if original.thread_id.is_empty() {
                    original.id.clone()
                } else {
                    original.thread_id.clone()
                },
                reply_to: original.id.clone(),
                intent: intent.to_string(),
                ..Default::default()
            },
        )
    }

    fn known_animas(&self) -> Option<Vec<String>> {
        let data_dir = self.shared_dir.parent()?;
        let path = data_dir.join("config.json");
        let config = load_config(&path).ok()?;
        if config.animas.contains_key(&self.anima_name) {
            Some(config.animas.keys().cloned().collect())
        } else {
            None
        }
    }

    fn scan_inbox(&self) -> Vec<InboxItem> {
        let known_animas = self.known_animas();
        let mut items = Vec::new();
        for path in sorted_json_files(&self.inbox_dir) {
            let Ok(msg) = parse_message_file(&path, &self.clock) else {
                self.quarantine_file(&path);
                continue;
            };
            if let Some(known) = &known_animas
                && msg.source == "anima"
                && !known.iter().any(|name| name == &msg.from_person)
            {
                self.quarantine_file(&path);
                continue;
            }
            items.push(InboxItem { msg, path });
        }
        items
    }

    /// Read unread messages in sorted filename order (v1 `receive`).
    pub fn receive(&self) -> Vec<Message> {
        self.scan_inbox().into_iter().map(|item| item.msg).collect()
    }

    /// Read unread messages with their paths for selective archiving
    /// (v1 `receive_with_paths`).
    pub fn receive_with_paths(&self) -> Vec<InboxItem> {
        self.scan_inbox()
    }

    fn quarantine_file(&self, path: &Path) -> bool {
        let quarantine_dir = self.inbox_dir.join("quarantine");
        if fs::create_dir_all(&quarantine_dir).is_err() {
            return false;
        }
        let Some(name) = path.file_name() else {
            return false;
        };
        fs::rename(path, quarantine_dir.join(name)).is_ok()
    }

    /// Port of v1 `_move_file_to_dir`: numeric suffix on collision.
    pub fn move_file_to_dir(src: &Path, dest_dir: &Path) -> Result<PathBuf> {
        fs::create_dir_all(dest_dir)
            .with_context(|| format!("create archive dir {}", dest_dir.display()))?;
        let name = src
            .file_name()
            .ok_or_else(|| anyhow!("source path has no filename: {}", src.display()))?;
        let mut dest = dest_dir.join(name);
        if dest.exists() {
            let stem = src
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let suffix = src
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_default();
            let mut counter = 2;
            while dest.exists() {
                dest = dest_dir.join(format!("{stem}_{counter}{suffix}"));
                counter += 1;
            }
        }
        fs::rename(src, &dest)
            .with_context(|| format!("move {} to {}", src.display(), dest.display()))?;
        Ok(dest)
    }

    /// Archive only the specified inbox items to `processed/`.
    pub fn archive_paths(&self, items: &[InboxItem]) -> Result<usize> {
        let processed_dir = self.inbox_dir.join("processed");
        fs::create_dir_all(&processed_dir)
            .with_context(|| format!("create processed dir {}", processed_dir.display()))?;
        let mut count = 0;
        for item in items {
            if !item.path.exists() {
                continue;
            }
            let name = item
                .path
                .file_name()
                .ok_or_else(|| anyhow!("item path has no filename: {}", item.path.display()))?;
            fs::rename(&item.path, processed_dir.join(name))
                .with_context(|| format!("archive {}", item.path.display()))?;
            count += 1;
        }
        Ok(count)
    }

    /// Receive then archive all unread messages (v1 `receive_and_archive`).
    pub fn receive_and_archive(&self) -> Result<Vec<Message>> {
        let items = self.scan_inbox();
        let messages = items.iter().map(|i| i.msg.clone()).collect();
        self.archive_paths(&items)?;
        Ok(messages)
    }

    /// Move all unread messages (and non-hidden non-JSON files) to `processed/`.
    pub fn archive_all(&self) -> Result<usize> {
        let processed_dir = self.inbox_dir.join("processed");
        fs::create_dir_all(&processed_dir)
            .with_context(|| format!("create processed dir {}", processed_dir.display()))?;
        let mut count = 0;
        for path in sorted_json_files(&self.inbox_dir) {
            let Some(name) = path.file_name() else {
                continue;
            };
            fs::rename(&path, processed_dir.join(name))
                .with_context(|| format!("archive {}", path.display()))?;
            count += 1;
        }
        let Ok(entries) = fs::read_dir(&self.inbox_dir) else {
            return Ok(count);
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') || name.ends_with(".json") {
                continue;
            }
            fs::rename(&path, processed_dir.join(name))
                .with_context(|| format!("clean inbox file {}", path.display()))?;
        }
        Ok(count)
    }

    pub fn has_unread(&self) -> bool {
        fs::read_dir(&self.inbox_dir)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let path = entry.path();
                    path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json")
                })
            })
            .unwrap_or(false)
    }

    pub fn unread_count(&self) -> usize {
        sorted_json_files(&self.inbox_dir).len()
    }

    /// Port of `Messenger.sweep_expired`.
    pub fn sweep_expired(
        &self,
        now: Option<DateTime<FixedOffset>>,
        ttl_hours: f64,
        expired_retention_days: i64,
        processed_retention_days: i64,
        quarantine_retention_days: i64,
    ) -> Map<String, Value> {
        let now_dt = now.unwrap_or_else(|| self.now());
        let mut result = Map::new();
        for key in [
            "expired",
            "protected",
            "quarantined",
            "deleted_expired",
            "deleted_processed",
            "deleted_quarantine",
            "errors",
        ] {
            result.insert(key.to_string(), Value::from(0));
        }
        let increment = |map: &mut Map<String, Value>, key: &str| {
            let current = map.get(key).and_then(Value::as_i64).unwrap_or(0);
            map.insert(key.to_string(), Value::from(current + 1));
        };
        for path in sorted_json_files(&self.inbox_dir) {
            let loaded = load_message_for_sweep(&path, &self.clock);
            let (msg, message_time) = match loaded {
                Ok(loaded) => loaded,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    if self.quarantine_file(&path) {
                        increment(&mut result, "quarantined");
                    } else {
                        increment(&mut result, "errors");
                    }
                    continue;
                }
            };
            let message_time = match message_time {
                Some(t) => t,
                None => match fs::metadata(&path).and_then(|m| m.modified()) {
                    Ok(mtime) => {
                        let dt: DateTime<chrono::Utc> = mtime.into();
                        dt.with_timezone(now_dt.offset())
                    }
                    Err(_) => {
                        increment(&mut result, "errors");
                        continue;
                    }
                },
            };
            if message_time > now_dt {
                continue;
            }
            let age_hours = (now_dt - message_time).num_milliseconds() as f64 / 3_600_000.0;
            if age_hours <= ttl_hours {
                continue;
            }
            if is_ttl_protected(&msg) {
                increment(&mut result, "protected");
                continue;
            }
            match Self::move_file_to_dir(&path, &self.inbox_dir.join("expired")) {
                Ok(_) => increment(&mut result, "expired"),
                Err(err)
                    if err
                        .downcast_ref::<std::io::Error>()
                        .map(|e| e.kind() == std::io::ErrorKind::NotFound)
                        .unwrap_or(err.to_string().contains("No such file")) => {}
                Err(_) => increment(&mut result, "errors"),
            }
        }
        for (key, dir, retention) in [
            (
                "deleted_expired",
                self.inbox_dir.join("expired"),
                expired_retention_days,
            ),
            (
                "deleted_processed",
                self.inbox_dir.join("processed"),
                processed_retention_days,
            ),
            (
                "deleted_quarantine",
                self.inbox_dir.join("quarantine"),
                quarantine_retention_days,
            ),
        ] {
            let deleted = cleanup_archive_dir(&dir, retention, &now_dt);
            result.insert(key.to_string(), Value::from(deleted as i64));
        }
        result
    }

    /// Look up a message by id across inbox, processed, and quarantine.
    pub fn find_message_by_id(&self, id: &str) -> Option<Message> {
        for dir in [
            self.inbox_dir.clone(),
            self.inbox_dir.join("processed"),
            self.inbox_dir.join("quarantine"),
        ] {
            let path = dir.join(format!("{id}.json"));
            if path.is_file()
                && let Ok(msg) = parse_message_file(&path, &self.clock)
            {
                return Some(msg);
            }
        }
        None
    }

    /// Return messages belonging to a thread from inbox and processed.
    pub fn messages_in_thread(&self, thread_id: &str) -> Vec<Message> {
        let mut messages = Vec::new();
        for dir in [self.inbox_dir.clone(), self.inbox_dir.join("processed")] {
            for path in sorted_json_files(&dir) {
                if let Ok(msg) = parse_message_file(&path, &self.clock)
                    && msg.thread_id == thread_id
                {
                    messages.push(msg);
                }
            }
        }
        messages.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        messages
    }
}

fn validate_delivery_id(delivery_id: &str) -> Result<()> {
    if delivery_id.is_empty()
        || delivery_id.len() > 160
        || !delivery_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("Invalid durable delivery ID");
    }
    Ok(())
}

fn sorted_json_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
}

fn normalize_message_value(mut value: Value) -> Result<Value> {
    let Some(obj) = value.as_object_mut() else {
        bail!("Inbox message JSON must be an object");
    };
    if !obj.contains_key("from_person") {
        if let Some(from) = obj.remove("from") {
            obj.insert("from_person".into(), from);
        }
    } else {
        obj.remove("from");
    }
    if !obj.contains_key("to_person") {
        if let Some(to) = obj.remove("to") {
            obj.insert("to_person".into(), to);
        }
    } else {
        obj.remove("to");
    }
    if !obj.contains_key("timestamp") {
        if let Some(ts) = obj.remove("ts") {
            obj.insert("timestamp".into(), ts);
        }
    } else {
        obj.remove("ts");
    }
    Ok(value)
}

fn parse_message_file(path: &Path, clock: &Clock) -> Result<Message> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read inbox message {}", path.display()))?;
    parse_message_text(&text, clock)
}

fn parse_message_text(text: &str, clock: &Clock) -> Result<Message> {
    let value: Value = serde_json::from_str(text).context("parse inbox message JSON")?;
    let normalized = normalize_message_value(value)?;
    let obj = normalized.as_object().cloned().unwrap_or_default();
    let has_id = obj.contains_key("id");
    let has_timestamp = obj.contains_key("timestamp");
    let mut msg: Message = serde_json::from_value(normalized).context("validate inbox message")?;
    if !has_id {
        let now = (clock)();
        msg.id = format!(
            "{}_{:06}",
            now.format("%Y%m%d_%H%M%S"),
            now.timestamp_subsec_micros()
        );
    }
    if !has_timestamp {
        msg.timestamp = format_iso(&(clock)());
    } else if msg.timestamp.is_empty() || parse_iso_aware(&msg.timestamp).is_none() {
        bail!("invalid message timestamp");
    }
    Ok(msg)
}

fn load_message_for_sweep(
    path: &Path,
    clock: &Clock,
) -> std::result::Result<(Message, Option<DateTime<FixedOffset>>), std::io::Error> {
    let text = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let Some(obj) = value.as_object() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Inbox message JSON must be an object",
        ));
    };
    let has_timestamp = obj.contains_key("timestamp") || obj.contains_key("ts");
    let normalized = normalize_message_value(value.clone())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    match parse_message_text(
        &serde_json::to_string(&normalized).unwrap_or_default(),
        clock,
    ) {
        Ok(msg) => {
            let timestamp = if has_timestamp {
                parse_iso_aware(&msg.timestamp)
            } else {
                None
            };
            Ok((msg, timestamp))
        }
        Err(err) => {
            if !has_timestamp {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    err.to_string(),
                ));
            }
            let mut without_ts = obj.clone();
            without_ts.remove("timestamp");
            without_ts.remove("ts");
            let normalized_without_ts = normalize_message_value(Value::Object(without_ts))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
            let msg = parse_message_text(
                &serde_json::to_string(&normalized_without_ts).unwrap_or_default(),
                clock,
            )
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
            Ok((msg, None))
        }
    }
}

fn is_ttl_protected(msg: &Message) -> bool {
    if msg.intent == "delegation" {
        return true;
    }
    if msg.source == "human" {
        return true;
    }
    if EXTERNAL_PLATFORM_SOURCES.contains(&msg.source.as_str()) {
        return !msg.intent.is_empty()
            || !msg.external_channel_id.is_empty()
            || !msg.external_user_id.is_empty();
    }
    false
}

fn cleanup_archive_dir(path: &Path, retention_days: i64, now: &DateTime<FixedOffset>) -> usize {
    if !path.is_dir() {
        return 0;
    }
    let cutoff_ts = now.timestamp() as f64 - (retention_days as f64 * 86400.0);
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if !entry_path.is_file() {
            continue;
        }
        let Ok(metadata) = entry_path.metadata() else {
            continue;
        };
        let Ok(mtime) = metadata.modified() else {
            continue;
        };
        let mtime_ts: DateTime<chrono::Utc> = mtime.into();
        if (mtime_ts.timestamp() as f64) < cutoff_ts && fs::remove_file(&entry_path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}
#[cfg(test)]
#[path = "messenger_tests.rs"]
mod tests;
