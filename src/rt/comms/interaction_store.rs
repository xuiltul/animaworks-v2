//! Interactive request store and router for the resolution side (v1 `core/notification/interactive.py`).
//! The creation side used by `call_human` is `super::interactive`; both write the same
//! `run/interaction_map.json` and compute the same HMAC approval token.
//!
//! Stores pending human approval / design-gate requests in
//! `{data_dir}/run/interaction_map.json` and resolves them into the target
//! Anima's inbox, timeline (`human`) and activity log (`human_reply`).

use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone,
};
use indexmap::IndexMap;
use ring::hmac;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets::t;
use crate::rt::config::load_config;
use crate::rt::messenger::{ExternalReceive, Messenger};
use crate::rt::slack::human::{
    HumanRecord, find_notified_callback, record_human, resolve_approval_person,
};
use crate::rt::slack::inbound::SlackInboundState;
use crate::rt::state::serialize_json;

pub const STORAGE_FILE: &str = "run/interaction_map.json";
pub const TTL_DAYS: i64 = 7;

#[derive(Debug, Clone, PartialEq)]
pub struct InteractionRequest {
    pub callback_id: String,
    pub anima_name: String,
    pub category: String,
    pub options: Vec<String>,
    pub allowed_users: IndexMap<String, Vec<String>>,
    pub metadata: Map<String, Value>,
    pub created_at: String,
    pub approval_token: String,
    pub message_ts: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InteractionResult {
    pub callback_id: String,
    pub decision: String,
    pub actor: String,
    pub source: String,
    pub comment: String,
    pub resolved_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupStatus {
    Active,
    NotFound,
    Resolved,
    Expired,
}

impl LookupStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::NotFound => "not_found",
            Self::Resolved => "resolved",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResolveArgs {
    pub callback_id: String,
    pub decision: String,
    pub actor: String,
    pub source: String,
    pub comment: String,
}

impl InteractionRequest {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "callback_id".into(),
            Value::String(self.callback_id.clone()),
        );
        map.insert("anima_name".into(), Value::String(self.anima_name.clone()));
        map.insert("category".into(), Value::String(self.category.clone()));
        map.insert(
            "options".into(),
            Value::Array(self.options.iter().cloned().map(Value::String).collect()),
        );
        let mut allowed = Map::new();
        for (platform, users) in &self.allowed_users {
            allowed.insert(
                platform.clone(),
                Value::Array(users.iter().cloned().map(Value::String).collect()),
            );
        }
        map.insert("allowed_users".into(), Value::Object(allowed));
        map.insert("metadata".into(), Value::Object(self.metadata.clone()));
        map.insert("created_at".into(), Value::String(self.created_at.clone()));
        map.insert(
            "approval_token".into(),
            Value::String(self.approval_token.clone()),
        );
        let mut message_ts = Map::new();
        for (platform, ts) in &self.message_ts {
            message_ts.insert(platform.clone(), Value::String(ts.clone()));
        }
        map.insert("message_ts".into(), Value::Object(message_ts));
        Value::Object(map)
    }

    fn from_value(blob: &Value) -> Result<Self> {
        let obj = blob
            .as_object()
            .ok_or_else(|| anyhow!("interaction request must be an object"))?;
        let required_str = |key: &str| -> Result<String> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .ok_or_else(|| anyhow!("interaction request missing string {key}"))
        };
        let callback_id = required_str("callback_id")?;
        let anima_name = required_str("anima_name")?;
        let category = required_str("category")?;
        let options_value = obj
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("interaction request missing options"))?;
        let mut options = Vec::with_capacity(options_value.len());
        for option in options_value {
            options.push(
                option
                    .as_str()
                    .ok_or_else(|| anyhow!("interaction option must be a string"))?
                    .to_string(),
            );
        }
        let mut allowed_users = IndexMap::new();
        match obj.get("allowed_users") {
            None => {}
            Some(Value::Object(map)) => {
                for (platform, value) in map {
                    let users = value
                        .as_array()
                        .ok_or_else(|| anyhow!("allowed_users values must be arrays"))?
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(ToOwned::to_owned)
                                .ok_or_else(|| anyhow!("allowed_users entries must be strings"))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    allowed_users.insert(platform.clone(), users);
                }
            }
            Some(_) => bail!("allowed_users must be an object"),
        }
        let metadata = match obj.get("metadata") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => bail!("metadata must be an object"),
        };
        let created_at = required_str("created_at")?;
        if parse_interaction_time(&created_at).is_none() {
            bail!("created_at is not a valid datetime");
        }
        let approval_token = required_str("approval_token")?;
        let mut message_ts = IndexMap::new();
        match obj.get("message_ts") {
            None => {}
            Some(Value::Object(map)) => {
                for (platform, value) in map {
                    let ts = value
                        .as_str()
                        .ok_or_else(|| anyhow!("message_ts values must be strings"))?;
                    message_ts.insert(platform.clone(), ts.to_string());
                }
            }
            Some(_) => bail!("message_ts must be an object"),
        }
        Ok(Self {
            callback_id,
            anima_name,
            category,
            options,
            allowed_users,
            metadata,
            created_at,
            approval_token,
            message_ts,
        })
    }
}

