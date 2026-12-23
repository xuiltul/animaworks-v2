//! Prompt-log writer and rotation, ported from v1
//! `core/agent/prompt_log.py` and `core/platform/state_writer.py` (prompt log
//! append/rotation methods).
//!
//! Files are `{anima_dir}/prompt_logs/{YYYY-MM-DD}.jsonl`, one compact JSON
//! record per line, formatted like Python `json.dumps(record,
//! ensure_ascii=False, default=str)`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, FixedOffset};
use serde_json::{Map, Value};

use crate::rt::state::{append_jsonl_locked, format_iso, now_local, serialize_json_compact};

/// v1 `_PROMPT_SOFT_LIMIT_BYTES`.
pub const PROMPT_SOFT_LIMIT_BYTES: usize = 600_000;
/// v1 `_PROMPT_HARD_LIMIT_BYTES`.
pub const PROMPT_HARD_LIMIT_BYTES: usize = 1_200_000;
/// v1 `_PROMPT_LOG_RETENTION_DAYS` / `state_writer._PROMPT_LOG_RETENTION_DAYS`.
pub const PROMPT_LOG_RETENTION_DAYS: i64 = 3;

pub type Clock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

/// Values used as fallbacks when a prompt-log request leaves a session field
/// empty (v1 `current_runtime_session()`).
#[derive(Debug, Clone, Default)]
pub struct PromptLogContext {
    pub request_id: String,
    pub session_type: String,
    pub thread_id: String,
    pub trigger: String,
    pub tool_session_id: String,
}

/// Input for v1 `_save_prompt_log` (`request_start` entry).
#[derive(Debug, Clone, Default)]
pub struct PromptLogStart {
    pub trigger: String,
    pub sender: String,
    pub model: String,
    pub mode: String,
    pub system_prompt: String,
    pub user_message: String,
    pub tools: Vec<String>,
    pub session_id: String,
    pub context_window: i64,
    pub prior_messages: Option<Vec<Value>>,
    pub tool_schemas: Option<Vec<Value>>,
    pub request_id: String,
    pub session_type: String,
    pub thread_id: String,
    pub tool_session_id: String,
    pub sdk_session_id: String,
}

impl PromptLogStart {
    pub fn new(
        trigger: impl Into<String>,
        sender: impl Into<String>,
        model: impl Into<String>,
        mode: impl Into<String>,
        system_prompt: impl Into<String>,
        user_message: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            trigger: trigger.into(),
            sender: sender.into(),
            model: model.into(),
            mode: mode.into(),
            system_prompt: system_prompt.into(),
            user_message: user_message.into(),
            session_id: session_id.into(),
            ..Self::default()
        }
    }
}

/// Input for v1 `_save_prompt_log_end` (`request_end` entry).
#[derive(Debug, Clone, Default)]
pub struct PromptLogEnd {
    pub session_id: String,
    pub final_messages: Option<Vec<Value>>,
    pub tool_call_count: i64,
    pub total_tokens_estimate: i64,
    pub request_id: String,
    pub session_type: String,
    pub thread_id: String,
    pub trigger: String,
    pub tool_session_id: String,
    pub sdk_session_id: String,
}

impl PromptLogEnd {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            ..Self::default()
        }
    }
}

fn resolve(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_string()
    } else {
        value.to_string()
    }
}

fn py_len(value: &str) -> usize {
    value.chars().count()
}

/// Writer bound to one anima directory, with the per-process (one runtime per
/// anima) daily rotation guard v1 keeps in `state_writer._PROMPT_ROTATION_DATE`.
pub struct PromptLog {
    anima_dir: PathBuf,
    clock: Clock,
    last_rotation_date: Mutex<Option<String>>,
}

