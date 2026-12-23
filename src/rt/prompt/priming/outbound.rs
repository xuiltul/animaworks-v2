//! Recent outbound and pending human notifications collection.
//! Ported from v1 `core/memory/priming/outbound.py`.
//!
//! Also includes the minimal read-only subset of v1 `core/hub/timeline.py`
//! (`list_items`, `load_timeline_reads`, `is_read_by_human`),
//! `core/messaging/board_reads.py` (`load_reads_at`, `is_after_ts`),
//! `core/config/anima_registry.py` (`read_anima_company_checked`) and
//! `core/notification/__init__.py` (`notification_key_for`) that priming needs.

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::activity::{ActivityEntry, ActivityLogger};
use crate::rt::assets::t;
use crate::rt::config::load_config;
use crate::rt::paths;
use crate::rt::prompt::priming::items::{MemoryItem, render_items, select_within_budget};
use crate::rt::prompt::tokens::estimate_tokens;
use crate::rt::state::{format_iso, parse_iso_aware};

const HUMAN_NOTIFY_BUDGET_TOKENS: usize = 500;
const HUMAN_NOTIFICATION_CHANNELS: [&str; 2] = ["chat", "heartbeat"];
const TIMELINE_HUMAN_KINDS: [&str; 3] = ["notified", "human", "answered"];
const TIMELINE_ACTIVITY_KINDS: [&str; 3] = ["activity", "done", "decided"];
const TIMELINE_HUMAN_LIMIT: usize = 15;
const TIMELINE_ACTIVITY_LIMIT: usize = 10;
const TIMELINE_FETCH_LIMIT: usize = 1000;
const TIMELINE_TEXT_CHARS: usize = 120;

fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn slice_chars(text: &str, start: usize, end: usize) -> String {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Python `str(value)` for the JSON scalar shapes timeline/activity use.
fn py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Python `str(value or "")`.
fn py_str_or_empty(value: Option<&Value>) -> String {
    if is_truthy(value) {
        py_str(value)
    } else {
        String::new()
    }
}

/// Parse an aware/naive ISO timestamp; naive is interpreted in system local
/// time for `_timestamp_rank`, matching `datetime.timestamp()`.
fn parse_rank_ts(value: &str) -> Option<DateTime<FixedOffset>> {
    let normalized = value.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, format) {
            return chrono::Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|dt| dt.fixed_offset());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return chrono::Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.fixed_offset());
    }
    None
}

fn timestamp_rank(value: &str) -> f64 {
    parse_rank_ts(value)
        .map(|dt| dt.timestamp() as f64 + dt.timestamp_subsec_micros() as f64 / 1_000_000.0)
        .unwrap_or(0.0)
}

/// v1 `core/memory/priming/outbound.py:28` `_timestamp_rank`.
fn _timestamp_rank(value: &str) -> f64 {
    match parse_rank_ts(value) {
        Some(dt) => dt.timestamp() as f64 + dt.timestamp_subsec_micros() as f64 / 1_000_000.0,
        None => 0.0,
    }
}

/// Collect recent outbound actions (channel_post, message_sent).
pub fn collect_recent_outbound(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
    max_entries: usize,
) -> String {
    let types: Vec<String> = vec!["channel_post".to_string(), "message_sent".to_string()];
    let activity = ActivityLogger::with_clock(anima_dir, move || now);
    let entries = activity.recent(1, 20, Some(&types), None);
    if entries.is_empty() {
        return String::new();
    }

    let cutoff = now - Duration::hours(2);
    let mut recent: Vec<&ActivityEntry> = Vec::new();
    for e in entries.iter().rev() {
        match parse_iso_aware(&e.ts) {
            Some(ts) => {
                if ts >= cutoff {
                    recent.push(e);
                }
            }
            None => continue,
        }
        if recent.len() >= max_entries {
            break;
        }
    }
    if recent.is_empty() {
        return String::new();
    }

    let mut items: Vec<MemoryItem> = Vec::new();
    for e in recent.iter().rev() {
        let time_str = if e.ts.chars().count() >= 16 {
            slice_chars(&e.ts, 11, 16)
        } else {
            e.ts.clone()
        };
        let raw_preview = if !e.summary.is_empty() {
            e.summary.as_str()
        } else {
            e.content.as_str()
        };
        let text_preview = first_chars(raw_preview, 200);
        let text = if e.r#type == "channel_post" {
            let ch = if e.channel.is_empty() {
                "?"
            } else {
                e.channel.as_str()
            };
            t(
                "priming.outbound_posted",
                &[
                    ("time_str", time_str.as_str()),
                    ("ch", ch),
                    ("text_preview", text_preview.as_str()),
                ],
            )
        } else if e.r#type == "dm_sent" || e.r#type == "message_sent" {
            let to = if e.to_person.is_empty() {
                "?"
            } else {
                e.to_person.as_str()
            };
            t(
                "priming.outbound_sent",
                &[
                    ("time_str", time_str.as_str()),
                    ("to", to),
                    ("text_preview", text_preview.as_str()),
                ],
            )
        } else {
            continue;
        };
        items.push(MemoryItem {
            source: "recent_outbound".to_string(),
            key: format!("{}|{}|{}", e.ts, e.channel, e.from_person),
            text,
            ref_: String::new(),
            updated: e.ts.clone(),
            rank: _timestamp_rank(&e.ts),
        });
    }
    if items.is_empty() {
        return String::new();
    }
    render_items(&items, &t("priming.outbound_header", &[]))
}