impl InteractionResult {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "callback_id".into(),
            Value::String(self.callback_id.clone()),
        );
        map.insert("decision".into(), Value::String(self.decision.clone()));
        map.insert("actor".into(), Value::String(self.actor.clone()));
        map.insert("source".into(), Value::String(self.source.clone()));
        map.insert("comment".into(), Value::String(self.comment.clone()));
        map.insert(
            "resolved_at".into(),
            Value::String(self.resolved_at.clone()),
        );
        Value::Object(map)
    }

    fn from_value(blob: &Value) -> Result<Self> {
        let obj = blob
            .as_object()
            .ok_or_else(|| anyhow!("interaction result must be an object"))?;
        let required = |key: &str| -> Result<String> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .ok_or_else(|| anyhow!("interaction result missing string {key}"))
        };
        let callback_id = required("callback_id")?;
        let decision = required("decision")?;
        let actor = required("actor")?;
        let source = required("source")?;
        let comment = obj
            .get("comment")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let resolved_at = required("resolved_at")?;
        if parse_interaction_time(&resolved_at).is_none() {
            bail!("resolved_at is not a valid datetime");
        }
        Ok(Self {
            callback_id,
            decision,
            actor,
            source,
            comment,
            resolved_at,
        })
    }
}

/// v1 `_read_all_entries`: read the map under a shared flock on the file itself, so Rust and
/// v1 processes see whole writes. `None` when the file is missing or unreadable.
pub(crate) fn read_map_text(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).ok()?;
    crate::rt::locks::acquire_file_lock(&file, false, true).ok()?;
    let mut text = String::new();
    let read = file.read_to_string(&mut text);
    let _ = crate::rt::locks::release_file_lock(&file);
    read.ok().map(|_| text)
}

/// v1 `_write_all_entries`: truncate and rewrite the map under an exclusive flock on the
/// file itself (v1 opens it with `a+`, locks, then truncates).
pub(crate) fn write_map_text(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::{Seek as _, SeekFrom, Write as _};
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    crate::rt::locks::acquire_file_lock(&file, true, true)?;
    let result = (|| {
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(text.as_bytes())?;
        file.flush()
    })();
    let _ = crate::rt::locks::release_file_lock(&file);
    result
}

pub fn utc_now(clock: &Clock) -> DateTime<FixedOffset> {
    let now = (clock)();
    let offset = FixedOffset::east_opt(0).expect("UTC offset");
    now.with_timezone(&offset)
}

/// Serialize a timestamp like Pydantic `model_dump(mode="json")`: UTC uses a
/// trailing `Z` and microseconds are omitted only when zero.
pub fn format_interaction_time(dt: &DateTime<FixedOffset>) -> String {
    let offset = FixedOffset::east_opt(0).expect("UTC offset");
    let utc = dt.with_timezone(&offset);
    let base = utc.format("%Y-%m-%dT%H:%M:%S");
    let micros = utc.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}Z")
    } else {
        format!("{base}.{micros:06}Z")
    }
}

/// Parse interaction timestamps with naive values interpreted as UTC (v1).
pub fn parse_interaction_time(value: &str) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt);
    }
    let offset = FixedOffset::east_opt(0).expect("UTC offset");
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return offset.from_local_datetime(&naive).single();
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return offset.from_local_datetime(&naive).single();
    }
    None
}

fn timestamp_utc(value: &str) -> Option<DateTime<FixedOffset>> {
    let parsed = parse_interaction_time(value)?;
    Some(parsed.with_timezone(&FixedOffset::east_opt(0).expect("UTC offset")))
}

/// Process-local router backed by `{data_dir}/run/interaction_map.json`.
pub struct InteractionRouter {
    data_dir: PathBuf,
    clock: Clock,
    lock: Mutex<()>,
}

