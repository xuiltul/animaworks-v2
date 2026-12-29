//! Unified activity log compatible with v1 `core/activity/logger.py`.
//!
//! Entries are append-only JSONL records in
//! `{anima_dir}/activity_log/{YYYY-MM-DD}.jsonl`. The read side mirrors v1
//! `_load_entries`, `recent` and `recent_page`.
use anyhow::{Result, anyhow};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::rt::locks::{locked_path, sibling_lock_path};
use crate::rt::state::{atomic_write_bytes, format_iso, now_local, serialize_json_compact};
use crate::web_events::EventHub;

pub const MAX_CONTENT_CHARS: usize = 20_000;
pub const EVENT_TYPE_ALIASES: [(&str, &str); 2] = [
    ("dm_sent", "message_sent"),
    ("dm_received", "message_received"),
];

/// Port of `activity_context_from_trigger` (`core/activity/logger.py:105-130`).
pub fn activity_context_from_trigger(trigger: &str, session_type: &str) -> String {
    let trigger = trigger.trim();
    let session_type = session_type.trim();
    if trigger.starts_with("task:") || trigger.starts_with("cron:") {
        return trigger.to_string();
    }
    if trigger == "heartbeat" {
        return "heartbeat".to_string();
    }
    if trigger == "inbox" || trigger.starts_with("inbox:") {
        return "inbox".to_string();
    }
    if trigger.starts_with("message:")
        || trigger.starts_with("goal:")
        || matches!(trigger, "" | "manual" | "chat" | "bootstrap" | "greet:user")
    {
        if session_type == "chat" || !trigger.is_empty() {
            return "chat".to_string();
        }
        return session_type.to_string();
    }
    if trigger.is_empty() {
        session_type.to_string()
    } else {
        trigger.to_string()
    }
}

pub fn resolve_type_filter(types: Option<&[String]>) -> Option<Vec<String>> {
    let types = types?;
    let mut resolved = Vec::new();
    for t in types {
        if !resolved.contains(t) {
            resolved.push(t.clone());
        }
        for (old, new) in EVENT_TYPE_ALIASES {
            let alias = if t == new {
                Some(old)
            } else if t == old {
                Some(new)
            } else {
                None
            };
            if let Some(alias) = alias
                && !resolved.iter().any(|x| x == alias)
            {
                resolved.push(alias.to_string());
            }
        }
    }
    Some(resolved)
}

#[derive(Debug, Clone, Default)]
pub struct ActivityFields {
    pub content: String,
    pub summary: String,
    pub from_person: String,
    pub to_person: String,
    pub channel: String,
    pub tool: String,
    pub via: String,
    /// Explicit activity context. `None` falls back to the bound session context.
    pub ctx: Option<String>,
    pub meta: Map<String, Value>,
    pub origin: String,
    pub origin_chain: Vec<String>,
    /// Suppress write errors (v1 `safe=True`).
    pub safe: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityEntry {
    pub ts: String,
    pub r#type: String,
    pub content: String,
    pub summary: String,
    pub from_person: String,
    pub to_person: String,
    pub channel: String,
    pub tool: String,
    pub via: String,
    pub meta: Map<String, Value>,
    pub origin: String,
    pub origin_chain: Vec<String>,
    pub ctx: String,
    pub line_number: usize,
    pub anima_name: String,
}

impl ActivityEntry {
    /// Port of `ActivityEntry.to_dict`: truthy fields only, legacy `from`/`to`
    /// keys appended at the end exactly like v1's dict pop/insert order.
    pub fn to_dict(&self) -> Map<String, Value> {
        let mut d = Map::new();
        if !self.ts.is_empty() {
            d.insert("ts".into(), json!(self.ts));
        }
        if !self.r#type.is_empty() {
            d.insert("type".into(), json!(self.r#type));
        }
        if !self.content.is_empty() {
            d.insert("content".into(), json!(self.content));
        }
        if !self.summary.is_empty() {
            d.insert("summary".into(), json!(self.summary));
        }
        if !self.channel.is_empty() {
            d.insert("channel".into(), json!(self.channel));
        }
        if !self.tool.is_empty() {
            d.insert("tool".into(), json!(self.tool));
        }
        if !self.via.is_empty() {
            d.insert("via".into(), json!(self.via));
        }
        if !self.meta.is_empty() {
            d.insert("meta".into(), Value::Object(self.meta.clone()));
        }
        if !self.origin.is_empty() {
            d.insert("origin".into(), json!(self.origin));
        }
        if !self.origin_chain.is_empty() {
            d.insert("origin_chain".into(), json!(self.origin_chain));
        }
        if !self.ctx.is_empty() {
            d.insert("ctx".into(), json!(self.ctx));
        }
        if !self.from_person.is_empty() {
            d.insert("from".into(), json!(self.from_person));
        }
        if !self.to_person.is_empty() {
            d.insert("to".into(), json!(self.to_person));
        }
        d
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.to_dict())
    }