// ── Minimal timeline subset ────────────────────────────────────────────────

fn month_paths(shared_dir: &Path, now: DateTime<FixedOffset>) -> [PathBuf; 2] {
    let today = now.date_naive();
    let current = format!("{:04}-{:02}", today.year(), today.month());
    let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
    let previous_date = first - Duration::days(1);
    let previous = format!("{:04}-{:02}", previous_date.year(), previous_date.month());
    [
        shared_dir.join("timeline").join(format!("{current}.jsonl")),
        shared_dir
            .join("timeline")
            .join(format!("{previous}.jsonl")),
    ]
}

fn read_timeline_jsonl(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if item.as_object().is_some_and(|o| {
            o.get("id").is_some_and(Value::is_string) && o.get("ts").is_some_and(Value::is_string)
        }) {
            items.push(item);
        }
    }
    items
}

/// `core/messaging/board_reads.py:126` `_parse_ts` (naive is UTC).
fn parse_utc_ts(value: &str) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return None;
    }
    let normalized = value.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, format) {
            let utc: DateTime<chrono::Utc> =
                DateTime::from_naive_utc_and_offset(naive, chrono::Utc);
            return Some(utc.fixed_offset());
        }
    }
    None
}

/// `core/messaging/board_reads.py:138` `is_after_ts`.
fn is_after_ts(candidate: &str, reference: &str) -> bool {
    if reference.is_empty() {
        return !candidate.is_empty();
    }
    if candidate.is_empty() {
        return false;
    }
    if let (Some(c), Some(r)) = (parse_utc_ts(candidate), parse_utc_ts(reference)) {
        return c > r;
    }
    candidate > reference
}

#[derive(Debug, Default)]
struct TimelineReads {
    readers: HashMap<String, String>,
    picked: HashMap<String, Vec<String>>,
}

fn load_timeline_reads(shared_dir: &Path) -> TimelineReads {
    let path = shared_dir.join("reads").join("timeline.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return TimelineReads::default();
    };
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return TimelineReads::default();
    };
    let Some(obj) = payload.as_object() else {
        return TimelineReads::default();
    };
    let mut reads = TimelineReads::default();
    if let Some(raw_readers) = obj.get("readers").and_then(Value::as_object) {
        for (reader, value) in raw_readers {
            if let Some(v) = value.as_object() {
                reads
                    .readers
                    .insert(reader.clone(), py_str_or_empty(v.get("upto_ts")));
            }
        }
    }
    if let Some(raw_picked) = obj.get("picked").and_then(Value::as_object) {
        for (reader, values) in raw_picked {
            if let Some(arr) = values.as_array() {
                reads.picked.insert(
                    reader.clone(),
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
        }
    }
    reads
}

fn is_read_for_reader(item: &Value, reads: &TimelineReads, reader: &str) -> bool {
    if item.get("source").and_then(Value::as_str) == Some("human")
        && reader == format!("human:{}", py_str(item.get("from")))
    {
        return true;
    }
    let item_id = py_str_or_empty(item.get("id"));
    if !item_id.is_empty()
        && reads
            .picked
            .get(reader)
            .is_some_and(|picked| picked.iter().any(|id| id == &item_id))
    {
        return true;
    }
    let Some(upto_ts) = reads.readers.get(reader) else {
        return false;
    };
    ts_at_least(item.get("ts"), upto_ts)
}

fn ts_at_least(candidate: Option<&Value>, reference: &str) -> bool {
    let candidate = py_str_or_empty(candidate);
    let threshold = reference.to_string();
    if candidate.is_empty() || threshold.is_empty() {
        return false;
    }
    if let (Some(c), Some(t)) = (parse_utc_ts(&candidate), parse_utc_ts(&threshold)) {
        return c <= t;
    }
    candidate <= threshold
}

fn is_read_by_human(item: &Value, reads: &TimelineReads) -> bool {
    if item.get("source").and_then(Value::as_str) == Some("human") {
        return true;
    }
    let human_readers: Vec<String> = reads
        .readers
        .keys()
        .chain(reads.picked.keys())
        .filter(|r| r.starts_with("human:"))
        .cloned()
        .collect();
    human_readers
        .iter()
        .any(|reader| is_read_for_reader(item, reads, reader))
}

fn list_items(
    shared_dir: &Path,
    company: &str,
    since: Option<&str>,
    limit: usize,
    now: DateTime<FixedOffset>,
) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    for path in month_paths(shared_dir, now) {
        for item in read_timeline_jsonl(&path) {
            if item.get("company").and_then(Value::as_str) != Some(company) {
                continue;
            }
            if let Some(since) = since {
                let ts = py_str_or_empty(item.get("ts"));
                if !is_after_ts(&ts, since) {
                    continue;
                }
            }
            items.push(item);
        }
    }
    items.sort_by(|a, b| {
        let ra = timestamp_rank(&py_str_or_empty(a.get("ts")));
        let rb = timestamp_rank(&py_str_or_empty(b.get("ts")));
        rb.total_cmp(&ra)
    });
    items.truncate(limit);
    items
}

