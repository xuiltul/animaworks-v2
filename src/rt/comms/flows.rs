//! Port of v1 `core/messaging/flows.py`: build Board/DM call flows.
use crate::rt::activity::ActivityEntry;
use crate::rt::comms::channels::{self, BoardAction, Principal};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_CALLS: usize = 5000;
const TEXT_LIMIT: usize = 80;
const MESSAGE_TYPES: [&str; 4] = ["message_sent", "message_received", "dm_sent", "dm_received"];
const MESSAGE_MARKERS: [&[u8]; 4] = [
    b"message_sent",
    b"message_received",
    b"dm_sent",
    b"dm_received",
];

#[derive(Clone)]
struct Logged {
    owner: String,
    entry: ActivityEntry,
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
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
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_text(k), py_repr_value(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_repr_value(value: &Value) -> String {
    match value {
        Value::String(s) => py_repr_text(s),
        other => py_str(other),
    }
}

fn py_repr_text(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

fn head(value: Option<&Value>) -> String {
    py_str_or_empty(value).chars().take(TEXT_LIMIT).collect()
}

fn head_entry(text: &str) -> String {
    text.chars().take(TEXT_LIMIT).collect()
}

fn parse_ts_value(value: &Value) -> Option<DateTime<Utc>> {
    let Value::String(text) = value else {
        return None;
    };
    if text.is_empty() {
        return None;
    }
    let normalized = text.replace('Z', "+00:00");
    crate::rt::state::parse_iso_aware(&normalized).map(|dt| dt.with_timezone(&Utc))
}

fn min_datetime() -> DateTime<Utc> {
    DateTime::<Utc>::MIN_UTC
}

fn anima_names(shared_dir: &Path) -> Vec<String> {
    let animas_dir = shared_dir
        .parent()
        .map(|parent| parent.join("animas"))
        .unwrap_or_else(|| shared_dir.join("animas"));
    let Ok(read_dir) = std::fs::read_dir(&animas_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read_dir
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn message_entries_in(path: &Path) -> Vec<ActivityEntry> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for raw_line in bytes.split(|b| *b == b'\n') {
        if !MESSAGE_MARKERS
            .iter()
            .any(|marker| raw_line.windows(marker.len()).any(|w| w == *marker))
        {
            continue;
        }
        let Ok(Value::Object(mut raw)) = serde_json::from_slice::<Value>(raw_line) else {
            continue;
        };
        if !raw.contains_key("type")
            && let Some(event) = raw.remove("event")
        {
            raw.insert("type".into(), event);
        }
        let is_message = raw
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| MESSAGE_TYPES.contains(&kind));
        if !is_message {
            continue;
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
        if let Some(entry) = ActivityEntry::from_raw_map(raw) {
            entries.push(entry);
        }
    }
    entries
}

fn load_activity(
    shared_dir: &Path,
    names: &[String],
    days: i64,
    today: NaiveDate,
) -> (Vec<Logged>, Vec<Logged>) {
    let animas_dir = shared_dir
        .parent()
        .map(|parent| parent.join("animas"))
        .unwrap_or_else(|| shared_dir.join("animas"));
    let mut sent = Vec::new();
    let mut received = Vec::new();
    for name in names {
        let log_dir = animas_dir.join(name).join("activity_log");
        let mut entries = Vec::new();
        for offset in 0..=days {
            let date = today - Duration::days(offset);
            let path = log_dir.join(format!("{date}.jsonl"));
            entries.extend(message_entries_in(&path));
        }
        entries.sort_by(|a, b| a.ts.cmp(&b.ts));
        for entry in entries {
            let logged = Logged {
                owner: name.clone(),
                entry,
            };
            match logged.entry.r#type.as_str() {
                "message_sent" | "dm_sent" => sent.push(logged),
                "message_received" | "dm_received" => received.push(logged),
                _ => {}
            }
        }
    }
    (sent, received)
}

fn readable_boards(shared_dir: &Path, username: &str) -> Vec<String> {
    let channels_dir = shared_dir.join("channels");
    let Ok(read_dir) = std::fs::read_dir(&channels_dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<String> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".jsonl").map(str::to_string))
        .collect();
    candidates.sort();
    let principal = Principal::human(username);
    candidates
        .into_iter()
        .filter(|channel| {
            channels::board_access(shared_dir, channel, &principal, BoardAction::Read).allowed
        })
        .collect()
}

fn targets_for_row(
    row: &Value,
    post_id: &str,
    deliveries: &HashMap<String, Value>,
    anima_set: &HashSet<String>,
) -> (Vec<(String, bool, String)>, bool) {
    if !post_id.is_empty()
        && let Some(record) = deliveries.get(post_id)
    {
        let mut targets = Vec::new();
        let mut seen = HashSet::new();
        if let Some(notified) = record.get("notified").and_then(Value::as_array) {
            for name in notified {
                if let Some(name) = name.as_str()
                    && !name.is_empty()
                    && seen.insert(name.to_string())
                {
                    targets.push((name.to_string(), true, String::new()));
                }
            }
        }
        if let Some(not_notified) = record.get("not_notified").and_then(Value::as_object) {
            for (name, reason) in not_notified {
                if !name.is_empty() && seen.insert(name.clone()) {
                    targets.push((name.clone(), false, py_str_or_empty(Some(reason))));
                }
            }
        }
        return (targets, false);
    }

    let text = py_str_or_empty(row.get("text"));
    let mentions = channels::extract_mentions(&text, anima_set);
    let mut target_set: HashSet<String> = if mentions.contains("all") {
        anima_set.clone()
    } else {
        mentions
    };
    let sender = py_str_or_empty(row.get("from"));
    target_set.remove(&sender);
    let mut sorted: Vec<String> = target_set.into_iter().collect();
    sorted.sort();
    (
        sorted
            .into_iter()
            .map(|n| (n, true, String::new()))
            .collect(),
        true,
    )
}

fn closest_from_indices<'a>(
    logs: &'a [Logged],
    indices: &[usize],
    after: DateTime<Utc>,
    within: Option<Duration>,
) -> Option<&'a Logged> {
    let mut candidates: Vec<(DateTime<Utc>, &'a Logged)> = Vec::new();
    for &idx in indices {
        let logged = &logs[idx];
        let Some(ts) = parse_ts_value(&Value::String(logged.entry.ts.clone())) else {
            continue;
        };
        if ts <= after {
            continue;
        }
        if let Some(window) = within
            && ts - after > window
        {
            continue;
        }
        candidates.push((ts, logged));
    }
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by_key(|a| a.0);
    Some(candidates[0].1)
}

fn infer_read(
    received_by_owner_from: &HashMap<(String, String), Vec<usize>>,
    logs: &[Logged],
    recipient: &str,
    sender: &str,
    sent_at: Option<DateTime<Utc>>,
) -> Option<String> {
    let sent_at = sent_at?;
    let indices = received_by_owner_from
        .get(&(recipient.to_string(), sender.to_string()))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let matched = closest_from_indices(
        logs,
        indices,
        sent_at - Duration::seconds(1),
        Some(Duration::hours(24)),
    )?;
    Some(matched.entry.ts.clone())
}

fn min_ts(logs: &[Logged], indices: &[usize]) -> Option<String> {
    let mut best: Option<(DateTime<Utc>, String)> = None;
    for &idx in indices {
        let logged = &logs[idx];
        let Some(ts) = parse_ts_value(&Value::String(logged.entry.ts.clone())) else {
            continue;
        };
        match &best {
            Some((best_ts, _)) if ts >= *best_ts => {}
            _ => best = Some((ts, logged.entry.ts.clone())),
        }
    }
    best.map(|(_, raw)| raw)
}

#[allow(clippy::too_many_arguments)]
fn board_reply(
    call_ts: Option<DateTime<Utc>>,
    channel: &str,
    post_id: &str,
    sender: &str,
    recipient: &str,
    rows_by_channel: &[(String, Vec<Value>)],
    sent_logs: &[Logged],
    sent_by_owner: &HashMap<String, Vec<usize>>,
    trigger_message_ids: &HashSet<String>,
) -> (Option<String>, Option<String>, String, bool) {
    if let Some(call_ts) = call_ts
        && !post_id.is_empty()
        && let Some((_, rows)) = rows_by_channel.iter().find(|(name, _)| name == channel)
    {
        for row in rows {
            if str_or_empty(row.get("reply_to")) != post_id {
                continue;
            }
            if py_str_or_empty(row.get("from")) != recipient {
                continue;
            }
            let Some(row_ts) = parse_ts_value(row.get("ts").unwrap_or(&Value::Null)) else {
                continue;
            };
            if row_ts <= call_ts {
                continue;
            }
            let reply_id = {
                let id = str_or_empty(row.get("id"));
                if id.is_empty() { None } else { Some(id) }
            };
            return (
                Some(str_or_empty(row.get("ts"))),
                reply_id,
                head(row.get("text")),
                false,
            );
        }
    }

    if let Some(call_ts) = call_ts
        && !trigger_message_ids.is_empty()
    {
        let indices = sent_by_owner
            .get(recipient)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for &idx in indices {
            let entry = &sent_logs[idx].entry;
            if entry.to_person != sender {
                continue;
            }
            let trigger_id = entry
                .meta
                .get("trigger_id")
                .map(|v| str_or_empty(Some(v)))
                .unwrap_or_default();
            if !trigger_message_ids.contains(&trigger_id) {
                continue;
            }
            let Some(entry_ts) = parse_ts_value(&Value::String(entry.ts.clone())) else {
                continue;
            };
            if entry_ts <= call_ts {
                continue;
            }
            let reply_id = entry
                .meta
                .get("message_id")
                .map(|v| str_or_empty(Some(v)))
                .filter(|s| !s.is_empty());
            return (
                Some(entry.ts.clone()),
                reply_id,
                head_entry(&entry.content),
                false,
            );
        }
    }

    if let Some(call_ts) = call_ts
        && let Some((_, rows)) = rows_by_channel.iter().find(|(name, _)| name == channel)
    {
        let mut candidates: Vec<(DateTime<Utc>, &Value)> = Vec::new();
        for row in rows {
            if py_str_or_empty(row.get("from")) != recipient {
                continue;
            }
            let Some(row_ts) = parse_ts_value(row.get("ts").unwrap_or(&Value::Null)) else {
                continue;
            };
            if row_ts > call_ts && row_ts <= call_ts + Duration::hours(24) {
                candidates.push((row_ts, row));
            }
        }
        if !candidates.is_empty() {
            candidates.sort_by_key(|a| a.0);
            let row = candidates[0].1;
            let reply_id = {
                let id = str_or_empty(row.get("id"));
                if id.is_empty() { None } else { Some(id) }
            };
            return (
                Some(str_or_empty(row.get("ts"))),
                reply_id,
                head(row.get("text")),
                true,
            );
        }
    }
    (None, None, String::new(), false)
}

fn dm_reply(
    call_ts: Option<DateTime<Utc>>,
    message_id: &str,
    sender: &str,
    recipient: &str,
    sent_logs: &[Logged],
    sent_by_owner: &HashMap<String, Vec<usize>>,
) -> (Option<String>, Option<String>, String, bool) {
    let indices = sent_by_owner
        .get(recipient)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(call_ts) = call_ts
        && !message_id.is_empty()
    {
        let mut direct: Vec<(DateTime<Utc>, &Logged)> = Vec::new();
        for &idx in indices {
            let logged = &sent_logs[idx];
            let entry = &logged.entry;
            if entry.to_person != sender {
                continue;
            }
            let reply_to = entry
                .meta
                .get("reply_to")
                .map(|v| str_or_empty(Some(v)))
                .unwrap_or_default();
            if reply_to != message_id {
                continue;
            }
            let ts = parse_ts_value(&Value::String(entry.ts.clone())).unwrap_or_else(min_datetime);
            if ts <= call_ts {
                continue;
            }
            direct.push((ts, logged));
        }
        if !direct.is_empty() {
            direct.sort_by_key(|a| a.0);
            let entry = &direct[0].1.entry;
            let reply_id = entry
                .meta
                .get("message_id")
                .map(|v| str_or_empty(Some(v)))
                .filter(|s| !s.is_empty());
            return (
                Some(entry.ts.clone()),
                reply_id,
                head_entry(&entry.content),
                false,
            );
        }
    }

    if let Some(call_ts) = call_ts {
        let filtered: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&idx| sent_logs[idx].entry.to_person == sender)
            .collect();
        if let Some(logged) =
            closest_from_indices(sent_logs, &filtered, call_ts, Some(Duration::hours(24)))
        {
            let entry = &logged.entry;
            let reply_id = entry
                .meta
                .get("message_id")
                .map(|v| str_or_empty(Some(v)))
                .filter(|s| !s.is_empty());
            return (
                Some(entry.ts.clone()),
                reply_id,
                head_entry(&entry.content),
                true,
            );
        }
    }
    (None, None, String::new(), false)
}