    /// Port of `ActivityEntry.to_api_dict`.
    pub fn to_api_dict(&self, anima_name: &str) -> Map<String, Value> {
        let name = if anima_name.is_empty() {
            &self.anima_name
        } else {
            anima_name
        };
        let mut d = Map::new();
        d.insert(
            "id".into(),
            json!(format!(
                "{name}:{}:{}:{}",
                self.ts, self.r#type, self.line_number
            )),
        );
        d.insert("ts".into(), json!(self.ts));
        d.insert("type".into(), json!(self.r#type));
        d.insert("anima".into(), json!(name));
        d.insert("summary".into(), json!(self.summary));
        d.insert("content".into(), json!(self.content));
        d.insert("from_person".into(), json!(self.from_person));
        d.insert("to_person".into(), json!(self.to_person));
        d.insert("channel".into(), json!(self.channel));
        d.insert("tool".into(), json!(self.tool));
        d.insert("via".into(), json!(self.via));
        d.insert("ctx".into(), json!(self.ctx));
        d.insert("meta".into(), Value::Object(self.meta.clone()));
        d
    }
}

fn raw_string(raw: &Map<String, Value>, key: &str) -> String {
    match raw.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

impl ActivityEntry {
    /// Build from a raw JSON map, applying v1 legacy aliases (`event`,
    /// `timestamp`, `from`, `to`) and ignoring unknown fields.
    pub fn from_raw_map(mut raw: Map<String, Value>) -> Option<Self> {
        if !raw.contains_key("type")
            && let Some(event) = raw.remove("event")
        {
            raw.insert("type".into(), event);
        }
        if !raw.contains_key("ts")
            && let Some(timestamp) = raw.remove("timestamp")
        {
            raw.insert("ts".into(), timestamp);
        }
        if let Some(from) = raw.remove("from") {
            raw.insert("from_person".into(), from);
        }
        if let Some(to) = raw.remove("to") {
            raw.insert("to_person".into(), to);
        }
        if !matches!(raw.get("ts"), Some(Value::String(_)))
            || !matches!(raw.get("type"), Some(Value::String(_)))
        {
            return None;
        }
        let meta = match raw.get("meta") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        let origin_chain = match raw.get("origin_chain") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        Some(Self {
            ts: raw_string(&raw, "ts"),
            r#type: raw_string(&raw, "type"),
            content: raw_string(&raw, "content"),
            summary: raw_string(&raw, "summary"),
            from_person: raw_string(&raw, "from_person"),
            to_person: raw_string(&raw, "to_person"),
            channel: raw_string(&raw, "channel"),
            tool: raw_string(&raw, "tool"),
            via: raw_string(&raw, "via"),
            meta,
            origin: raw_string(&raw, "origin"),
            origin_chain,
            ctx: raw_string(&raw, "ctx"),
            line_number: 0,
            anima_name: String::new(),
        })
    }
}

pub type Clock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

/// Process-wide live event destination (port of v1 `_LIVE_EVENT_SINK`).
pub type LiveEventSink = Arc<dyn Fn(&Value) + Send + Sync>;
pub type MonotonicClock = Arc<dyn Fn() -> f64 + Send + Sync>;

static LIVE_EVENT_SINK: OnceLock<Mutex<Option<LiveEventSink>>> = OnceLock::new();
static LIVE_EVENT_RATE_LIMITER: OnceLock<LiveEventRateLimiter> = OnceLock::new();
static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();

/// Port of v1 `set_live_event_sink`.
pub fn set_live_event_sink(sink: Option<LiveEventSink>) {
    let cell = LIVE_EVENT_SINK.get_or_init(|| Mutex::new(None));
    *cell.lock().unwrap_or_else(|e| e.into_inner()) = sink;
}

fn current_live_event_sink() -> Option<LiveEventSink> {
    LIVE_EVENT_SINK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn monotonic_now() -> f64 {
    MONOTONIC_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64()
}

/// Port of v1 `_LiveEventRateLimiter`: per-anima token bucket.
pub struct LiveEventRateLimiter {
    rate: f64,
    capacity: f64,
    buckets: Mutex<HashMap<String, (f64, f64, u64)>>,
    clock: MonotonicClock,
}

impl LiveEventRateLimiter {
    pub fn new(rate: f64, capacity: f64) -> Self {
        Self::with_clock(rate, capacity, Arc::new(monotonic_now))
    }

    /// Build a limiter with an injectable monotonic clock (tests).
    pub fn with_clock(rate: f64, capacity: f64, clock: MonotonicClock) -> Self {
        Self {
            rate,
            capacity,
            buckets: Mutex::new(HashMap::new()),
            clock,
        }
    }

    /// Consume a token; returns `(allowed, drops accumulated since last emit)`.
    pub fn allow(&self, anima_name: &str) -> (bool, u64) {
        let now = (self.clock)();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        let (mut tokens, updated_at, dropped) =
            buckets
                .get(anima_name)
                .copied()
                .unwrap_or((self.capacity, now, 0));
        tokens = self
            .capacity
            .min(tokens + (now - updated_at).max(0.0) * self.rate);
        if tokens < 1.0 {
            buckets.insert(anima_name.to_string(), (tokens, now, dropped + 1));
            return (false, 0);
        }
        buckets.insert(anima_name.to_string(), (tokens - 1.0, now, 0));
        (true, dropped)
    }

    pub fn reset(&self) {
        self.buckets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

fn live_event_rate_limiter() -> &'static LiveEventRateLimiter {
    LIVE_EVENT_RATE_LIMITER.get_or_init(|| LiveEventRateLimiter::new(3.0, 5.0))
}

/// Clear the process-wide live event bucket store (v1 `_live_rate_limiter.reset()`).
pub fn reset_live_event_rate_limiter() {
    if let Some(limiter) = LIVE_EVENT_RATE_LIMITER.get() {
        limiter.reset();
    }
}

#[derive(Clone)]
pub struct ActivityLogger {
    anima_dir: PathBuf,
    log_dir: PathBuf,
    anima_name: String,
    bound_ctx: Arc<std::sync::Mutex<String>>,
    clock: Clock,
}

impl ActivityLogger {
    pub fn new(anima_dir: impl AsRef<Path>) -> Self {
        Self::with_clock_arc(anima_dir, Arc::new(now_local))
    }

    pub fn with_clock<F>(anima_dir: impl AsRef<Path>, clock: F) -> Self
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        Self::with_clock_arc(anima_dir, Arc::new(clock))
    }

    pub fn with_clock_arc(anima_dir: impl AsRef<Path>, clock: Clock) -> Self {
        let anima_dir = anima_dir.as_ref().to_path_buf();
        let log_dir = anima_dir.join("activity_log");
        let anima_name = anima_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        Self {
            anima_dir,
            log_dir,
            anima_name,
            bound_ctx: Arc::new(std::sync::Mutex::new(String::new())),
            clock,
        }
    }

    pub fn anima_dir(&self) -> &Path {
        &self.anima_dir
    }
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
    pub fn anima_name(&self) -> &str {
        &self.anima_name
    }

    /// Bind the context used when a log call omits `ctx` (v1
    /// `bind_runtime_session`).
    pub fn bind_context(&self, trigger: &str, session_type: &str) {
        let ctx = activity_context_from_trigger(trigger, session_type);
        self.set_bound_context(&ctx);
    }

    /// Bind a pre-resolved v1 activity context label.
    pub fn set_bound_context(&self, ctx: &str) {
        *self.bound_ctx.lock().unwrap_or_else(|e| e.into_inner()) = ctx.to_string();
    }

    pub fn clear_context(&self) {
        *self.bound_ctx.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
    }

    pub fn resolve_context(&self, ctx: Option<&str>) -> String {
        if let Some(ctx) = ctx {
            return ctx.to_string();
        }
        self.bound_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    fn now_iso(&self) -> String {
        format_iso(&self.now())
    }

    /// Record an activity entry, matching v1 `ActivityLogger.log`.
    pub fn log(&self, event_type: &str, fields: ActivityFields) -> Result<ActivityEntry> {
        self.log_with_ts(self.now_iso(), event_type, fields)
    }

    /// Record an activity entry with an explicit timestamp (steer responses reuse the
    /// `message_received` timestamp).
    pub fn log_at(
        &self,
        ts: impl Into<String>,
        event_type: &str,
        fields: ActivityFields,
    ) -> Result<ActivityEntry> {
        self.log_with_ts(ts.into(), event_type, fields)
    }

    fn log_with_ts(
        &self,
        ts: String,
        event_type: &str,
        fields: ActivityFields,
    ) -> Result<ActivityEntry> {
        let content = if fields.content.chars().count() > MAX_CONTENT_CHARS {
            let original_len = fields.content.chars().count();
            let truncated: String = fields.content.chars().take(MAX_CONTENT_CHARS).collect();
            format!(
                "{}\n... (truncated {} chars → {})",
                truncated,
                format_with_commas(original_len),
                format_with_commas(MAX_CONTENT_CHARS)
            )
        } else {
            fields.content.clone()
        };
        let entry = ActivityEntry {
            ts,
            r#type: event_type.to_string(),
            content,
            summary: fields.summary,
            from_person: fields.from_person,
            to_person: fields.to_person,
            channel: fields.channel,
            tool: fields.tool,
            via: fields.via,
            ctx: self.resolve_context(fields.ctx.as_deref()),
            meta: fields.meta,
            origin: fields.origin,
            origin_chain: fields.origin_chain,
            line_number: 0,
            anima_name: self.anima_name.clone(),
        };
        let write_result = self.append(&entry);
        self.emit_live_event(&entry);
        match write_result {
            Ok(()) => Ok(entry),
            Err(_err) if fields.safe => Ok(entry),
            Err(err) => Err(anyhow!("Activity log write failed: {err}")),
        }
    }

    fn emit_live_event(&self, entry: &ActivityEntry) {
        let sink = current_live_event_sink();
        self.emit_live_event_inner(entry, sink.as_ref(), live_event_rate_limiter());
    }

    /// Inner emitter with explicit sink/limiter so tests do not touch global state.
    fn emit_live_event_inner(
        &self,
        entry: &ActivityEntry,
        sink: Option<&LiveEventSink>,
        limiter: &LiveEventRateLimiter,
    ) {
        const TASK_LIFECYCLE: [&str; 4] = [
            "task_created",
            "task_updated",
            "task_exec_start",
            "task_exec_end",
        ];
        const LIVE_EVENT_TYPES: [&str; 8] = [
            "inbox_processing_start",
            "inbox_processing_end",
            "message_sent",
            "response_sent",
            "external_reply_sent",
            "channel_post",
            "human_notify",
            "human_reply",
        ];
        let is_lifecycle = TASK_LIFECYCLE.contains(&entry.r#type.as_str());
        let is_live = entry.r#type == "tool_use"
            || entry.r#type == "tool_result"
            || is_lifecycle
            || LIVE_EVENT_TYPES.contains(&entry.r#type.as_str());
        if !is_live {
            return;
        }
        let dropped = if is_lifecycle {
            0
        } else {
            let (allowed, dropped) = limiter.allow(&self.anima_name);
            if !allowed {
                return;
            }
            dropped
        };
        fn truthy(value: Option<&Value>) -> bool {
            match value {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
                Some(Value::String(s)) => !s.is_empty(),
                Some(Value::Array(a)) => !a.is_empty(),
                Some(Value::Object(o)) => !o.is_empty(),
            }
        }
        let is_error = truthy(entry.meta.get("is_error"))
            || entry.meta.get("result_status").and_then(Value::as_str) == Some("fail");
        let kind = if entry.r#type == "tool_use" || entry.r#type == "tool_result" {
            entry.r#type.clone()
        } else {
            String::new()
        };
        let mut data = Map::new();
        data.insert("name".into(), Value::String(self.anima_name.clone()));
        data.insert("type".into(), Value::String(entry.r#type.clone()));
        data.insert("kind".into(), Value::String(kind));
        data.insert("tool".into(), Value::String(entry.tool.clone()));
        data.insert("is_error".into(), Value::Bool(is_error));
        data.insert(
            "summary".into(),
            Value::String(entry.summary.chars().take(200).collect()),
        );
        data.insert(
            "content".into(),
            Value::String(entry.content.chars().take(200).collect()),
        );
        data.insert(
            "from_person".into(),
            Value::String(entry.from_person.clone()),
        );
        data.insert("to_person".into(), Value::String(entry.to_person.clone()));
        data.insert("channel".into(), Value::String(entry.channel.clone()));
        data.insert("ctx".into(), Value::String(entry.ctx.clone()));
        data.insert("ts".into(), Value::String(entry.ts.clone()));
        data.insert("meta".into(), Value::Object(entry.meta.clone()));
        if dropped > 0 {
            data.insert("dropped".into(), json!(dropped));
        }
        let mut payload = Map::new();
        payload.insert("event".into(), Value::String("anima.tool_activity".into()));
        payload.insert("data".into(), Value::Object(data));
        let payload = Value::Object(payload);
        if let Some(sink) = sink
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(&payload))).is_ok()
        {
            return;
        }
        let parent = self.anima_dir.parent();
        let Some(parent) = parent else { return };
        if parent.file_name().and_then(|s| s.to_str()) != Some("animas") {
            return;
        }
        let Some(data_root) = parent.parent() else {
            return;
        };
        let event_dir = data_root.join("run").join("events").join(&self.anima_name);
        if fs::create_dir_all(&event_dir).is_err() {
            return;
        }
        let text = serialize_json_compact(&payload);
        let name = format!(
            "ta_{}.json",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let _ = atomic_write_bytes(&event_dir.join(name), text.as_bytes(), None, false);
    }

    fn append(&self, entry: &ActivityEntry) -> std::result::Result<(), String> {
        fs::create_dir_all(&self.log_dir).map_err(|e| e.to_string())?;
        let date_str: String = entry.ts.chars().take(10).collect();
        let path = self.log_dir.join(format!("{date_str}.jsonl"));
        let payload = format!("{}\n", serialize_json_compact(&entry.to_value()));
        let lock_path = sibling_lock_path(&path);
        let _guard = locked_path(&lock_path, true, true, true, false).map_err(|e| e.to_string())?;
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o644)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.write_all(payload.as_bytes())
            .map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Port of `ActivityLogger._load_entries`.
    pub fn load_entries(
        &self,
        days: i64,
        hours: Option<f64>,
        types: Option<&[String]>,
        involving: Option<&str>,
        since: Option<&DateTime<FixedOffset>>,
        until: Option<&DateTime<FixedOffset>>,
    ) -> Vec<ActivityEntry> {
        let now = self.now();
        let today = now.date_naive();
        let type_set = resolve_type_filter(types);

        let mut scan_days = days;
        let mut cutoff: Option<DateTime<FixedOffset>> = None;
        if let Some(since) = since {
            cutoff = Some(*since);
            let since_date = since.date_naive();
            let delta_days = if since_date <= today {
                (today - since_date).num_days()
            } else {
                0
            };
            scan_days = delta_days + 1;
        } else if let Some(hours) = hours {
            scan_days = (hours / 24.0).ceil() as i64 + 1;
            cutoff = Some(now - chrono::Duration::seconds((hours * 3600.0) as i64));
        }

        let mut entries: Vec<ActivityEntry> = Vec::new();
        for day_offset in 0..scan_days.max(0) {
            let target = today - chrono::Duration::days(day_offset);
            if let Some(until) = until
                && target > until.date_naive()
            {
                continue;
            }
            if let Some(cutoff) = cutoff
                && target < cutoff.date_naive()
            {
                continue;
            }
            let path = self.log_dir.join(format!("{target}.jsonl"));
            if !path.exists() {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for (index, raw_line) in text.lines().enumerate() {
                let line_num = index + 1;
                let line = raw_line.trim();
                if line.is_empty() {
                    continue;
                }
                if line.chars().count() > MAX_CONTENT_CHARS * 2 {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let Value::Object(mut raw) = value else {
                    continue;
                };
                // Aliases are normalized in ActivityEntry::from_raw_map after
                // filtering; filter checks support both legacy and new names.
                let entry_type = raw
                    .get("type")
                    .or_else(|| raw.get("event"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(set) = &type_set
                    && !set.iter().any(|t| t == entry_type)
                {
                    continue;
                }
                if let Some(name) = involving {
                    let involves = raw
                        .get("from")
                        .or_else(|| raw.get("from_person"))
                        .and_then(Value::as_str)
                        == Some(name)
                        || raw
                            .get("to")
                            .or_else(|| raw.get("to_person"))
                            .and_then(Value::as_str)
                            == Some(name)
                        || raw.get("channel").and_then(Value::as_str) == Some(name);
                    if !involves {
                        continue;
                    }
                }
                let ts_raw = raw.get("ts").or_else(|| raw.get("timestamp")).cloned();
                let ts_string = match &ts_raw {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                if let Some(cutoff) = cutoff
                    && let Some(ts) = parse_ts_for_filter(&ts_string, *cutoff.offset())
                    && ts < cutoff
                {
                    continue;
                }
                if let Some(until) = until
                    && let Some(ts) = parse_ts_for_filter(&ts_string, *until.offset())
                    && ts > *until
                {
                    continue;
                }
                let Some(mut entry) = ActivityEntry::from_raw_map(std::mem::take(&mut raw)) else {
                    continue;
                };
                entry.line_number = line_num;
                entry.anima_name = self.anima_name.clone();
                entries.push(entry);
            }
        }
        entries.sort_by(|a, b| a.ts.cmp(&b.ts));
        entries
    }

    /// Port of `ActivityLogger.recent`.
    pub fn recent(
        &self,
        days: i64,
        limit: i64,
        types: Option<&[String]>,
        involving: Option<&str>,
    ) -> Vec<ActivityEntry> {
        let mut entries = self.load_entries(days, None, types, involving, None, None);
        if limit > 0 && entries.len() as i64 > limit {
            let keep = limit as usize;
            let start = entries.len() - keep;
            entries = entries[start..].to_vec();
        }
        entries
    }

    /// Port of `ActivityLogger.recent_page` (newest first).
    pub fn recent_page(
        &self,
        days: i64,
        hours: Option<f64>,
        limit: i64,
        offset: i64,
        types: Option<&[String]>,
        involving: Option<&str>,
    ) -> ActivityPage {
        let offset = offset.max(0);
        let mut all_entries = self.load_entries(days, hours, types, involving, None, None);
        let total = all_entries.len() as i64;
        all_entries.reverse();
        let offset_usize = offset as usize;
        if limit <= 0 {
            let page = if offset_usize >= all_entries.len() {
                Vec::new()
            } else {
                all_entries[offset_usize..].to_vec()
            };
            return ActivityPage {
                entries: page,
                total,
                offset,
                limit: total,
                has_more: false,
            };
        }
        let limit = limit.min(500);
        let limit_usize = limit as usize;
        let page = if offset_usize >= all_entries.len() {
            Vec::new()
        } else {
            let end = (offset_usize + limit_usize).min(all_entries.len());
            all_entries[offset_usize..end].to_vec()
        };
        ActivityPage {
            entries: page,
            total,
            offset,
            limit,
            has_more: offset + limit < total,
        }
    }

    /// Port of `ActivityLogger.find_group_by_id` (`core/activity/timeline.py`).
    pub fn find_group_by_id(&self, group_id: &str, hours_window: i64) -> Option<Value> {
        const GROUP_TYPES: &[&str] = &[
            "heartbeat",
            "chat",
            "dm",
            "cron",
            "task",
            "inbox",
            "task_exec",
            "single",
        ];
        let rest = group_id.strip_prefix("grp-")?;
        let (identity, group_type) = rest.rsplit_once(':')?;
        if !GROUP_TYPES.contains(&group_type) {
            return None;
        }
        let prefix = format!("{}:", self.anima_name);
        let start_ts = identity.strip_prefix(&prefix)?;
        let offset = *self.now().offset();
        let start =
            crate::rt::prompt_inputs::fsutil::parse_python_datetime(start_ts, offset).ok()?;
        let target_log = self.log_dir.join(format!("{}.jsonl", start.date_naive()));
        if !target_log.exists() {
            return None;
        }
        let window = chrono::Duration::hours(hours_window);
        let since = start - window;
        let until = start + window;
        let entries = self.load_entries(2, None, None, None, Some(&since), Some(&until));
        group_by_trigger(&entries)
            .into_iter()
            .find(|group| group.get("id").and_then(Value::as_str) == Some(group_id))
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

/// Python `_first`: first non-empty stripped string among values.
fn first_nonempty(values: &[Option<&Value>]) -> String {
    for value in values {
        let Some(value) = value else { continue };
        if value.is_null() {
            continue;
        }
        let text = match value {
            Value::String(s) => s.trim().to_string(),
            other => py_str(other).trim().to_string(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn meta_of(entry: &ActivityEntry) -> &Map<String, Value> {
    // ActivityEntry.meta is already a map; empty maps are fine.
    &entry.meta
}

fn entry_api_value(entry: &ActivityEntry, tool_result: Option<&Value>) -> Value {
    let mut map = entry.to_api_dict("");
    if entry.r#type == "tool_use"
        && let Some(result) = tool_result
    {
        map.insert("tool_result".into(), result.clone());
    }
    Value::Object(map)
}

struct PairedEntry<'a> {
    entry: &'a ActivityEntry,
    tool_result: Option<Value>,
}

fn tool_time_diff(a: &str, b: &str) -> f64 {
    let offset = crate::rt::state::app_offset();
    let Some(ta) = crate::rt::prompt_inputs::fsutil::parse_python_datetime(a, offset).ok() else {
        return f64::INFINITY;
    };
    let Some(tb) = crate::rt::prompt_inputs::fsutil::parse_python_datetime(b, offset).ok() else {
        return f64::INFINITY;
    };
    let delta = ta.with_timezone(&chrono::Utc) - tb.with_timezone(&chrono::Utc);
    (delta.num_microseconds().unwrap_or(0) as f64 / 1_000_000.0).abs()
}

fn find_tool_result_fallback(entries: &[ActivityEntry], at: usize) -> Option<usize> {
    let tool_use = &entries[at];
    for (idx, entry) in entries.iter().enumerate().skip(at + 1) {
        if entry.r#type == "tool_result"
            && entry.tool == tool_use.tool
            && tool_time_diff(&tool_use.ts, &entry.ts) < 300.0
        {
            return Some(idx);
        }
        if entry.r#type == "message_received" || entry.r#type == "response_sent" {
            break;
        }
    }
    None
}

/// Port of `TimelineMixin._pair_tool_results` plus tool_result attachment.
fn pair_tool_results(entries: &[ActivityEntry]) -> Vec<PairedEntry<'_>> {
    let mut result_by_id: HashMap<String, usize> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if entry.r#type != "tool_result" {
            continue;
        }
        if let Some(value) = entry.meta.get("tool_use_id")
            && py_truthy(value)
        {
            result_by_id.insert(py_str(value), idx);
        }
    }
    let mut paired_ids: HashSet<usize> = HashSet::new();
    let mut tool_results: HashMap<usize, Value> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if entry.r#type != "tool_use" {
            continue;
        }
        let tid = entry
            .meta
            .get("tool_use_id")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .unwrap_or_default();
        let mut result_idx = if tid.is_empty() {
            None
        } else {
            result_by_id.get(&tid).copied()
        };
        if result_idx.is_none() {
            result_idx = find_tool_result_fallback(entries, idx);
        }
        let Some(result_idx) = result_idx else {
            continue;
        };
        let result = &entries[result_idx];
        let result_dict = result.to_api_dict("");
        let id = result_dict.get("id").cloned().unwrap_or(json!(""));
        let content = if !result.content.is_empty() {
            result.content.clone()
        } else {
            result.summary.clone()
        };
        let is_error = result.meta.get("is_error").is_some_and(py_truthy)
            || result.meta.get("result_status").and_then(Value::as_str) == Some("fail");
        tool_results.insert(
            idx,
            json!({
                "id": id,
                "ts": result.ts,
                "type": result.r#type,
                "content": content,
                "is_error": is_error,
            }),
        );
        paired_ids.insert(result_idx);
    }
    entries
        .iter()
        .enumerate()
        .filter(|(idx, _)| !paired_ids.contains(idx))
        .map(|(idx, entry)| PairedEntry {
            entry,
            tool_result: tool_results.get(&idx).cloned(),
        })
        .collect()
}

fn open_group(entry: &ActivityEntry, event_dict: Value) -> Value {
    let gtype = match entry.r#type.as_str() {
        "heartbeat_start" => "heartbeat",
        "message_received" => {
            let from_type = first_nonempty(&[meta_of(entry).get("from_type")]);
            let from_type = if from_type.is_empty() {
                "human".to_string()
            } else {
                from_type
            };
            if from_type == "anima" { "dm" } else { "chat" }
        }
        "cron_executed" => "cron",
        "task_created" | "task_updated" => "task",
        "inbox_processing_start" => "inbox",
        "task_exec_start" => "task_exec",
        _ => "single",
    };
    let mut summary = if !entry.summary.is_empty() {
        entry.summary.clone()
    } else {
        first_nonempty(&[meta_of(entry).get("task_name")])
    };
    if gtype == "dm" {
        summary = first_nonempty(&[
            Some(&Value::String(entry.from_person.clone())),
            Some(&Value::String(entry.to_person.clone())),
            Some(&Value::String(summary)),
        ]);
    }
    let anima = entry.anima_name.clone();
    json!({
        "id": format!("grp-{anima}:{}:{gtype}", entry.ts),
        "type": gtype,
        "anima": anima,
        "ctx": entry.ctx,
        "start_ts": entry.ts,
        "end_ts": entry.ts,
        "summary": summary,
        "event_count": 1,
        "is_open": true,
        "events": [event_dict],
    })
}

fn make_single_group(entry: &ActivityEntry, event_dict: Value) -> Value {
    let anima = entry.anima_name.clone();
    json!({
        "id": format!("grp-{anima}:{}:single", entry.ts),
        "type": "single",
        "anima": anima,
        "ctx": entry.ctx,
        "start_ts": entry.ts,
        "end_ts": entry.ts,
        "summary": entry.summary,
        "event_count": 1,
        "is_open": false,
        "events": [event_dict],
    })
}

fn group_events_len(group: &Value) -> usize {
    group
        .get("events")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn append_group_event(group: &mut Value, event_dict: Value, ts: &str) {
    if let Some(events) = group.get_mut("events").and_then(Value::as_array_mut) {
        events.push(event_dict);
    }
    group["end_ts"] = json!(ts);
}

fn finalize_group(group: &mut Value) {
    group["event_count"] = json!(group_events_len(group));
}

fn find_recent_group(
    groups: &[Value],
    anima: &str,
    gtype: Option<&str>,
    preferred_ctx: &str,
) -> Option<usize> {
    let prefer = preferred_ctx;
    let mut fallback = None;
    for idx in (0..groups.len()).rev() {
        let grp = &groups[idx];
        if grp.get("anima").and_then(Value::as_str) != Some(anima) {
            continue;
        }
        if let Some(gtype) = gtype
            && grp.get("type").and_then(Value::as_str) != Some(gtype)
        {
            continue;
        }
        let ctx = grp.get("ctx").and_then(Value::as_str).unwrap_or("");
        if !prefer.is_empty() && ctx == prefer {
            return Some(idx);
        }
        if fallback.is_none() {
            fallback = Some(idx);
        }
        if prefer.is_empty() {
            return Some(idx);
        }
    }
    fallback
}

fn close_types(group_type: &str) -> &'static [&'static str] {
    match group_type {
        "heartbeat" => &["heartbeat_end"],
        "chat" => &["response_sent"],
        "dm" => &["response_sent", "message_sent", "dm_sent"],
        "inbox" => &["inbox_processing_end"],
        _ => &[],
    }
}

const TRIGGER_TYPES: &[&str] = &[
    "heartbeat_start",
    "message_received",
    "cron_executed",
    "task_created",
    "task_updated",
    "inbox_processing_start",
    "task_exec_start",
];

/// Port of `ActivityLogger.group_by_trigger` (`core/activity/timeline.py`).
pub fn group_by_trigger(entries: &[ActivityEntry]) -> Vec<Value> {
    let paired = pair_tool_results(entries);
    let mut groups: Vec<Value> = Vec::new();
    // Keyed by (anima, ctx); Vec preserves Python dict insertion order.
    let mut active: Vec<((String, String), Value)> = Vec::new();

    for paired_entry in paired {
        let entry = paired_entry.entry;
        let etype = entry.r#type.as_str();
        let anima = entry.anima_name.as_str();
        let ctx = entry.ctx.as_str();
        let event_dict = entry_api_value(entry, paired_entry.tool_result.as_ref());
        let is_trigger = TRIGGER_TYPES.contains(&etype);

        if is_trigger {
            if let Some(idx) = active
                .iter()
                .position(|(key, _)| key.0 == anima && key.1 == ctx)
            {
                let mut same = active.remove(idx).1;
                same["is_open"] = json!(false);
                finalize_group(&mut same);
                groups.push(same);
            }
            let group = open_group(entry, event_dict);
            active.push(((anima.to_string(), ctx.to_string()), group));
            continue;
        }

        if etype == "heartbeat_end" {
            let hb_idx = active
                .iter()
                .position(|(key, group)| {
                    key.0 == anima
                        && key.1 == ctx
                        && group.get("type").and_then(Value::as_str) == Some("heartbeat")
                })
                .or_else(|| {
                    active.iter().position(|(key, group)| {
                        key.0 == anima
                            && group.get("type").and_then(Value::as_str) == Some("heartbeat")
                    })
                });
            if let Some(idx) = hb_idx {
                let mut group = active.remove(idx).1;
                append_group_event(&mut group, event_dict, &entry.ts);
                group["is_open"] = json!(false);
                if !entry.summary.is_empty() {
                    group["summary"] = json!(entry.summary);
                }
                finalize_group(&mut group);
                groups.push(group);
                continue;
            }
            if let Some(idx) = find_recent_group(&groups, anima, Some("heartbeat"), ctx) {
                append_group_event(&mut groups[idx], event_dict, &entry.ts);
                groups[idx]["is_open"] = json!(false);
                if !entry.summary.is_empty() {
                    groups[idx]["summary"] = json!(entry.summary);
                }
                groups[idx]["event_count"] = json!(group_events_len(&groups[idx]));
                continue;
            }
            if let Some(idx) = active
                .iter()
                .position(|(key, _)| key.0 == anima && key.1 == ctx)
            {
                append_group_event(&mut active[idx].1, event_dict, &entry.ts);
                continue;
            }
        }

        if let Some(idx) = active
            .iter()
            .position(|(key, _)| key.0 == anima && key.1 == ctx)
        {
            let close = active[idx]
                .1
                .get("type")
                .and_then(Value::as_str)
                .map(|group_type| close_types(group_type).contains(&etype))
                .unwrap_or(false);
            append_group_event(&mut active[idx].1, event_dict, &entry.ts);
            if close {
                let mut group = active.remove(idx).1;
                group["is_open"] = json!(false);
                finalize_group(&mut group);
                groups.push(group);
            }
            continue;
        }

        if let Some(idx) = find_recent_group(&groups, anima, None, ctx) {
            append_group_event(&mut groups[idx], event_dict, &entry.ts);
            groups[idx]["event_count"] = json!(group_events_len(&groups[idx]));
            continue;
        }

        groups.push(make_single_group(entry, event_dict));
    }

    for (_, mut group) in active {
        finalize_group(&mut group);
        groups.push(group);
    }

    groups
}

const VISIBLE_TOOL_NAMES: &[&str] = &[
    "delegate_task",
    "update_task",
    "backlog_task",
    "submit_tasks",
    "call_human",
    "post_channel",
    "send_message",
];
const COMPLETED_STATUSES: &[&str] = &[
    "done",
    "completed",
    "closed",
    "resolved",
    "success",
    "succeeded",
    "finished",
];

fn semantic_meta(event: &Value) -> Option<&Map<String, Value>> {
    event.get("meta").and_then(Value::as_object)
}

fn semantic_events(group: &Value) -> Vec<&Value> {
    group
        .get("events")
        .and_then(Value::as_array)
        .map(|events| events.iter().filter(|event| event.is_object()).collect())
        .unwrap_or_default()
}

fn semantic_event_type(event: &Value) -> String {
    first_nonempty(&[event.get("type"), event.get("name")])
}

fn semantic_actor(event: &Value, group: &Value) -> String {
    let meta = semantic_meta(event);
    first_nonempty(&[
        meta.and_then(|m| m.get("actor")),
        meta.and_then(|m| m.get("from_person")),
        event.get("from_person"),
        event.get("from"),
        event.get("anima"),
        group.get("anima"),
        event.get("tool"),
    ])
}

fn semantic_target(event: &Value) -> String {
    let meta = semantic_meta(event);
    first_nonempty(&[
        meta.and_then(|m| m.get("target")),
        meta.and_then(|m| m.get("to_person")),
        meta.and_then(|m| m.get("assignee")),
        meta.and_then(|m| m.get("assigned_to")),
        meta.and_then(|m| m.get("delegatee")),
        event.get("to_person"),
        event.get("to"),
    ])
}

fn semantic_channel(event: &Value) -> String {
    first_nonempty(&[
        semantic_meta(event).and_then(|m| m.get("channel")),
        event.get("channel"),
    ])
    .trim_start_matches('#')
    .to_string()
}

fn semantic_tool(event: &Value) -> String {
    first_nonempty(&[
        semantic_meta(event).and_then(|m| m.get("tool")),
        event.get("tool"),
        event.get("tool_name"),
    ])
}

fn semantic_summary(event: &Value) -> String {
    let meta = semantic_meta(event);
    first_nonempty(&[
        event.get("summary"),
        meta.and_then(|m| m.get("summary")),
        meta.and_then(|m| m.get("text")),
        event.get("content"),
        meta.and_then(|m| m.get("task_name")),
        meta.and_then(|m| m.get("title")),
    ])
}

fn semantic_tool_result_summary(event: &Value) -> String {
    let Some(result) = event.get("tool_result").and_then(Value::as_object) else {
        return String::new();
    };
    first_nonempty(&[result.get("summary"), result.get("content")])
}

fn semantic_line_type(kind: &str, event: &Value, actor: &str, target: &str) -> String {
    if matches!(kind, "delegation" | "channel" | "external") {
        return kind.to_string();
    }
    let from_type = first_nonempty(&[
        semantic_meta(event).and_then(|m| m.get("from_type")),
        event.get("from_type"),
    ]);
    if from_type == "external" {
        return "external".to_string();
    }
    if !actor.is_empty() && !target.is_empty() {
        "internal".to_string()
    } else {
        String::new()
    }
}

fn semantic_is_completed(event: &Value) -> bool {
    let meta = semantic_meta(event);
    let status = first_nonempty(&[
        meta.and_then(|m| m.get("status")),
        meta.and_then(|m| m.get("state")),
        event.get("status"),
    ]);
    COMPLETED_STATUSES.contains(&status.to_lowercase().as_str())
}

fn semantic_source_id(event: &Value, group_index: usize, event_index: usize) -> String {
    let id = first_nonempty(&[event.get("id")]);
    if id.is_empty() {
        format!("{group_index}:{event_index}")
    } else {
        id
    }
}

fn semantic_source_event_ids(event: &Value, group_index: usize, event_index: usize) -> Vec<String> {
    let mut ids = vec![semantic_source_id(event, group_index, event_index)];
    if let Some(result) = event.get("tool_result").and_then(Value::as_object) {
        let result_id = first_nonempty(&[result.get("id")]);
        if !result_id.is_empty() {
            ids.push(result_id);
        }
    }
    ids
}

fn semantic_raw_event_count(events: &[&Value]) -> usize {
    events.len()
        + events
            .iter()
            .filter(|event| {
                event
                    .get("tool_result")
                    .and_then(Value::as_object)
                    .is_some()
            })
            .count()
}

fn semantic_source_types(events: &[&Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for event in events {
        let event_type = semantic_event_type(event);
        for item in [
            event_type,
            if event
                .get("tool_result")
                .and_then(Value::as_object)
                .is_some()
            {
                "tool_result".to_string()
            } else {
                String::new()
            },
        ] {
            if !item.is_empty() && seen.insert(item.clone()) {
                out.push(item);
            }
        }
    }
    out
}

fn semantic_suppressed_count(events: &[&Value]) -> usize {
    let mut count = 0;
    for event in events {
        let event_type = semantic_event_type(event);
        let tool = semantic_tool(event);
        if (event_type == "tool_use" && !VISIBLE_TOOL_NAMES.contains(&tool.as_str()))
            || event_type == "tool_result"
            || (event_type.starts_with("tool_") && event_type != "tool_use")
        {
            count += 1;
        }
        if event
            .get("tool_result")
            .and_then(Value::as_object)
            .is_some()
        {
            count += 1;
        }
    }
    count
}

fn semantic_resolve_group_id(group: &Value) -> String {
    let events = semantic_events(group);
    for (key, prefix) in [
        ("task_id", "task"),
        ("task_name", "task"),
        ("issue_id", "issue"),
        ("github_issue", "issue"),
    ] {
        for event in &events {
            let value = first_nonempty(&[semantic_meta(event).and_then(|m| m.get(key))]);
            if !value.is_empty() {
                return format!("{prefix}:{value}");
            }
        }
    }
    for event in &events {
        let meta = semantic_meta(event);
        let repo = first_nonempty(&[meta.and_then(|m| m.get("repo"))]);
        let number = first_nonempty(&[meta.and_then(|m| m.get("number"))]);
        if !repo.is_empty() && !number.is_empty() {
            return format!("issue:{repo}#{number}");
        }
    }
    for key in ["thread_id", "message_id", "conversation_id"] {
        for event in &events {
            let value = first_nonempty(&[semantic_meta(event).and_then(|m| m.get(key))]);
            if !value.is_empty() {
                return format!("thread:{value}");
            }
        }
    }
    for event in &events {
        let channel = semantic_channel(event);
        if !channel.is_empty() {
            return format!("channel:{channel}");
        }
    }
    let id = first_nonempty(&[group.get("id")]);
    let id = if id.is_empty() {
        "unknown".to_string()
    } else {
        id
    };
    format!("group:{id}")
}

struct SemanticCtx<'a> {
    group: &'a Value,
    group_index: usize,
    group_id: String,
    group_type: String,
    raw_event_count: usize,
    suppressed_count: usize,
    source_types: Vec<String>,
    event_index: usize,
}

impl Clone for SemanticCtx<'_> {
    fn clone(&self) -> Self {
        Self {
            group: self.group,
            group_index: self.group_index,
            group_id: self.group_id.clone(),
            group_type: self.group_type.clone(),
            raw_event_count: self.raw_event_count,
            suppressed_count: self.suppressed_count,
            source_types: self.source_types.clone(),
            event_index: self.event_index,
        }
    }
}

struct EmitSpec {
    actor: String,
    target: String,
    kind: &'static str,
    label: String,
    summary: String,
    importance: i64,
    status: &'static str,
    line_type: String,
    channel: String,
    tool: String,
}

impl EmitSpec {
    fn new(
        actor: String,
        target: String,
        kind: &'static str,
        label: String,
        summary: String,
        importance: i64,
        status: &'static str,
    ) -> Self {
        Self {
            actor,
            target,
            kind,
            label,
            summary,
            importance,
            status,
            line_type: String::new(),
            channel: String::new(),
            tool: String::new(),
        }
    }

    fn with_line_type(mut self, value: impl Into<String>) -> Self {
        self.line_type = value.into();
        self
    }

    fn with_channel(mut self, value: impl Into<String>) -> Self {
        self.channel = value.into();
        self
    }

    fn with_tool(mut self, value: impl Into<String>) -> Self {
        self.tool = value.into();
        self
    }
}

fn trim_text(value: &str, limit: usize) -> String {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = text.chars().count();
    if len <= limit {
        return text;
    }
    if limit > 3 {
        let prefix: String = text.chars().take(limit - 3).collect();
        format!("{}...", prefix.trim_end())
    } else {
        text.chars().take(limit).collect()
    }
}

fn semantic_emit(event: &Value, ctx: &SemanticCtx, spec: EmitSpec) -> Value {
    let source_id = semantic_source_id(event, ctx.group_index, ctx.event_index);
    let ts = first_nonempty(&[event.get("ts"), event.get("timestamp")]);
    let mut item = json!({
        "id": format!("sem:{}:{source_id}", ctx.group_id),
        "ts": ts,
        "actor": trim_text(&spec.actor, 80),
        "target": trim_text(&spec.target, 80),
        "kind": spec.kind,
        "label": trim_text(&spec.label, 48),
        "summary": trim_text(&spec.summary, 180),
        "importance": spec.importance.clamp(1, 5),
        "group_id": &ctx.group_id,
        "group_type": &ctx.group_type,
        "status": spec.status,
        "source_event_ids": semantic_source_event_ids(event, ctx.group_index, ctx.event_index),
        "raw_event_count": ctx.raw_event_count,
        "line_type": spec.line_type,
        "channel": trim_text(&spec.channel, 80),
        "tool": trim_text(&spec.tool, 80),
        "debug": {
            "suppressed_count": ctx.suppressed_count,
            "source_types": ctx.source_types.clone(),
        },
    });
    let activity_ctx = first_nonempty(&[event.get("ctx")]);
    if !activity_ctx.is_empty() {
        item["ctx"] = json!(activity_ctx);
    }
    item
}

fn semantic_fallback_event(event: &Value, ctx: &SemanticCtx) -> Value {
    let mut source_ids: Vec<String> = Vec::new();
    for (index, source_event) in semantic_events(ctx.group).into_iter().enumerate() {
        source_ids.extend(semantic_source_event_ids(
            source_event,
            ctx.group_index,
            index,
        ));
    }
    let label = if semantic_event_type(event).starts_with("tool") {
        "Tool activity".to_string()
    } else {
        "Activity".to_string()
    };
    let summary = {
        let value = semantic_summary(event);
        if value.is_empty() {
            first_nonempty(&[ctx.group.get("summary")])
        } else {
            value
        }
    };
    let mut item = semantic_emit(
        event,
        ctx,
        EmitSpec::new(
            semantic_actor(event, ctx.group),
            semantic_target(event),
            "other",
            label,
            summary,
            1,
            "progress",
        )
        .with_tool(semantic_tool(event)),
    );
    item["source_event_ids"] = json!(
        source_ids
            .into_iter()
            .filter(|id| !id.is_empty())
            .collect::<Vec<_>>()
    );
    item
}

fn project_tool_use(
    event: &Value,
    ctx: &SemanticCtx,
    actor: String,
    target: String,
    channel: String,
    tool: String,
    summary: String,
) -> Option<Value> {
    if !VISIBLE_TOOL_NAMES.contains(&tool.as_str()) {
        return None;
    }
    let mut kind: &'static str = "tool";
    let mut label = format!("Tool: {tool}");
    let mut importance = 2;
    let mut line_type = String::new();
    let mut event_channel = String::new();
    let mut target = target;
    match tool.as_str() {
        "delegate_task" => {
            kind = "delegation";
            label = if target.is_empty() {
                "Delegated task".to_string()
            } else {
                format!("Delegated to {target}")
            };
            importance = 4;
            line_type = "delegation".to_string();
        }
        "update_task" | "backlog_task" | "submit_tasks" => {
            kind = "task";
            label = format!("Task tool: {tool}");
            importance = 4;
        }
        "post_channel" => {
            kind = "channel";
            label = if channel.is_empty() {
                "Posted to channel".to_string()
            } else {
                format!("Posted to #{channel}")
            };
            importance = 4;
            line_type = "channel".to_string();
            target = if channel.is_empty() {
                target
            } else {
                format!("#{channel}")
            };
            event_channel = channel;
        }
        "send_message" | "call_human" => {
            kind = "external";
            label = if tool == "send_message" {
                "External message".to_string()
            } else {
                "Human call".to_string()
            };
            importance = 4;
            line_type = "external".to_string();
        }
        _ => {}
    }
    let summary = if summary.is_empty() {
        semantic_tool_result_summary(event)
    } else {
        summary
    };
    Some(semantic_emit(
        event,
        ctx,
        EmitSpec::new(actor, target, kind, label, summary, importance, "progress")
            .with_line_type(line_type)
            .with_channel(event_channel)
            .with_tool(tool),
    ))
}

fn project_semantic_event(event: &Value, ctx: &SemanticCtx) -> Option<Value> {
    let event_type = semantic_event_type(event);
    let actor = semantic_actor(event, ctx.group);
    let target = semantic_target(event);
    let channel = semantic_channel(event);
    let tool = semantic_tool(event);
    let summary = semantic_summary(event);

    if event_type == "tool_use" {
        return project_tool_use(event, ctx, actor, target, channel, tool, summary);
    }
    if event_type == "tool_result" || (event_type.starts_with("tool_") && event_type != "tool_use")
    {
        return None;
    }

    if event_type == "message_received" || event_type == "dm_received" {
        let line_target = target.clone();
        let target = if target.is_empty() {
            first_nonempty(&[event.get("anima"), ctx.group.get("anima")])
        } else {
            target
        };
        let label = format!(
            "Message from {}",
            if actor.is_empty() {
                "unknown"
            } else {
                actor.as_str()
            }
        );
        let line_type = semantic_line_type("message", event, &actor, &line_target);
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(actor, target, "message", label, summary, 4, "started")
                .with_line_type(line_type),
        ));
    }

    if event_type == "message_sent" || event_type == "dm_sent" {
        let is_delegation = first_nonempty(&[
            semantic_meta(event).and_then(|m| m.get("intent")),
            event.get("intent"),
        ]) == "delegation";
        let label = if is_delegation && !target.is_empty() {
            format!("Delegated to {target}")
        } else {
            format!(
                "Message to {}",
                if target.is_empty() {
                    "recipient"
                } else {
                    target.as_str()
                }
            )
        };
        let kind = if is_delegation {
            "delegation"
        } else {
            "message"
        };
        let line_type = if is_delegation {
            "delegation".to_string()
        } else {
            semantic_line_type("message", event, &actor, &target)
        };
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                target,
                kind,
                label,
                summary,
                if is_delegation { 4 } else { 3 },
                "progress",
            )
            .with_line_type(line_type),
        ));
    }

    if event_type == "response_sent" || event_type == "external_reply_sent" {
        let label = if target.is_empty() {
            "Response sent".to_string()
        } else {
            format!("Responded to {target}")
        };
        let line_type = semantic_line_type("response", event, &actor, &target);
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(actor, target, "response", label, summary, 3, "completed")
                .with_line_type(line_type),
        ));
    }

    if event_type == "channel_post" {
        let target = if channel.is_empty() {
            target
        } else {
            format!("#{channel}")
        };
        let label = if channel.is_empty() {
            "Channel post".to_string()
        } else {
            format!("Posted to #{channel}")
        };
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(actor, target, "channel", label, summary, 4, "progress")
                .with_line_type("channel")
                .with_channel(channel)
                .with_tool(tool),
        ));
    }