impl PromptLog {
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
        Self {
            anima_dir: anima_dir.as_ref().to_path_buf(),
            clock,
            last_rotation_date: Mutex::new(None),
        }
    }

    pub fn anima_dir(&self) -> &Path {
        &self.anima_dir
    }

    /// Port of v1 `_save_prompt_log`: writes one `request_start` record.
    pub fn log_request_start(
        &self,
        input: &PromptLogStart,
        ctx: Option<&PromptLogContext>,
    ) -> Result<PathBuf> {
        let now = (self.clock)();
        self.maybe_rotate(now)?;

        let ctx_request_id = ctx.map(|c| c.request_id.as_str()).unwrap_or("");
        let ctx_session_type = ctx.map(|c| c.session_type.as_str()).unwrap_or("");
        let ctx_thread_id = ctx.map(|c| c.thread_id.as_str()).unwrap_or("");
        let tool_session_fallback = ctx
            .map(|c| c.tool_session_id.as_str())
            .unwrap_or(input.session_id.as_str());

        let mut entry = Map::new();
        entry.insert("ts".into(), Value::String(format_iso(&now)));
        entry.insert("type".into(), Value::String("request_start".into()));
        entry.insert(
            "request_id".into(),
            Value::String(resolve(&input.request_id, ctx_request_id)),
        );
        entry.insert("trigger".into(), Value::String(input.trigger.clone()));
        entry.insert(
            "session_type".into(),
            Value::String(resolve(&input.session_type, ctx_session_type)),
        );
        entry.insert(
            "thread_id".into(),
            Value::String(resolve(&input.thread_id, ctx_thread_id)),
        );
        entry.insert("from".into(), Value::String(input.sender.clone()));
        entry.insert("model".into(), Value::String(input.model.clone()));
        entry.insert("mode".into(), Value::String(input.mode.clone()));
        entry.insert(
            "system_prompt_length".into(),
            Value::from(py_len(&input.system_prompt)),
        );
        entry.insert(
            "system_prompt".into(),
            Value::String(input.system_prompt.clone()),
        );
        entry.insert(
            "user_message".into(),
            Value::String(input.user_message.clone()),
        );
        entry.insert(
            "tools".into(),
            Value::Array(input.tools.iter().cloned().map(Value::String).collect()),
        );
        entry.insert("session_id".into(), Value::String(input.session_id.clone()));
        entry.insert(
            "tool_session_id".into(),
            Value::String(resolve(&input.tool_session_id, tool_session_fallback)),
        );
        entry.insert(
            "sdk_session_id".into(),
            Value::String(input.sdk_session_id.clone()),
        );
        entry.insert("context_window".into(), Value::from(input.context_window));
        entry.insert(
            "prior_messages".into(),
            input
                .prior_messages
                .as_ref()
                .map(|messages| Value::Array(messages.clone()))
                .unwrap_or(Value::Null),
        );
        entry.insert(
            "prior_messages_count".into(),
            Value::from(input.prior_messages.as_ref().map(Vec::len).unwrap_or(0)),
        );
        entry.insert(
            "tool_schemas".into(),
            input
                .tool_schemas
                .as_ref()
                .map(|schemas| Value::Array(schemas.clone()))
                .unwrap_or(Value::Null),
        );

        self.append(&Value::Object(entry), now)
    }

    /// Port of v1 `_save_prompt_log_end`: writes one `request_end` record.
    pub fn log_request_end(
        &self,
        input: &PromptLogEnd,
        ctx: Option<&PromptLogContext>,
    ) -> Result<PathBuf> {
        let now = (self.clock)();
        self.maybe_rotate(now)?;

        let ctx_request_id = ctx.map(|c| c.request_id.as_str()).unwrap_or("");
        let ctx_session_type = ctx.map(|c| c.session_type.as_str()).unwrap_or("");
        let ctx_thread_id = ctx.map(|c| c.thread_id.as_str()).unwrap_or("");
        let ctx_trigger = ctx.map(|c| c.trigger.as_str()).unwrap_or("");
        let tool_session_fallback = ctx
            .map(|c| c.tool_session_id.as_str())
            .unwrap_or(input.session_id.as_str());

        let mut entry = Map::new();
        entry.insert("ts".into(), Value::String(format_iso(&now)));
        entry.insert("type".into(), Value::String("request_end".into()));
        entry.insert(
            "request_id".into(),
            Value::String(resolve(&input.request_id, ctx_request_id)),
        );
        entry.insert("session_id".into(), Value::String(input.session_id.clone()));
        entry.insert(
            "session_type".into(),
            Value::String(resolve(&input.session_type, ctx_session_type)),
        );
        entry.insert(
            "thread_id".into(),
            Value::String(resolve(&input.thread_id, ctx_thread_id)),
        );
        entry.insert(
            "trigger".into(),
            Value::String(resolve(&input.trigger, ctx_trigger)),
        );
        entry.insert(
            "tool_session_id".into(),
            Value::String(resolve(&input.tool_session_id, tool_session_fallback)),
        );
        entry.insert(
            "sdk_session_id".into(),
            Value::String(input.sdk_session_id.clone()),
        );
        entry.insert(
            "final_messages_count".into(),
            Value::from(input.final_messages.as_ref().map(Vec::len).unwrap_or(0)),
        );
        entry.insert(
            "final_messages".into(),
            input
                .final_messages
                .as_ref()
                .map(|messages| Value::Array(messages.clone()))
                .unwrap_or(Value::Null),
        );
        entry.insert("tool_call_count".into(), Value::from(input.tool_call_count));
        entry.insert(
            "total_tokens_estimate".into(),
            Value::from(input.total_tokens_estimate),
        );

        self.append(&Value::Object(entry), now)
    }

    /// Port of v1 `_rotate_prompt_logs` (daily-guarded through the state
    /// writer).
    pub fn rotate(&self) -> Result<()> {
        let now = (self.clock)();
        self.rotate_if_needed(now)
    }

    fn maybe_rotate(&self, now: DateTime<FixedOffset>) -> Result<()> {
        self.rotate_if_needed(now)
    }

    fn rotate_if_needed(&self, now: DateTime<FixedOffset>) -> Result<()> {
        let today = now.format("%Y-%m-%d").to_string();
        let mut guard = self
            .last_rotation_date
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.as_deref() == Some(today.as_str()) {
            return Ok(());
        }
        *guard = Some(today);
        rotate_prompt_logs(&self.anima_dir.join("prompt_logs"), now)
    }

    fn append(&self, record: &Value, now: DateTime<FixedOffset>) -> Result<PathBuf> {
        let date = now.format("%Y-%m-%d").to_string();
        let log_dir = self.anima_dir.join("prompt_logs");
        let path = log_dir.join(format!("{date}.jsonl"));
        append_jsonl_locked(&path, Some(record), None, false, true)?;
        Ok(path)
    }
}