fn call_truthy(call: &Value, key: &str) -> bool {
    call.get(key).is_some_and(py_truthy)
}

fn call_sort_ts(call: &Value) -> DateTime<Utc> {
    parse_ts_value(call.get("t").unwrap_or(&Value::Null)).unwrap_or_else(min_datetime)
}

fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let diff = value - floor;
    let rounded = if diff < 0.5 {
        floor
    } else if diff > 0.5 {
        floor + 1.0
    } else if (floor as i64) % 2 == 0 {
        floor
    } else {
        floor + 1.0
    };
    rounded as i64
}

fn summarize(calls: &[Value], now: DateTime<Utc>) -> Value {
    let delivered = calls
        .iter()
        .filter(|call| call_truthy(call, "delivered"))
        .count();
    let read = calls
        .iter()
        .filter(|call| call_truthy(call, "read"))
        .count();
    let replied_calls: Vec<&Value> = calls
        .iter()
        .filter(|call| call_truthy(call, "reply"))
        .collect();
    let mut reply_seconds: Vec<f64> = Vec::new();
    for call in &replied_calls {
        let start = parse_ts_value(call.get("t").unwrap_or(&Value::Null));
        let end = parse_ts_value(call.get("reply").unwrap_or(&Value::Null));
        if let (Some(start), Some(end)) = (start, end) {
            let delta = end.signed_duration_since(start);
            reply_seconds.push(delta.num_microseconds().unwrap_or(0) as f64 / 1_000_000.0);
        }
    }
    let mut waiting = 0usize;
    for call in calls {
        if !call_truthy(call, "delivered") || call_truthy(call, "reply") {
            continue;
        }
        if let Some(start) = parse_ts_value(call.get("t").unwrap_or(&Value::Null)) {
            let delta = now.signed_duration_since(start);
            if delta >= Duration::zero() && delta <= Duration::days(2) {
                waiting += 1;
            }
        }
    }
    let median_reply_seconds = if reply_seconds.is_empty() {
        None
    } else {
        reply_seconds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = reply_seconds.len() / 2;
        let median = if reply_seconds.len() % 2 == 1 {
            reply_seconds[mid]
        } else {
            (reply_seconds[mid - 1] + reply_seconds[mid]) / 2.0
        };
        Some(round_half_even(median))
    };
    json!({
        "calls": calls.len(),
        "delivered": delivered,
        "read": read,
        "replied": replied_calls.len(),
        "median_reply_seconds": median_reply_seconds,
        "waiting": waiting,
    })
}