    if event_type == "task_created" || event_type == "task_updated" {
        let completed = semantic_is_completed(event);
        let label = if event_type == "task_created" {
            "Task created".to_string()
        } else if completed {
            "Task completed".to_string()
        } else {
            "Task updated".to_string()
        };
        let summary = if summary.is_empty() {
            first_nonempty(&[semantic_meta(event).and_then(|m| m.get("task_name"))])
        } else {
            summary
        };
        let status = if event_type == "task_created" {
            "started"
        } else if completed {
            "completed"
        } else {
            "progress"
        };
        let line_type = semantic_line_type("task", event, &actor, &target);
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(actor, target, "task", label, summary, 5, status)
                .with_line_type(line_type),
        ));
    }

    if event_type == "inbox_processing_start" || event_type == "inbox_processing_end" {
        let done = event_type.ends_with("_end");
        let label = if done {
            "Inbox processing completed".to_string()
        } else {
            "Inbox processing started".to_string()
        };
        let line_type = semantic_line_type("inbox", event, &actor, &target);
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                target,
                "inbox",
                label,
                summary,
                4,
                if done { "completed" } else { "started" },
            )
            .with_line_type(line_type)
            .with_channel(channel),
        ));
    }

    if event_type == "heartbeat_start" || event_type == "heartbeat_end" {
        let done = event_type == "heartbeat_end";
        let label = if done {
            "Heartbeat completed".to_string()
        } else {
            "Heartbeat started".to_string()
        };
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                String::new(),
                "heartbeat",
                label,
                summary,
                if done { 3 } else { 2 },
                if done { "completed" } else { "started" },
            ),
        ));
    }

    if event_type == "cron_executed" {
        let task_name = first_nonempty(&[semantic_meta(event).and_then(|m| m.get("task_name"))]);
        let label = if task_name.is_empty() {
            "Cron executed".to_string()
        } else {
            format!("Cron: {task_name}")
        };
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(actor, target, "cron", label, summary, 3, "started"),
        ));
    }

    if event_type == "human_notify" {
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                target,
                "external",
                "Human notification".to_string(),
                summary,
                5,
                "progress",
            )
            .with_line_type("external")
            .with_channel(channel)
            .with_tool(tool),
        ));
    }

    if event_type == "memory_write" {
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                target,
                "memory",
                "Memory updated".to_string(),
                summary,
                2,
                "progress",
            ),
        ));
    }

    if event_type == "error"
        || first_nonempty(&[
            event.get("level"),
            semantic_meta(event).and_then(|m| m.get("level")),
        ])
        .to_lowercase()
            == "error"
    {
        let line_type = semantic_line_type("error", event, &actor, &target);
        return Some(semantic_emit(
            event,
            ctx,
            EmitSpec::new(
                actor,
                target,
                "error",
                "Error".to_string(),
                summary,
                5,
                "failed",
            )
            .with_line_type(line_type)
            .with_tool(tool),
        ));
    }

    None
}