/// Port of v1 `_rotate_prompt_logs`: delete prompt-log files older than the
/// retention window (`stem < today - retention_days`).
pub fn rotate_prompt_logs(log_dir: &Path, now: DateTime<FixedOffset>) -> Result<()> {
    let cutoff = (now - Duration::days(PROMPT_LOG_RETENTION_DAYS))
        .format("%Y-%m-%d")
        .to_string();
    delete_old_logs(log_dir, &cutoff)
}

fn delete_old_logs(log_dir: &Path, cutoff_str: &str) -> Result<()> {
    if !log_dir.is_dir() {
        return Ok(());
    }
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(log_dir)
        .with_context(|| format!("read prompt log dir {}", log_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    for path in paths {
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stem.as_str() < cutoff_str {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("delete old prompt log {}", path.display()));
                }
            }
        }
    }
    Ok(())
}

/// Port of v1 `rotate_all_prompt_logs`: server-side maintenance helper.
/// Returns the number of deleted files per anima (only animas with deletions).
pub fn rotate_all_prompt_logs(
    animas_dir: &Path,
    retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<std::collections::BTreeMap<String, usize>> {
    let cutoff = (now - Duration::days(retention_days))
        .format("%Y-%m-%d")
        .to_string();
    let mut anima_dirs = Vec::new();
    for entry in std::fs::read_dir(animas_dir)
        .with_context(|| format!("read animas dir {}", animas_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            anima_dirs.push(path);
        }
    }
    anima_dirs.sort();
    let mut results = std::collections::BTreeMap::new();
    for anima_dir in anima_dirs {
        let log_dir = anima_dir.join("prompt_logs");
        if !log_dir.is_dir() {
            continue;
        }
        let deleted = delete_old_logs_count(&log_dir, &cutoff)?;
        if deleted > 0 {
            results.insert(
                anima_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                deleted,
            );
        }
    }
    Ok(results)
}

fn delete_old_logs_count(log_dir: &Path, cutoff_str: &str) -> Result<usize> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(log_dir)
        .with_context(|| format!("read prompt log dir {}", log_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    let mut deleted = 0;
    for path in paths {
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stem.as_str() < cutoff_str {
            match std::fs::remove_file(&path) {
                Ok(()) => deleted += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => deleted += 1,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("delete old prompt log {}", path.display()));
                }
            }
        }
    }
    Ok(deleted)
}