pub fn build_flows(
    shared_dir: &Path,
    days: i64,
    via: &str,
    username: &str,
    now_local: DateTime<chrono::FixedOffset>,
) -> Value {
    let now = now_local.with_timezone(&Utc);
    let cutoff = now - Duration::days(days);
    let today = now_local.date_naive();
    let names = anima_names(shared_dir);
    let anima_set: HashSet<String> = names.iter().cloned().collect();

    let (sent_logs, received_logs) = load_activity(shared_dir, &names, days, today);
    let mut sent_by_owner: HashMap<String, Vec<usize>> = HashMap::new();
    let mut received_by_owner_message: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut received_by_owner_board: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut board_mention_by_inbox: HashMap<String, (String, String)> = HashMap::new();
    let mut received_by_owner_from: HashMap<(String, String), Vec<usize>> = HashMap::new();

    for (idx, logged) in sent_logs.iter().enumerate() {
        sent_by_owner
            .entry(logged.owner.clone())
            .or_default()
            .push(idx);
    }
    for (idx, logged) in received_logs.iter().enumerate() {
        let entry = &logged.entry;
        if !entry.from_person.is_empty() {
            received_by_owner_from
                .entry((logged.owner.clone(), entry.from_person.clone()))
                .or_default()
                .push(idx);
        }
        let message_id = entry
            .meta
            .get("message_id")
            .map(|v| str_or_empty(Some(v)))
            .unwrap_or_default();
        if !message_id.is_empty() {
            received_by_owner_message
                .entry((logged.owner.clone(), message_id.clone()))
                .or_default()
                .push(idx);
        }
        let post_id = entry
            .meta
            .get("board_post_id")
            .map(|v| str_or_empty(Some(v)))
            .unwrap_or_default();
        if !post_id.is_empty() {
            received_by_owner_board
                .entry((logged.owner.clone(), post_id.clone()))
                .or_default()
                .push(idx);
            if !message_id.is_empty() {
                board_mention_by_inbox.insert(message_id, (post_id, logged.owner.clone()));
            }
        }
    }

    let boards = readable_boards(shared_dir, username);
    let rows_by_channel: Vec<(String, Vec<Value>)> = boards
        .into_iter()
        .map(|channel| {
            let rows = channels::read_board_entries(shared_dir, &channel);
            (channel, rows)
        })
        .collect();

    let mut calls: Vec<Value> = Vec::new();
    let mut triggers: HashMap<String, (String, String)> = HashMap::new();
    let mut board_index: HashMap<(String, String), String> = HashMap::new();
    let mut dm_index: HashMap<String, String> = HashMap::new();

    for (channel, rows) in &rows_by_channel {
        let deliveries = channels::load_deliveries(shared_dir, channel);
        for (row_index, row) in rows.iter().enumerate() {
            let Some(row_ts) = parse_ts_value(row.get("ts").unwrap_or(&Value::Null)) else {
                continue;
            };
            if row_ts < cutoff {
                continue;
            }
            let sender = py_str_or_empty(row.get("from"));
            let post_id = str_or_empty(row.get("id"));
            let (targets, inferred_call) = targets_for_row(row, &post_id, &deliveries, &anima_set);
            let text = head(row.get("text"));
            let (trigger_type, trigger_id) = match row.get("trigger") {
                Some(Value::Object(trigger)) => (
                    str_or_empty(trigger.get("type")),
                    str_or_empty(trigger.get("id")),
                ),
                _ => (String::new(), String::new()),
            };

            for (recipient, delivered, reason) in targets {
                let call_id = if !post_id.is_empty() {
                    format!("board:{post_id}:{recipient}")
                } else {
                    format!("board:{channel}:{row_index}:{recipient}")
                };
                let received_indices = if !post_id.is_empty() {
                    received_by_owner_board
                        .get(&(recipient.clone(), post_id.clone()))
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut read_ts = min_ts(&received_logs, &received_indices);
                let mut inferred_read = false;
                if read_ts.is_none() && delivered {
                    read_ts = infer_read(
                        &received_by_owner_from,
                        &received_logs,
                        &recipient,
                        &sender,
                        Some(row_ts),
                    );
                    inferred_read = read_ts.is_some();
                }
                let mut trigger_message_ids = HashSet::new();
                for &idx in &received_indices {
                    if let Some(value) = received_logs[idx].entry.meta.get("message_id") {
                        let mid = str_or_empty(Some(value));
                        if !mid.is_empty() {
                            trigger_message_ids.insert(mid);
                        }
                    }
                }
                let (reply_ts, reply_id, reply_text, inferred_reply) = board_reply(
                    Some(row_ts),
                    channel,
                    &post_id,
                    &sender,
                    &recipient,
                    &rows_by_channel,
                    &sent_logs,
                    &sent_by_owner,
                    &trigger_message_ids,
                );
                let call = json!({
                    "id": call_id.clone(),
                    "via": "board",
                    "place": channel.clone(),
                    "from": sender.clone(),
                    "to": recipient.clone(),
                    "t": str_or_empty(row.get("ts")),
                    "delivered": delivered,
                    "reason": reason,
                    "read": read_ts,
                    "reply": reply_ts,
                    "reply_id": reply_id,
                    "reply_text": reply_text,
                    "inferred": inferred_call || inferred_reply || inferred_read,
                    "parent": Value::Null,
                    "text": text,
                });
                calls.push(call);
                if !post_id.is_empty() {
                    board_index.insert((post_id.clone(), recipient.clone()), call_id.clone());
                }
                if !trigger_id.is_empty() {
                    triggers.insert(call_id, (trigger_type.clone(), trigger_id.clone()));
                }
            }
        }
    }

    for sender in &names {
        let Some(indices) = sent_by_owner.get(sender) else {
            continue;
        };
        for &idx in indices {
            let entry = &sent_logs[idx].entry;
            let recipient = entry.to_person.clone();
            if !anima_set.contains(&recipient) || recipient == *sender {
                continue;
            }
            let Some(entry_ts) = parse_ts_value(&Value::String(entry.ts.clone())) else {
                continue;
            };
            if entry_ts < cutoff {
                continue;
            }
            let message_id = entry
                .meta
                .get("message_id")
                .map(|v| str_or_empty(Some(v)))
                .unwrap_or_default();
            let call_id = if !message_id.is_empty() {
                format!("dm:{message_id}")
            } else {
                format!("dm:{sender}:{}", entry.ts)
            };
            let received_indices = if !message_id.is_empty() {
                received_by_owner_message
                    .get(&(recipient.clone(), message_id.clone()))
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut read_ts = min_ts(&received_logs, &received_indices);
            let mut inferred_read = false;
            if read_ts.is_none() {
                read_ts = infer_read(
                    &received_by_owner_from,
                    &received_logs,
                    &recipient,
                    sender,
                    Some(entry_ts),
                );
                inferred_read = read_ts.is_some();
            }
            let (reply_ts, reply_id, reply_text, inferred_reply) = dm_reply(
                Some(entry_ts),
                &message_id,
                sender,
                &recipient,
                &sent_logs,
                &sent_by_owner,
            );
            let call = json!({
                "id": call_id.clone(),
                "via": "dm",
                "place": Value::Null,
                "from": sender.clone(),
                "to": recipient.clone(),
                "t": entry.ts.clone(),
                "delivered": true,
                "reason": "",
                "read": read_ts,
                "reply": reply_ts,
                "reply_id": reply_id,
                "reply_text": reply_text,
                "inferred": inferred_reply || inferred_read,
                "parent": Value::Null,
                "text": head_entry(&entry.content),
            });
            calls.push(call);
            if !message_id.is_empty() {
                dm_index.insert(message_id, call_id.clone());
            }
            let trigger_id = entry
                .meta
                .get("trigger_id")
                .map(|v| str_or_empty(Some(v)))
                .unwrap_or_default();
            if !trigger_id.is_empty() {
                triggers.insert(call_id, (String::new(), trigger_id));
            }
        }
    }

    for call in &mut calls {
        let call_id = call["id"].as_str().unwrap_or("").to_string();
        let call_from = call["from"].as_str().unwrap_or("").to_string();
        let Some((trigger_type, trigger_id)) = triggers.get(&call_id) else {
            continue;
        };
        let mut parent_id: Option<String> = None;
        if trigger_type == "board_mention" {
            parent_id = board_index
                .get(&(trigger_id.clone(), call_from.clone()))
                .cloned();
        } else if !trigger_id.is_empty() {
            parent_id = dm_index.get(trigger_id).cloned();
            if parent_id.is_none()
                && let Some((post_id, owner)) = board_mention_by_inbox.get(trigger_id)
                && owner == &call_from
            {
                parent_id = board_index
                    .get(&(post_id.clone(), call_from.clone()))
                    .cloned();
            }
        }
        if let Some(parent_id) = parent_id {
            call["parent"] = Value::String(parent_id);
        }
    }

    if via != "all" {
        calls.retain(|call| call.get("via").and_then(Value::as_str) == Some(via));
    }
    calls.sort_by(|a, b| {
        let ta = call_sort_ts(a);
        let tb = call_sort_ts(b);
        let aid = a["id"].as_str().unwrap_or("");
        let bid = b["id"].as_str().unwrap_or("");
        tb.cmp(&ta).then_with(|| bid.cmp(aid))
    });
    calls.truncate(MAX_CALLS);
    let summary = summarize(&calls, now);
    json!({
        "calls": calls,
        "summary": summary,
    })
}
