//! Hidden conversation ranges and post-rewind history markers.

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::engine::claude_session;
use crate::rt::locks::{locked_path, sibling_lock_path};
use crate::rt::state::{atomic_write_json, parse_iso_aware};

/// Every hidden interval of one thread. A thread can be rewound more than once.
pub type HiddenRange = Vec<(DateTime<FixedOffset>, DateTime<FixedOffset>)>;

const CHAT_CONVERSATION_TYPES: &[&str] = &[
    "message_received",
    "message_sent",
    "response_sent",
    "external_reply_sent",
    "tool_use",
    "tool_result",
];

const CONVERSATION_TRUNCATION_MARKER: &str = "\n[...truncated, original ";
const ACTIVITY_TRUNCATION_MARKER: &str = "\n... (truncated ";

fn normalize_thread_id(thread_id: &str) -> &str {
    if thread_id.is_empty() {
        "default"
    } else {
        thread_id
    }
}

fn state_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("chat_rewinds.json")
}

fn load_map(anima_dir: &Path) -> Map<String, Value> {
    let raw = match fs::read_to_string(state_path(anima_dir)) {
        Ok(raw) => raw,
        Err(_) => return Map::new(),
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn parse_interval(value: &Value) -> Option<(DateTime<FixedOffset>, DateTime<FixedOffset>)> {
    let from = parse_iso_aware(value.get("from")?.as_str()?)?;
    let until = parse_iso_aware(value.get("until")?.as_str()?)?;
    (from <= until).then_some((from, until))
}

/// Returns the hidden activity ranges for one thread; missing or corrupt entries are ignored.
pub fn hidden_range(anima_dir: &Path, thread_id: &str) -> Option<HiddenRange> {
    let thread_id = normalize_thread_id(thread_id);
    let map = load_map(anima_dir);
    let entry = map.get(thread_id)?;
    let earlier = entry.get("earlier").and_then(Value::as_array);
    let ranges: HiddenRange = std::iter::once(entry)
        .chain(earlier.into_iter().flatten())
        .filter_map(parse_interval)
        .collect();
    (!ranges.is_empty()).then_some(ranges)
}

/// Whether the next Mode S message must receive the history prompt.
pub fn needs_history(anima_dir: &Path, thread_id: &str) -> bool {
    let thread_id = normalize_thread_id(thread_id);
    load_map(anima_dir)
        .get(thread_id)
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("needs_history"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Persist the range of chat entries hidden from the screen for a rewound thread.
pub fn record_rewind(
    anima_dir: &Path,
    thread_id: &str,
    from_ts: &str,
    until_ts: &str,
) -> Result<()> {
    let thread_id = normalize_thread_id(thread_id);
    let path = state_path(anima_dir);
    let _guard = locked_path(
        &sibling_lock_path(&path),
        true,
        true,
        true,
        false,
    )
    .context("lock chat rewinds state")?;
    let mut map = load_map(anima_dir);
    // Keep earlier rewinds hidden, dropping those the new range already covers.
    let new_from = parse_iso_aware(from_ts);
    let mut earlier: Vec<Value> = Vec::new();
    if let Some(previous) = map.get(thread_id) {
        let older = previous.get("earlier").and_then(Value::as_array);
        for value in older.into_iter().flatten().chain(std::iter::once(previous)) {
            let Some((from, _)) = parse_interval(value) else {
                continue;
            };
            if new_from.is_none_or(|new_from| from < new_from) {
                earlier.push(serde_json::json!({"from": value["from"], "until": value["until"]}));
            }
        }
    }
    let mut entry = Map::new();
    if !earlier.is_empty() {
        entry.insert("earlier".into(), Value::Array(earlier));
    }
    entry.insert("from".into(), Value::String(from_ts.to_string()));
    entry.insert("until".into(), Value::String(until_ts.to_string()));
    entry.insert("needs_history".into(), Value::Bool(true));
    map.insert(thread_id.to_string(), Value::Object(entry));
    atomic_write_json(&path, &Value::Object(map))?;
    Ok(())
}

fn file_has_id(path: &Path) -> bool {
    fs::read_to_string(path)
        .map(|raw| !raw.trim().is_empty())
        .unwrap_or(false)
}

fn has_engine_session_id(anima_dir: &Path, thread_id: &str) -> bool {
    if claude_session::load_session_id(anima_dir, "chat", thread_id).is_some() {
        return true;
    }
    let base = anima_dir.join("shortterm").join("chat");
    let (codex_cursor_dir, grok_agy_dir) = if thread_id == "default" {
        (base.clone(), base.join("default"))
    } else {
        (base.join(thread_id), base.join(thread_id))
    };
    file_has_id(&codex_cursor_dir.join("codex_thread_id.txt"))
        || file_has_id(&codex_cursor_dir.join("cursor_chat_id.txt"))
        || file_has_id(&grok_agy_dir.join("grok_session_id.txt"))
        || file_has_id(&grok_agy_dir.join("agy_session_id.txt"))
}

/// Clear the history marker once any engine has persisted a new conversation id.
pub fn clear_needs_history_if_session_created(anima_dir: &Path, thread_id: &str) {
    let thread_id = normalize_thread_id(thread_id);
    if !needs_history(anima_dir, thread_id) || !has_engine_session_id(anima_dir, thread_id) {
        return;
    }
    let path = state_path(anima_dir);
    let Ok(_guard) = locked_path(
        &sibling_lock_path(&path),
        true,
        true,
        true,
        false,
    ) else {
        return;
    };
    let mut map = load_map(anima_dir);
    let Some(entry) = map.get_mut(thread_id).and_then(Value::as_object_mut) else {
        return;
    };
    if entry.get("needs_history").and_then(Value::as_bool) != Some(true) {
        return;
    }
    entry.insert("needs_history".into(), Value::Bool(false));
    let _ = atomic_write_json(&path, &Value::Object(map));
}

fn strip_truncation_suffix(text: &str) -> (String, bool) {
    if let Some(pos) = text.rfind(CONVERSATION_TRUNCATION_MARKER) {
        let tail = &text[pos + CONVERSATION_TRUNCATION_MARKER.len()..];
        if let Some(digits) = tail.strip_suffix(" chars]")
            && !digits.is_empty()
            && digits.chars().all(|ch| ch.is_ascii_digit())
        {
            return (text[..pos].to_string(), true);
        }
    }
    if let Some(pos) = text.rfind(ACTIVITY_TRUNCATION_MARKER) {
        let tail = &text[pos + ACTIVITY_TRUNCATION_MARKER.len()..];
        if tail.ends_with(')') {
            return (text[..pos].to_string(), true);
        }
    }
    (text.to_string(), false)
}

fn normalize_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

/// Match a stored message body against the displayed body, tolerating whitespace and
/// storage truncation. `stored_limit` marks unmarked manually truncated bodies.
pub fn human_text_matches(stored: &str, displayed: &str, stored_limit: usize) -> bool {
    let stored_raw_len = stored.chars().count();
    let (stored_core, mut stored_truncated) = strip_truncation_suffix(stored);
    if stored_raw_len >= stored_limit {
        stored_truncated = true;
    }
    let (displayed_core, displayed_truncated) = strip_truncation_suffix(displayed);
    let stored_norm = normalize_text(&stored_core);
    let displayed_norm = normalize_text(&displayed_core);
    if stored_norm == displayed_norm {
        return true;
    }
    if stored_norm.is_empty() || displayed_norm.is_empty() {
        return false;
    }
    if (stored_truncated || displayed_truncated)
        && (displayed_norm.starts_with(&stored_norm)
            || stored_norm.starts_with(&displayed_norm))
    {
        return true;
    }
    false
}

pub fn timestamp_in_hidden(range: &HiddenRange, ts: &DateTime<FixedOffset>) -> bool {
    range.iter().any(|(from, until)| ts >= from && ts <= until)
}

pub fn iso_timestamp_hidden(range: Option<&HiddenRange>, ts: &str) -> bool {
    let Some(range) = range else {
        return false;
    };
    parse_iso_aware(ts).is_some_and(|dt| timestamp_in_hidden(range, &dt))
}

/// True when an activity entry is a chat message/reply/tool record inside the hidden range.
pub fn entry_is_hidden(
    range: Option<&HiddenRange>,
    ts: &str,
    entry_type: &str,
    ctx: &str,
    channel: &str,
) -> bool {
    let Some(range) = range else {
        return false;
    };
    if !CHAT_CONVERSATION_TYPES.contains(&entry_type) {
        return false;
    }
    if ctx.trim() != "chat" && channel.trim() != "chat" {
        return false;
    }
    iso_timestamp_hidden(Some(range), ts)
}

fn parse_queue_timestamp(value: &str) -> Option<DateTime<FixedOffset>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt);
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return Some(
                Utc.from_utc_datetime(&naive)
                    .with_timezone(&FixedOffset::east_opt(0).expect("valid utc offset")),
            );
        }
    }
    None
}

