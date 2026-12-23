//! Port of v1 `core/anima/heartbeat_inputs.py` and the initiative ledger
//! reader used by heartbeat prompt assembly.

use super::activity::ActivityReader;
use crate::rt::assets::t;
use crate::rt::prompt_inputs::fsutil::{PyJson, json_dumps_py, py_str, py_truthy};
use crate::rt::prompt_inputs::tasks::{Task, TaskStore, is_wakeable, waiting_label};
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const DIGEST_STATE_FILE: &str = "state/heartbeat_digest_state.json";

const EXCLUDED_HEADINGS: &[&str] = &[
    "活動時間",
    "稼働時間",
    "active hours",
    "활동 시간",
    "활동시간",
    "活动时间",
    "変化の材料",
    "change sources",
    "변화의 재료",
    "变化的材料",
];
const OBJECTIVE_HEADINGS: &[&str] = &["目標", "objectives", "goals", "목표", "目标"];
const DIGEST_COMMAND_TASK_NAMES: &[&str] = &["heartbeat_digest_command"];
const PREVIEW_CHARS: usize = 60;
const MAX_SENDERS: usize = 8;
const MAX_ITEMS: usize = 8;

fn heading_re() -> Regex {
    Regex::new(r"^(#{1,6})\s+(.*)$").expect("heading regex")
}

fn fence_re() -> Regex {
    Regex::new(r"^\s*(```|~~~)").expect("fence regex")
}

fn digest_command_re() -> Regex {
    Regex::new(r"(?i)^\s*[-*]?\s*digest_command\s*[:：]\s*(.+?)\s*$").expect("digest command regex")
}

fn heading_key(text: &str) -> String {
    let trimmed = text.trim();
    let stripped = trimmed
        .trim_start_matches([':', '：'])
        .trim_end_matches([':', '：'])
        .trim();
    let collapsed = Regex::new(r"\s+")
        .expect("whitespace regex")
        .replace_all(stripped, " ")
        .to_string();
    collapsed.to_lowercase()
}