fn timeline_line(item: &Value, reads: &TimelineReads) -> String {
    let ts = py_str_or_empty(item.get("ts"));
    let time_str = if ts.chars().count() >= 16 {
        slice_chars(&ts, 11, 16)
    } else {
        ts.clone()
    };
    let raw_text = py_str_or_empty(item.get("text"));
    let collapsed = raw_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = first_chars(&collapsed, TIMELINE_TEXT_CHARS);
    let mut marks = String::new();
    if !is_read_by_human(item, reads) {
        marks.push_str(&t("priming.timeline_unread_mark", &[]));
    }
    if is_truthy(item.get("about")) {
        marks.push_str(&t("priming.timeline_update_mark", &[]));
    }

    let kind = py_str_or_empty(item.get("kind"));
    let from_name = py_str_or_empty(item.get("from"));
    let to_name = py_str_or_empty(item.get("to"));
    if (kind == "human" || kind == "answered") && !to_name.is_empty() {
        return t(
            "priming.timeline_direction_line",
            &[
                ("time_str", time_str.as_str()),
                ("kind", kind.as_str()),
                ("from_name", from_name.as_str()),
                ("to_name", to_name.as_str()),
                ("text", text.as_str()),
                ("marks", marks.as_str()),
            ],
        );
    }
    if kind == "activity" && is_truthy(item.get("label")) {
        let label = py_str(item.get("label"));
        return t(
            "priming.timeline_labeled_line",
            &[
                ("time_str", time_str.as_str()),
                ("label", label.as_str()),
                ("kind", kind.as_str()),
                ("from_name", from_name.as_str()),
                ("text", text.as_str()),
                ("marks", marks.as_str()),
            ],
        );
    }
    t(
        "priming.timeline_line",
        &[
            ("time_str", time_str.as_str()),
            ("kind", kind.as_str()),
            ("from_name", from_name.as_str()),
            ("text", text.as_str()),
            ("marks", marks.as_str()),
        ],
    )
}

/// `core/config/anima_registry.py:102` `read_anima_company_checked`.
fn read_anima_company_checked(anima_dir: &Path) -> (bool, Option<String>) {
    if !anima_dir.is_dir() {
        return (false, None);
    }
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return (false, None);
    }
    let Ok(text) = fs::read_to_string(&status_path) else {
        return (false, None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (false, None);
    };
    let Some(obj) = value.as_object() else {
        return (false, None);
    };
    let Some(raw) = obj.get("company").and_then(Value::as_str) else {
        return (true, None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        (true, None)
    } else {
        (true, Some(trimmed.to_string()))
    }
}

fn collect_timeline_section(
    data_dir: &Path,
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
) -> String {
    let Ok(config) = load_config(Some(data_dir)) else {
        return String::new();
    };
    let Some(hub) = config.extra.get("hub").and_then(Value::as_object) else {
        return String::new();
    };
    let timeline_enabled = hub
        .get("timeline_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let company = hub.get("company").and_then(Value::as_str).unwrap_or("");
    if !timeline_enabled || company.is_empty() {
        return String::new();
    }
    let (readable, anima_company) = read_anima_company_checked(anima_dir);
    if !readable || anima_company.as_deref() != Some(company) {
        return String::new();
    }

    let shared_dir = paths::shared_dir_in(data_dir);
    let since = format_iso(&(now - Duration::hours(24)));
    let items = list_items(
        &shared_dir,
        company,
        Some(&since),
        TIMELINE_FETCH_LIMIT,
        now,
    );
    if items.is_empty() {
        return String::new();
    }
    let reads = load_timeline_reads(&shared_dir);
    let self_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");

    let human_items: Vec<&Value> = items
        .iter()
        .filter(|item| {
            item.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| TIMELINE_HUMAN_KINDS.contains(&k))
        })
        .take(TIMELINE_HUMAN_LIMIT)
        .collect();
    let activity_items: Vec<&Value> = items
        .iter()
        .filter(|item| {
            item.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| TIMELINE_ACTIVITY_KINDS.contains(&k))
                && item.get("from").and_then(Value::as_str) != Some(self_name)
        })
        .take(TIMELINE_ACTIVITY_LIMIT)
        .collect();
    if human_items.is_empty() && activity_items.is_empty() {
        return String::new();
    }

    let mut lines = vec![t("priming.timeline_header", &[])];
    for item in &human_items {
        lines.push(timeline_line(item, &reads));
    }
    if !activity_items.is_empty() {
        lines.push(t("priming.timeline_activity_header", &[]));
        for item in &activity_items {
            lines.push(timeline_line(item, &reads));
        }
    }
    lines.join("\n")
}