/// Drop transcript records whose thread and timestamp fall in a hidden range.
pub fn retain_visible_transcript_entries(anima_dir: &Path, entries: &mut Vec<Value>) {
    let mut ranges: std::collections::HashMap<String, Option<HiddenRange>> =
        std::collections::HashMap::new();
    entries.retain(|entry| {
        let thread_id = entry
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        let range = ranges
            .entry(thread_id.clone())
            .or_insert_with(|| hidden_range(anima_dir, &thread_id));
        let Some(ts) = entry.get("ts").and_then(Value::as_str) else {
            return true;
        };
        !iso_timestamp_hidden(range.as_ref(), ts)
    });
}

/// Drop queued chat history entries whose UTC timestamp falls in the hidden range.
pub fn retain_visible_queue_history(
    anima_dir: &Path,
    thread_id: &str,
    messages: &mut Vec<Value>,
) {
    let Some(range) = hidden_range(anima_dir, thread_id) else {
        return;
    };
    messages.retain(|message| {
        let role = message.get("role").and_then(Value::as_str);
        if !matches!(role, Some("assistant" | "user" | "human")) {
            return true;
        }
        let Some(ts) = message.get("ts").and_then(Value::as_str) else {
            return true;
        };
        let Some(dt) = parse_queue_timestamp(ts) else {
            return true;
        };
        !timestamp_in_hidden(&range, &dt)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_rewind_keeps_the_first_range_hidden_and_absorbs_covered_ones() {
        let dir = tempfile::tempdir().unwrap();
        let hidden = |ts: &str| {
            iso_timestamp_hidden(hidden_range(dir.path(), "default").as_ref(), ts)
        };
        let at = |clock: &str| format!("2026-12-20T{clock}+09:00");
        record_rewind(dir.path(), "default", &at("09:00:00"), &at("09:01:00")).unwrap();
        record_rewind(dir.path(), "default", &at("09:03:00"), &at("09:04:00")).unwrap();
        assert!(hidden(&at("09:00:30")));
        assert!(!hidden(&at("09:02:00")));
        assert!(hidden(&at("09:03:30")));

        record_rewind(dir.path(), "default", &at("08:59:00"), &at("09:05:00")).unwrap();
        assert!(hidden(&at("09:02:00")));
        assert_eq!(hidden_range(dir.path(), "default").unwrap().len(), 1);
    }
}
