//! Company hub timeline storage, ported from v1 `core/hub/timeline.py`.

use crate::rt::comms::channels::{advance_upto_at, is_after_ts, load_reads_at};
use crate::rt::state::{append_jsonl_locked, format_iso};
use chrono::{DateTime, Datelike, FixedOffset, Months, TimeZone, Utc};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_TEXT_CHARS: usize = 4000;
pub const KINDS: &[&str] = &[
    "notified", "done", "decided", "human", "answered", "activity",
];
pub const SOURCES: &[&str] = &["anima", "system", "human"];
pub const PRIORITIES: &[&str] = &["low", "normal", "high", "urgent"];

pub fn timeline_dir(shared_dir: &Path) -> PathBuf {
    shared_dir.join("timeline")
}

pub fn reads_path(shared_dir: &Path) -> PathBuf {
    shared_dir.join("reads").join("timeline.json")
}

fn month_path(shared_dir: &Path, month: &str) -> PathBuf {
    timeline_dir(shared_dir).join(format!("{month}.jsonl"))
}

/// Return the current and previous month files, newest first, relative to *now*.
pub fn month_paths_at(shared_dir: &Path, now: DateTime<FixedOffset>) -> Vec<PathBuf> {
    let current = format!("{:04}-{:02}", now.year(), now.month());
    let date = now.date_naive();
    let first = date.with_day(1).unwrap_or(date);
    let previous = first - Months::new(1);
    let previous = format!("{:04}-{:02}", previous.year(), previous.month());
    vec![
        month_path(shared_dir, &current),
        month_path(shared_dir, &previous),
    ]
}

pub fn month_paths(shared_dir: &Path) -> Vec<PathBuf> {
    month_paths_at(shared_dir, crate::rt::state::now_local())
}

pub fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|item| {
            item.as_object().is_some_and(|obj| {
                obj.get("id").is_some_and(Value::is_string)
                    && obj.get("ts").is_some_and(Value::is_string)
            })
        })
        .collect()
}

fn parse_ts_utc(value: &str) -> Option<DateTime<Utc>> {
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&value.replace('Z', "+00:00")) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    None
}

fn timestamp_rank(item: &Value) -> f64 {
    item.get("ts")
        .and_then(Value::as_str)
        .and_then(parse_ts_utc)
        .map(|dt| dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9)
        .unwrap_or(0.0)
}

fn ts_at_most(value: Option<&Value>, reference: Option<&Value>) -> bool {
    let candidate = value.and_then(Value::as_str).unwrap_or("");
    let threshold = reference.and_then(Value::as_str).unwrap_or("");
    if candidate.is_empty() || threshold.is_empty() {
        return false;
    }
    match (parse_ts_utc(candidate), parse_ts_utc(threshold)) {
        (Some(c), Some(t)) => c <= t,
        _ => candidate <= threshold,
    }
}

fn find_in_months_at(
    shared_dir: &Path,
    item_id: &str,
    now: DateTime<FixedOffset>,
) -> Option<Value> {
    for path in month_paths_at(shared_dir, now) {
        for item in read_jsonl(&path) {
            if item.get("id").and_then(Value::as_str) == Some(item_id) {
                return Some(item);
            }
        }
    }
    None
}

/// Return a timeline item by id, searching every month file (newest first).
pub fn find_item(shared_dir: &Path, item_id: &str) -> Option<Value> {
    if item_id.is_empty() {
        return None;
    }
    let mut paths: Vec<PathBuf> = fs::read_dir(timeline_dir(shared_dir))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();
    paths.reverse();
    for path in paths {
        for item in read_jsonl(&path) {
            if item.get("id").and_then(Value::as_str) == Some(item_id) {
                return Some(item);
            }
        }
    }
    None
}