/// Convenience for tests / callers that want the serialized entry without
/// writing. Mirrors the v1 Python `json.dumps` formatting.
pub fn serialize_prompt_record(value: &Value) -> String {
    serialize_json_compact(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 7, 21, 9, 30, 15)
            .unwrap()
    }

    fn writer(dir: &Path) -> PromptLog {
        PromptLog::with_clock(dir, fixed_now)
    }

    #[test]
    fn constants_match_v1() {
        assert_eq!(PROMPT_SOFT_LIMIT_BYTES, 600_000);
        assert_eq!(PROMPT_HARD_LIMIT_BYTES, 1_200_000);
        assert_eq!(PROMPT_LOG_RETENTION_DAYS, 3);
    }

    #[test]
    fn request_start_and_end_match_v1_shape_and_context_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/hana");
        let log = writer(&anima);

        let mut start = PromptLogStart::new(
            "chat",
            "tester",
            "model-a",
            "S",
            "システム",
            "こんにちは",
            "sess-1",
        );
        start.tools = vec!["tool_a".into()];
        let path = log.log_request_start(&start, None).unwrap();
        assert_eq!(path, anima.join("prompt_logs/2026-07-21.jsonl"));

        let mut end = PromptLogEnd::new("sess-1");
        end.final_messages = Some(vec![serde_json::json!({"role": "assistant"})]);
        end.tool_call_count = 2;
        end.total_tokens_estimate = 123;
        let ctx = PromptLogContext {
            request_id: "ctx-req".into(),
            session_type: "chat".into(),
            thread_id: "thr".into(),
            trigger: "manual".into(),
            tool_session_id: "ctx-tool".into(),
        };
        log.log_request_end(&end, Some(&ctx)).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with(
            r#"{"ts": "2026-07-21T09:30:15+09:00", "type": "request_start", "request_id": "", "trigger": "chat", "session_type": "", "thread_id": "", "from": "tester", "model": "model-a", "mode": "S", "system_prompt_length": 4, "system_prompt": "システム", "user_message": "こんにちは", "tools": ["tool_a"], "session_id": "sess-1", "tool_session_id": "sess-1", "sdk_session_id": "", "context_window": 0, "prior_messages": null, "prior_messages_count": 0, "tool_schemas": null}"#
        ));
        assert!(lines[1].contains(
            r#""request_id": "ctx-req", "session_id": "sess-1", "session_type": "chat", "thread_id": "thr", "trigger": "manual", "tool_session_id": "ctx-tool""#
        ));
    }

    #[test]
    fn rotation_deletes_older_logs_and_keeps_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/hana");
        let logs = anima.join("prompt_logs");
        std::fs::create_dir_all(&logs).unwrap();
        for name in ["2026-07-17.jsonl", "2026-07-18.jsonl", "2026-07-17.txt"] {
            std::fs::write(logs.join(name), "x\n").unwrap();
        }
        let log = writer(&anima);
        log.rotate().unwrap();
        assert!(!logs.join("2026-07-17.jsonl").exists());
        assert!(logs.join("2026-07-18.jsonl").exists());
        assert!(logs.join("2026-07-17.txt").exists());
        assert!(
            log.log_request_start(&PromptLogStart::default(), None)
                .is_ok()
        );
    }

    #[test]
    fn rotate_all_returns_deleted_counts_per_anima() {
        let dir = tempfile::tempdir().unwrap();
        let animas = dir.path().join("animas");
        std::fs::create_dir_all(animas.join("beta/prompt_logs")).unwrap();
        std::fs::create_dir_all(animas.join("alpha")).unwrap();
        std::fs::write(animas.join("beta/prompt_logs/2026-07-16.jsonl"), "x\n").unwrap();
        std::fs::write(animas.join("beta/prompt_logs/2026-07-17.jsonl"), "x\n").unwrap();
        std::fs::write(animas.join("beta/prompt_logs/2026-07-19.jsonl"), "x\n").unwrap();
        let result = rotate_all_prompt_logs(&animas, 3, fixed_now()).unwrap();
        assert_eq!(result.get("beta"), Some(&2));
        assert_eq!(result.len(), 1);
        assert!(animas.join("beta/prompt_logs/2026-07-19.jsonl").exists());
    }

    #[test]
    fn serialize_record_matches_python_json_defaults() {
        let value = serde_json::json!({"ts": "2026", "a": [1, "日本語"]});
        assert_eq!(
            serialize_prompt_record(&value),
            r#"{"ts": "2026", "a": [1, "日本語"]}"#
        );
    }

    #[test]
    fn prompt_log_new_arc_clock_and_free_rotate_work() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/hana");
        let log = PromptLog::new(&anima);
        assert_eq!(log.anima_dir(), anima.as_path());
        let path = log
            .log_request_start(&PromptLogStart::default(), None)
            .unwrap();
        assert!(path.exists());

        let other = dir.path().join("animas/other");
        let logs = other.join("prompt_logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("2026-07-17.jsonl"), "old\n").unwrap();
        let clock: Clock = std::sync::Arc::new(fixed_now);
        let other_log = PromptLog::with_clock_arc(&other, clock);
        assert_eq!(other_log.anima_dir(), other.as_path());
        rotate_prompt_logs(&logs, fixed_now()).unwrap();
        assert!(!logs.join("2026-07-17.jsonl").exists());
    }
}