fn project_semantic_group(group: &Value, group_index: usize) -> Vec<Value> {
    let events = semantic_events(group);
    if events.is_empty() {
        return Vec::new();
    }
    let base_ctx = SemanticCtx {
        group,
        group_index,
        group_id: semantic_resolve_group_id(group),
        group_type: {
            let value = first_nonempty(&[group.get("type")]);
            if value.is_empty() {
                "single".to_string()
            } else {
                value
            }
        },
        raw_event_count: semantic_raw_event_count(&events),
        suppressed_count: semantic_suppressed_count(&events),
        source_types: semantic_source_types(&events),
        event_index: 0,
    };
    let mut semantic_events_out = Vec::new();
    let mut fallback_source: Option<&Value> = None;
    for (event_index, event) in events.iter().enumerate() {
        let mut ctx = base_ctx.clone();
        ctx.event_index = event_index;
        if let Some(item) = project_semantic_event(event, &ctx) {
            semantic_events_out.push(item);
        } else if fallback_source.is_none() {
            fallback_source = Some(event);
        }
    }
    if !semantic_events_out.is_empty() {
        return semantic_events_out;
    }
    let fallback = fallback_source.unwrap_or(events[0]);
    vec![semantic_fallback_event(fallback, &base_ctx)]
}

/// Port of `core/activity/replay.py` `build_semantic_replay_events`.
pub fn build_semantic_replay_events(groups: &[Value]) -> Vec<Value> {
    let mut projected = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        projected.extend(project_semantic_group(group, group_index));
    }
    projected.sort_by(|a, b| {
        let ats = a.get("ts").and_then(Value::as_str).unwrap_or("");
        let bts = b.get("ts").and_then(Value::as_str).unwrap_or("");
        let aid = a.get("id").and_then(Value::as_str).unwrap_or("");
        let bid = b.get("id").and_then(Value::as_str).unwrap_or("");
        ats.cmp(bts).then_with(|| aid.cmp(bid))
    });
    projected
}