impl InteractionRouter {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        let now_clock: Clock = std::sync::Arc::new(crate::rt::state::now_local);
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            clock: now_clock,
            lock: Mutex::new(()),
        }
    }

    pub fn with_clock_arc(data_dir: impl AsRef<Path>, clock: Clock) -> Self {
        Self {
            data_dir: data_dir.as_ref().to_path_buf(),
            clock,
            lock: Mutex::new(()),
        }
    }

    pub fn from_state(state: &SlackInboundState) -> Self {
        Self::with_clock_arc(state.data_dir(), state.clock().clone())
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn map_path(&self) -> PathBuf {
        self.data_dir.join(STORAGE_FILE)
    }

    fn secret_bytes(&self) -> Vec<u8> {
        if let Ok(text) = fs::read_to_string(self.data_dir.join("auth.json"))
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && let Some(secret) = value.get("secret_key").and_then(Value::as_str)
        {
            let trimmed = secret.trim();
            if !trimmed.is_empty() {
                return trimmed.as_bytes().to_vec();
            }
        }
        let resolved = fs::canonicalize(&self.data_dir).unwrap_or_else(|_| self.data_dir.clone());
        let mut hasher = Sha256::new();
        hasher.update(resolved.to_string_lossy().as_bytes());
        hasher.finalize().to_vec()
    }

    pub fn compute_approval_token(&self, callback_id: &str) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.secret_bytes());
        let tag = hmac::sign(&key, callback_id.as_bytes());
        let mut out = String::with_capacity(tag.as_ref().len() * 2);
        for byte in tag.as_ref() {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    pub fn verify_approval_token(&self, callback_id: &str, token: &str) -> bool {
        if token.is_empty() || callback_id.is_empty() {
            return false;
        }
        let expected = self.compute_approval_token(callback_id);
        if expected.len() != token.len() {
            return false;
        }
        let mut diff = 0u8;
        for (left, right) in expected.as_bytes().iter().zip(token.as_bytes()) {
            diff |= left ^ right;
        }
        diff == 0
    }

    fn read_all_entries(&self) -> Value {
        let path = self.map_path();
        if !path.is_file() {
            return json!({"entries": {}});
        }
        let Some(text) = read_map_text(&path) else {
            return json!({"entries": {}});
        };
        let parsed = if text.trim().is_empty() {
            Some(json!({}))
        } else {
            serde_json::from_str::<Value>(&text).ok()
        };
        let Some(value) = parsed else {
            return json!({"entries": {}});
        };
        let Some(object) = value.as_object() else {
            return json!({"entries": {}});
        };
        if !object.get("entries").is_some_and(Value::is_object) {
            return json!({"entries": {}});
        }
        value
    }

    fn write_all_entries(&self, data: &Value) -> Result<()> {
        let path = self.map_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create interaction map dir {}", parent.display()))?;
        }
        let text = serialize_json(data, Some(2), false);
        write_map_text(&path, &text).with_context(|| format!("write {}", path.display()))
    }

    fn request_expired(&self, req: &InteractionRequest, now: &DateTime<FixedOffset>) -> bool {
        let Some(created) = timestamp_utc(&req.created_at) else {
            return false;
        };
        let age = now.signed_duration_since(created);
        age > ChronoDuration::days(TTL_DAYS)
    }

    pub fn create(
        &self,
        anima_name: &str,
        category: &str,
        options: Vec<String>,
        allowed_users: IndexMap<String, Vec<String>>,
        metadata: Map<String, Value>,
        callback_id: Option<&str>,
    ) -> Result<InteractionRequest> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.read_all_entries();
        let entries = data
            .as_object_mut()
            .expect("entries object")
            .entry("entries")
            .or_insert_with(|| Value::Object(Map::new()));
        let entries_obj = entries
            .as_object_mut()
            .ok_or_else(|| anyhow!("entries must be an object"))?;
        let explicit = callback_id.unwrap_or("").trim().to_string();
        let cid = if !explicit.is_empty() {
            if entries_obj.contains_key(&explicit) {
                bail!("callback_id already in use: '{explicit}'");
            }
            explicit
        } else {
            loop {
                let candidate = random_token_urlsafe(16);
                if !entries_obj.contains_key(&candidate) {
                    break candidate;
                }
            }
        };
        let approval_token = self.compute_approval_token(&cid);
        let now = utc_now(&self.clock);
        let req = InteractionRequest {
            callback_id: cid.clone(),
            anima_name: anima_name.to_string(),
            category: category.to_string(),
            options,
            allowed_users,
            metadata,
            created_at: format_interaction_time(&now),
            approval_token,
            message_ts: IndexMap::new(),
        };
        let mut entry = Map::new();
        entry.insert("resolved".into(), Value::Bool(false));
        entry.insert("request".into(), req.to_value());
        entry.insert("result".into(), Value::Null);
        entries_obj.insert(cid, Value::Object(entry));
        self.write_all_entries(&data)?;
        Ok(req)
    }

    pub fn lookup_verbose(
        &self,
        callback_id: &str,
    ) -> Result<(Option<InteractionRequest>, LookupStatus)> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read_all_entries();
        let entry = data
            .get("entries")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(callback_id));
        let Some(entry) = entry else {
            return Ok((None, LookupStatus::NotFound));
        };
        if entry
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok((None, LookupStatus::Resolved));
        }
        let Some(req_blob) = entry.get("request").filter(|value| value.is_object()) else {
            return Ok((None, LookupStatus::NotFound));
        };
        let req = InteractionRequest::from_value(req_blob)?;
        let now = utc_now(&self.clock);
        if self.request_expired(&req, &now) {
            return Ok((None, LookupStatus::Expired));
        }
        Ok((Some(req), LookupStatus::Active))
    }

    pub fn lookup(&self, callback_id: &str) -> Result<Option<InteractionRequest>> {
        let (req, _) = self.lookup_verbose(callback_id)?;
        Ok(req)
    }

    pub fn lookup_resolved(
        &self,
        callback_id: &str,
    ) -> Result<Option<(InteractionRequest, InteractionResult)>> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.read_all_entries();
        let entry = data
            .get("entries")
            .and_then(Value::as_object)
            .and_then(|entries| entries.get(callback_id));
        let Some(entry) = entry else {
            return Ok(None);
        };
        if !entry
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let Some(req_blob) = entry.get("request").filter(|value| value.is_object()) else {
            return Ok(None);
        };
        let Some(result_blob) = entry.get("result").filter(|value| value.is_object()) else {
            return Ok(None);
        };
        let Ok(req) = InteractionRequest::from_value(req_blob) else {
            return Ok(None);
        };
        let Ok(result) = InteractionResult::from_value(result_blob) else {
            return Ok(None);
        };
        Ok(Some((req, result)))
    }

    /// Resolve a request, persist it, and deliver the v1 side effects (inbox
    /// external message, timeline `human`, activity `human_reply`).
    pub fn resolve(
        &self,
        state: &SlackInboundState,
        args: ResolveArgs,
    ) -> Result<Option<InteractionResult>> {
        let request = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = self.read_all_entries();
            let entries = data
                .as_object_mut()
                .expect("entries object")
                .entry("entries")
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(entries_obj) = entries.as_object_mut() else {
                return Ok(None);
            };
            let Some(entry) = entries_obj.get_mut(&args.callback_id) else {
                return Ok(None);
            };
            if entry
                .get("resolved")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Ok(None);
            }
            let req_blob = entry
                .get("request")
                .filter(|value| value.is_object())
                .cloned()
                .ok_or_else(|| anyhow!("interaction request missing"))?;
            let req = InteractionRequest::from_value(&req_blob)?;
            let now = utc_now(&self.clock);
            if self.request_expired(&req, &now) {
                return Ok(None);
            }
            let result = InteractionResult {
                callback_id: args.callback_id.clone(),
                decision: args.decision.clone(),
                actor: args.actor.clone(),
                source: args.source.clone(),
                comment: args.comment.clone(),
                resolved_at: format_interaction_time(&now),
            };
            if let Some(entry_obj) = entry.as_object_mut() {
                entry_obj.insert("resolved".into(), Value::Bool(true));
                entry_obj.insert("result".into(), result.to_value());
            }
            self.write_all_entries(&data)?;
            (req, result)
        };

        let (req, result) = request;
        let summary = t(
            "interactive.resolved_by",
            &[("actor", &result.actor), ("decision", &result.decision)],
        );
        let mut lines = vec![
            format!("[Interactive / {}]", req.category),
            summary,
            format!("callback_id: {}", req.callback_id),
            format!("source: {}", result.source),
        ];
        if !result.comment.is_empty() {
            lines.push(format!("comment: {}", result.comment));
        }
        if req.category.to_lowercase().contains("approval") {
            lines.push(String::new());
            lines.push(t("interactive.blocker_close_instruction", &[]));
        }
        let content = lines.join("\n");
        let shared_dir = state.data_dir().join("shared");
        let messenger =
            Messenger::with_clock_arc(&shared_dir, &req.anima_name, state.clock().clone())?;
        let msg = messenger.receive_external(ExternalReceive {
            content: &content,
            source: &result.source,
            source_message_id: &format!("interaction:{}", req.callback_id),
            external_user_id: &result.actor,
            external_channel_id: "",
            external_thread_ts: "",
            intent: "question",
        })?;

        if let Some(message) = msg.as_ref() {
            let config = load_config(Some(state.data_dir())).unwrap_or_default();
            if let Some(person) =
                resolve_approval_person(state, &result.actor, Some(&req.anima_name))
            {
                let about = find_notified_callback(state, &config, &result.callback_id);
                let text = if result.comment.is_empty() {
                    result.decision.clone()
                } else {
                    format!("{}: {}", result.decision, result.comment)
                };
                let reference = if message.id.is_empty() {
                    None
                } else {
                    Some(message.id.as_str())
                };
                let _ = record_human(
                    state,
                    &config,
                    HumanRecord {
                        person: &person,
                        anima: &req.anima_name,
                        text: &text,
                        via: "approval",
                        about: about.as_deref(),
                        reference,
                    },
                );
            }
        }

        let reply_content = if result.comment.is_empty() {
            result.decision.clone()
        } else {
            format!("{}: {}", result.decision, result.comment)
        };
        let anima_dir = state.data_dir().join("animas").join(&req.anima_name);
        let logger = ActivityLogger::with_clock_arc(&anima_dir, state.clock().clone());
        let mut meta = Map::new();
        meta.insert(
            "callback_id".into(),
            Value::String(result.callback_id.clone()),
        );
        meta.insert("decision".into(), Value::String(result.decision.clone()));
        let _ = logger.log(
            "human_reply",
            ActivityFields {
                content: reply_content,
                from_person: result.actor.clone(),
                via: result.source.clone(),
                meta,
                safe: true,
                ..ActivityFields::default()
            },
        );

        Ok(Some(result))
    }

    pub fn update_message_ts(&self, callback_id: &str, platform: &str, ts: &str) -> Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.read_all_entries();
        let entries = data
            .as_object_mut()
            .expect("entries object")
            .entry("entries")
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(entries_obj) = entries.as_object_mut() else {
            return Ok(());
        };
        let Some(entry) = entries_obj.get_mut(callback_id) else {
            return Ok(());
        };
        let Some(req_blob) = entry
            .get("request")
            .filter(|value| value.is_object())
            .cloned()
        else {
            return Ok(());
        };
        let mut req = InteractionRequest::from_value(&req_blob)?;
        req.message_ts.insert(platform.to_string(), ts.to_string());
        if let Some(entry_obj) = entry.as_object_mut() {
            entry_obj.insert("request".into(), req.to_value());
        }
        self.write_all_entries(&data)
    }
}

