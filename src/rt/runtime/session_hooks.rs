//! Runtime chat-session hooks ported from v1:
//! - `clear_all_engine_sessions` (`core/execution/session/engine_session.py`)
//! - `prepare_clean_start` (`core/agent/cycle.py` 390-410)
//! - `compact_mode_s_shared` / `_extract_recent_chat_context`
//!   (`core/agent/session_compactor.py`)
//! - `guard_chat_sdk_session` / `save_handoff_shortterm` (`core/agent/cycle.py`)

use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value, json};

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::config::ModelConfig;
use crate::rt::engine::Mode;
use crate::rt::engine::claude_session;
use crate::rt::engine::litellm::context::ContextTracker;
use crate::rt::engine::litellm::shortterm::{SessionState, ShortTermMemory};
use crate::rt::prompt::session::is_clean_start_session;
use crate::rt::state;

const MAX_CONVERSATION_ROUNDS: usize = 3;
const MAX_TOOL_ENTRIES: usize = 10;
const TOOL_INPUT_TRUNCATE: usize = 500;
const TOOL_RESULT_TRUNCATE: usize = 500;
const SCAN_DAYS: i64 = 2;

fn normalize_thread_id(thread_id: &str) -> &str {
    if thread_id.is_empty() {
        "default"
    } else {
        thread_id
    }
}

fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn codex_cursor_path(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
    filename: &str,
) -> PathBuf {
    let base = anima_dir.join("shortterm").join(session_type);
    if thread_id == "default" {
        base.join(filename)
    } else {
        base.join(thread_id).join(filename)
    }
}

fn grok_session_path(anima_dir: &Path, session_type: &str, thread_id: &str) -> PathBuf {
    anima_dir
        .join("shortterm")
        .join(session_type)
        .join(thread_id)
        .join("grok_session_id.txt")
}

fn agy_session_path(anima_dir: &Path, session_type: &str, thread_id: &str) -> PathBuf {
    anima_dir
        .join("shortterm")
        .join(session_type)
        .join(thread_id)
        .join("agy_session_id.txt")
}

fn remove_file_missing_ok(path: &Path, engine: &str) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "session_hooks: failed to clear {engine} session {}: {err}",
            path.display()
        );
    }
}

/// v1 `clear_engine_session` for one engine name (without touching the others).
/// Used by manual compaction, which resolves `executor.session_engine` rather than a
/// [`Mode`] letter.
pub(crate) fn clear_engine_session_by_name(
    engine: &str,
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
) {
    let thread_id = normalize_thread_id(thread_id);
    match engine {
        "agent_sdk" => claude_session::clear_session(anima_dir, session_type, thread_id),
        "codex" => remove_file_missing_ok(
            &codex_cursor_path(anima_dir, session_type, thread_id, "codex_thread_id.txt"),
            "codex",
        ),
        "cursor" => remove_file_missing_ok(
            &codex_cursor_path(anima_dir, session_type, thread_id, "cursor_chat_id.txt"),
            "cursor",
        ),
        "grok" => {
            let path = grok_session_path(anima_dir, session_type, thread_id);
            if let Err(err) = crate::rt::engine::grok::clear_session(&path) {
                eprintln!("session_hooks: failed to clear grok session: {err}");
            }
        }
        "agy" => {
            let path = agy_session_path(anima_dir, session_type, thread_id);
            if let Err(err) = crate::rt::engine::agy::clear_session(&path) {
                eprintln!("session_hooks: failed to clear agy session: {err}");
            }
        }
        _ => {}
    }
}

/// v1 `clear_engine_session` for one mode (without touching the others).
pub(crate) fn clear_engine_session(
    mode: Mode,
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
) {
    let engine = match mode {
        Mode::S => "agent_sdk",
        Mode::C => "codex",
        Mode::A => return,
        Mode::X => "grok",
        Mode::Y => "agy",
    };
    clear_engine_session_by_name(engine, anima_dir, session_type, thread_id);
}

/// v1 `clear_all_engine_sessions`: clear persisted sessions for every engine
/// (`agent_sdk`, `codex`, `cursor`, `grok`, `agy`), logging and skipping errors.
pub(crate) fn clear_all_engine_sessions(anima_dir: &Path, session_type: &str, thread_id: &str) {
    let thread_id = normalize_thread_id(thread_id);
    for engine in ["agent_sdk", "codex", "cursor", "grok", "agy"] {
        clear_engine_session_by_name(engine, anima_dir, session_type, thread_id);
    }
}