fn parse_ts_for_filter(value: &str, tz: FixedOffset) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return tz.from_local_datetime(&naive).single();
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return tz.from_local_datetime(&date.and_hms_opt(0, 0, 0)?).single();
    }
    None
}

fn format_with_commas(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    let len = digits.len();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityPage {
    pub entries: Vec<ActivityEntry>,
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
    pub has_more: bool,
}

/// Convenience wrapper matching `ActivityPage` API output shape.
pub fn entry_json(entry: &ActivityEntry) -> Value {
    entry.to_value()
}

fn read_event_file(path: &Path) -> std::result::Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("event file does not hold a JSON object".to_string())
    }
}

/// Port of v1 `_read_event_files` (`server/supervisor/manager.py`).
pub fn read_event_files(events_base: &Path) -> (Vec<(PathBuf, Value)>, Vec<PathBuf>) {
    let mut events = Vec::new();
    let mut unreadable = Vec::new();
    let Ok(anima_dirs) = fs::read_dir(events_base) else {
        return (events, unreadable);
    };
    for anima_dir in anima_dirs.flatten().map(|entry| entry.path()) {
        if !anima_dir.is_dir() {
            continue;
        }
        let mut json_files: Vec<PathBuf> = fs::read_dir(&anima_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".json"))
            })
            .collect();
        json_files.sort();
        for event_file in json_files {
            match read_event_file(&event_file) {
                Ok(data) => events.push((event_file, data)),
                Err(err) => {
                    eprintln!(
                        "Failed to process event file {}: {err}",
                        event_file.display()
                    );
                    unreadable.push(event_file);
                }
            }
        }
    }
    (events, unreadable)
}