/// `core/notification/__init__.py:14` `notification_key_for`.
fn notification_key_for(subject: &str, body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{subject}\n{body}").as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Collect recent call_human notifications for context injection.
pub fn collect_pending_human_notifications(
    data_dir: &Path,
    anima_dir: &Path,
    channel: &str,
    now: DateTime<FixedOffset>,
) -> String {
    if !HUMAN_NOTIFICATION_CHANNELS.contains(&channel) {
        return String::new();
    }

    let timeline = collect_timeline_section(data_dir, anima_dir, now);
    if !timeline.is_empty() {
        return timeline;
    }

    let types: Vec<String> = vec!["human_notify".to_string()];
    let activity = ActivityLogger::with_clock(anima_dir, move || now);
    let entries = activity.recent(1, 10, Some(&types), None);
    if entries.is_empty() {
        return String::new();
    }

    let mut items: Vec<MemoryItem> = Vec::new();
    let header = t("priming.pending_human_notifications_header", &[]);
    for entry in entries.iter().rev() {
        let ts = first_chars(&entry.ts, 16);
        let body = if !entry.content.is_empty() {
            entry.content.as_str()
        } else {
            entry.summary.as_str()
        };
        let subject = py_str_or_empty(entry.meta.get("subject"));
        let notification_key = py_str_or_empty(entry.meta.get("notification_key"));
        let notification_key = if notification_key.is_empty() {
            notification_key_for(&subject, body)
        } else {
            notification_key
        };
        let raw_summary = if !subject.is_empty() { &subject } else { body };
        let collapsed = raw_summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let summary = first_chars(&collapsed, 80);
        if summary.is_empty() {
            continue;
        }
        let line = t(
            "priming.human_notification_summary",
            &[("time_str", ts.as_str()), ("summary", summary.as_str())],
        );
        items.push(MemoryItem {
            source: "pending_human_notifications".to_string(),
            key: notification_key,
            text: line,
            ref_: String::new(),
            updated: entry.ts.clone(),
            rank: _timestamp_rank(&entry.ts),
        });
    }

    let available = HUMAN_NOTIFY_BUDGET_TOKENS.saturating_sub(estimate_tokens(&header));
    let mut selected = select_within_budget(&items, available);
    while !selected.is_empty()
        && estimate_tokens(&render_items(&selected, &header)) > HUMAN_NOTIFY_BUDGET_TOKENS
    {
        selected.pop();
    }
    if selected.is_empty() {
        return String::new();
    }
    selected.sort_by(|a, b| a.updated.cmp(&b.updated));
    render_items(&selected, &header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_key_matches_python_sha256() {
        // sha256("Sub\nBody")
        assert_eq!(
            notification_key_for("Sub", "Body"),
            "83c29288f779caa526c99d62fe41f84746265246dbc55de9379f802919321086"
        );
    }

    #[test]
    fn reads_helpers_parse_and_compare() {
        assert!(is_after_ts(
            "2026-01-02T00:00:00+09:00",
            "2026-01-01T00:00:00+09:00"
        ));
        assert!(!is_after_ts(
            "2026-01-01T00:00:00+09:00",
            "2026-01-01T00:00:00+09:00"
        ));
        let reads = TimelineReads {
            readers: HashMap::from([(
                "human:a".to_string(),
                "2026-01-02T00:00:00+09:00".to_string(),
            )]),
            picked: HashMap::new(),
        };
        let item =
            serde_json::json!({"id": "tl_1", "ts": "2026-01-01T00:00:00+09:00", "source": "anima"});
        assert!(is_read_by_human(&item, &reads));
    }
}