/// List company items from current and previous month, newest first.
pub fn list_items_at(
    shared_dir: &Path,
    company: &str,
    since: Option<&str>,
    limit: Option<i64>,
    now: DateTime<FixedOffset>,
) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    for path in month_paths_at(shared_dir, now) {
        for item in read_jsonl(&path) {
            if item.get("company").and_then(Value::as_str) != Some(company) {
                continue;
            }
            if let Some(since) = since {
                let ts = item.get("ts").cloned().unwrap_or(Value::Null);
                if !is_after_ts(&ts, &Value::String(since.to_string())) {
                    continue;
                }
            }
            items.push(item);
        }
    }
    items.sort_by(|a, b| {
        timestamp_rank(b)
            .partial_cmp(&timestamp_rank(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if let Some(limit) = limit
        && limit >= 0
    {
        items.truncate(limit as usize);
    }
    items
}

pub fn list_items(
    shared_dir: &Path,
    company: &str,
    since: Option<&str>,
    limit: Option<i64>,
) -> Vec<Value> {
    list_items_at(
        shared_dir,
        company,
        since,
        limit,
        crate::rt::state::now_local(),
    )
}

pub fn load_timeline_reads(shared_dir: &Path) -> Value {
    load_reads_at(&reads_path(shared_dir), "timeline")
}

pub fn advance_timeline_read(
    shared_dir: &Path,
    reader: &str,
    upto_id: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    let Some(item) = find_item(shared_dir, upto_id) else {
        return false;
    };
    let ts = item.get("ts").and_then(Value::as_str).unwrap_or("");
    advance_upto_at(
        &reads_path(shared_dir),
        "timeline",
        reader,
        Some(upto_id),
        ts,
        now,
    )
}

pub fn is_read_for_reader(item: &Value, reads: &Value, reader: &str) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.get("source").and_then(Value::as_str) == Some("human")
        && reader
            == format!(
                "human:{}",
                obj.get("from").and_then(Value::as_str).unwrap_or("")
            )
    {
        return true;
    }
    let item_id = obj.get("id").and_then(Value::as_str).unwrap_or("");
    if !item_id.is_empty()
        && reads
            .get("picked")
            .and_then(|p| p.get(reader))
            .and_then(Value::as_array)
            .is_some_and(|picked| picked.iter().any(|v| v.as_str() == Some(item_id)))
    {
        return true;
    }
    let Some(record) = reads
        .get("readers")
        .and_then(|r| r.get(reader))
        .and_then(Value::as_object)
    else {
        return false;
    };
    ts_at_most(obj.get("ts"), record.get("upto_ts"))
}

pub fn is_read_by_human(item: &Value, reads: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.get("source").and_then(Value::as_str) == Some("human") {
        return true;
    }
    let mut human_readers: BTreeSet<String> = BTreeSet::new();
    for key in ["readers", "picked"] {
        if let Some(map) = reads.get(key).and_then(Value::as_object) {
            for reader in map.keys() {
                if reader.starts_with("human:") {
                    human_readers.insert(reader.clone());
                }
            }
        }
    }
    human_readers
        .iter()
        .any(|reader| is_read_for_reader(item, reads, reader))
}

pub fn count_unread(items: &[Value], reads: &Value, reader: &str, exclude_kinds: &[&str]) -> usize {
    items
        .iter()
        .filter(|item| {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            !exclude_kinds.contains(&kind) && !is_read_for_reader(item, reads, reader)
        })
        .count()
}

pub fn decorate_items(
    items: &[Value],
    reads: &Value,
    reader: &str,
    reference_items: Option<&[Value]>,
) -> Vec<Value> {
    let reference = reference_items.unwrap_or(items);
    let mut by_id: BTreeMap<String, &Value> = BTreeMap::new();
    for item in reference {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), item);
        }
    }
    let mut updates: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in reference {
        let item_id = item.get("id").and_then(Value::as_str);
        let about = item.get("about").and_then(Value::as_str);
        if let (Some(item_id), Some(about)) = (item_id, about)
            && by_id.contains_key(about)
        {
            updates
                .entry(about.to_string())
                .or_default()
                .push(item_id.to_string());
        }
    }
    let mut decorated = Vec::with_capacity(items.len());
    for item in items {
        let mut result = item.clone();
        let read = if reader.is_empty() {
            false
        } else {
            is_read_for_reader(item, reads, reader)
        };
        let read_by_human = is_read_by_human(item, reads);
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let update_ids = updates.get(item_id).cloned().unwrap_or_default();
        let about = item.get("about").and_then(Value::as_str);
        let changed = if !reader.is_empty()
            && let Some(about) = about
            && let Some(original) = by_id.get(about)
        {
            !read && is_read_for_reader(original, reads, reader)
        } else {
            false
        };
        if let Some(obj) = result.as_object_mut() {
            obj.insert("read".into(), Value::Bool(read));
            obj.insert("read_by_human".into(), Value::Bool(read_by_human));
            obj.insert(
                "updates".into(),
                Value::Array(update_ids.into_iter().map(Value::String).collect()),
            );
            obj.insert("changed".into(), Value::Bool(changed));
        }
        decorated.push(result);
    }
    decorated
}