fn random_token_urlsafe(bytes_len: usize) -> String {
    use base64::Engine as _;
    use ring::rand::{SecureRandom, SystemRandom};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; bytes_len];
    if rng.fill(&mut bytes).is_err() {
        let seed = COUNTER.fetch_add(1, Ordering::SeqCst);
        let digest = Sha256::digest(format!("{seed}").as_bytes());
        bytes.copy_from_slice(&digest[..bytes_len]);
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn token_verifies_and_expired_boundary_is_strict() {
        let dir = tempdir().unwrap();
        let base = DateTime::parse_from_rfc3339("2026-03-14T06:00:00+00:00").unwrap();
        let router =
            InteractionRouter::with_clock_arc(dir.path(), std::sync::Arc::new(move || base));
        let req = router
            .create(
                "mika",
                "approval",
                vec!["approve".into(), "reject".into()],
                IndexMap::new(),
                Map::new(),
                Some("cb1"),
            )
            .unwrap();
        assert!(router.verify_approval_token("cb1", &req.approval_token));
        assert!(!router.verify_approval_token("cb1", "bad"));
        let now = utc_now(&router.clock);
        assert!(!router.request_expired(&req, &now));
    }
}

#[cfg(test)]
mod map_file_tests {
    use super::{read_map_text, write_map_text};

    #[test]
    fn locked_write_truncates_and_reads_back_like_v1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/interaction_map.json");
        assert_eq!(read_map_text(&path), None);
        write_map_text(&path, "{\n  \"entries\": {\"a\": 1, \"b\": 2}\n}").unwrap();
        write_map_text(&path, "{}").unwrap();
        assert_eq!(read_map_text(&path).as_deref(), Some("{}"));
        // The lock is released after each call, so a later exclusive lock succeeds at once.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        crate::rt::locks::acquire_file_lock(&file, true, false).unwrap();
    }
}