/// v1 `parse_digest_command`.
pub fn parse_digest_command(content: &str) -> Option<String> {
    let fence = fence_re();
    let cmd_re = digest_command_re();
    let mut in_fence = false;
    for line in content.lines() {
        if fence.is_match(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(caps) = cmd_re.captures(line) {
            let mut command = caps
                .get(1)
                .map(|m| m.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let chars: Vec<char> = command.chars().collect();
            if chars.len() >= 2 && chars[0] == '`' && chars[chars.len() - 1] == '`' {
                command = chars[1..chars.len() - 1]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string();
            }
            return if command.is_empty() {
                None
            } else {
                Some(command)
            };
        }
    }
    None
}

/// v1 `extract_objectives`.
pub fn extract_objectives(content: &str) -> String {
    let fence = fence_re();
    let head = heading_re();
    let cmd_re = digest_command_re();
    let mut kept: Vec<String> = Vec::new();
    let mut skip_level: Option<usize> = None;
    let mut in_fence = false;
    for line in content.lines() {
        if fence.is_match(line) {
            in_fence = !in_fence;
            if skip_level.is_none() {
                kept.push(line.to_string());
            }
            continue;
        }
        let match_heading = if in_fence {
            None
        } else {
            head.captures(line.trim())
        };
        if let Some(caps) = match_heading {
            let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(1);
            if let Some(skip) = skip_level
                && level <= skip
            {
                skip_level = None;
            }
            if skip_level.is_some() {
                continue;
            }
            if level == 1 && kept.is_empty() {
                continue;
            }
            let text = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if EXCLUDED_HEADINGS.contains(&heading_key(text).as_str()) {
                skip_level = Some(level);
                continue;
            }
            kept.push(format!(
                "{} {}",
                "#".repeat(std::cmp::min(6, level + 1)),
                text.trim()
            ));
            continue;
        }
        if skip_level.is_some() {
            continue;
        }
        if !in_fence && cmd_re.is_match(line) {
            continue;
        }
        kept.push(line.to_string());
    }
    while kept
        .first()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        kept.remove(0);
    }
    if let Some(first_line) = kept.first()
        && let Some(caps) = head.captures(first_line.trim())
    {
        let text = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        if OBJECTIVE_HEADINGS.contains(&heading_key(text).as_str()) {
            kept.remove(0);
        }
    }
    kept.join("\n").trim().to_string()
}

/// v1 `render_wake_reason`.
pub fn render_wake_reason(wake: Option<&Value>) -> String {
    let obj = wake.and_then(|v| v.as_object());
    let get = |key: &str| obj.and_then(|m| m.get(key));
    let kind = get("kind").and_then(|v| v.as_str());
    if kind == Some("interval") {
        let minutes = match get("minutes") {
            Some(value) => py_str(value),
            None => "?".to_string(),
        };
        return t("heartbeat.wake.interval", &[("minutes", &minutes)]);
    }
    if kind == Some("self") {
        let raw = get("reason")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let trimmed = raw.trim();
        let base = if trimmed.is_empty() { "-" } else { trimmed };
        let reason: String = base.chars().take(200).collect();
        return t("heartbeat.wake.self", &[("reason", &reason)]);
    }
    if kind == Some("first") {
        return t("heartbeat.wake.first", &[]);
    }
    t("heartbeat.wake.manual", &[])
}

/// Collapse whitespace and truncate to `limit` characters with an ellipsis.
pub fn clip_text(text: &str, limit: usize) -> String {
    let collapsed = Regex::new(r"\s+")
        .expect("whitespace regex")
        .replace_all(text, " ")
        .trim()
        .to_string();
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= limit {
        collapsed
    } else if limit == 0 {
        String::new()
    } else {
        let mut out: String = chars.iter().take(limit - 1).collect();
        out.push('…');
        out
    }
}

fn clip_value(value: &Value, limit: usize) -> String {
    let text = if py_truthy(value) {
        py_str(value)
    } else {
        String::new()
    };
    clip_text(&text, limit)
}

fn clip_any(value: Option<&Value>, limit: usize) -> String {
    match value {
        Some(v) => clip_value(v, limit),
        None => String::new(),
    }
}

/// `_clip` variant without whitespace collapsing (initiative ledger).
fn clip_raw(value: Option<&Value>, limit: usize) -> String {
    let text = match value {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    text.trim().chars().take(limit).collect()
}

fn parse_ts_value(value: Option<&Value>, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    let text = value?.as_str()?;
    if text.is_empty() {
        return None;
    }
    crate::rt::prompt_inputs::fsutil::parse_timestamp(text, offset)
}

fn parse_ts_str(text: &str, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    if text.is_empty() {
        return None;
    }
    crate::rt::prompt_inputs::fsutil::parse_timestamp(text, offset)
}

fn hhmm(ts: Option<DateTime<FixedOffset>>, out_offset: FixedOffset) -> String {
    match ts {
        Some(dt) => dt.with_timezone(&out_offset).format("%H:%M").to_string(),
        None => "?".to_string(),
    }
}

/// v1 `previous_heartbeat_start`.
pub fn previous_heartbeat_start(activity: &ActivityReader) -> Option<DateTime<FixedOffset>> {
    let types = vec!["heartbeat_start".to_string()];
    let entries = activity.recent(2, 2, Some(&types), None);
    if entries.len() < 2 {
        return None;
    }
    parse_ts_str(&entries[0].ts, *activity.now.offset())
}

fn sorted_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                if let Some(v) = map.get(key) {
                    out.insert(key.clone(), sorted_json(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sorted_json).collect()),
        other => other.clone(),
    }
}

fn char_prefix(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn dedupe(
    entries: Vec<crate::rt::prompt_inputs::activity::ActivityEntry>,
) -> Vec<crate::rt::prompt_inputs::activity::ActivityEntry> {
    let mut seen: HashSet<(String, String, String, String, String, String, String)> =
        HashSet::new();
    let mut unique = Vec::new();
    for entry in entries {
        let meta_key = if entry.meta.is_object() {
            let sorted = sorted_json(&entry.meta);
            char_prefix(&json_dumps_py(&sorted), 300)
        } else {
            String::new()
        };
        let preview_src = if !entry.summary.is_empty() {
            entry.summary.clone()
        } else {
            entry.content.clone()
        };
        let key = (
            entry.r#type.clone(),
            char_prefix(&entry.ts, 19),
            entry.from_person.clone(),
            entry.to_person.clone(),
            entry.channel.clone(),
            meta_key,
            char_prefix(&preview_src, 120),
        );
        if seen.insert(key) {
            unique.push(entry);
        }
    }
    unique
}

fn activity_since(
    activity: &ActivityReader,
    since: DateTime<FixedOffset>,
    types: &[String],
) -> Vec<crate::rt::prompt_inputs::activity::ActivityEntry> {
    let offset = *activity.now.offset();
    let entries = activity.recent(2, 5000, Some(types), None);
    let result: Vec<_> = entries
        .into_iter()
        .filter(|entry| {
            parse_ts_str(&entry.ts, offset)
                .map(|ts| ts >= since)
                .unwrap_or(false)
        })
        .collect();
    dedupe(result)
}

fn is_human_message(entry: &crate::rt::prompt_inputs::activity::ActivityEntry) -> bool {
    if entry.r#type == "human_reply" {
        return true;
    }
    let meta = entry.meta_obj();
    entry.r#type == "message_received"
        && (meta
            .and_then(|m| m.get("from_type"))
            .and_then(|v| v.as_str())
            == Some("human")
            || entry.origin == "human")
}

fn message_lines(
    entries: &[crate::rt::prompt_inputs::activity::ActivityEntry],
    offset: FixedOffset,
) -> Vec<String> {
    let mut lines = Vec::new();
    let humans: Vec<_> = entries.iter().filter(|e| is_human_message(e)).collect();
    let animas: Vec<_> = entries
        .iter()
        .filter(|e| e.r#type == "message_received" && !is_human_message(e))
        .collect();
    let mut by_sender: Vec<(
        String,
        Vec<&crate::rt::prompt_inputs::activity::ActivityEntry>,
    )> = Vec::new();
    for entry in animas {
        let sender = if entry.from_person.is_empty() {
            "?".to_string()
        } else {
            entry.from_person.clone()
        };
        match by_sender.iter_mut().find(|(s, _)| *s == sender) {
            Some((_, rows)) => rows.push(entry),
            None => by_sender.push((sender, vec![entry])),
        }
    }
    if !by_sender.is_empty() {
        by_sender.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        let mut items: Vec<String> = by_sender
            .iter()
            .take(MAX_SENDERS)
            .map(|(sender, rows)| {
                let last = rows.last().expect("nonempty sender rows");
                let preview = if last.summary.is_empty() {
                    &last.content
                } else {
                    &last.summary
                };
                let ts = hhmm(parse_ts_str(&last.ts, offset), offset);
                let count = rows.len().to_string();
                t(
                    "heartbeat.digest.message_item",
                    &[
                        ("sender", sender.as_str()),
                        ("count", count.as_str()),
                        ("ts", ts.as_str()),
                        ("preview", clip_text(preview, PREVIEW_CHARS).as_str()),
                    ],
                )
            })
            .collect();
        if by_sender.len() > MAX_SENDERS {
            items.push(t(
                "heartbeat.digest.more",
                &[("count", &(by_sender.len() - MAX_SENDERS).to_string())],
            ));
        }
        lines.push(t(
            "heartbeat.digest.messages",
            &[("items", &items.join(", "))],
        ));
    }
    if !humans.is_empty() {
        let start = humans.len().saturating_sub(5);
        let items: Vec<String> = humans[start..]
            .iter()
            .map(|e| {
                let sender = if !e.from_person.is_empty() {
                    e.from_person.clone()
                } else if !e.channel.is_empty() {
                    e.channel.clone()
                } else {
                    "?".to_string()
                };
                let preview_src = if e.summary.is_empty() {
                    e.content.as_str()
                } else {
                    e.summary.as_str()
                };
                let ts = hhmm(parse_ts_str(&e.ts, offset), offset);
                let preview = clip_text(preview_src, PREVIEW_CHARS);
                t(
                    "heartbeat.digest.human_item",
                    &[
                        ("sender", sender.as_str()),
                        ("ts", ts.as_str()),
                        ("preview", preview.as_str()),
                    ],
                )
            })
            .collect();
        lines.push(t(
            "heartbeat.digest.humans",
            &[("items", &items.join(", "))],
        ));
    }
    lines
}

fn cron_rows_since(
    anima_dir: &Path,
    since: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
) -> Vec<Map<String, Value>> {
    let mut rows = Vec::new();
    let log_dir = anima_dir.join("state").join("cron_logs");
    let offset = *now.offset();
    let mut days: BTreeSet<chrono::NaiveDate> = BTreeSet::new();
    days.insert(since.with_timezone(&offset).date_naive());
    days.insert(now.date_naive());
    for day in days {
        let path = log_dir.join(format!("{}.jsonl", day.format("%Y-%m-%d")));
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let value: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let Some(obj) = value.as_object() else {
                continue;
            };
            if obj
                .get("task")
                .and_then(|v| v.as_str())
                .map(|s| DIGEST_COMMAND_TASK_NAMES.contains(&s))
                .unwrap_or(false)
            {
                continue;
            }
            if parse_ts_value(obj.get("timestamp"), offset)
                .map(|ts| ts >= since)
                .unwrap_or(false)
            {
                rows.push(obj.clone());
            }
        }
    }
    rows
}

fn count_into(counts: &mut Vec<(String, i64)>, key: String) {
    if let Some((_, count)) = counts.iter_mut().find(|(k, _)| *k == key) {
        *count += 1;
    } else {
        counts.push((key, 1));
    }
}

fn top_counts(counts: &[(String, i64)], limit: usize) -> Vec<(String, i64)> {
    let mut sorted = counts.to_vec();
    sorted.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    sorted.truncate(limit);
    sorted
}

fn cron_lines(
    anima_dir: &Path,
    since: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
    activity_entries: &[crate::rt::prompt_inputs::activity::ActivityEntry],
) -> Vec<String> {
    let rows = cron_rows_since(anima_dir, since, now);
    let fired: Vec<&Map<String, Value>> = rows
        .iter()
        .filter(|r| r.get("event").and_then(|v| v.as_str()) == Some("fired"))
        .collect();
    let skipped: Vec<&Map<String, Value>> = rows
        .iter()
        .filter(|r| r.get("event").and_then(|v| v.as_str()) == Some("skipped"))
        .collect();
    let mut failed: Vec<(String, i64)> = Vec::new();
    for row in &rows {
        if row.get("event").and_then(|v| v.as_str()) == Some("failed") {
            let task = match row.get("task") {
                Some(v) => py_str(v),
                None => "None".to_string(),
            };
            count_into(&mut failed, task);
        }
    }
    for row in &rows {
        if let Some(exit) = row.get("exit_code") {
            let is_zero = match exit {
                Value::Null => true,
                Value::Bool(b) => !*b,
                Value::Number(n) => n.as_f64() == Some(0.0),
                _ => false,
            };
            if !is_zero {
                let task = match row.get("task") {
                    Some(v) => py_str(v),
                    None => "None".to_string(),
                };
                count_into(&mut failed, task);
            }
        }
    }
    let llm_runs: Vec<_> = activity_entries
        .iter()
        .filter(|e| {
            e.r#type == "cron_executed"
                && e.meta_obj()
                    .map(|m| m.contains_key("status"))
                    .unwrap_or(false)
                && e.meta_obj()
                    .and_then(|m| m.get("task_name"))
                    .and_then(|v| v.as_str())
                    .map(|name| !DIGEST_COMMAND_TASK_NAMES.contains(&name))
                    .unwrap_or(true)
        })
        .collect();
    if fired.is_empty() && skipped.is_empty() && failed.is_empty() && llm_runs.is_empty() {
        return Vec::new();
    }
    let mut fired_tasks: HashSet<String> = HashSet::new();
    for row in &fired {
        fired_tasks.insert(py_str(row.get("task").unwrap_or(&Value::Null)));
    }
    let mut lines = vec![t(
        "heartbeat.digest.cron",
        &[
            ("fired", &fired.len().to_string()),
            ("tasks", &fired_tasks.len().to_string()),
            ("llm", &llm_runs.len().to_string()),
            (
                "failed",
                &failed.iter().map(|(_, c)| *c).sum::<i64>().to_string(),
            ),
            ("skipped", &skipped.len().to_string()),
        ],
    )];
    if !failed.is_empty() {
        let items: Vec<String> = top_counts(&failed, MAX_ITEMS)
            .into_iter()
            .map(|(name, count)| format!("{} ×{count}", clip_text(&name, 40)))
            .collect();
        lines.push(t(
            "heartbeat.digest.cron_failed",
            &[("items", &items.join(", "))],
        ));
    }
    if !skipped.is_empty() {
        let mut reasons: Vec<(String, i64)> = Vec::new();
        for row in &skipped {
            let task = clip_any(row.get("task"), 40);
            let reason = clip_any(row.get("reason"), 30);
            count_into(&mut reasons, format!("{task}（{reason}）"));
        }
        let items: Vec<String> = top_counts(&reasons, MAX_ITEMS)
            .into_iter()
            .map(|(name, count)| format!("{name} ×{count}"))
            .collect();
        lines.push(t(
            "heartbeat.digest.cron_skipped",
            &[("items", &items.join(", "))],
        ));
    }
    lines
}

fn fallback_lines(entries: &[crate::rt::prompt_inputs::activity::ActivityEntry]) -> Vec<String> {
    let mut counts: Vec<(String, i64)> = Vec::new();
    let mut channels: HashMap<String, BTreeSet<String>> = HashMap::new();
    for entry in entries {
        if entry.r#type != "model_fallback" {
            continue;
        }
        let meta = entry.meta_obj();
        let primary = meta
            .and_then(|m| m.get("primary"))
            .map(py_str)
            .unwrap_or_else(|| "?".to_string());
        let fallback = meta
            .and_then(|m| m.get("fallback"))
            .map(py_str)
            .unwrap_or_else(|| "?".to_string());
        let key = format!("{primary} → {fallback}");
        count_into(&mut counts, key.clone());
        let channel = if !entry.channel.is_empty() {
            entry.channel.clone()
        } else if !entry.ctx.is_empty() {
            entry.ctx.clone()
        } else {
            "-".to_string()
        };
        channels.entry(key).or_default().insert(channel);
    }
    if counts.is_empty() {
        return Vec::new();
    }
    let items: Vec<String> = top_counts(&counts, MAX_ITEMS)
        .into_iter()
        .map(|(route, count)| {
            let chans = channels
                .get(&route)
                .map(|set| set.iter().cloned().collect::<Vec<_>>().join(", "))
                .unwrap_or_default();
            t(
                "heartbeat.digest.fallback_item",
                &[
                    ("route", route.as_str()),
                    ("count", &count.to_string()),
                    ("channels", chans.as_str()),
                ],
            )
        })
        .collect();
    vec![t(
        "heartbeat.digest.fallbacks",
        &[("items", &items.join("; "))],
    )]
}