pub fn reader_record(reads: &Value, reader: &str) -> (String, String) {
    let record = reads.get("readers").and_then(|r| r.get(reader));
    let upto_id = record
        .and_then(|r| r.get("upto_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let upto_ts = record
        .and_then(|r| r.get("upto_ts"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (upto_id, upto_ts)
}

pub struct TimelineAppend<'a> {
    pub from_name: &'a str,
    pub company: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub source: &'a str,
    pub about: Option<&'a str>,
    pub urgent: bool,
    pub ref_value: Option<&'a str>,
    pub priority: Option<&'a str>,
    pub delivered: Option<bool>,
    pub to: Option<&'a str>,
    pub via: Option<&'a str>,
    pub label: Option<&'a str>,
    pub key: Option<&'a str>,
    pub callback_id: Option<&'a str>,
}

fn valid_via(value: &str) -> bool {
    let len = value.chars().count();
    (1..=32).contains(&len)
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn valid_about_id(value: &str) -> bool {
    value.len() == 19
        && value.starts_with("tl_")
        && value[3..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Append one timeline item at *now* and return the stored record.
pub fn append_item_at(
    shared_dir: &Path,
    params: &TimelineAppend<'_>,
    now: DateTime<FixedOffset>,
) -> Result<Value, String> {
    let kind_value = params.kind;
    if !KINDS.contains(&kind_value) {
        return Err(format!(
            "Invalid timeline kind: {}",
            crate::web_channels::py_repr(kind_value)
        ));
    }
    let source_value = params.source;
    if !SOURCES.contains(&source_value) {
        return Err(format!(
            "Invalid timeline source: {}",
            crate::web_channels::py_repr(source_value)
        ));
    }
    if source_value == "human" && kind_value != "human" {
        return Err("Timeline source 'human' requires kind 'human'".to_string());
    }
    if kind_value == "human" && source_value != "human" {
        return Err("Timeline kind 'human' requires source 'human'".to_string());
    }
    if let Some(priority) = params.priority
        && !PRIORITIES.contains(&priority)
    {
        return Err(format!(
            "Invalid timeline priority: {}",
            crate::web_channels::py_repr(priority)
        ));
    }
    if let Some(via) = params.via
        && !valid_via(via)
    {
        return Err(format!(
            "Invalid timeline via: {}",
            crate::web_channels::py_repr(via)
        ));
    }
    let text_value: String = params.text.trim().chars().take(MAX_TEXT_CHARS).collect();
    if text_value.is_empty() {
        return Err("Timeline text must not be empty".to_string());
    }
    let company_value = params.company.trim();
    if company_value.is_empty() {
        return Err("Timeline company must not be empty".to_string());
    }
    let about_value = if let Some(about) = params.about {
        let trimmed = about.trim();
        if !valid_about_id(trimmed) {
            return Err(format!(
                "Invalid timeline item id: {}",
                crate::web_channels::py_repr(trimmed)
            ));
        }
        if find_in_months_at(shared_dir, trimmed, now).is_none() {
            return Err(format!(
                "Timeline item not found: {}",
                crate::web_channels::py_repr(trimmed)
            ));
        }
        Some(trimmed.to_string())
    } else {
        None
    };
    let ts = format_iso(&now);
    let id = format!(
        "tl_{}",
        uuid::Uuid::new_v4()
            .simple()
            .to_string()
            .chars()
            .take(16)
            .collect::<String>()
    );
    let mut item = Map::new();
    item.insert("id".into(), Value::String(id));
    item.insert("ts".into(), Value::String(ts.clone()));
    item.insert("from".into(), Value::String(params.from_name.to_string()));
    item.insert("company".into(), Value::String(company_value.to_string()));
    item.insert("kind".into(), Value::String(kind_value.to_string()));
    item.insert("text".into(), Value::String(text_value));
    item.insert(
        "about".into(),
        about_value.map_or(Value::Null, Value::String),
    );
    item.insert("urgent".into(), Value::Bool(params.urgent));
    item.insert(
        "ref".into(),
        params
            .ref_value
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    item.insert("source".into(), Value::String(source_value.to_string()));
    item.insert(
        "priority".into(),
        params
            .priority
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    item.insert(
        "delivered".into(),
        params.delivered.map_or(Value::Null, Value::Bool),
    );
    item.insert(
        "to".into(),
        params
            .to
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    item.insert(
        "via".into(),
        params
            .via
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    item.insert(
        "label".into(),
        params.label.map_or(Value::Null, |v| {
            Value::String(v.chars().take(200).collect())
        }),
    );
    item.insert(
        "key".into(),
        params
            .key
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    item.insert(
        "callback_id".into(),
        params
            .callback_id
            .map_or(Value::Null, |v| Value::String(v.to_string())),
    );
    let month: String = ts.chars().take(7).collect();
    let path = month_path(shared_dir, &month);
    let value = Value::Object(item);
    append_jsonl_locked(&path, Some(&value), None, false, false)
        .map_err(|_| "Timeline write failed".to_string())?;
    Ok(value)
}

pub fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct HubTimeline {
    pub timeline_enabled: bool,
    pub company: String,
}

/// Read the hub timeline settings from `DATA/config.json`.
pub fn hub_timeline(data_dir: &Path) -> Option<HubTimeline> {
    let config = crate::rt::config::load_config(Some(data_dir)).ok()?;
    let hub = config.extra.get("hub")?.as_object()?;
    Some(HubTimeline {
        timeline_enabled: hub
            .get("timeline_enabled")
            .map(python_truthy)
            .unwrap_or(false),
        company: hub
            .get("company")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
    })
}

/// Read an Anima's `status.json` company the way v1 `read_anima_company_checked` does.
pub fn read_anima_company(animas_dir: &Path, name: &str) -> (bool, Option<String>) {
    crate::rt::mcp::comms::checked_company_membership(name, animas_dir)
}
