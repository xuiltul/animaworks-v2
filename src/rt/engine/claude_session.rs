//! Mode S session state persistence (`core/execution/engines/claude/_sdk_session.py`).
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionState {
    pub session_id: String,
    pub timestamp: String,
    pub created_at: String,
    pub updated_at: String,
    pub baseline_tokens: i64,
    pub last_tokens: i64,
    pub last_ratio: f64,
    pub model: String,
    pub swept_at: String,
}

pub(crate) fn session_path(anima_dir: &Path, session_type: &str, thread_id: &str) -> PathBuf {
    let filename = if thread_id == "default" {
        format!("current_session_{session_type}.json")
    } else {
        format!("current_session_{session_type}_{thread_id}.json")
    };
    anima_dir.join("state").join(filename)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, false)
}

fn number_to_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Null => Some(0),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|v| i64::try_from(v).ok()))
            .or_else(|| n.as_f64().map(|v| v.trunc() as i64)),
        Value::String(s) if s.is_empty() => Some(0),
        Value::String(s) => s
            .parse::<i64>()
            .ok()
            .or_else(|| s.parse::<f64>().ok().map(|v| v.trunc() as i64)),
        _ => None,
    }
}

fn number_to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.is_empty() => Some(0.0),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn state_from_value(data: &Value) -> Option<SessionState> {
    let map = data.as_object()?;
    let session_id = map.get("session_id")?.as_str()?.to_string();
    if session_id.is_empty()
        && ![
            "created_at",
            "updated_at",
            "baseline_tokens",
            "last_tokens",
            "last_ratio",
        ]
        .iter()
        .any(|key| map.contains_key(*key))
    {
        return None;
    }
    let timestamp = map
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(now_iso);
    let created_at = map
        .get("created_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| timestamp.clone());
    let updated_at = map
        .get("updated_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| timestamp.clone());
    let baseline_tokens = map
        .get("baseline_tokens")
        .map(number_to_i64)
        .unwrap_or(Some(0))?
        .max(0);
    let last_tokens = map
        .get("last_tokens")
        .map(number_to_i64)
        .unwrap_or(Some(0))?
        .max(0);
    let last_ratio = map
        .get("last_ratio")
        .map(number_to_f64)
        .unwrap_or(Some(0.0))?;
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let swept_at = map
        .get("swept_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some(SessionState {
        session_id,
        timestamp,
        created_at,
        updated_at,
        baseline_tokens,
        last_tokens,
        last_ratio,
        model,
        swept_at,
    })
}

pub(crate) fn load_state(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
) -> Option<SessionState> {
    let raw = fs::read_to_string(session_path(anima_dir, session_type, thread_id)).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    state_from_value(&value)
}

pub(crate) fn load_session_id(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
) -> Option<String> {
    load_state(anima_dir, session_type, thread_id)
        .map(|state| state.session_id)
        .filter(|id| !id.is_empty())
}

fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4().simple()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

pub(crate) fn save_session_id(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
    session_id: &str,
) -> std::io::Result<()> {
    let now = now_iso();
    let existing = load_state(anima_dir, session_type, thread_id);
    let state = match existing {
        None => SessionState {
            session_id: session_id.to_string(),
            timestamp: now.clone(),
            created_at: now.clone(),
            updated_at: now,
            baseline_tokens: 0,
            last_tokens: 0,
            last_ratio: 0.0,
            model: String::new(),
            swept_at: String::new(),
        },
        Some(existing) => SessionState {
            session_id: session_id.to_string(),
            timestamp: now,
            created_at: existing.created_at,
            updated_at: existing.updated_at,
            baseline_tokens: existing.baseline_tokens,
            last_tokens: existing.last_tokens,
            last_ratio: existing.last_ratio,
            model: existing.model,
            swept_at: existing.swept_at,
        },
    };
    write_state(anima_dir, session_type, thread_id, &state)
}

/// v1 `arecord_session_measurement`
/// (`core/execution/engines/claude/_sdk_session.py` 218-290).
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_session_measurement(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
    tokens: i64,
    ratio: f64,
    model: &str,
    session_id: Option<&str>,
    baseline_tokens: i64,
) -> std::io::Result<()> {
    let now = now_iso();
    let existing = load_state(anima_dir, session_type, thread_id);
    let state = match existing {
        None => SessionState {
            session_id: session_id.unwrap_or("").to_string(),
            timestamp: now.clone(),
            created_at: now.clone(),
            updated_at: now,
            baseline_tokens: if baseline_tokens != 0 {
                baseline_tokens.max(0)
            } else {
                tokens.max(0)
            },
            last_tokens: tokens.max(0),
            last_ratio: ratio,
            model: model.to_string(),
            swept_at: String::new(),
        },
        Some(existing) => SessionState {
            session_id: session_id
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(existing.session_id),
            timestamp: now.clone(),
            created_at: existing.created_at,
            updated_at: now,
            baseline_tokens: if existing.baseline_tokens != 0 {
                existing.baseline_tokens
            } else if baseline_tokens != 0 {
                baseline_tokens.max(0)
            } else {
                tokens.max(0)
            },
            last_tokens: tokens.max(0),
            last_ratio: ratio,
            model: if model.is_empty() {
                existing.model
            } else {
                model.to_string()
            },
            swept_at: existing.swept_at,
        },
    };
    write_state(anima_dir, session_type, thread_id, &state)
}

/// The session after `/compact`: small again, and as good as new for the age limit.
pub(crate) fn record_compaction(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
    session_id: &str,
    post_tokens: i64,
    context_window: i64,
) -> std::io::Result<()> {
    let Some(mut state) = load_state(anima_dir, session_type, thread_id) else {
        return Ok(());
    };
    let now = now_iso();
    state.session_id = session_id.to_string();
    state.timestamp = now.clone();
    state.created_at = now.clone();
    state.updated_at = now;
    state.last_tokens = post_tokens.max(0);
    state.last_ratio = state.last_tokens as f64 / context_window.max(1) as f64;
    write_state(anima_dir, session_type, thread_id, &state)
}

/// v1 `StateWriter.save_session_record` writes Mode S state with Python
/// `json.dumps(record, indent=None, ensure_ascii=False)` plus a trailing newline.
fn write_state(
    anima_dir: &Path,
    session_type: &str,
    thread_id: &str,
    state: &SessionState,
) -> std::io::Result<()> {
    fn string(value: &str) -> String {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
    }
    let text = format!(
        "{{\"session_id\": {}, \"timestamp\": {}, \"created_at\": {}, \"updated_at\": {}, \"baseline_tokens\": {}, \"last_tokens\": {}, \"last_ratio\": {}, \"model\": {}, \"swept_at\": {}}}\n",
        string(&state.session_id),
        string(&state.timestamp),
        string(&state.created_at),
        string(&state.updated_at),
        state.baseline_tokens,
        state.last_tokens,
        serde_json::to_string(&state.last_ratio).unwrap_or_else(|_| "0.0".to_string()),
        string(&state.model),
        string(&state.swept_at),
    );
    atomic_write(&session_path(anima_dir, session_type, thread_id), &text)
}

pub(crate) fn clear_session(anima_dir: &Path, session_type: &str, thread_id: &str) {
    let path = session_path(anima_dir, session_type, thread_id);
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}