/// v1 `_prepare_clean_start`: archive/clear short-term memory, stream checkpoint,
/// and every engine session before a non-chat (heartbeat/cron/task/inbox) cycle.
pub(crate) async fn prepare_clean_start(
    anima_dir: &Path,
    trigger: &str,
    session_type: &str,
    thread_id: &str,
) {
    if !is_clean_start_session(trigger) {
        return;
    }
    let thread_id = normalize_thread_id(thread_id);
    let shortterm = ShortTermMemory::new(anima_dir, session_type, thread_id);
    if let Err(err) = shortterm.aclear_for_clean_start().await {
        eprintln!("session_hooks: failed to clear short-term memory on clean start: {err}");
    }
    clear_all_engine_sessions(anima_dir, session_type, thread_id);
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn py_repr_string(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr()` for JSON-compatible values (used by `str(args)` in extraction).
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => {
            if !n.is_i64()
                && !n.is_u64()
                && let Some(f) = n.as_f64()
                && f.fract() == 0.0
                && f.is_finite()
            {
                return format!("{f:.1}");
            }
            n.to_string()
        }
        Value::String(s) => py_repr_string(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_string(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

enum ExtractedTurn<'a> {
    User(String),
    Assistant(String),
    Tool(&'a crate::rt::activity::ActivityEntry),
}

/// v1 `_extract_recent_chat_context`: reconstruct recent chat turns/tools from
/// activity log entries; returns `{}` when nothing qualifies.
pub(crate) fn extract_recent_chat_context(
    anima_dir: &Path,
    thread_id: &str,
    now: DateTime<FixedOffset>,
) -> Value {
    let thread_id = normalize_thread_id(thread_id);
    let logger = ActivityLogger::with_clock(anima_dir, move || now);
    let types: Vec<String> = [
        "message_received",
        "response_sent",
        "tool_use",
        "tool_result",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let entries = logger.load_entries(SCAN_DAYS, None, Some(&types), None, None, None);

    let mut raw: Vec<&crate::rt::activity::ActivityEntry> = Vec::new();
    let mut in_turn = false;
    for entry in &entries {
        let meta = &entry.meta;
        let meta_str = |key: &str| meta.get(key).and_then(Value::as_str);
        let trigger = meta_str("trigger").unwrap_or("");
        if entry.channel == "inbox"
            || meta_str("session_type") == Some("inbox")
            || trigger == "inbox"
            || trigger.starts_with("inbox:")
        {
            continue;
        }
        let is_tool = entry.r#type == "tool_use" || entry.r#type == "tool_result";
        if is_tool {
            if !in_turn || !(entry.ctx == "chat" || entry.ctx.is_empty()) {
                continue;
            }
            let entry_thread = match meta.get("thread_id") {
                None => Some(thread_id),
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => None,
            };
            if entry_thread != Some(thread_id) {
                continue;
            }
            raw.push(entry);
            continue;
        }
        let entry_thread = match meta.get("thread_id") {
            None => Some("default"),
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => None,
        };
        if entry_thread != Some(thread_id) {
            continue;
        }
        match entry.r#type.as_str() {
            "message_received" => {
                if meta_str("from_type") != Some("human") {
                    continue;
                }
                in_turn = true;
                raw.push(entry);
            }
            "response_sent" => {
                in_turn = false;
                raw.push(entry);
            }
            _ => {}
        }
    }
    if raw.is_empty() {
        return Value::Object(Map::new());
    }

    let mut turns: Vec<ExtractedTurn<'_>> = Vec::new();
    let mut user_count = 0usize;
    let mut assistant_count = 0usize;
    let mut tool_count = 0usize;
    for entry in raw.iter().rev() {
        if user_count >= MAX_CONVERSATION_ROUNDS
            && assistant_count >= MAX_CONVERSATION_ROUNDS
            && tool_count >= MAX_TOOL_ENTRIES
        {
            break;
        }
        match entry.r#type.as_str() {
            "message_received" => {
                if user_count >= MAX_CONVERSATION_ROUNDS {
                    continue;
                }
                user_count += 1;
                turns.push(ExtractedTurn::User(entry.content.clone()));
            }
            "response_sent" => {
                if assistant_count >= MAX_CONVERSATION_ROUNDS {
                    continue;
                }
                assistant_count += 1;
                let content = if entry.content.is_empty() {
                    entry.summary.clone()
                } else {
                    entry.content.clone()
                };
                turns.push(ExtractedTurn::Assistant(content));
            }
            "tool_use" | "tool_result" => {
                if tool_count >= MAX_TOOL_ENTRIES {
                    continue;
                }
                tool_count += 1;
                turns.push(ExtractedTurn::Tool(entry));
            }
            _ => {}
        }
    }
    turns.reverse();

    let mut conversation_parts: Vec<String> = Vec::new();
    let mut tool_uses: Vec<Value> = Vec::new();
    let mut pending_use: Option<Map<String, Value>> = None;
    for turn in &turns {
        match turn {
            ExtractedTurn::User(content) => {
                conversation_parts.push(format!("user: {content}"));
            }
            ExtractedTurn::Assistant(content) => {
                conversation_parts.push(format!("assistant: {content}"));
            }
            ExtractedTurn::Tool(entry) => {
                let meta = &entry.meta;
                if entry.r#type == "tool_use" {
                    if let Some(pending) = pending_use.take() {
                        tool_uses.push(Value::Object(pending));
                    }
                    let tool_name = if !entry.tool.is_empty() {
                        entry.tool.clone()
                    } else {
                        clip_chars(&entry.content, 100)
                    };
                    let input = match meta.get("args") {
                        Some(args) if python_truthy(args) => {
                            clip_chars(&py_repr(args), TOOL_INPUT_TRUNCATE)
                        }
                        _ => clip_chars(&entry.content, TOOL_INPUT_TRUNCATE),
                    };
                    let mut pending = Map::new();
                    pending.insert("name".to_string(), Value::String(tool_name));
                    pending.insert("input".to_string(), Value::String(input));
                    pending.insert(
                        "tool_use_id".to_string(),
                        meta.get("tool_use_id").cloned().unwrap_or(json!("")),
                    );
                    pending_use = Some(pending);
                } else {
                    let result_text = clip_chars(&entry.content, TOOL_RESULT_TRUNCATE);
                    let result_id = meta.get("tool_use_id").cloned().unwrap_or(json!(""));
                    let matches_pending = pending_use.as_ref().is_some_and(|pending| {
                        python_truthy(&result_id) && pending.get("tool_use_id") == Some(&result_id)
                    });
                    if matches_pending {
                        if let Some(mut pending) = pending_use.take() {
                            pending.insert("result".to_string(), Value::String(result_text));
                            pending.remove("tool_use_id");
                            tool_uses.push(Value::Object(pending));
                        }
                    } else {
                        if let Some(mut pending) = pending_use.take() {
                            pending.remove("tool_use_id");
                            tool_uses.push(Value::Object(pending));
                        }
                        tool_uses.push(json!({
                            "name": "tool_result",
                            "input": "",
                            "result": result_text,
                        }));
                    }
                }
            }
        }
    }
    if let Some(mut pending) = pending_use.take() {
        pending.remove("tool_use_id");
        tool_uses.push(Value::Object(pending));
    }
    if tool_uses.len() > MAX_TOOL_ENTRIES {
        let drop = tool_uses.len() - MAX_TOOL_ENTRIES;
        tool_uses.drain(0..drop);
    }

    let mut first_user = "";
    for turn in &turns {
        if let ExtractedTurn::User(content) = turn {
            first_user = content;
            break;
        }
    }

    let accumulated_response = clip_chars(&conversation_parts.join("\n"), 8000);
    let original_prompt = clip_chars(first_user, 2000);
    let mut out = Map::new();
    out.insert(
        "accumulated_response".to_string(),
        Value::String(accumulated_response),
    );
    out.insert("tool_uses".to_string(), Value::Array(tool_uses));
    out.insert(
        "original_prompt".to_string(),
        Value::String(original_prompt),
    );
    out.insert(
        "timestamp".to_string(),
        Value::String(state::format_iso(&now)),
    );
    out.insert(
        "trigger".to_string(),
        Value::String("manual_compaction".to_string()),
    );
    out.insert(
        "notes".to_string(),
        Value::String("Auto-extracted from activity_log (session discarded)".to_string()),
    );
    Value::Object(out)
}

/// v1 `_compact_mode_s_shared`: extract context from activity log, save pending
/// short-term state when non-empty, then discard the agent_sdk chat session.
pub(crate) async fn compact_mode_s_shared(
    anima_dir: &Path,
    thread_id: &str,
    trigger: &str,
    notes: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    let thread_id = normalize_thread_id(thread_id);
    let ctx = extract_recent_chat_context(anima_dir, thread_id, now);
    let accumulated = ctx
        .get("accumulated_response")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_tools = ctx
        .get("tool_uses")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    if !accumulated.is_empty() || has_tools {
        let shortterm = ShortTermMemory::new(anima_dir, "chat", thread_id);
        if let Err(err) = shortterm.ensure_ready().await {
            eprintln!("session_hooks: short-term ensure_ready failed: {err}");
        }
        let state = SessionState {
            session_id: String::new(),
            timestamp: ctx
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            trigger: trigger.to_string(),
            original_prompt: ctx
                .get("original_prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            accumulated_response: accumulated.to_string(),
            tool_uses: ctx
                .get("tool_uses")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            context_usage_ratio: 0.0,
            turn_count: 0,
            notes: if notes.is_empty() {
                ctx.get("notes")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            } else {
                notes.to_string()
            },
        };
        let archive_ts = now.format("%Y%m%d_%H%M%S").to_string();
        if let Err(err) = shortterm.save_state_at(&state, &archive_ts) {
            eprintln!("session_hooks: failed to save extracted short-term state: {err}");
        }
    }
    claude_session::clear_session(anima_dir, "chat", thread_id);
    true
}

fn parse_created_at_utc(text: &str) -> Option<DateTime<Utc>> {
    let normalized = text.replacen(' ', "T", 1);
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(naive) = date.and_hms_opt(0, 0, 0)
    {
        return Some(Utc.from_utc_datetime(&naive));
    }
    None
}

fn age_hours_since(created_at: &str, now: DateTime<FixedOffset>) -> f64 {
    let Some(created) = parse_created_at_utc(created_at) else {
        return 0.0;
    };
    let delta = now.with_timezone(&Utc).signed_duration_since(created);
    let hours = delta
        .num_microseconds()
        .map(|micros| micros as f64 / 3_600_000_000.0)
        .unwrap_or_else(|| delta.num_seconds() as f64 / 3600.0);
    hours.max(0.0)
}

/// v1 `_guard_chat_sdk_session`: recycle an overgrown/expired Claude SDK chat
/// session before the cycle runs. Returns the state when the session stays.
pub(crate) async fn guard_chat_sdk_session(
    anima_dir: &Path,
    thread_id: &str,
    model: &ModelConfig,
    now: DateTime<FixedOffset>,
) -> Option<claude_session::SessionState> {
    let thread_id = normalize_thread_id(thread_id);
    let state = claude_session::load_state(anima_dir, "chat", thread_id)?;
    if state.session_id.is_empty() {
        claude_session::clear_session(anima_dir, "chat", thread_id);
        return None;
    }

    let age_hours = age_hours_since(&state.created_at, now);
    let mut reasons: Vec<&str> = Vec::new();
    if state.last_ratio >= model.context_absolute_ceiling {
        reasons.push("ceiling");
    }
    if age_hours >= model.max_session_age_hours {
        reasons.push("max_age");
    }
    if reasons.is_empty() {
        return Some(state);
    }
    let reason = reasons.join("+");

    compact_mode_s_shared(
        anima_dir,
        thread_id,
        "session_recycled",
        "Auto-saved before session recycling",
        now,
    )
    .await;

    let mut meta = Map::new();
    meta.insert("reason".to_string(), Value::String(reason.clone()));
    meta.insert("last_ratio".to_string(), json!(state.last_ratio));
    meta.insert("age_hours".to_string(), json!(age_hours));
    meta.insert(
        "session_id".to_string(),
        Value::String(state.session_id.clone()),
    );
    meta.insert(
        "thread_id".to_string(),
        Value::String(thread_id.to_string()),
    );
    let logger = ActivityLogger::with_clock(anima_dir, move || now);
    let fields = ActivityFields {
        summary: format!("SDK chat session recycled ({reason})"),
        ctx: Some("chat".to_string()),
        meta,
        ..Default::default()
    };
    if let Err(err) = logger.log("session_recycled", fields) {
        eprintln!("session_hooks: failed to log session_recycled activity: {err}");
    }
    None
}

/// Result fields for v1 `_save_handoff_shortterm`.
pub(crate) struct HandoffShortterm<'a> {
    pub result_text: &'a str,
    pub tool_records: &'a [Value],
    pub session_id: &'a str,
    pub turn_count: i64,
    pub trigger: &'a str,
    pub prompt: &'a str,
}

/// v1 `_save_handoff_shortterm`: persist the current cycle outcome as pending
/// short-term state before the session is discarded.
pub(crate) fn save_handoff_shortterm(
    shortterm: &ShortTermMemory,
    handoff: &HandoffShortterm<'_>,
    tracker: &ContextTracker,
    now: DateTime<FixedOffset>,
) -> anyhow::Result<()> {
    let state = SessionState {
        session_id: handoff.session_id.to_string(),
        timestamp: state::format_iso(&now),
        trigger: handoff.trigger.to_string(),
        original_prompt: handoff.prompt.to_string(),
        accumulated_response: handoff.result_text.to_string(),
        tool_uses: handoff.tool_records.to_vec(),
        context_usage_ratio: tracker.usage_ratio(),
        turn_count: handoff.turn_count,
        notes: String::new(),
    };
    let archive_ts = now.format("%Y%m%d_%H%M%S").to_string();
    shortterm.save_state_at(&state, &archive_ts)?;
    Ok(())
}