/// Port of v1 `_remove_event_files`.
pub fn remove_event_files(paths: &[PathBuf]) {
    for path in paths {
        if let Err(err) = fs::remove_file(path) {
            eprintln!("Failed to remove event file {}: {err}", path.display());
        }
    }
}

/// Port of v1 `_poll_anima_events` body: broadcast then delete delivered/unreadable files.
pub fn drain_event_files(events_base: &Path, hub: &EventHub) {
    let (events, unreadable) = read_event_files(events_base);
    let mut delivered = unreadable;
    for (event_file, value) in events {
        let event_type = value.get("event").and_then(Value::as_str).unwrap_or("");
        let data = value
            .get("data")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        hub.emit(event_type, data);
        delivered.push(event_file);
    }
    remove_event_files(&delivered);
}

/// Port of v1 `_event_file_drain_loop`: every second on the blocking pool until stopped.
pub fn spawn_event_file_drain(hub: EventHub, events_base: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let hub = hub.clone();
            let events_base = events_base.clone();
            match tokio::task::spawn_blocking(move || drain_event_files(&events_base, &hub)).await {
                Ok(()) => {}
                Err(err) => eprintln!("Event file drain failed: {err}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    })
}
#[cfg(test)]
#[path = "activity_tests.rs"]
mod tests;