/// Ordered snapshot rows: `(task_id, fields)` preserving field insertion order.
pub type Snapshot = Vec<(String, Vec<(String, String)>)>;

fn snapshot_row<'a>(row: &'a [(String, String)], key: &str) -> Option<&'a str> {
    row.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn set_snapshot_field(row: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some((_, v)) = row.iter_mut().find(|(k, _)| k == key) {
        *v = value;
    } else {
        row.push((key.to_string(), value));
    }
}

fn previous_row_str(before: &Value, key: &str) -> Option<String> {
    let obj = before.as_object()?;
    obj.get(key).map(py_str)
}

fn previous_row_eq(before: &Value, key: &str, value: Option<&str>) -> bool {
    let Some(obj) = before.as_object() else {
        return false;
    };
    match (obj.get(key), value) {
        (Some(Value::String(s)), Some(v)) => s == v,
        (None, None) => true,
        _ => false,
    }
}

/// v1 `task_snapshot`.
pub fn task_snapshot(
    tasks: &[Task],
    previous: Option<&Map<String, Value>>,
    now: DateTime<FixedOffset>,
) -> Snapshot {
    let offset = *now.offset();
    let mut snapshot: Snapshot = Vec::new();
    let mut due: Vec<(DateTime<FixedOffset>, String)> = Vec::new();
    for task in tasks {
        let wait = task.waiting_for();
        let waiting = wait
            .and_then(|w| waiting_label(w, offset))
            .unwrap_or_default();
        let owner = match task.meta_get("delegated_to") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => task.assignee.clone(),
        };
        let mut row: Vec<(String, String)> = vec![
            ("status".to_string(), task.status.clone()),
            ("summary".to_string(), clip_text(&task.summary, 80)),
            ("waiting".to_string(), clip_text(&waiting, 80)),
            ("owner".to_string(), owner),
        ];
        if task.status == "delegated" {
            let delegated_status = match task.meta_get("delegated_status") {
                Some(v) if py_truthy(v) => py_str(v),
                _ => String::new(),
            };
            row.push(("delegated_status".to_string(), delegated_status));
        }
        let row_waiting = snapshot_row(&row, "waiting").unwrap_or("").to_string();
        let skip_followup = task.status != "pending"
            || row_waiting.is_empty()
            || wait.map(is_wakeable).unwrap_or(false);
        if !skip_followup
            && let Some(prev) = previous
            && let Some(before) = prev.get(&task.task_id)
            && before.is_object()
        {
            let before_waiting = before
                .as_object()
                .and_then(|o| o.get("waiting"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if before_waiting.as_deref() == Some(row_waiting.as_str()) {
                if let Some(reminded) = before
                    .as_object()
                    .and_then(|o| o.get("reminded"))
                    .filter(|v| py_truthy(v))
                {
                    row.push(("reminded".to_string(), py_str(reminded)));
                }
                let mut last = parse_ts_str(&task.updated_at, offset)
                    .filter(|_| !task.updated_at.is_empty())
                    .or_else(|| {
                        if task.updated_at.is_empty() {
                            parse_ts_str(&task.ts, offset)
                        } else {
                            None
                        }
                    });
                let reminded = snapshot_row(&row, "reminded").and_then(|s| parse_ts_str(s, offset));
                if let (Some(mut l), Some(r)) = (last, reminded) {
                    if r > l {
                        l = r;
                    }
                    last = Some(l);
                }
                if let Some(last) = last
                    && (now - last).num_seconds() >= 24 * 60 * 60
                {
                    due.push((last, task.task_id.clone()));
                }
            }
        }
        set_snapshot_row(&mut snapshot, task.task_id.clone(), row);
    }
    if !due.is_empty() {
        due.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let task_id = due[0].1.clone();
        let now_iso = crate::rt::prompt_inputs::fsutil::now_iso(now);
        if let Some((_, row)) = snapshot.iter_mut().find(|(id, _)| *id == task_id) {
            set_snapshot_field(row, "reminded", now_iso);
        }
    }
    snapshot
}

fn set_snapshot_row(snapshot: &mut Snapshot, task_id: String, row: Vec<(String, String)>) {
    if let Some((_, existing)) = snapshot.iter_mut().find(|(id, _)| *id == task_id) {
        *existing = row;
    } else {
        snapshot.push((task_id, row));
    }
}

fn snapshot_to_py(snapshot: &Snapshot) -> PyJson {
    PyJson::Object(
        snapshot
            .iter()
            .map(|(id, row)| {
                (
                    id.clone(),
                    PyJson::Object(
                        row.iter()
                            .map(|(k, v)| (k.clone(), PyJson::Str(v.clone())))
                            .collect(),
                    ),
                )
            })
            .collect(),
    )
}

/// Read `state/heartbeat_digest_state.json` (missing/invalid -> empty object).
pub fn read_digest_state(anima_dir: &Path) -> Map<String, Value> {
    let path = anima_dir.join(DIGEST_STATE_FILE);
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Map::new(),
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Save the digest state byte-for-byte like v1 (`indent=None`, ensure_ascii=False).
pub fn save_digest_state(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
    snapshot: &Snapshot,
) -> anyhow::Result<()> {
    let payload = PyJson::Object(vec![
        (
            "ts".to_string(),
            PyJson::Str(crate::rt::prompt_inputs::fsutil::now_iso(now)),
        ),
        ("tasks".to_string(), snapshot_to_py(snapshot)),
    ]);
    let text = format!("{}\n", payload.dump());
    crate::rt::prompt_inputs::fsutil::atomic_write_text(&anima_dir.join(DIGEST_STATE_FILE), &text)
}

fn task_lines(
    previous: Option<&Map<String, Value>>,
    current: &Snapshot,
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
) -> Vec<String> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    let _offset = *now.offset();
    let mut changes: Vec<String> = Vec::new();
    let mut resolved: Vec<String> = Vec::new();
    let mut follow_up: Vec<String> = Vec::new();
    let missing: Vec<String> = previous
        .keys()
        .filter(|id| !current.iter().any(|(cid, _)| cid == *id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        let store = TaskStore::new(anima_dir);
        for tid in missing.iter().take(MAX_ITEMS) {
            let Some(task) = store.get_task_by_id(anima_dir, tid) else {
                continue;
            };
            if task.status == "done" || task.status == "cancelled" {
                let old = previous
                    .get(tid)
                    .map(|v| previous_row_str(v, "status").unwrap_or_else(|| "?".to_string()))
                    .unwrap_or_else(|| "?".to_string());
                changes.push(t(
                    "heartbeat.digest.task_changed",
                    &[
                        ("id", tid.as_str()),
                        ("old", old.as_str()),
                        ("new", task.status.as_str()),
                        ("summary", clip_text(&task.summary, 80).as_str()),
                    ],
                ));
            }
        }
    }
    for (task_id, row) in current {
        let before = previous.get(task_id);
        let mut status = snapshot_row(row, "delegated_status")
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| snapshot_row(row, "status").unwrap_or("").to_string());
        let mut summary = snapshot_row(row, "summary").unwrap_or("").to_string();
        if let Some(owner) = snapshot_row(row, "owner")
            && !owner.is_empty()
        {
            summary = format!("{owner} · {summary}");
        }
        let waiting = snapshot_row(row, "waiting").unwrap_or("");
        if !waiting.is_empty() {
            status = format!("{status} ({waiting})");
        }
        let reminded = snapshot_row(row, "reminded");
        let before_reminded = before
            .and_then(|b| b.as_object())
            .and_then(|o| o.get("reminded"))
            .filter(|v| py_truthy(v))
            .map(py_str);
        if reminded.is_some() && reminded.map(|s| Some(s.to_string())) != before_reminded.map(Some)
        {
            follow_up.push(t(
                "heartbeat.digest.follow_up",
                &[
                    ("id", task_id.as_str()),
                    ("summary", summary.as_str()),
                    ("wait", waiting),
                ],
            ));
        }
        let Some(before) = before else {
            changes.push(t(
                "heartbeat.digest.task_new",
                &[
                    ("id", task_id.as_str()),
                    ("status", status.as_str()),
                    ("summary", summary.as_str()),
                ],
            ));
            continue;
        };
        let before_waiting = before
            .as_object()
            .and_then(|o| o.get("waiting"))
            .filter(|v| py_truthy(v))
            .map(py_str);
        if before_waiting.is_some() && waiting.is_empty() {
            resolved.push(t(
                "heartbeat.digest.wait_item",
                &[
                    ("id", task_id.as_str()),
                    ("summary", summary.as_str()),
                    ("wait", before_waiting.as_deref().unwrap_or("")),
                ],
            ));
            continue;
        }
        let before_status = before.as_object().and_then(|o| o.get("status"));
        let row_status = snapshot_row(row, "status");
        let status_changed = !previous_row_eq(before, "status", row_status);
        let waiting_changed = !previous_row_eq(
            before,
            "waiting",
            if waiting.is_empty() {
                None
            } else {
                Some(waiting)
            },
        ) && !(before.as_object().and_then(|o| o.get("waiting")).is_none()
            && waiting.is_empty());
        let _ = before_status;
        let mut field_changed = false;
        for key in ["owner", "delegated_status", "summary"] {
            if before
                .as_object()
                .map(|o| o.contains_key(key))
                .unwrap_or(false)
                && !previous_row_eq(before, key, snapshot_row(row, key))
            {
                field_changed = true;
            }
        }
        if status_changed || waiting_changed || field_changed {
            let old_base = before
                .as_object()
                .and_then(|o| o.get("delegated_status"))
                .filter(|v| py_truthy(v))
                .map(py_str)
                .or_else(|| before.as_object().and_then(|o| o.get("status")).map(py_str))
                .unwrap_or_else(|| "?".to_string());
            let old = if let Some(bw) = before_waiting {
                format!("{old_base} ({bw})")
            } else {
                old_base
            };
            changes.push(t(
                "heartbeat.digest.task_changed",
                &[
                    ("id", task_id.as_str()),
                    ("old", old.as_str()),
                    ("new", status.as_str()),
                    ("summary", summary.as_str()),
                ],
            ));
        }
    }
    let mut lines = follow_up;
    if !resolved.is_empty() {
        lines.push(t(
            "heartbeat.digest.waits",
            &[(
                "items",
                &resolved
                    .iter()
                    .take(MAX_ITEMS)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
            )],
        ));
    }
    if !changes.is_empty() {
        let extra = changes.len() as i64 - MAX_ITEMS as i64;
        let mut items: Vec<String> = changes.iter().take(MAX_ITEMS).cloned().collect();
        if extra > 0 {
            items.push(t("heartbeat.digest.more", &[("count", &extra.to_string())]));
        }
        lines.push(t("heartbeat.digest.tasks", &[("items", &items.join(", "))]));
    }
    lines
}

/// v1 `build_digest`.
pub fn build_digest(
    anima_dir: &Path,
    activity: &ActivityReader,
    since: Option<DateTime<FixedOffset>>,
    previous_tasks: Option<&Map<String, Value>>,
    current_tasks: Option<&Snapshot>,
    max_chars: i64,
) -> String {
    let now = activity.now;
    let offset = *now.offset();
    let floor = now - chrono::Duration::hours(24);
    let start = match since {
        Some(s) => std::cmp::max(s, floor),
        None => floor,
    };
    let types = vec![
        "message_received".to_string(),
        "human_reply".to_string(),
        "model_fallback".to_string(),
        "cron_executed".to_string(),
    ];
    let entries = match std::panic::catch_unwind(|| activity_since(activity, start, &types)) {
        Ok(e) => e,
        Err(_) => return t("heartbeat.digest.unavailable", &[]),
    };
    let mut lines: Vec<String> = Vec::new();
    if let Some(tasks) = current_tasks {
        lines.extend(task_lines(previous_tasks, tasks, anima_dir, now));
    }
    lines.extend(message_lines(&entries, offset));
    lines.extend(cron_lines(anima_dir, start, now, &entries));
    lines.extend(fallback_lines(&entries));
    if lines.is_empty() {
        return t("heartbeat.digest.none", &[]);
    }
    let text = lines.join("\n");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() as i64 > max_chars && max_chars > 0 {
        let keep = (max_chars - 1) as usize;
        let prefix: String = chars.iter().take(keep).collect();
        format!("{}…", prefix.trim_end())
    } else {
        text
    }
}

fn py_int(value: &Value) -> i64 {
    match value {
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// v1 `render_digest_command`.
pub fn render_digest_command(payload: Option<&Value>, offset: FixedOffset) -> String {
    let Some(Value::Object(map)) = payload else {
        return String::new();
    };
    let checked = hhmm(parse_ts_value(map.get("checked_at"), offset), offset);
    let exit_code = map
        .get("exit_code")
        .filter(|v| py_truthy(v))
        .map(py_int)
        .unwrap_or(0);
    let output = match map.get("output") {
        Some(v) if py_truthy(v) => py_str(v).trim().to_string(),
        _ => String::new(),
    };
    if exit_code != 0 {
        let stderr_source = match map.get("stderr") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => Value::String(output.clone()),
        };
        let stderr = clip_value(&stderr_source, 200);
        return t(
            "heartbeat.digest_command.failed",
            &[
                ("code", &exit_code.to_string()),
                ("stderr", stderr.as_str()),
                ("checked", checked.as_str()),
            ],
        );
    }
    if !map.get("changed").map(py_truthy).unwrap_or(false) {
        let head = output
            .lines()
            .next()
            .map(|line| clip_text(line, 80))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_string());
        return t(
            "heartbeat.digest_command.unchanged",
            &[("head", head.as_str()), ("checked", checked.as_str())],
        );
    }
    let body: String = if output.is_empty() {
        "-".to_string()
    } else {
        output.chars().take(1000).collect()
    };
    let header = t(
        "heartbeat.digest_command.changed",
        &[("checked", checked.as_str())],
    );
    format!("{header}\n```\n{body}\n```")
}

#[derive(Clone, Debug)]
struct Initiative {
    id: String,
    objective: String,
    evidence: String,
    trigger: String,
    state: String,
    next_step: String,
    last_step: String,
    evaluation: Option<String>,
    created_at: String,
    updated_at: String,
    closed_at: String,
}

fn event_str(event: &Map<String, Value>, key: &str) -> String {
    match event.get(key) {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn event_clip(event: &Map<String, Value>, key: &str, limit: usize) -> String {
    clip_raw(event.get(key), limit)
}

/// v1 `render_initiatives`.
pub fn render_initiatives(anima_dir: &Path, limit: usize) -> (String, Option<String>) {
    let path = anima_dir.join("state").join("initiatives.jsonl");
    let text = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
        Err(_) => return (t("heartbeat.initiatives.none", &[]), None),
    };
    let mut order: Vec<String> = Vec::new();
    let mut records: HashMap<String, Initiative> = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(event) = value.as_object() else {
            continue;
        };
        let Some(id) = event.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let op = match event.get("op") {
            Some(v) if py_truthy(v) => v.clone(),
            _ => continue,
        };
        let ts = event_str(event, "ts");
        let op_str = op.as_str().unwrap_or("");
        if op_str == "open" {
            let record = Initiative {
                id: id.to_string(),
                objective: event_clip(event, "objective", 500),
                evidence: event_clip(event, "evidence", 500),
                trigger: event_clip(event, "trigger", 500),
                state: "open".to_string(),
                next_step: event_clip(event, "next_step", 500),
                last_step: String::new(),
                evaluation: None,
                created_at: ts.clone(),
                updated_at: ts,
                closed_at: String::new(),
            };
            if !records.contains_key(id) {
                order.push(id.to_string());
            }
            records.insert(id.to_string(), record);
            continue;
        }
        if op_str == "evaluate" && event.get("source").and_then(|v| v.as_str()) == Some("no_signal")
        {
            continue;
        }
        let Some(record) = records.get_mut(id) else {
            continue;
        };
        if !ts.is_empty() {
            record.updated_at = ts.clone();
        }
        if op_str == "step" {
            record.last_step = event_clip(event, "step", 500);
            if event.contains_key("next_step") {
                record.next_step = event_clip(event, "next_step", 500);
            }
            if event.get("trigger").map(py_truthy).unwrap_or(false) {
                record.trigger = event_clip(event, "trigger", 500);
            }
        } else if op_str == "state" {
            if let Some(state) = event.get("state").and_then(|v| v.as_str())
                && ["open", "waiting", "done", "dropped"].contains(&state)
            {
                record.state = state.to_string();
                record.closed_at = if state == "done" || state == "dropped" {
                    ts.clone()
                } else {
                    String::new()
                };
            }
        } else if op_str == "evaluate"
            && let Some(verdict) = event.get("verdict").and_then(|v| v.as_str())
            && ["accepted", "ignored", "rejected"].contains(&verdict)
        {
            record.evaluation = Some(verdict.to_string());
        }
    }
    let mut active: Vec<&Initiative> = order
        .iter()
        .filter_map(|id| records.get(id))
        .filter(|r| r.state == "open" || r.state == "waiting")
        .collect();
    active.sort_by(|a, b| {
        let rank = |s: &str| if s == "open" { 0 } else { 1 };
        rank(&a.state)
            .cmp(&rank(&b.state))
            .then_with(|| a.created_at.cmp(&b.created_at))
    });
    if active.is_empty() {
        return (t("heartbeat.initiatives.none", &[]), None);
    }
    let mut lines: Vec<String> = Vec::new();
    for record in active.iter().take(limit) {
        let verdict = record
            .evaluation
            .clone()
            .unwrap_or_else(|| t("heartbeat.initiatives.unevaluated", &[]));
        lines.push(format!(
            "- {} [{}] {}",
            record.id,
            record.state,
            clip_raw(Some(&Value::String(record.objective.clone())), 120)
        ));
        let evidence = if record.evidence.is_empty() {
            "-".to_string()
        } else {
            clip_raw(Some(&Value::String(record.evidence.clone())), 120)
        };
        let trigger = if record.trigger.is_empty() {
            "-".to_string()
        } else {
            clip_raw(Some(&Value::String(record.trigger.clone())), 120)
        };
        let last = if record.last_step.is_empty() {
            "-".to_string()
        } else {
            clip_raw(Some(&Value::String(record.last_step.clone())), 120)
        };
        let next = if record.next_step.is_empty() {
            "-".to_string()
        } else {
            clip_raw(Some(&Value::String(record.next_step.clone())), 120)
        };
        lines.push(format!(
            "  {}",
            t(
                "heartbeat.initiatives.detail",
                &[
                    ("evidence", evidence.as_str()),
                    ("trigger", trigger.as_str()),
                    ("last", last.as_str()),
                    ("next", next.as_str()),
                    ("verdict", verdict.as_str()),
                ]
            )
        ));
    }
    if active.len() > limit {
        lines.push(t(
            "heartbeat.digest.more",
            &[("count", &(active.len() - limit).to_string())],
        ));
    }
    (lines.join("\n"), Some(active[0].id.clone()))
}

/// v1 `human_quota`.
pub fn human_quota(activity: &ActivityReader, per_day: i64) -> (i64, i64) {
    let offset = *activity.now.offset();
    let today = activity.now.date_naive();
    let types = vec!["human_notify".to_string()];
    let entries = dedupe(activity.recent(1, 500, Some(&types), None));
    let mut used = 0i64;
    for entry in entries {
        if let Some(ts) = parse_ts_str(&entry.ts, offset)
            && ts.with_timezone(&offset).date_naive() == today
        {
            used += 1;
        }
    }
    (used, std::cmp::max(0, per_day - used))
}
