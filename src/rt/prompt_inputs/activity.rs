//! Read-only port of v1's activity JSONL logger (`core/activity/logger.py`).
//! This is the canonical reader re-exported by `crate::rt::triggers::activity`.

use super::fsutil::{parse_python_datetime, parse_timestamp};
use crate::rt::state::parse_iso_aware;
use chrono::{DateTime, Duration, FixedOffset};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_CONTENT_CHARS: usize = 20_000;

/// One activity log record.  Unknown/extra JSON keys are ignored.
#[derive(Clone, Debug, Default, PartialEq)]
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
    pub meta: Value,
    pub origin: String,
    pub origin_chain: Vec<String>,
    pub ctx: String,
}

impl ActivityEntry {
    pub fn meta_obj(&self) -> Option<&serde_json::Map<String, Value>> {
        self.meta.as_object()
    }
}

/// Alias normalization matching v1 `resolve_type_filter`.
pub fn resolve_type_filter(types: Option<&[String]>) -> Option<Vec<String>> {
    types.map(|list| {
        list.iter()
            .map(|t| match t.as_str() {
                "dm_sent" => "message_sent".to_string(),
                "dm_received" => "message_received".to_string(),
                other => other.to_string(),
            })
            .collect()
    })
}

/// Chronological reader over `<anima_dir>/activity_log/<date>.jsonl`.
#[derive(Clone)]
pub struct ActivityReader {
    pub anima_dir: PathBuf,
    pub data_dir: PathBuf,
    pub now: DateTime<FixedOffset>,
}

impl ActivityReader {
    pub fn new(anima_dir: &Path, now: DateTime<FixedOffset>) -> Self {
        let data_dir = anima_dir
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        Self {
            anima_dir: anima_dir.to_path_buf(),
            data_dir,
            now,
        }
    }

    pub fn with_data_dir(anima_dir: &Path, data_dir: &Path, now: DateTime<FixedOffset>) -> Self {
        Self {
            anima_dir: anima_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            now,
        }
    }

    /// v1 `_find_notification` (server/routes/sessions.py): find a `human_notify`
    /// conversation message whose notification id or timestamp matches.
    pub fn find_notification(&self, notification_id: &str) -> Option<Value> {
        let normalized = notification_id.replace('Z', "+00:00");
        let specific_day = parse_iso_aware(&normalized).map(|dt| dt.date_naive());
        let today = self.now.date_naive();
        let max_days: i64 = if specific_day.is_some() { 1 } else { 365 };
        let target_raw = 15050usize;
        let mut chunks: Vec<Vec<ActivityEntry>> = Vec::new();
        let mut entry_count = 0usize;
        let mut files_scanned = 0usize;
        for day_offset in 0..max_days {
            let target_day = specific_day.unwrap_or_else(|| today - Duration::days(day_offset));
            let path = self
                .anima_dir
                .join("activity_log")
                .join(format!("{}.jsonl", target_day.format("%Y-%m-%d")));
            if !path.is_file() {
                if specific_day.is_none() && day_offset > 30 && entry_count == 0 {
                    break;
                }
                continue;
            }
            let day_entries = self.load_specific_day_entries("default", false, target_day);
            entry_count += day_entries.len();
            chunks.push(day_entries);
            files_scanned += 1;
            if entry_count >= target_raw || files_scanned >= 30 {
                break;
            }
        }
        chunks.reverse();
        let entries: Vec<ActivityEntry> = chunks.into_iter().flatten().collect();
        for message in self.entries_to_messages(&entries) {
            if message.get("type").and_then(Value::as_str) != Some("human_notify") {
                continue;
            }
            if notification_id_matches(message.get("notification_id"), notification_id)
                || notification_id_matches(message.get("ts"), notification_id)
            {
                return Some(message);
            }
        }
        None
    }

    /// Conversation feed page matching v1 `_feed_with_thread_file`.
    /// Groups background activity and merges durable conversation-file turns for
    /// named threads. Read-only: never writes state or files.
    pub fn conversation_feed(
        &self,
        thread_id: &str,
        before: Option<&str>,
        min_user_items: usize,
        strict_thread: bool,
    ) -> Value {
        let offset = *self.now.offset();
        let mut feed = self.feed_page(thread_id, before, min_user_items, strict_thread);
        if matches!(thread_id, "default" | "inbox") {
            return feed;
        }
        let Some(mut file_view) = thread_file_view(&self.anima_dir, thread_id, offset) else {
            return feed;
        };
        summarize_view_tool_calls(&mut file_view);
        let upper = match before {
            Some(value) if !value.is_empty() => {
                feed_epoch(&Value::String(value.to_string()), offset).unwrap_or(f64::INFINITY)
            }
            _ => f64::INFINITY,
        };
        let mut newest: Option<f64> = None;
        if let Some(sessions) = file_view.get("sessions").and_then(Value::as_array) {
            for session in sessions {
                let Some(messages) = session.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                for message in messages {
                    let Some(ts) = message.get("ts") else {
                        continue;
                    };
                    if let Some(epoch) = feed_epoch(ts, offset)
                        && epoch < upper
                        && newest.is_none_or(|current| epoch > current)
                    {
                        newest = Some(epoch);
                    }
                }
            }
        }
        for _ in 0..4 {
            let has_items = feed
                .get("items")
                .is_some_and(|items| entry_truthy(Some(items)));
            let has_more = feed.get("has_more").is_some_and(|v| entry_truthy(Some(v)));
            let next_before = feed
                .get("next_before")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if has_items || !has_more {
                break;
            }
            let Some(next_before) = next_before else {
                break;
            };
            let lower = feed_epoch(&Value::String(next_before.clone()), offset);
            match (newest, lower) {
                (Some(n), Some(l)) if n < l => {
                    feed = self.feed_page(
                        thread_id,
                        Some(next_before.as_str()),
                        min_user_items,
                        strict_thread,
                    );
                }
                _ => break,
            }
        }
        merge_thread_file(&feed, &file_view, before, min_user_items, offset)
    }

    fn feed_page(
        &self,
        thread_id: &str,
        before: Option<&str>,
        min_user_items: usize,
        strict_thread: bool,
    ) -> Value {
        let offset = *self.now.offset();
        let today = self.now.date_naive();
        let before_truthy = before.is_some_and(|b| !b.is_empty());
        let cursor_day = if before_truthy {
            local_timestamp_date(before.unwrap(), offset).unwrap_or(today)
        } else {
            today
        };
        let first_day = if today < cursor_day {
            today
        } else {
            cursor_day
        };
        let last_day = first_day - Duration::days(FEED_MAX_DAYS - 1);
        let mut has_more = false;

        let (aliases, external_aliases) = load_alias_maps(&self.data_dir);
        let sibling_names = sibling_anima_names(&self.anima_dir);
        let anima_name = self
            .anima_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mirror_enabled = thread_id != "inbox";
        let log_dir = self.anima_dir.join("activity_log");
        let scan_dates: Vec<chrono::NaiveDate> = (0..FEED_MAX_DAYS)
            .map(|i| first_day - Duration::days(i))
            .collect();
        let marker = if !matches!(thread_id, "default" | "inbox") {
            format!("\"{thread_id}\"")
        } else {
            String::new()
        };
        let hidden = crate::rt::chat_rewinds::hidden_range(&self.anima_dir, thread_id);

        let mut descending_entries: Vec<ActivityEntry> = Vec::new();
        let mut context_entries: Vec<ActivityEntry> = Vec::new();
        let mut raw_count = 0usize;
        let mut user_count = 0usize;
        let mut target_response_ts = String::new();
        let mut pending_mirror_stop = false;
        let mut mirror_lookahead = 0usize;
        let mut files_scanned = 0usize;

        'days: for (day_index, target_day) in scan_dates.iter().enumerate() {
            let path = log_dir.join(format!("{}.jsonl", target_day.format("%Y-%m-%d")));
            if !path.is_file() {
                continue;
            }
            files_scanned += 1;
            if files_scanned > FEED_MAX_FILES {
                has_more = true;
                break;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let mut raw_lines: Vec<&[u8]> = content.as_bytes().split(|b| *b == b'\n').collect();
            raw_lines.reverse();
            let lines: Vec<String> = raw_lines
                .into_iter()
                .filter(|line| line.iter().any(|b| !b.is_ascii_whitespace()))
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect();
            let mut index = 0usize;
            let mut stop_scan = false;
            while raw_count < FEED_MAX_RAW_ENTRIES {
                let Some(line) = lines.get(index) else {
                    break;
                };
                index += 1;
                if !marker.is_empty() && !line.contains(&marker) {
                    continue;
                }
                raw_count += 1;
                let Ok(Value::Object(mut raw)) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let entry_type = raw
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !CONVERSATION_TYPES.contains(&entry_type.as_str()) {
                    continue;
                }
                let raw_ts = py_str_or_empty(raw.get("ts"));
                if before_truthy && raw_ts.as_str() >= before.unwrap() {
                    continue;
                }
                let is_inbox_entry = is_inbox_raw(&raw);
                let raw_meta = raw.get("meta").cloned().unwrap_or_else(|| json!({}));
                let meta = raw_meta.as_object().cloned().unwrap_or_default();
                let mirror_candidate =
                    mirror_enabled && is_slack_mirror_raw_candidate(&raw, &aliases);
                if thread_id != "inbox"
                    && is_inbox_entry
                    && !matches!(
                        entry_type.as_str(),
                        "human_notify" | "human_reply" | "external_reply_sent"
                    )
                    && !mirror_candidate
                {
                    continue;
                }
                let has_thread_id = meta.contains_key("thread_id");
                if strict_thread {
                    if !has_thread_id
                        || meta.get("thread_id").and_then(Value::as_str) != Some(thread_id)
                    {
                        continue;
                    }
                } else {
                    let default_tid = if is_inbox_entry && thread_id == "inbox" {
                        "inbox"
                    } else {
                        "default"
                    };
                    let entry_tid = match meta.get("thread_id") {
                        Some(Value::String(s)) => Some(s.as_str()),
                        Some(_) => None,
                        None => Some(default_tid),
                    };
                    let matches_thread = entry_tid == Some(thread_id)
                        || (thread_id == "default"
                            && (mirror_candidate || entry_type == "external_reply_sent"));
                    if !matches_thread {
                        continue;
                    }
                }
                if let Some(value) = raw.remove("from") {
                    raw.insert("from_person".to_string(), value);
                }
                if let Some(value) = raw.remove("to") {
                    raw.insert("to_person".to_string(), value);
                }
                raw.insert("meta".to_string(), Value::Object(meta.clone()));
                let Some(entry) = parse_entry(&raw) else {
                    continue;
                };
                if crate::rt::chat_rewinds::entry_is_hidden(
                    hidden.as_ref(),
                    &entry.ts,
                    &entry.r#type,
                    &entry.ctx,
                    &entry.channel,
                ) {
                    continue;
                }
                descending_entries.push(entry.clone());
                context_entries.push(entry.clone());

                if pending_mirror_stop {
                    if entry.r#type == "inbox_processing_start" {
                        stop_scan = true;
                        break;
                    }
                    mirror_lookahead += 1;
                    if mirror_lookahead > 100 {
                        stop_scan = true;
                        break;
                    }
                }

                if !is_user_item_entry(&entry, &sibling_names, &anima_name, &aliases) {
                    continue;
                }
                user_count += 1;
                if user_count < min_user_items {
                    continue;
                }
                if entry.r#type == "response_sent" {
                    target_response_ts = entry.ts.clone();
                    continue;
                }
                if !target_response_ts.is_empty() && entry.r#type != "message_received" {
                    continue;
                }
                if !target_response_ts.is_empty() && entry.ts >= target_response_ts {
                    continue;
                }
                if mirror_candidate {
                    pending_mirror_stop = true;
                    continue;
                }
                stop_scan = true;
                break;
            }
            if stop_scan || raw_count >= FEED_MAX_RAW_ENTRIES {
                let older_days_exist = scan_dates[day_index + 1..].iter().any(|older_day| {
                    log_dir
                        .join(format!("{}.jsonl", older_day.format("%Y-%m-%d")))
                        .is_file()
                });
                has_more = index < lines.len() || older_days_exist;
                if stop_scan {
                    break 'days;
                }
                if raw_count >= FEED_MAX_RAW_ENTRIES {
                    break 'days;
                }
            }
        }
        if !has_more && raw_count < FEED_MAX_RAW_ENTRIES {
            has_more = has_log_before_date(&log_dir, last_day);
        }

        descending_entries.reverse();
        if mirror_enabled && !descending_entries.is_empty() {
            context_entries.reverse();
            descending_entries = apply_slack_mirror(
                descending_entries,
                Some(&context_entries),
                &anima_name,
                &aliases,
                offset,
            );
        }

        let messages = entries_to_feed_messages(
            &descending_entries,
            &external_aliases,
            &sibling_names,
            offset,
            true,
        );
        let items_vec = build_feed_items(
            messages,
            &descending_entries,
            &anima_name,
            &sibling_names,
            &aliases,
            offset,
        );
        let items = Value::Array(items_vec);
        let mut next_before = Value::Null;
        if has_more {
            let items_arr = items.as_array().cloned().unwrap_or_default();
            if let Some(first) = items_arr.first() {
                if first.get("kind").and_then(Value::as_str) == Some("bg_group") {
                    next_before = first.get("from_ts").cloned().unwrap_or(Value::Null);
                } else {
                    next_before = first
                        .get("message")
                        .and_then(|m| m.get("ts"))
                        .cloned()
                        .unwrap_or(Value::Null);
                }
            } else if let Some(entry) = descending_entries.first() {
                next_before = json!(entry.ts);
            } else {
                next_before = json!(
                    cursor_day
                        .checked_sub_signed(Duration::days(FEED_MAX_DAYS - 1))
                        .map(|d| d.format("%Y-%m-%d").to_string())
                        .unwrap_or_default()
                );
            }
        }
        json!({
            "items": items,
            "has_more": has_more,
            "next_before": next_before,
        })
    }

    /// v1 `ActivityLogger._entries_to_messages(entries)` (default `tool_detail`), with the
    /// notification reply resolution it applies.
    pub fn entries_to_messages(&self, entries: &[ActivityEntry]) -> Vec<Value> {
        let (_, external_aliases) = load_alias_maps(&self.data_dir);
        let sibling_names = sibling_anima_names(&self.anima_dir);
        entries_to_feed_messages(
            entries,
            &external_aliases,
            &sibling_names,
            *self.now.offset(),
            false,
        )
        .into_iter()
        .map(|message| message.value)
        .collect()
    }

    /// v1 `get_conversation_background`.
    pub fn conversation_background(
        &self,
        thread_id: &str,
        from_ts: &str,
        to_ts: &str,
        strict_thread: bool,
    ) -> Value {
        let offset = *self.now.offset();
        let from_time = parse_python_datetime(from_ts, offset).unwrap_or(self.now);
        let scan_from = from_time - Duration::days(1);
        let (entries, scan_truncated) =
            self.load_bounded_entries(thread_id, strict_thread, scan_from, to_ts);
        let (_, external_aliases) = load_alias_maps(&self.data_dir);
        let sibling_names = sibling_anima_names(&self.anima_dir);
        let messages =
            entries_to_feed_messages(&entries, &external_aliases, &sibling_names, offset, true);
        let sessions = group_activity_sessions(messages, offset);
        let entries_by_ts: HashMap<String, Vec<&ActivityEntry>> = {
            let mut map: HashMap<String, Vec<&ActivityEntry>> = HashMap::new();
            for entry in &entries {
                map.entry(entry.ts.clone()).or_default().push(entry);
            }
            map
        };
        let (aliases, _) = load_alias_maps(&self.data_dir);
        let self_name = self
            .anima_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let to_time = activity_parse_timestamp(to_ts, self.now, offset);
        let mut background: Vec<Value> = Vec::new();
        for (trigger, session_messages) in sessions {
            let background_session = matches!(trigger.as_str(), "heartbeat" | "cron" | "task")
                && !session_messages.is_empty()
                && session_messages
                    .iter()
                    .all(|m| m.value.get("role").and_then(Value::as_str) == Some("system"));
            let mut kept: Vec<Value> = Vec::new();
            for message in session_messages {
                let is_user_item = if background_session {
                    false
                } else {
                    entry_for_message(&message, &entries_by_ts).is_some_and(|entry| {
                        is_user_item_entry(entry, &sibling_names, &self_name, &aliases)
                    })
                };
                if is_user_item {
                    continue;
                }
                let ts = message
                    .value
                    .get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !activity_ts_at_or_after(ts, from_time, self.now, offset) {
                    continue;
                }
                if let Some(to_time) = to_time
                    && !activity_ts_at_or_before(ts, to_time, self.now, offset)
                {
                    continue;
                }
                kept.push(message.value);
            }
            if kept.is_empty() {
                continue;
            }
            let session_start = kept[0].get("ts").cloned().unwrap_or_else(|| json!(""));
            let session_end = kept
                .last()
                .and_then(|m| m.get("ts"))
                .cloned()
                .unwrap_or_else(|| json!(""));
            background.push(json!({
                "session_start": session_start,
                "session_end": session_end,
                "trigger": trigger,
                "messages": kept,
            }));
        }
        let total: usize = background
            .iter()
            .filter_map(|session| session.get("messages").and_then(Value::as_array))
            .map(Vec::len)
            .sum();
        let truncated = scan_truncated || total > 200;
        if truncated {
            let mut remaining = 200usize;
            let mut limited: Vec<Value> = Vec::new();
            for session in background.iter().rev() {
                if remaining == 0 {
                    break;
                }
                let Some(messages) = session.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                let take = messages.len().min(remaining);
                let Some(slice) = messages.get(messages.len() - take..) else {
                    continue;
                };
                let mut new_session = session.clone();
                new_session["messages"] = Value::Array(slice.to_vec());
                new_session["session_start"] =
                    slice[0].get("ts").cloned().unwrap_or_else(|| json!(""));
                limited.push(new_session);
                remaining -= take;
            }
            limited.reverse();
            background = limited;
        }
        json!({
            "sessions": Value::Array(background),
            "truncated": truncated,
        })
    }

    /// v1 `get_conversation_tool_calls`.
    pub fn conversation_tool_calls(
        &self,
        message_ts: &str,
        thread_id: &str,
        strict_thread: bool,
    ) -> Option<Vec<Value>> {
        let offset = *self.now.offset();
        let message_time = parse_python_datetime(message_ts, offset).ok()?;
        let entries =
            self.load_specific_day_entries(thread_id, strict_thread, message_time.date_naive());
        let messages = self.entries_to_messages(&entries);
        for item in messages {
            let is_match = item.get("role").and_then(Value::as_str) == Some("assistant")
                && item.get("ts").and_then(Value::as_str) == Some(message_ts);
            if is_match {
                return item
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .filter(|calls| !calls.is_empty())
                    .cloned();
            }
        }
        None
    }

    /// Conversation-file fallback tool calls for `conversation/tool-calls`.
    pub fn thread_file_tool_calls(&self, thread_id: &str, message_ts: &str) -> Option<Vec<Value>> {
        let view = thread_file_view(&self.anima_dir, thread_id, *self.now.offset())?;
        let sessions = view.get("sessions")?.as_array()?;
        for session in sessions {
            let Some(messages) = session.get("messages").and_then(Value::as_array) else {
                continue;
            };
            for message in messages {
                let is_match = message.get("role").and_then(Value::as_str) == Some("assistant")
                    && message.get("ts").and_then(Value::as_str) == Some(message_ts);
                if is_match {
                    return message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .filter(|calls| !calls.is_empty())
                        .cloned();
                }
            }
        }
        None
    }

    fn load_bounded_entries(
        &self,
        thread_id: &str,
        strict_thread: bool,
        scan_from: DateTime<FixedOffset>,
        to_ts: &str,
    ) -> (Vec<ActivityEntry>, bool) {
        let offset = *self.now.offset();
        let today = self.now.date_naive();
        let range_start = scan_from.with_timezone(&offset).date_naive();
        let to_time = activity_parse_timestamp(to_ts, self.now, offset);
        let range_end = to_time
            .map(|dt| dt.with_timezone(&offset).date_naive())
            .unwrap_or(today);
        let first_day = today.min(range_end);
        let last_day = range_start.max(first_day - Duration::days(FEED_MAX_DAYS));
        let mut has_more = range_start < last_day;
        let scan_dates: Vec<chrono::NaiveDate> = (0..=(first_day - last_day).num_days())
            .map(|i| first_day - Duration::days(i))
            .collect();
        let (aliases, _external_aliases) = load_alias_maps(&self.data_dir);
        let anima_name = self
            .anima_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mirror_enabled = thread_id != "inbox";
        let log_dir = self.anima_dir.join("activity_log");
        let marker = if !matches!(thread_id, "default" | "inbox") {
            format!("\"{thread_id}\"")
        } else {
            String::new()
        };
        let hidden = crate::rt::chat_rewinds::hidden_range(&self.anima_dir, thread_id);
        let mut descending_entries: Vec<ActivityEntry> = Vec::new();
        let mut context_entries: Vec<ActivityEntry> = Vec::new();
        let mut raw_count = 0usize;
        let mut files_scanned = 0usize;
        'days: for (day_index, target_day) in scan_dates.iter().enumerate() {
            let path = log_dir.join(format!("{}.jsonl", target_day.format("%Y-%m-%d")));
            if !path.is_file() {
                continue;
            }
            files_scanned += 1;
            if files_scanned > FEED_MAX_FILES {
                has_more = true;
                break;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let mut raw_lines: Vec<&[u8]> = content.as_bytes().split(|b| *b == b'\n').collect();
            raw_lines.reverse();
            let lines: Vec<String> = raw_lines
                .into_iter()
                .filter(|line| line.iter().any(|b| !b.is_ascii_whitespace()))
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect();
            let mut index = 0usize;
            while raw_count < FEED_MAX_RAW_ENTRIES {
                let Some(line) = lines.get(index) else {
                    break;
                };
                index += 1;
                if !marker.is_empty() && !line.contains(&marker) {
                    continue;
                }
                raw_count += 1;
                let Ok(Value::Object(mut raw)) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let entry_type = raw
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !CONVERSATION_TYPES.contains(&entry_type.as_str()) {
                    continue;
                }
                let raw_ts = py_str_or_empty(raw.get("ts"));
                if !activity_ts_at_or_after(&raw_ts, scan_from, self.now, offset) {
                    continue;
                }
                if let Some(to_time) = to_time
                    && !activity_ts_at_or_before(&raw_ts, to_time, self.now, offset)
                {
                    continue;
                }
                let is_inbox_entry = is_inbox_raw(&raw);
                let raw_meta = raw.get("meta").cloned().unwrap_or_else(|| json!({}));
                let meta = raw_meta.as_object().cloned().unwrap_or_default();
                let mirror_candidate =
                    mirror_enabled && is_slack_mirror_raw_candidate(&raw, &aliases);
                if thread_id != "inbox"
                    && is_inbox_entry
                    && !matches!(
                        entry_type.as_str(),
                        "human_notify" | "human_reply" | "external_reply_sent"
                    )
                    && !mirror_candidate
                {
                    continue;
                }
                let has_thread_id = meta.contains_key("thread_id");
                if strict_thread {
                    if !has_thread_id
                        || meta.get("thread_id").and_then(Value::as_str) != Some(thread_id)
                    {
                        continue;
                    }
                } else {
                    let default_tid = if is_inbox_entry && thread_id == "inbox" {
                        "inbox"
                    } else {
                        "default"
                    };
                    let entry_tid = match meta.get("thread_id") {
                        Some(Value::String(s)) => Some(s.as_str()),
                        Some(_) => None,
                        None => Some(default_tid),
                    };
                    let matches_thread = entry_tid == Some(thread_id)
                        || (thread_id == "default"
                            && (mirror_candidate || entry_type == "external_reply_sent"));
                    if !matches_thread {
                        continue;
                    }
                }
                if let Some(value) = raw.remove("from") {
                    raw.insert("from_person".to_string(), value);
                }
                if let Some(value) = raw.remove("to") {
                    raw.insert("to_person".to_string(), value);
                }
                raw.insert("meta".to_string(), Value::Object(meta.clone()));
                let Some(entry) = parse_entry(&raw) else {
                    continue;
                };
                if crate::rt::chat_rewinds::entry_is_hidden(
                    hidden.as_ref(),
                    &entry.ts,
                    &entry.r#type,
                    &entry.ctx,
                    &entry.channel,
                ) {
                    continue;
                }
                descending_entries.push(entry.clone());
                context_entries.push(entry);
            }
            if raw_count >= FEED_MAX_RAW_ENTRIES {
                let older_days_exist = scan_dates[day_index + 1..].iter().any(|older_day| {
                    log_dir
                        .join(format!("{}.jsonl", older_day.format("%Y-%m-%d")))
                        .is_file()
                });
                has_more = index < lines.len() || older_days_exist;
                break 'days;
            }
        }
        descending_entries.reverse();
        if mirror_enabled && !descending_entries.is_empty() {
            context_entries.reverse();
            descending_entries = apply_slack_mirror(
                descending_entries,
                Some(&context_entries),
                &anima_name,
                &aliases,
                offset,
            );
        }
        (descending_entries, has_more)
    }

    pub(crate) fn load_specific_day_entries(
        &self,
        thread_id: &str,
        strict_thread: bool,
        target_day: chrono::NaiveDate,
    ) -> Vec<ActivityEntry> {
        self.load_specific_day_entries_filtered(thread_id, strict_thread, target_day, true)
    }

    pub(crate) fn load_specific_day_entries_unfiltered(
        &self,
        thread_id: &str,
        strict_thread: bool,
        target_day: chrono::NaiveDate,
    ) -> Vec<ActivityEntry> {
        self.load_specific_day_entries_filtered(thread_id, strict_thread, target_day, false)
    }

    fn load_specific_day_entries_filtered(
        &self,
        thread_id: &str,
        strict_thread: bool,
        target_day: chrono::NaiveDate,
        apply_hidden: bool,
    ) -> Vec<ActivityEntry> {
        let offset = *self.now.offset();
        let (aliases, _external_aliases) = load_alias_maps(&self.data_dir);
        let anima_name = self
            .anima_dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mirror_enabled = thread_id != "inbox";
        let hidden = apply_hidden
            .then(|| crate::rt::chat_rewinds::hidden_range(&self.anima_dir, thread_id))
            .flatten();
        let path = self
            .anima_dir
            .join("activity_log")
            .join(format!("{}.jsonl", target_day.format("%Y-%m-%d")));
        let mut day_entries: Vec<ActivityEntry> = Vec::new();
        if let Ok(content) = fs::read_to_string(&path) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(Value::Object(mut raw)) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let entry_type = raw
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !CONVERSATION_TYPES.contains(&entry_type.as_str()) {
                    continue;
                }
                let is_inbox_entry = is_inbox_raw(&raw);
                let raw_meta = raw.get("meta").cloned().unwrap_or_else(|| json!({}));
                let meta = raw_meta.as_object().cloned().unwrap_or_default();
                let mirror_candidate =
                    mirror_enabled && is_slack_mirror_raw_candidate(&raw, &aliases);
                if thread_id != "inbox"
                    && is_inbox_entry
                    && !matches!(
                        entry_type.as_str(),
                        "human_notify" | "human_reply" | "external_reply_sent"
                    )
                    && !mirror_candidate
                {
                    continue;
                }
                let has_thread_id = meta.contains_key("thread_id");
                if strict_thread {
                    if !has_thread_id
                        || meta.get("thread_id").and_then(Value::as_str) != Some(thread_id)
                    {
                        continue;
                    }
                } else {
                    let default_tid = if is_inbox_entry && thread_id == "inbox" {
                        "inbox"
                    } else {
                        "default"
                    };
                    let entry_tid = match meta.get("thread_id") {
                        Some(Value::String(s)) => Some(s.as_str()),
                        Some(_) => None,
                        None => Some(default_tid),
                    };
                    let matches_thread = entry_tid == Some(thread_id)
                        || (thread_id == "default"
                            && (mirror_candidate || entry_type == "external_reply_sent"));
                    if !matches_thread {
                        continue;
                    }
                }
                if let Some(value) = raw.remove("from") {
                    raw.insert("from_person".to_string(), value);
                }
                if let Some(value) = raw.remove("to") {
                    raw.insert("to_person".to_string(), value);
                }
                raw.insert("meta".to_string(), Value::Object(meta));
                if let Some(entry) = parse_entry(&raw)
                    && !crate::rt::chat_rewinds::entry_is_hidden(
                        hidden.as_ref(),
                        &entry.ts,
                        &entry.r#type,
                        &entry.ctx,
                        &entry.channel,
                    )
                {
                    day_entries.push(entry);
                }
            }
        }
        if mirror_enabled && !day_entries.is_empty() {
            let context_entries = day_entries.clone();
            day_entries = apply_slack_mirror(
                day_entries,
                Some(&context_entries),
                &anima_name,
                &aliases,
                offset,
            );
        }
        day_entries
    }

    pub fn recent(
        &self,
        days: i64,
        limit: usize,
        types: Option<&[String]>,
        involving: Option<&str>,
    ) -> Vec<ActivityEntry> {
        let entries = self.load_entries(days, types, involving, None, None);
        if entries.len() > limit {
            entries[entries.len() - limit..].to_vec()
        } else {
            entries
        }
    }

    pub fn load_entries(
        &self,
        days: i64,
        types: Option<&[String]>,
        involving: Option<&str>,
        since: Option<DateTime<FixedOffset>>,
        until: Option<DateTime<FixedOffset>>,
    ) -> Vec<ActivityEntry> {
        let offset = *self.now.offset();
        let today = self.now.date_naive();
        let type_set = resolve_type_filter(types);
        let type_set: Option<std::collections::HashSet<String>> =
            type_set.map(|v| v.into_iter().collect());

        let (scan_days, cutoff): (i64, Option<DateTime<FixedOffset>>) = if let Some(s) = since {
            let delta = if s.date_naive() <= today {
                (today - s.date_naive()).num_days()
            } else {
                0
            };
            (delta + 1, Some(s))
        } else {
            (days, None)
        };

        let mut entries = Vec::new();
        for offset_days in 0..scan_days {
            let target = today - Duration::days(offset_days);
            if let Some(u) = until
                && target > u.date_naive()
            {
                continue;
            }
            if let Some(c) = cutoff
                && target < c.date_naive()
            {
                continue;
            }
            let path = self
                .anima_dir
                .join("activity_log")
                .join(format!("{target}.jsonl"));
            if !path.exists() {
                continue;
            }
            let Ok(raw_bytes) = fs::read(&path) else {
                continue;
            };
            let text = String::from_utf8_lossy(&raw_bytes);
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line.chars().count() > MAX_CONTENT_CHARS * 2 {
                    continue;
                }
                let Ok(mut raw) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let Some(obj) = raw.as_object_mut() else {
                    continue;
                };
                if obj.contains_key("event")
                    && !obj.contains_key("type")
                    && let Some(v) = obj.remove("event")
                {
                    obj.insert("type".into(), v);
                }
                if let Some(set) = &type_set {
                    let ty = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if !set.contains(ty) {
                        continue;
                    }
                }
                if let Some(name) = involving {
                    let involves = obj
                        .get("from")
                        .or_else(|| obj.get("from_person"))
                        .and_then(|v| v.as_str())
                        == Some(name)
                        || obj
                            .get("to")
                            .or_else(|| obj.get("to_person"))
                            .and_then(|v| v.as_str())
                            == Some(name)
                        || obj.get("channel").and_then(|v| v.as_str()) == Some(name);
                    if !involves {
                        continue;
                    }
                }
                if obj.contains_key("timestamp")
                    && !obj.contains_key("ts")
                    && let Some(v) = obj.remove("timestamp")
                {
                    obj.insert("ts".into(), v);
                }
                if let Some(v) = obj.remove("from") {
                    obj.insert("from_person".into(), v);
                }
                if let Some(v) = obj.remove("to") {
                    obj.insert("to_person".into(), v);
                }
                if cutoff.is_some() || until.is_some() {
                    let ts_str = obj.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                    let Some(ts) = parse_timestamp(ts_str, offset) else {
                        continue;
                    };
                    if let Some(c) = cutoff
                        && ts < c
                    {
                        continue;
                    }
                    if let Some(u) = until
                        && ts > u
                    {
                        continue;
                    }
                }
                if let Some(entry) = parse_entry(obj) {
                    entries.push(entry);
                }
            }
        }
        entries.sort_by(|a, b| a.ts.cmp(&b.ts));
        entries
    }
}

fn parse_entry(obj: &serde_json::Map<String, Value>) -> Option<ActivityEntry> {
    let str_field = |key: &str| -> Option<String> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(String::new()),
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(super_str(other)),
        }
    };
    let meta = match obj.get("meta") {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(_) => return None,
    };
    let origin_chain = match obj.get("origin_chain") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => super_str(other),
            })
            .collect(),
        Some(_) => return None,
    };
    // `ts` and `type` are required by ActivityEntry.
    let ts = match obj.get("ts") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => super_str(other),
    };
    let ty = match obj.get("type") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => super_str(other),
    };
    Some(ActivityEntry {
        ts,
        r#type: ty,
        content: str_field("content")?,
        summary: str_field("summary")?,
        from_person: str_field("from_person")?,
        to_person: str_field("to_person")?,
        channel: str_field("channel")?,
        tool: str_field("tool")?,
        via: str_field("via")?,
        meta,
        origin: str_field("origin")?,
        origin_chain,
        ctx: str_field("ctx")?,
    })
}

// ── Config-backed user aliases and Slack mirror helpers ──────────────

fn load_alias_maps(data_dir: &Path) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut slack = HashMap::new();
    let mut external = HashMap::new();
    let Ok(text) = fs::read_to_string(data_dir.join("config.json")) else {
        return (slack, external);
    };
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return (slack, external);
    };
    let Some(aliases) = root
        .get("external_messaging")
        .and_then(|v| v.get("user_aliases"))
        .and_then(Value::as_object)
    else {
        return (slack, external);
    };
    for (alias, cfg) in aliases {
        let Some(cfg) = cfg.as_object() else {
            continue;
        };
        if let Some(uid) = cfg.get("slack_user_id").and_then(Value::as_str) {
            let uid = uid.trim();
            if !uid.is_empty() {
                slack.insert(uid.to_string(), alias.clone());
            }
        }
        for key in ["slack_user_id", "discord_user_id", "chatwork_room_id"] {
            if let Some(id) = cfg.get(key).and_then(Value::as_str)
                && !id.is_empty()
            {
                external.insert(id.to_string(), alias.clone());
            }
        }
    }
    (slack, external)
}

fn py_get_str(meta: &Value, key: &str) -> String {
    meta.get(key).map(super_str).unwrap_or_default()
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(v) if !entry_truthy(Some(v)) => String::new(),
        Some(Value::Bool(_)) => "True".to_string(),
        Some(v) => super_str(v),
    }
}

fn is_inbox_raw(raw: &Map<String, Value>) -> bool {
    if raw.get("channel").and_then(Value::as_str) == Some("inbox") {
        return true;
    }
    let Some(meta) = raw.get("meta").and_then(Value::as_object) else {
        return false;
    };
    if meta.get("session_type").and_then(Value::as_str) == Some("inbox") {
        return true;
    }
    match meta.get("trigger") {
        Some(Value::String(s)) => s == "inbox" || s.starts_with("inbox:"),
        _ => false,
    }
}

fn is_inbox_entry(entry: &ActivityEntry) -> bool {
    if entry.channel == "inbox" {
        return true;
    }
    let Some(meta) = entry.meta.as_object() else {
        return false;
    };
    if meta.get("session_type").and_then(Value::as_str) == Some("inbox") {
        return true;
    }
    match meta.get("trigger") {
        Some(Value::String(s)) => s == "inbox" || s.starts_with("inbox:"),
        _ => false,
    }
}

fn slack_send_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\banimaworks-tool\s+slack\s+send\b").unwrap())
}

fn is_slack_send_command(command: &str) -> bool {
    !command.is_empty() && slack_send_regex().is_match(command)
}

fn is_slack_mirror_raw_candidate(
    raw: &Map<String, Value>,
    aliases: &HashMap<String, String>,
) -> bool {
    if aliases.is_empty() {
        return false;
    }
    let Some(meta) = raw.get("meta").and_then(Value::as_object) else {
        return false;
    };
    let entry_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
    if entry_type == "message_received" {
        let trigger = meta.get("trigger").map(super_str).unwrap_or_default();
        if meta.get("from_type").and_then(Value::as_str) != Some("slack")
            || !trigger.starts_with("inbox:slack:")
        {
            return false;
        }
        let uid = trigger["inbox:slack:".len()..]
            .split(',')
            .next()
            .unwrap_or("")
            .trim();
        return aliases.contains_key(uid);
    }
    if entry_type == "tool_use" {
        if raw.get("tool").and_then(Value::as_str) != Some("Bash") {
            return false;
        }
        let command = meta
            .get("args")
            .and_then(Value::as_object)
            .and_then(|args| args.get("command"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return is_slack_send_command(command);
    }
    false
}

fn tool_command(entry: &ActivityEntry) -> String {
    let Some(meta) = entry.meta.as_object() else {
        return String::new();
    };
    match meta.get("args") {
        Some(Value::Object(args)) => args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn is_slack_send_tool_use(entry: &ActivityEntry) -> bool {
    entry.r#type == "tool_use"
        && entry.tool == "Bash"
        && is_slack_send_command(&tool_command(entry))
}

fn alias_for_slack_user(
    text: &str,
    channel: &str,
    thread_ts: &str,
    trigger: &str,
    anima_name: &str,
    aliases: &HashMap<String, String>,
    notification_thread_owner: Option<&str>,
) -> Option<String> {
    if aliases.is_empty() {
        return None;
    }
    let mention = regex::Regex::new(r"<@([A-Z0-9]+)>").unwrap();
    for caps in mention.captures_iter(text) {
        let uid = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if let Some(alias) = aliases.get(uid) {
            return Some(alias.clone());
        }
    }
    let channel_value = channel.trim();
    if let Some(alias) = aliases.get(channel_value) {
        return Some(alias.clone());
    }
    if let Some(rest) = channel_value.strip_prefix('@') {
        let alias = rest.trim();
        if aliases.values().any(|v| v == alias) {
            return Some(alias.to_string());
        }
    }
    let trigger_value = trigger.trim();
    if let Some(rest) = trigger_value.strip_prefix("inbox:slack:") {
        let uid = rest.split(',').next().unwrap_or("").trim();
        if let Some(alias) = aliases.get(uid) {
            return Some(alias.clone());
        }
    }
    if !thread_ts.is_empty()
        && !anima_name.is_empty()
        && notification_thread_owner == Some(anima_name)
    {
        return aliases.values().next().cloned();
    }
    None
}

fn is_user_addressed_slack_tool_use(
    entry: &ActivityEntry,
    anima_name: &str,
    aliases: &HashMap<String, String>,
) -> bool {
    if !is_slack_send_tool_use(entry) {
        return false;
    }
    let Some((channel, body, thread_ts)) = parse_slack_send_command(&tool_command(entry)) else {
        return false;
    };
    let trigger = entry
        .meta
        .as_object()
        .map(|_| py_get_str(&entry.meta, "trigger"))
        .unwrap_or_default();
    alias_for_slack_user(
        &body, &channel, &thread_ts, &trigger, anima_name, aliases, None,
    )
    .is_some()
}

fn is_shell_redirection(token: &str) -> bool {
    if matches!(token, "<" | ">" | ">>" | "<<" | "&>") {
        return true;
    }
    let re = regex::Regex::new(r"^\d*(?:>>?|<<?)(?:&\d+)?$").unwrap();
    re.is_match(token)
}

fn python_shlex_split(input: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut index = 0usize;
    loop {
        let mut token = String::new();
        let mut quoted = false;
        let mut state = ' ';
        let mut escapedstate = ' ';
        loop {
            let next = chars.get(index).copied();
            if next.is_some() {
                index += 1;
            }
            match state {
                ' ' => match next {
                    None => break,
                    Some(' ' | '\t' | '\r' | '\n') => {
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some('\\') => {
                        escapedstate = 'a';
                        state = '\\';
                    }
                    Some(ch) if ch == '\'' || ch == '"' => {
                        state = ch;
                    }
                    Some(ch) => {
                        token.push(ch);
                        state = 'a';
                    }
                },
                '\'' | '"' => {
                    quoted = true;
                    match next {
                        None => return None,
                        Some(ch) if ch == state => {
                            state = 'a';
                        }
                        Some('\\') if state == '"' => {
                            escapedstate = state;
                            state = '\\';
                        }
                        Some(ch) => token.push(ch),
                    }
                }
                '\\' => {
                    let ch = next?;
                    if (escapedstate == '\'' || escapedstate == '"')
                        && ch != '\\'
                        && ch != escapedstate
                    {
                        token.push('\\');
                    }
                    token.push(ch);
                    state = escapedstate;
                }
                'a' => match next {
                    None => break,
                    Some(' ' | '\t' | '\r' | '\n') => {
                        state = ' ';
                        if !token.is_empty() || quoted {
                            break;
                        }
                    }
                    Some(ch) if ch == '\'' || ch == '"' => {
                        state = ch;
                    }
                    Some('\\') => {
                        escapedstate = 'a';
                        state = '\\';
                    }
                    Some(ch) => token.push(ch),
                },
                _ => unreachable!(),
            }
        }
        if token.is_empty() && !quoted {
            break;
        }
        tokens.push(token);
    }
    Some(tokens)
}

fn parse_slack_send_command(command: &str) -> Option<(String, String, String)> {
    if command.is_empty() || !is_slack_send_command(command) {
        return None;
    }
    let tokens = python_shlex_split(command)?;
    let mut start = None;
    if tokens.len() >= 3 {
        for index in 0..=tokens.len() - 3 {
            if tokens[index] == "animaworks-tool"
                && tokens[index + 1] == "slack"
                && tokens[index + 2] == "send"
            {
                start = Some(index + 3);
                break;
            }
        }
    }
    let start = start?;
    if start >= tokens.len() {
        return None;
    }
    let stop_tokens = ["&&", "||", ";", "|", "&", ">", ">>", "<"];
    let thread_options = ["--thread", "--thread-ts", "-t"];
    let mut positionals: Vec<String> = Vec::new();
    let mut thread_ts = String::new();
    let mut index = start;
    while index < tokens.len() {
        let token = &tokens[index];
        if stop_tokens.contains(&token.as_str()) || is_shell_redirection(token) {
            break;
        }
        if thread_options.contains(&token.as_str()) {
            if index + 1 >= tokens.len() {
                return None;
            }
            thread_ts = tokens[index + 1].clone();
            index += 2;
            continue;
        }
        if let Some(value) = token
            .strip_prefix("--thread=")
            .or_else(|| token.strip_prefix("--thread-ts="))
        {
            thread_ts = value.to_string();
            index += 1;
            continue;
        }
        if token.starts_with("-t") && token != "-t" {
            thread_ts = token[2..].to_string();
            index += 1;
            continue;
        }
        positionals.push(token.clone());
        index += 1;
    }
    if positionals.is_empty() {
        return None;
    }
    let channel = positionals[0].clone();
    let message = positionals[1..].join(" ");
    if channel.is_empty() || message.is_empty() {
        return None;
    }
    Some((channel, message, thread_ts))
}

fn display_text(text: &str, aliases: &HashMap<String, String>) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut value = text.trim_start().to_string();
    let mention = regex::Regex::new(r"<@([A-Z0-9]+)>").unwrap();
    if let Some(m) = mention.find(&value)
        && m.start() == 0
    {
        let end = m.end();
        value = value[end..].trim_start().to_string();
    }
    value = mention
        .replace_all(&value, |caps: &regex::Captures| {
            let uid = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            format!("@{}", aliases.get(uid).map(String::as_str).unwrap_or(uid))
        })
        .into_owned();
    let channel_ref = regex::Regex::new(r"<#([A-Z0-9]+)\|([^>]+)>").unwrap();
    value = channel_ref
        .replace_all(&value, |caps: &regex::Captures| {
            format!("#{}", caps.get(2).map(|m| m.as_str()).unwrap_or(""))
        })
        .into_owned();
    let channel_bare = regex::Regex::new(r"<#([A-Z0-9]+)>").unwrap();
    value = channel_bare
        .replace_all(&value, |caps: &regex::Captures| {
            format!("#{}", caps.get(1).map(|m| m.as_str()).unwrap_or(""))
        })
        .into_owned();
    let link = regex::Regex::new(r"<(https?://[^|>]+)\|([^>]+)>").unwrap();
    value = link
        .replace_all(&value, |caps: &regex::Captures| {
            format!(
                "[{}]({})",
                caps.get(2).map(|m| m.as_str()).unwrap_or(""),
                caps.get(1).map(|m| m.as_str()).unwrap_or("")
            )
        })
        .into_owned();
    let bare_url = regex::Regex::new(r"<(https?://[^>]+)>").unwrap();
    value = bare_url
        .replace_all(&value, |caps: &regex::Captures| {
            caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string()
        })
        .into_owned();
    let bold =
        fancy_regex::Regex::new(r"(?<![*\w])\*(?![\s*])([^*\n]+?)(?<!\s)\*(?![*\w])").unwrap();
    value = bold.replace_all(&value, "**${1}**").into_owned();
    let strike =
        fancy_regex::Regex::new(r"(?<![~\w])~(?![\s~])([^~\n]+?)(?<!\s)~(?![~\w])").unwrap();
    value = strike.replace_all(&value, "~~${1}~~").into_owned();
    value = value
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    value.trim().to_string()
}

fn strip_thread_context(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let thread_ctx =
        regex::Regex::new(r"(?s)\[Thread context[^\]]*\].*?\[/Thread context\]\s*").unwrap();
    let value = thread_ctx.replacen(text, 1, "").into_owned();
    let annotation =
        regex::Regex::new(r"(?m)^\s*\[(?:slack:|宛先注意:|Addressee notice:|슬랙:)[^\]]*\]\s*$")
            .unwrap();
    annotation.replace_all(&value, "").trim().to_string()
}

fn normalise_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn seconds_between(earlier: &str, later: &str, offset: FixedOffset) -> Option<f64> {
    let first = super::fsutil::parse_python_datetime_with_awareness(earlier, offset).ok()?;
    let second = super::fsutil::parse_python_datetime_with_awareness(later, offset).ok()?;
    if first.1 != second.1 {
        return None;
    }
    let delta = second.0.signed_duration_since(first.0);
    delta.num_microseconds().map(|us| us as f64 / 1_000_000.0)
}

fn trigger_in_inbox_window(tool_use: &ActivityEntry, context_entries: &[ActivityEntry]) -> String {
    let mut start_index = None;
    for (index, entry) in context_entries.iter().enumerate() {
        if entry.ts > tool_use.ts {
            break;
        }
        if entry.r#type == "inbox_processing_start" {
            start_index = Some(index);
        }
    }
    let Some(start_index) = start_index else {
        return String::new();
    };
    let mut trigger = String::new();
    for entry in &context_entries[start_index + 1..] {
        if entry.ts > tool_use.ts {
            break;
        }
        if entry.r#type == "inbox_processing_end" {
            return String::new();
        }
        if entry.r#type != "message_received" {
            continue;
        }
        let candidate = entry
            .meta
            .as_object()
            .map(|_| py_get_str(&entry.meta, "trigger"))
            .unwrap_or_default();
        if candidate.starts_with("inbox:slack:") {
            trigger = candidate;
        }
    }
    trigger
}

fn has_duplicate_external_reply(
    tool_use_ts: &str,
    display: &str,
    context_entries: &[ActivityEntry],
    offset: FixedOffset,
) -> bool {
    let normalised = normalise_ws(display);
    if normalised.is_empty() {
        return false;
    }
    for entry in context_entries {
        if entry.r#type != "external_reply_sent" {
            continue;
        }
        if normalise_ws(&entry.content) != normalised {
            continue;
        }
        if let Some(elapsed) = seconds_between(tool_use_ts, &entry.ts, offset)
            && (0.0..=600.0).contains(&elapsed)
        {
            return true;
        }
    }
    false
}

fn derive_sent_reply_entry(
    tool_use: &ActivityEntry,
    context_entries: &[ActivityEntry],
    anima_name: &str,
    aliases: &HashMap<String, String>,
    offset: FixedOffset,
) -> Option<ActivityEntry> {
    if !is_slack_send_tool_use(tool_use) {
        return None;
    }
    let (channel, body, thread_ts) = parse_slack_send_command(&tool_command(tool_use))?;
    let trigger = trigger_in_inbox_window(tool_use, context_entries);
    let recipient = alias_for_slack_user(
        &body, &channel, &thread_ts, &trigger, anima_name, aliases, None,
    )?;
    let tool_use_id = tool_use
        .meta
        .as_object()
        .map(|_| py_get_str(&tool_use.meta, "tool_use_id"))
        .unwrap_or_default();
    for entry in context_entries {
        if entry.r#type != "tool_result" {
            continue;
        }
        let Some(meta) = entry.meta.as_object() else {
            continue;
        };
        if !tool_use_id.is_empty() && py_get_str(&entry.meta, "tool_use_id") == tool_use_id {
            if meta.get("is_error").is_some_and(|v| entry_truthy(Some(v))) {
                return None;
            }
            break;
        }
    }
    let display = display_text(&body, aliases);
    if display.is_empty() {
        return None;
    }
    if has_duplicate_external_reply(&tool_use.ts, &display, context_entries, offset) {
        return None;
    }
    let meta = json!({
        "thread_id": "default",
        "external_channel_id": channel,
        "external_thread_ts": thread_ts,
        "external_ts": "",
        "derived": true,
    });
    Some(ActivityEntry {
        ts: tool_use.ts.clone(),
        r#type: "external_reply_sent".to_string(),
        content: display,
        to_person: recipient,
        via: "slack".to_string(),
        channel: "slack".to_string(),
        ctx: tool_use.ctx.clone(),
        meta,
        ..Default::default()
    })
}

fn mirror_inbound_message(
    entry: &ActivityEntry,
    context_entries: &[ActivityEntry],
    aliases: &HashMap<String, String>,
    offset: FixedOffset,
) -> Option<ActivityEntry> {
    if entry.r#type != "message_received" {
        return None;
    }
    let meta = entry.meta.as_object()?;
    if py_get_str(&entry.meta, "from_type") != "slack" {
        return None;
    }
    let trigger = py_get_str(&entry.meta, "trigger");
    let rest = trigger.strip_prefix("inbox:slack:")?;
    let uid = rest.split(',').next().unwrap_or("").trim();
    let alias = aliases.get(uid)?.clone();
    for other in context_entries {
        if other.r#type != "human_reply" || other.via != "slack" {
            continue;
        }
        if let Some(elapsed) = seconds_between(&other.ts, &entry.ts, offset)
            && (0.0..=30.0).contains(&elapsed)
        {
            return None;
        }
    }
    let content = strip_thread_context(&entry.content);
    if content.trim().is_empty() {
        return None;
    }
    let mut mirrored_meta = meta.clone();
    mirrored_meta.insert("derived".into(), json!(true));
    mirrored_meta.insert("mirror".into(), json!("slack_inbound"));
    Some(ActivityEntry {
        ts: entry.ts.clone(),
        r#type: "human_reply".to_string(),
        content,
        from_person: alias,
        channel: "slack".to_string(),
        via: "slack".to_string(),
        ctx: entry.ctx.clone(),
        meta: Value::Object(mirrored_meta),
        ..Default::default()
    })
}

fn apply_slack_mirror(
    entries: Vec<ActivityEntry>,
    context_entries: Option<&[ActivityEntry]>,
    anima_name: &str,
    aliases: &HashMap<String, String>,
    offset: FixedOffset,
) -> Vec<ActivityEntry> {
    if aliases.is_empty() {
        return entries;
    }
    let fallback: Vec<ActivityEntry>;
    let context = match context_entries {
        Some(ctx) => ctx,
        None => {
            fallback = entries.clone();
            &fallback
        }
    };
    let mut result = Vec::new();
    for entry in entries {
        if entry.r#type == "message_received" {
            let is_candidate = entry.meta.as_object().is_some_and(|meta| {
                let trigger_ok = meta
                    .get("trigger")
                    .and_then(Value::as_str)
                    .is_some_and(|t| {
                        t.starts_with("inbox:slack:")
                            && aliases.contains_key(
                                t["inbox:slack:".len()..]
                                    .split(',')
                                    .next()
                                    .unwrap_or("")
                                    .trim(),
                            )
                    });
                meta.get("from_type").and_then(Value::as_str) == Some("slack") && trigger_ok
            });
            if !is_candidate {
                result.push(entry);
                continue;
            }
            if let Some(mirrored) = mirror_inbound_message(&entry, context, aliases, offset) {
                result.push(mirrored);
            }
            continue;
        }
        if is_slack_send_tool_use(&entry) {
            if let Some(derived) =
                derive_sent_reply_entry(&entry, context, anima_name, aliases, offset)
            {
                result.push(derived);
                continue;
            }
            if entry.ctx == "inbox" {
                continue;
            }
            if let Some((_, body, _)) = parse_slack_send_command(&tool_command(&entry)) {
                let display = display_text(&body, aliases);
                if has_duplicate_external_reply(&entry.ts, &display, context, offset) {
                    continue;
                }
            }
        }
        result.push(entry);
    }
    result
}

const FEED_MAX_DAYS: i64 = 14;
const FEED_MAX_FILES: usize = 30;
const FEED_MAX_RAW_ENTRIES: usize = 20_000;
const FILE_TWIN_MAX_SKEW_SECONDS: f64 = 600.0;
const FILE_TWIN_TEXT_PROBE: usize = 200;
const GAP_SECONDS: f64 = 600.0;

const CONVERSATION_TYPES: &[&str] = &[
    "message_received",
    "message_sent",
    "response_sent",
    "external_reply_sent",
    "tool_use",
    "tool_result",
    "heartbeat_start",
    "heartbeat_end",
    "cron_executed",
    "task_exec_start",
    "task_exec_end",
    "error",
    "human_notify",
    "human_reply",
    "voice_call",
];

#[derive(Clone)]
struct FeedMessage {
    value: Value,
    trigger: String,
    entry_type: String,
    entry_from: String,
    entry_to: String,
    entry_channel: String,
    entry_meta: Value,
}

fn sibling_anima_names(anima_dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(parent) = anima_dir.parent() else {
        return out;
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return out;
    };
    for entry in entries.flatten() {
        if entry.path().is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            out.insert(name.to_string());
        }
    }
    out
}

fn entry_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn meta_value(meta: &Value, key: &str) -> Value {
    meta.get(key).cloned().unwrap_or(Value::Null)
}

fn meta_string(meta: &Value, key: &str, default: &str) -> String {
    match meta.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => default.to_string(),
        Some(other) => super_str(other),
    }
}

fn source_key_for_entry(entry: &ActivityEntry) -> String {
    if entry.r#type.starts_with("heartbeat_") {
        return "heartbeat".to_string();
    }
    if entry.r#type == "cron_executed" {
        return "cron".to_string();
    }
    if entry.r#type.starts_with("task_exec_") {
        return "task".to_string();
    }
    if entry.channel == "inbox" {
        return "inbox".to_string();
    }
    if entry.channel == "chat" {
        return "chat".to_string();
    }
    if entry.r#type == "message_sent" {
        return "dm".to_string();
    }
    if entry.channel.is_empty() {
        "chat".to_string()
    } else {
        entry.channel.clone()
    }
}

fn is_user_item_entry(
    entry: &ActivityEntry,
    sibling_names: &BTreeSet<String>,
    self_name: &str,
    aliases: &HashMap<String, String>,
) -> bool {
    if entry.r#type == "external_reply_sent" {
        return true;
    }
    if entry.r#type == "tool_use" && is_user_addressed_slack_tool_use(entry, self_name, aliases) {
        return true;
    }
    if entry.r#type == "message_received" && !aliases.is_empty() {
        let meta = &entry.meta;
        let trigger = py_get_str(meta, "trigger");
        if meta.get("from_type").and_then(Value::as_str) == Some("slack")
            && let Some(rest) = trigger.strip_prefix("inbox:slack:")
        {
            let uid = rest.split(',').next().unwrap_or("").trim();
            if aliases.contains_key(uid) {
                return true;
            }
        }
    }
    if entry.r#type == "message_received" {
        let from_type = entry
            .meta
            .get("from_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let platform = matches!(
            entry.channel.as_str(),
            "slack" | "chatwork" | "googlechat" | "discord" | "zoom"
        );
        let is_human_channel = matches!(entry.channel.as_str(), "chat" | "inbox") || platform;
        let is_external_human = matches!(from_type, "human" | "external")
            || matches!(
                from_type,
                "slack" | "chatwork" | "googlechat" | "discord" | "zoom"
            );
        if !is_human_channel && !is_external_human {
            return false;
        }
        // Goal turns are recorded in chat activity for history, but no human sent them;
        // they must not count as user items or be displayed as a human's words.
        if from_type == "goal" {
            return false;
        }
        return !sibling_names.contains(&entry.from_person) && from_type != "anima";
    }
    if entry.r#type == "response_sent" {
        return !(!entry.to_person.is_empty() && sibling_names.contains(&entry.to_person));
    }
    if matches!(entry.r#type.as_str(), "human_reply" | "voice_call") {
        return true;
    }
    if entry.r#type == "human_notify" {
        return !(entry.from_person == self_name && entry.to_person == self_name);
    }
    false
}

fn extract_emotion(text: &str) -> (String, String) {
    use std::sync::OnceLock;
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    static FALLBACK: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?s)<!--\s*emotion:\s*(\{.*?\})\s*(?:-->)?")
            .expect("valid emotion regex")
    });
    let Some(captured) = pattern.captures(text) else {
        return (text.to_string(), "neutral".to_string());
    };
    let clean = pattern.replace_all(text, "").trim_end().to_string();
    let raw = captured.get(1).map(|m| m.as_str()).unwrap_or("");
    let mut emotion = String::new();
    let mut non_string_truthy = false;
    if let Ok(parsed) = serde_json::from_str::<Value>(raw)
        && let Some(obj) = parsed.as_object()
        && let Some(value) = obj.get("emotion")
        && entry_truthy(Some(value))
    {
        if let Some(value) = value.as_str() {
            emotion = value.to_string();
        } else {
            non_string_truthy = true;
        }
    }
    if emotion.is_empty() && !non_string_truthy {
        let fallback = FALLBACK.get_or_init(|| {
            regex::Regex::new(r#""emotion"\s*:\s*"([^"]+)""#).expect("valid fallback regex")
        });
        if let Some(caps) = fallback.captures(raw) {
            emotion = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
        }
    }
    let emotion = if matches!(
        emotion.as_str(),
        "neutral" | "smile" | "laugh" | "troubled" | "surprised" | "thinking" | "embarrassed"
    ) {
        emotion
    } else {
        "neutral".to_string()
    };
    (clean, emotion)
}

fn split_interim_texts(content: &str, interim: &[Value]) -> (String, Vec<String>) {
    let mut rest = content.trim_start().to_string();
    let mut found = Vec::new();
    for item in interim {
        let text = py_str_or_empty(Some(item)).trim().to_string();
        if text.is_empty() {
            continue;
        }
        if !rest.starts_with(&text) {
            break;
        }
        found.push(text.clone());
        rest = rest[text.len()..].trim_start().to_string();
    }
    if found.is_empty() || rest.is_empty() {
        (content.to_string(), Vec::new())
    } else {
        (rest, found)
    }
}

fn tool_target_from_input(value: &Value) -> String {
    let obj = match value {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| value.clone()),
        other => other.clone(),
    };
    let target = match &obj {
        Value::Object(map) => {
            let keys = [
                "file_path",
                "path",
                "command",
                "query",
                "pattern",
                "url",
                "to",
                "name",
                "channel",
            ];
            keys.iter()
                .find_map(|key| map.get(*key).filter(|v| entry_truthy(Some(v))).cloned())
        }
        Value::Null => None,
        other => Some(other.clone()),
    };
    let Some(target) = target else {
        return String::new();
    };
    let raw = match target {
        Value::Object(_) | Value::Array(_) => python_json_dumps(&target),
        Value::String(s) => s,
        other => py_str_value(&other),
    };
    let compact = regex::Regex::new(r"\s+")
        .expect("valid whitespace regex")
        .replace_all(&raw, " ")
        .trim()
        .to_string();
    compact.chars().take(80).collect()
}

fn flush_tool_calls(messages: &mut [FeedMessage], pending: &mut Vec<Value>) {
    if pending.is_empty() {
        return;
    }
    for message in messages.iter_mut().rev() {
        if message.value["role"] == "assistant" {
            if let Some(obj) = message.value.as_object_mut()
                && let Some(calls) = obj.get_mut("tool_calls").and_then(Value::as_array_mut)
            {
                calls.append(pending);
            }
            return;
        }
    }
    pending.clear();
}

fn push_message(
    messages: &mut Vec<FeedMessage>,
    value: Value,
    entry: &ActivityEntry,
    trigger: &str,
) {
    messages.push(FeedMessage {
        value,
        trigger: trigger.to_string(),
        entry_type: entry.r#type.clone(),
        entry_from: entry.from_person.clone(),
        entry_to: entry.to_person.clone(),
        entry_channel: entry.channel.clone(),
        entry_meta: entry.meta.clone(),
    });
}

fn truncate_tool_field(value: &Value, limit: usize) -> Value {
    match value {
        Value::String(s) => {
            let chars: Vec<char> = s.chars().collect();
            if chars.len() <= limit {
                value.clone()
            } else {
                let head: String = chars.iter().take(limit).collect();
                json!(format!(
                    "{}\n…({} chars truncated)",
                    head,
                    chars.len() - limit
                ))
            }
        }
        Value::Array(_) | Value::Object(_) => {
            let serialized = python_json_dumps(value);
            let chars: Vec<char> = serialized.chars().collect();
            if chars.len() <= limit {
                value.clone()
            } else {
                let head: String = chars.iter().take(limit).collect();
                json!(format!(
                    "{}\n…({} chars truncated)",
                    head,
                    chars.len() - limit
                ))
            }
        }
        _ => value.clone(),
    }
}

fn summarize_tool_call_value(call: &Value) -> Value {
    let tool_name = call.get("tool_name").cloned().unwrap_or_else(|| json!(""));
    let tool_use_id = call
        .get("tool_use_id")
        .cloned()
        .unwrap_or_else(|| json!(""));
    let is_error = call.get("is_error").is_some_and(|v| entry_truthy(Some(v)));
    let target = if let Some(target) = call.get("target").filter(|v| entry_truthy(Some(v))) {
        target.clone()
    } else {
        let input = match call.get("input") {
            Some(value) => value.clone(),
            None => call
                .get("input_summary")
                .cloned()
                .unwrap_or_else(|| json!("")),
        };
        json!(tool_target_from_input(&input))
    };
    json!({
        "tool_name": tool_name,
        "tool_use_id": tool_use_id,
        "is_error": is_error,
        "target": target,
    })
}

fn find_tool_result_fallback<'a>(
    entries: &'a [ActivityEntry],
    tool_use_entry: &ActivityEntry,
    offset: FixedOffset,
) -> Option<&'a ActivityEntry> {
    let mut found = false;
    for entry in entries {
        if std::ptr::eq(entry, tool_use_entry) {
            found = true;
            continue;
        }
        if !found {
            continue;
        }
        if entry.r#type == "tool_result"
            && entry.tool == tool_use_entry.tool
            && timestamp_gap(&tool_use_entry.ts, &entry.ts, offset)
                .is_some_and(|seconds| seconds < 300.0)
        {
            return Some(entry);
        }
        if matches!(entry.r#type.as_str(), "message_received" | "response_sent") {
            break;
        }
    }
    None
}

fn entries_to_feed_messages(
    entries: &[ActivityEntry],
    aliases: &HashMap<String, String>,
    sibling_names: &BTreeSet<String>,
    offset: FixedOffset,
    summarize_tools: bool,
) -> Vec<FeedMessage> {
    let mut result_by_id: HashMap<String, &ActivityEntry> = HashMap::new();
    for entry in entries {
        if entry.r#type == "tool_result" {
            let tid = meta_value(&entry.meta, "tool_use_id");
            if entry_truthy(Some(&tid)) {
                result_by_id.insert(python_json_dumps(&tid), entry);
            }
        }
    }
    let mut messages = Vec::new();
    let mut pending_tool_calls: Vec<Value> = Vec::new();
    for entry in entries {
        match entry.r#type.as_str() {
            "message_received" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let from = aliases
                    .get(&entry.from_person)
                    .cloned()
                    .unwrap_or_else(|| entry.from_person.clone());
                let role = if entry.meta.get("from_type").and_then(Value::as_str) == Some("goal") {
                    "goal"
                } else {
                    "human"
                };
                let mut msg = json!({
                    "ts": entry.ts,
                    "role": role,
                    "content": entry.content,
                    "from_person": from,
                    "to_person": entry.to_person,
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                if let Some(files) = entry
                    .meta
                    .get("files")
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                {
                    msg["files"] = files.clone();
                }
                push_message(&mut messages, msg, entry, "chat");
            }
            "message_sent" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let msg = json!({
                    "ts": entry.ts,
                    "role": "assistant",
                    "content": entry.content,
                    "from_person": "",
                    "to_person": entry.to_person,
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "chat");
            }
            "response_sent" => {
                let (clean_content, emotion) = extract_emotion(&entry.content);
                let emotion_value = if clean_content != entry.content {
                    json!(emotion)
                } else {
                    Value::Null
                };
                let mut msg = json!({
                    "ts": entry.ts,
                    "role": "assistant",
                    "content": clean_content,
                    "emotion": emotion_value,
                    "from_person": "",
                    "to_person": entry.to_person,
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                if let Some(interim) = entry.meta.get("interim_texts").and_then(Value::as_array)
                    && !interim.is_empty()
                {
                    let (body, found) = split_interim_texts(&clean_content, interim);
                    if !found.is_empty() {
                        msg["content"] = json!(body);
                        msg["interim_texts"] = json!(found);
                    }
                }
                if let Some(thinking) = entry
                    .meta
                    .get("thinking_text")
                    .filter(|v| entry_truthy(Some(v)))
                {
                    msg["thinking_text"] = thinking.clone();
                }
                let images = entry
                    .meta
                    .get("images")
                    .filter(|v| entry_truthy(Some(v)))
                    .or_else(|| {
                        entry
                            .meta
                            .get("artifacts")
                            .filter(|v| entry_truthy(Some(v)))
                    });
                if let Some(images) = images
                    && images.as_array().is_some_and(|a| !a.is_empty())
                {
                    msg["images"] = images.clone();
                }
                if let Some(files) = entry
                    .meta
                    .get("files")
                    .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                {
                    msg["files"] = files.clone();
                }
                if !pending_tool_calls.is_empty()
                    && let Some(calls) = msg.get_mut("tool_calls").and_then(Value::as_array_mut)
                {
                    calls.append(&mut pending_tool_calls);
                }
                push_message(&mut messages, msg, entry, "chat");
            }
            "tool_use" => {
                if entry.tool == "call_human" {
                    continue;
                }
                let tid = meta_value(&entry.meta, "tool_use_id");
                let tid_key = if entry_truthy(Some(&tid)) {
                    Some(python_json_dumps(&tid))
                } else {
                    None
                };
                let mut result_entry = tid_key
                    .as_ref()
                    .and_then(|key| result_by_id.get(key).copied());
                if result_entry.is_none() {
                    result_entry = find_tool_result_fallback(entries, entry, offset);
                }
                let raw_input = match entry.meta.get("args") {
                    Some(value) => value.clone(),
                    None => json!(entry.content),
                };
                let raw_result = result_entry
                    .map(|result| json!(result.content))
                    .unwrap_or_else(|| json!(""));
                let mut tc = json!({
                    "tool_use_id": tid,
                    "tool_name": entry.tool,
                    "input": truncate_tool_field(&raw_input, 500),
                    "result": truncate_tool_field(&raw_result, 1500),
                    "is_error": result_entry
                        .and_then(|result| result.meta.get("is_error"))
                        .is_some_and(|v| entry_truthy(Some(v))),
                });
                if entry_truthy(entry.meta.get("blocked")) {
                    tc["is_error"] = json!(true);
                    let reason = entry.meta.get("reason").map(super_str).unwrap_or_default();
                    tc["result"] = json!(crate::rt::assets::t(
                        "activity.blocked",
                        &[("reason", reason.as_str())]
                    ));
                }
                if summarize_tools {
                    let mut summarized = tc.clone();
                    summarized["input"] = raw_input.clone();
                    let summary = summarize_tool_call_value(&summarized);
                    pending_tool_calls.push(summary);
                } else {
                    pending_tool_calls.push(tc);
                }
            }
            "tool_result" => {}
            "human_notify" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let priority = entry
                    .meta
                    .get("priority")
                    .cloned()
                    .unwrap_or_else(|| json!("normal"));
                let callback_id = entry
                    .meta
                    .get("callback_id")
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let notification_id = if let Some(value) = entry
                    .meta
                    .get("notification_id")
                    .filter(|v| entry_truthy(Some(v)))
                {
                    value.clone()
                } else {
                    json!(entry.ts)
                };
                let needs_reply = priority != json!("low") || entry_truthy(Some(&callback_id));
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "type": "human_notify",
                    "content": entry.content,
                    "subject": entry.meta.get("subject").cloned().unwrap_or_else(|| json!("")),
                    "priority": priority,
                    "callback_id": callback_id,
                    "notification_key": entry.meta.get("notification_key").cloned().unwrap_or_else(|| json!("")),
                    "notification_id": notification_id,
                    "needs_reply": needs_reply,
                    "replied": false,
                    "emotion": Value::Null,
                    "from_person": "",
                    "source_key": "call_human",
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "chat");
            }
            "external_reply_sent" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let to = aliases
                    .get(&entry.to_person)
                    .cloned()
                    .unwrap_or_else(|| entry.to_person.clone());
                let mut msg = json!({
                    "ts": entry.ts,
                    "role": "assistant",
                    "type": "external_reply",
                    "content": entry.content,
                    "via": entry.via,
                    "to_person": to,
                    "from_person": "",
                    "source_key": "external_reply",
                    "tool_calls": [],
                });
                if entry_truthy(entry.meta.get("derived")) {
                    msg["derived"] = json!(true);
                }
                push_message(&mut messages, msg, entry, "chat");
            }
            "human_reply" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let from = aliases
                    .get(&entry.from_person)
                    .cloned()
                    .unwrap_or_else(|| entry.from_person.clone());
                let mut msg = json!({
                    "ts": entry.ts,
                    "role": "human",
                    "type": "human_reply",
                    "content": entry.content,
                    "from_person": from,
                    "via": entry.via,
                    "notification_id": entry.meta.get("notification_id").cloned().unwrap_or_else(|| json!("")),
                    "callback_id": entry.meta.get("callback_id").cloned().unwrap_or_else(|| json!("")),
                    "source_key": "call_human_reply",
                    "tool_calls": [],
                });
                if entry_truthy(entry.meta.get("derived")) {
                    msg["derived"] = json!(true);
                }
                push_message(&mut messages, msg, entry, "chat");
            }
            "voice_call" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    json!(entry.summary)
                } else {
                    json!(entry.content)
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "assistant",
                    "type": "voice_call",
                    "content": content,
                    "started_at": entry.meta.get("started_at").cloned().unwrap_or_else(|| json!("")),
                    "duration_seconds": entry.meta.get("duration_seconds").cloned().unwrap_or_else(|| json!(0)),
                    "transcript": entry.meta.get("transcript").cloned().unwrap_or_else(|| json!([])),
                    "source_key": "voice_call",
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "chat");
            }
            "heartbeat_start" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    entry.summary.clone()
                } else {
                    crate::rt::assets::t("activity.heartbeat_start", &[])
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "heartbeat");
            }
            "heartbeat_end" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    entry.summary.clone()
                } else if !entry.content.is_empty() {
                    entry.content.clone()
                } else {
                    crate::rt::assets::t("activity.heartbeat_end", &[])
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "heartbeat");
            }
            "cron_executed" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    json!(entry.summary)
                } else if !entry.content.is_empty() {
                    json!(entry.content)
                } else if let Some(task_name) = entry
                    .meta
                    .get("task_name")
                    .filter(|v| entry_truthy(Some(v)))
                {
                    task_name.clone()
                } else {
                    json!(crate::rt::assets::t("activity.cron_task_exec", &[]))
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "cron");
            }
            "task_exec_start" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    entry.summary.clone()
                } else {
                    crate::rt::assets::t("activity.task_exec_start_label", &[])
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "task");
            }
            "task_exec_end" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let content = if !entry.summary.is_empty() {
                    entry.summary.clone()
                } else if !entry.content.is_empty() {
                    entry.content.clone()
                } else {
                    crate::rt::assets::t("activity.task_exec_end_label", &[])
                };
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "task");
            }
            "error" => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls);
                let body = if !entry.content.is_empty() {
                    entry.content.clone()
                } else {
                    entry.summary.clone()
                };
                let content = format!(
                    "{}{}",
                    crate::rt::assets::t("activity.error_prefix", &[]),
                    body
                );
                let msg = json!({
                    "ts": entry.ts,
                    "role": "system",
                    "content": content,
                    "from_person": "",
                    "source_key": source_key_for_entry(entry),
                    "tool_calls": [],
                });
                push_message(&mut messages, msg, entry, "chat");
            }
            _ => {}
        }
    }
    flush_tool_calls(&mut messages, &mut pending_tool_calls);
    resolve_notify_replies(&mut messages, sibling_names, summarize_tools);
    messages
}

fn resolve_notify_replies(
    messages: &mut [FeedMessage],
    sibling_names: &BTreeSet<String>,
    summarize_tools: bool,
) {
    let notify_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.value.get("type").and_then(Value::as_str) == Some("human_notify"))
        .map(|(i, _)| i)
        .collect();
    let reply_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.value.get("type").and_then(Value::as_str) == Some("human_reply"))
        .map(|(i, _)| i)
        .collect();
    for reply_idx in reply_indices {
        let reply_ts = py_str_or_empty(messages[reply_idx].value.get("ts"));
        let candidates: Vec<usize> = notify_indices
            .iter()
            .copied()
            .filter(|idx| py_str_or_empty(messages[*idx].value.get("ts")) <= reply_ts)
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let notification_id = messages[reply_idx]
            .value
            .get("notification_id")
            .cloned()
            .unwrap_or(Value::Null);
        let callback_id = messages[reply_idx]
            .value
            .get("callback_id")
            .cloned()
            .unwrap_or(Value::Null);
        let has_notification_id = entry_truthy(Some(&notification_id));
        let has_callback_id = entry_truthy(Some(&callback_id));
        let mut matched = None;
        for idx in candidates.iter().rev() {
            let notify = &messages[*idx].value;
            let matches = (has_notification_id
                && notify.get("notification_id") == Some(&notification_id))
                || (has_callback_id && notify.get("callback_id") == Some(&callback_id));
            if matches {
                matched = Some(*idx);
                break;
            }
        }
        if matched.is_none() {
            matched = candidates
                .iter()
                .rev()
                .copied()
                .find(|idx| !messages[*idx].value["replied"].as_bool().unwrap_or(false));
        }
        let Some(matched) = matched.or_else(|| candidates.last().copied()) else {
            continue;
        };
        if let Some(obj) = messages[matched].value.as_object_mut() {
            obj.insert("replied".into(), json!(true));
        }
        if has_notification_id || has_callback_id {
            let notify = &messages[matched].value;
            let subject = py_str_or_empty(notify.get("subject"));
            let quote = if !subject.is_empty() {
                subject
            } else {
                normalise_ws(&py_str_or_empty(notify.get("content")))
            };
            let quote: String = quote.chars().take(80).collect();
            if let Some(obj) = messages[reply_idx].value.as_object_mut() {
                obj.insert("reply_quote".into(), json!(quote));
            }
        }
    }
    if !notify_indices.is_empty() {
        let human_ts: Vec<String> = messages
            .iter()
            .filter(|m| {
                m.value.get("role").and_then(Value::as_str) == Some("human")
                    && m.value.get("type").and_then(Value::as_str) != Some("human_reply")
                    && !py_str_or_empty(m.value.get("from_person")).is_empty()
                    && !sibling_names.contains(&py_str_or_empty(m.value.get("from_person")))
            })
            .map(|m| py_str_or_empty(m.value.get("ts")))
            .collect();
        for idx in notify_indices {
            let replied = messages[idx].value["replied"].as_bool().unwrap_or(false);
            if replied {
                continue;
            }
            let notify_ts = py_str_or_empty(messages[idx].value.get("ts"));
            if human_ts.iter().any(|ts| ts.as_str() > notify_ts.as_str())
                && let Some(obj) = messages[idx].value.as_object_mut()
            {
                obj.insert("replied".into(), json!(true));
            }
        }
    }
    if summarize_tools {
        for message in messages.iter_mut() {
            let assistant = message.value.get("role").and_then(Value::as_str) == Some("assistant");
            if assistant && let Some(obj) = message.value.as_object_mut() {
                let has_calls = obj
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if has_calls {
                    if let Some(calls) = obj.get_mut("tool_calls").and_then(Value::as_array_mut) {
                        for call in calls.iter_mut() {
                            *call = summarize_tool_call_value(call);
                        }
                    }
                    obj.insert("tool_calls_detail".into(), json!("lazy"));
                }
            }
        }
    }
}

fn notification_id_matches(value: Option<&Value>, notification_id: &str) -> bool {
    match value {
        Some(Value::String(text)) => text == notification_id,
        Some(Value::Number(number)) => number.to_string() == notification_id,
        _ => false,
    }
}

fn activity_parse_timestamp(
    value: &str,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return Some(now);
    }
    parse_python_datetime(value, offset).ok()
}

fn activity_ts_at_or_after(
    value: &str,
    bound: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> bool {
    activity_parse_timestamp(value, now, offset).is_some_and(|ts| ts >= bound)
}

fn activity_ts_at_or_before(
    value: &str,
    bound: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
    offset: FixedOffset,
) -> bool {
    activity_parse_timestamp(value, now, offset).is_some_and(|ts| ts <= bound)
}

fn group_activity_sessions(
    messages: Vec<FeedMessage>,
    offset: FixedOffset,
) -> Vec<(String, Vec<FeedMessage>)> {
    let Some(first) = messages.first() else {
        return Vec::new();
    };
    let mut sessions: Vec<(String, Vec<FeedMessage>)> = Vec::new();
    let mut current_trigger = first.trigger.as_str().to_string();
    let mut current: Vec<FeedMessage> = Vec::new();
    for message in messages {
        let effective_trigger = if message.trigger.is_empty() {
            "chat".to_string()
        } else {
            message.trigger.clone()
        };
        if !current.is_empty() {
            let prev_ts = current
                .last()
                .and_then(|m| m.value["ts"].as_str())
                .unwrap_or("");
            let ts = message.value["ts"].as_str().unwrap_or("");
            let trigger_changed = effective_trigger != current_trigger;
            let gap = timestamp_gap(prev_ts, ts, offset).is_none_or(|d| d >= GAP_SECONDS);
            if trigger_changed || gap {
                sessions.push((current_trigger.clone(), std::mem::take(&mut current)));
            }
        }
        current_trigger = effective_trigger;
        current.push(message);
    }
    if !current.is_empty() {
        sessions.push((current_trigger, current));
    }
    sessions
}

fn build_feed_items(
    messages: Vec<FeedMessage>,
    entries: &[ActivityEntry],
    self_name: &str,
    sibling_names: &BTreeSet<String>,
    aliases: &HashMap<String, String>,
    offset: FixedOffset,
) -> Vec<Value> {
    let Some(first) = messages.first() else {
        return Vec::new();
    };
    let mut sessions: Vec<(String, Vec<FeedMessage>)> = Vec::new();
    let mut current_trigger = first.trigger.as_str().to_string();
    let mut current: Vec<FeedMessage> = Vec::new();
    for message in messages {
        let effective_trigger = if message.trigger.is_empty() {
            "chat".to_string()
        } else {
            message.trigger.clone()
        };
        if !current.is_empty() {
            let prev_ts = current
                .last()
                .and_then(|m| m.value["ts"].as_str())
                .unwrap_or("");
            let ts = message.value["ts"].as_str().unwrap_or("");
            let trigger_changed = effective_trigger != current_trigger;
            let gap = timestamp_gap(prev_ts, ts, offset).is_none_or(|d| d >= GAP_SECONDS);
            if trigger_changed || gap {
                sessions.push((current_trigger.clone(), std::mem::take(&mut current)));
            }
        }
        current_trigger = effective_trigger;
        current.push(message);
    }
    if !current.is_empty() {
        sessions.push((current_trigger, current));
    }
    let entries_by_ts: HashMap<String, Vec<&ActivityEntry>> = {
        let mut map: HashMap<String, Vec<&ActivityEntry>> = HashMap::new();
        for entry in entries {
            map.entry(entry.ts.clone()).or_default().push(entry);
        }
        map
    };
    let mut items = Vec::new();
    let mut current_group: Option<BgGroup> = None;
    for (trigger, session_messages) in sessions {
        let background_session = matches!(trigger.as_str(), "heartbeat" | "cron" | "task")
            && !session_messages.is_empty()
            && session_messages
                .iter()
                .all(|m| m.value["role"].as_str() == Some("system"));
        for message in session_messages {
            let is_user_item;
            let kind;
            let peer;
            if background_session {
                is_user_item = false;
                kind = trigger.clone();
                peer = String::new();
            } else {
                let entry = entry_for_message(&message, &entries_by_ts);
                is_user_item =
                    entry.is_some_and(|e| is_user_item_entry(e, sibling_names, self_name, aliases));
                if is_user_item {
                    kind = String::new();
                    peer = String::new();
                } else {
                    let from_person = entry
                        .map(|e| e.from_person.as_str())
                        .unwrap_or(message.entry_from.as_str())
                        .to_string();
                    let to_person = entry
                        .map(|e| e.to_person.as_str())
                        .unwrap_or(message.entry_to.as_str())
                        .to_string();
                    if from_person == self_name && to_person == self_name && !self_name.is_empty() {
                        kind = "notice".to_string();
                        peer = String::new();
                    } else {
                        let mut peer_name = String::new();
                        if sibling_names.contains(&from_person) && from_person != self_name {
                            peer_name = from_person;
                        } else if sibling_names.contains(&to_person) && to_person != self_name {
                            peer_name = to_person;
                        }
                        if !peer_name.is_empty() {
                            kind = "dm".to_string();
                            peer = peer_name;
                        } else {
                            let entry_type = entry
                                .map(|e| e.r#type.as_str())
                                .unwrap_or(message.entry_type.as_str());
                            kind = if matches!(trigger.as_str(), "heartbeat" | "cron" | "task") {
                                trigger.clone()
                            } else if entry_type.starts_with("heartbeat_") {
                                "heartbeat".to_string()
                            } else if entry_type == "cron_executed" {
                                "cron".to_string()
                            } else {
                                "task".to_string()
                            };
                            peer = String::new();
                        }
                    }
                }
            }
            if is_user_item {
                flush_bg_group(&mut items, &mut current_group);
                items.push(json!({"kind": "message", "message": message.value}));
                continue;
            }
            let ts = message.value["ts"].as_str().unwrap_or("").to_string();
            let group = current_group.get_or_insert_with(|| BgGroup {
                from_ts: ts.clone(),
                to_ts: ts.clone(),
                count: 0,
                kinds: HashMap::new(),
                participants: BTreeSet::new(),
            });
            group.to_ts = ts;
            group.count += 1;
            *group.kinds.entry(kind).or_insert(0) += 1;
            if !peer.is_empty() {
                group.participants.insert(peer);
            }
        }
    }
    flush_bg_group(&mut items, &mut current_group);
    items
}

fn entry_for_message<'a>(
    message: &FeedMessage,
    entries_by_ts: &'a HashMap<String, Vec<&'a ActivityEntry>>,
) -> Option<&'a ActivityEntry> {
    let ts = message.value["ts"].as_str().unwrap_or("");
    let candidates = entries_by_ts.get(ts)?;
    let preferred: Vec<String> = match message.value.get("type").and_then(Value::as_str) {
        Some("human_notify") => vec!["human_notify".into()],
        Some("human_reply") => vec!["human_reply".into()],
        Some("external_reply") => vec!["external_reply_sent".into()],
        Some("voice_call") => vec!["voice_call".into()],
        _ => {
            if message.value["role"] == "human" {
                vec!["message_received".into(), "human_reply".into()]
            } else if message.value["role"] == "assistant" {
                vec![
                    "response_sent".into(),
                    "message_sent".into(),
                    "external_reply_sent".into(),
                    "voice_call".into(),
                ]
            } else if message
                .value
                .get("_trigger")
                .is_some_and(|v| entry_truthy(Some(v)))
            {
                vec![
                    "heartbeat_start".into(),
                    "heartbeat_end".into(),
                    "cron_executed".into(),
                    "task_exec_start".into(),
                    "task_exec_end".into(),
                ]
            } else {
                vec![
                    "error".into(),
                    "heartbeat_start".into(),
                    "heartbeat_end".into(),
                    "cron_executed".into(),
                    "task_exec_start".into(),
                    "task_exec_end".into(),
                ]
            }
        }
    };
    candidates
        .iter()
        .copied()
        .find(|entry| preferred.iter().any(|t| t == &entry.r#type))
        .or_else(|| candidates.first().copied())
}

struct BgGroup {
    from_ts: String,
    to_ts: String,
    count: usize,
    kinds: HashMap<String, usize>,
    participants: BTreeSet<String>,
}

fn flush_bg_group(items: &mut Vec<Value>, current: &mut Option<BgGroup>) {
    let Some(group) = current.take() else {
        return;
    };
    let priority = ["dm", "cron", "heartbeat", "task", "notice"];
    let mut kinds = Map::new();
    for (key, value) in &group.kinds {
        kinds.insert(key.clone(), json!(value));
    }
    let mut label = "dm";
    let mut best_count = 0usize;
    let mut first = true;
    for kind in priority {
        let count = group.kinds.get(kind).copied().unwrap_or(0);
        if first || count > best_count {
            label = kind;
            best_count = count;
            first = false;
        }
    }
    let participants: Vec<String> = group.participants.into_iter().take(5).collect();
    items.push(json!({
        "kind": "bg_group",
        "from_ts": group.from_ts,
        "to_ts": group.to_ts,
        "count": group.count,
        "kinds": Value::Object(kinds),
        "participants": participants,
        "label_hint": label,
    }));
}

fn local_timestamp_date(value: &str, offset: FixedOffset) -> Option<chrono::NaiveDate> {
    parse_python_datetime(value, offset)
        .ok()
        .map(|parsed| parsed.date_naive())
}

fn has_log_before_date(log_dir: &Path, cutoff: chrono::NaiveDate) -> bool {
    if !log_dir.is_dir() {
        return false;
    }
    let cutoff_name = cutoff.format("%Y-%m-%d").to_string();
    let Ok(entries) = fs::read_dir(log_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        if stem < cutoff_name.as_str() {
            return true;
        }
    }
    false
}

fn timestamp_gap(a: &str, b: &str, offset: FixedOffset) -> Option<f64> {
    let ta = parse_python_datetime(a, offset).ok()?;
    let tb = parse_python_datetime(b, offset).ok()?;
    let micros = (tb.timestamp_micros() - ta.timestamp_micros()).abs();
    Some(micros as f64 / 1_000_000.0)
}

fn feed_epoch(value: &Value, offset: FixedOffset) -> Option<f64> {
    if !entry_truthy(Some(value)) {
        return None;
    }
    let text = py_str_value(value);
    let parsed = parse_python_datetime(&text, offset).ok()?;
    Some(parsed.timestamp_micros() as f64 / 1_000_000.0)
}

fn thread_file_view(anima_dir: &Path, thread_id: &str, offset: FixedOffset) -> Option<Value> {
    let path = anima_dir
        .join("state")
        .join("conversations")
        .join(format!("{thread_id}.json"));
    if !path.is_file() {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let turns_value = match data.get("turns") {
        Some(value) => value.clone(),
        None => json!([]),
    };
    let turns = turns_value.as_array()?;
    let mut messages = Vec::new();
    for turn in turns {
        let Some(turn) = turn.as_object() else {
            continue;
        };
        let role = turn.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "human" | "assistant") {
            continue;
        }
        let mut tool_calls = Vec::new();
        if let Some(records) = turn.get("tool_records").and_then(Value::as_array) {
            for rec in records {
                let Some(rec) = rec.as_object() else {
                    continue;
                };
                let tool_id = rec.get("tool_id").cloned().unwrap_or_else(|| json!(""));
                let tool_name = rec.get("tool_name").cloned().unwrap_or_else(|| json!(""));
                let input = rec
                    .get("input_summary")
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let result = rec
                    .get("result_summary")
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let is_error = entry_truthy(rec.get("is_error"));
                tool_calls.push(json!({
                    "tool_use_id": tool_id,
                    "tool_name": tool_name,
                    "input": input,
                    "result": result,
                    "is_error": is_error,
                }));
            }
        }
        let content = turn.get("content").cloned().unwrap_or_else(|| json!(""));
        let ts = turn.get("timestamp").cloned().unwrap_or_else(|| json!(""));
        let mut message = json!({
            "ts": ts,
            "role": role,
            "content": content,
            "from_person": if role == "human" { "human" } else { "" },
            "to_person": "",
            "source_key": "chat",
            "tool_calls": tool_calls,
        });
        if role == "assistant" && content.is_string() {
            let raw_content = content.as_str().unwrap_or("");
            let (clean_content, emotion) = extract_emotion(raw_content);
            message["content"] = json!(clean_content);
            message["emotion"] = if clean_content != raw_content {
                json!(emotion)
            } else {
                Value::Null
            };
        }
        messages.push(message);
    }
    if messages.is_empty() {
        return None;
    }
    let sessions = group_value_messages_into_sessions(&messages, 10.0, offset);
    let mut view = json!({
        "sessions": sessions,
        "has_more": false,
        "next_before": Value::Null,
    });
    if let Some(summary) = data
        .get("compressed_summary")
        .filter(|v| entry_truthy(Some(v)))
    {
        view["compressed_summary"] = summary.clone();
        view["compressed_turn_count"] = data
            .get("compressed_turn_count")
            .cloned()
            .unwrap_or_else(|| json!(0));
    }
    Some(view)
}

fn group_value_messages_into_sessions(
    messages: &[Value],
    gap_seconds: f64,
    offset: FixedOffset,
) -> Vec<Value> {
    let mut sessions = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    let mut current_trigger = String::from("chat");
    for message in messages {
        let msg_trigger = message.get("_trigger").filter(|v| entry_truthy(Some(v)));
        let effective_trigger = msg_trigger
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "chat".to_string());
        if !current.is_empty() {
            let prev_ts = current
                .last()
                .and_then(|m| m.get("ts"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ts = message.get("ts").and_then(Value::as_str).unwrap_or("");
            let gap =
                timestamp_gap(prev_ts, ts, offset).is_none_or(|seconds| seconds >= gap_seconds);
            let trigger_changed = effective_trigger != current_trigger;
            if gap || trigger_changed {
                let session_start = current[0].get("ts").cloned().unwrap_or_else(|| json!(""));
                let session_end = current
                    .last()
                    .and_then(|m| m.get("ts"))
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                sessions.push(json!({
                    "session_start": session_start,
                    "session_end": session_end,
                    "trigger": current_trigger,
                    "messages": current,
                }));
                current = Vec::new();
            }
        }
        current_trigger = effective_trigger;
        current.push(message.clone());
    }
    if !current.is_empty() {
        let session_start = current[0].get("ts").cloned().unwrap_or_else(|| json!(""));
        let session_end = current
            .last()
            .and_then(|m| m.get("ts"))
            .cloned()
            .unwrap_or_else(|| json!(""));
        sessions.push(json!({
            "session_start": session_start,
            "session_end": session_end,
            "trigger": current_trigger,
            "messages": current,
        }));
    }
    sessions
}

fn summarize_view_tool_calls(view: &mut Value) {
    let Some(sessions) = view.get_mut("sessions").and_then(Value::as_array_mut) else {
        return;
    };
    for session in sessions {
        let Some(messages) = session.get_mut("messages").and_then(Value::as_array_mut) else {
            continue;
        };
        for message in messages {
            let is_assistant = message.get("role").and_then(Value::as_str) == Some("assistant");
            let has_calls = message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty());
            if !is_assistant || !has_calls {
                continue;
            }
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls.iter_mut() {
                    *call = summarize_tool_call_value(call);
                }
            }
            if let Some(obj) = message.as_object_mut() {
                obj.insert("tool_calls_detail".into(), json!("lazy"));
            }
        }
    }
}

fn is_same_turn_text(activity_text: Option<&Value>, file_text: Option<&Value>) -> bool {
    let left = py_str_or_empty(activity_text).trim().to_string();
    let right = py_str_or_empty(file_text).trim().to_string();
    if left.is_empty() || right.is_empty() {
        return left == right;
    }
    let (short, long) = if left.chars().count() <= right.chars().count() {
        (left.as_str(), right.as_str())
    } else {
        (right.as_str(), left.as_str())
    };
    let prefix: String = short.chars().take(200).collect();
    let short_chars: Vec<char> = short.chars().collect();
    let suffix_start = short_chars.len().saturating_sub(200);
    let suffix: String = short_chars[suffix_start..].iter().collect();
    long.starts_with(&prefix) || long.ends_with(&suffix)
}

fn file_twins(
    activity_messages: &[Value],
    file_turns: &[(f64, Value)],
    offset: FixedOffset,
) -> HashMap<usize, usize> {
    let mut twins: HashMap<usize, usize> = HashMap::new();
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    for (message_index, message) in activity_messages.iter().enumerate() {
        let Some(ts) = feed_epoch(message.get("ts").unwrap_or(&Value::Null), offset) else {
            continue;
        };
        if entry_truthy(message.get("type")) {
            continue;
        }
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "human" | "assistant") {
            continue;
        }
        let mut best_index = None;
        let mut best_skew = 600.0f64;
        for (index, (file_ts, file_message)) in file_turns.iter().enumerate() {
            let skew = (file_ts - ts).abs();
            if taken.contains(&index)
                || skew > best_skew
                || file_message
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    != role
                || !is_same_turn_text(message.get("content"), file_message.get("content"))
            {
                continue;
            }
            best_index = Some(index);
            best_skew = skew;
        }
        if let Some(index) = best_index {
            taken.insert(index);
            twins.insert(message_index, index);
        }
    }
    twins
}

fn merge_thread_file(
    feed: &Value,
    file_view: &Value,
    before: Option<&str>,
    page_size: usize,
    offset: FixedOffset,
) -> Value {
    let upper = match before {
        Some(text) if !text.is_empty() => feed_epoch(&json!(text), offset).unwrap_or(f64::INFINITY),
        _ => f64::INFINITY,
    };
    let has_more_initial =
        entry_truthy(feed.get("has_more")) && entry_truthy(feed.get("next_before"));
    let mut has_more = has_more_initial;
    let mut next_before = if has_more {
        feed.get("next_before").cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut floor = if has_more {
        feed_epoch(feed.get("next_before").unwrap_or(&Value::Null), offset)
            .unwrap_or(f64::NEG_INFINITY)
    } else {
        f64::NEG_INFINITY
    };

    let mut file_turns: Vec<(f64, Value)> = Vec::new();
    if let Some(sessions) = file_view.get("sessions").and_then(Value::as_array) {
        for session in sessions {
            if let Some(messages) = session.get("messages").and_then(Value::as_array) {
                for message in messages {
                    if let Some(ts) = feed_epoch(message.get("ts").unwrap_or(&Value::Null), offset)
                    {
                        file_turns.push((ts, message.clone()));
                    }
                }
            }
        }
    }
    file_turns.sort_by(|a, b| a.0.total_cmp(&b.0));

    let items = feed
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let activity_messages: Vec<Value> = items
        .iter()
        .filter(|item| item.get("kind").and_then(Value::as_str) == Some("message"))
        .map(|item| item.get("message").cloned().unwrap_or(Value::Null))
        .collect();
    let twins = file_twins(&activity_messages, &file_turns, offset);

    let mut rows: Vec<(f64, Value, bool, String)> = Vec::new();
    let mut claimed: BTreeSet<usize> = BTreeSet::new();
    let mut message_index = 0usize;
    for item in &items {
        if item.get("kind").and_then(Value::as_str) != Some("message") {
            let start = py_str_or_empty(item.get("from_ts"));
            let epoch =
                feed_epoch(item.get("from_ts").unwrap_or(&Value::Null), offset).unwrap_or(0.0);
            rows.push((epoch, item.clone(), false, start));
            continue;
        }
        let ts_text = py_str_or_empty(item.get("message").and_then(|m| m.get("ts")));
        let ts = feed_epoch(&json!(ts_text), offset).unwrap_or(0.0);
        let mut cursor = ts_text;
        if let Some(&twin_index) = twins.get(&message_index) {
            let (twin_ts, twin_message) = &file_turns[twin_index];
            claimed.insert(twin_index);
            if *twin_ts >= upper {
                message_index += 1;
                continue;
            }
            if *twin_ts < ts {
                cursor = twin_message
                    .get("ts")
                    .map(py_str_value)
                    .unwrap_or_else(|| "None".to_string());
            }
            if *twin_ts < floor {
                floor = *twin_ts;
                next_before = json!(cursor);
            }
        }
        message_index += 1;
        rows.push((ts, item.clone(), false, cursor));
    }

    for (index, (ts, message)) in file_turns.iter().enumerate() {
        if !claimed.contains(&index) && floor <= *ts && *ts < upper {
            let cursor = message
                .get("ts")
                .map(py_str_value)
                .unwrap_or_else(|| "None".to_string());
            rows.push((
                *ts,
                json!({"kind": "message", "message": message}),
                true,
                cursor,
            ));
        }
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));

    let file_row_count = rows.iter().filter(|row| row.2).count();
    if file_row_count > page_size {
        let file_rows: Vec<&(f64, Value, bool, String)> = rows.iter().filter(|row| row.2).collect();
        let mut cut = file_rows[file_rows.len() - page_size].0;
        let mut revised_cut = cut;
        for row in rows.iter().filter(|row| row.0 >= cut) {
            let epoch = feed_epoch(&json!(row.3), offset).filter(|value| *value != 0.0);
            if let Some(epoch) = epoch
                && epoch < revised_cut
            {
                revised_cut = epoch;
            }
        }
        cut = revised_cut;
        let kept: Vec<(f64, Value, bool, String)> =
            rows.iter().filter(|row| row.0 >= cut).cloned().collect();
        has_more = true;
        let mut best_key: Option<f64> = None;
        let mut best_cursor: Option<String> = None;
        for row in &kept {
            let key = feed_epoch(&json!(row.3), offset)
                .filter(|value| *value != 0.0)
                .unwrap_or(cut);
            if best_key.is_none_or(|current| key < current) {
                best_key = Some(key);
                best_cursor = Some(row.3.clone());
            }
        }
        if let Some(cursor) = best_cursor {
            next_before = json!(cursor);
        }
        let straddling: Vec<(f64, Value, bool, String)> = rows
            .iter()
            .filter(|row| {
                row.0 < cut
                    && feed_epoch(row.1.get("to_ts").unwrap_or(&Value::Null), offset).unwrap_or(0.0)
                        >= cut
            })
            .cloned()
            .collect();
        let mut next_rows = straddling;
        next_rows.extend(kept);
        rows = next_rows;
    }

    let mut merged: Vec<Value> = rows.into_iter().map(|row| row.1).collect();
    if !has_more
        && file_view
            .get("compressed_summary")
            .is_some_and(|v| entry_truthy(Some(v)))
    {
        let summary = file_view
            .get("compressed_summary")
            .cloned()
            .unwrap_or(Value::Null);
        let turn_count = file_view
            .get("compressed_turn_count")
            .cloned()
            .unwrap_or_else(|| json!(0));
        let ts = if let Some((_, first_message)) = file_turns.first() {
            first_message
                .get("ts")
                .map(py_str_value)
                .unwrap_or_else(|| "None".to_string())
        } else {
            String::new()
        };
        merged.insert(
            0,
            json!({
                "kind": "message",
                "message": {
                    "ts": ts,
                    "role": "system",
                    "type": "thread_summary",
                    "content": summary,
                    "compressed_turn_count": turn_count,
                    "from_person": "",
                    "source_key": "chat",
                    "tool_calls": [],
                },
            }),
        );
    }
    json!({
        "items": merged,
        "has_more": has_more,
        "next_before": if has_more { next_before } else { Value::Null },
    })
}

fn py_str_value(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => python_repr_json(other),
    }
}

fn super_str(v: &Value) -> String {
    py_str_value(v)
}

fn python_repr_json(v: &Value) -> String {
    // Python str() for containers uses single-quoted repr; enough for scalar
    // fallbacks while keeping exact JSON rendering for tool targets.
    match v {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_repr_json).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, val)| format!("{:?}: {}", k, python_repr_json(val)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::String(s) => format!("{s:?}"),
        other => py_str_value(other),
    }
}

fn python_json_dumps(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}")),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_json_dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, val)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_else(|_| format!("{k:?}")),
                        python_json_dumps(val)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

/// Convenience wrapper mirroring v1 `activity.recent`.
pub fn recent(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
    days: i64,
    limit: usize,
    types: Option<&[String]>,
    involving: Option<&str>,
    _extra: HashMap<String, Value>,
) -> Vec<ActivityEntry> {
    ActivityReader::new(anima_dir, now).recent(days, limit, types, involving)
}

#[cfg(test)]
mod chat_rewind_tests {
    use super::*;
    use serde_json::json;

    fn test_reader(entries: &[Value]) -> (tempfile::TempDir, ActivityReader) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let anima_dir = root.join("animas").join("sora");
        let log_dir = anima_dir.join("activity_log");
        fs::create_dir_all(&log_dir).unwrap();
        let mut content_by_day: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for entry in entries {
            let day: String = entry["ts"]
                .as_str()
                .unwrap()
                .chars()
                .take(10)
                .collect();
            content_by_day
                .entry(day)
                .or_default()
                .push_str(&format!("{}\n", entry));
        }
        for (day, content) in content_by_day {
            fs::write(log_dir.join(format!("{day}.jsonl")), content).unwrap();
        }
        let now = crate::rt::state::parse_iso_aware("2026-12-20T10:00:00+09:00").unwrap();
        let reader = ActivityReader::with_data_dir(&anima_dir, root, now);
        (dir, reader)
    }

    fn chat_pair(
        thread_id: &str,
        human_ts: &str,
        reply_ts: &str,
        human: &str,
        reply: &str,
    ) -> Vec<Value> {
        vec![
            json!({
                "ts": human_ts,
                "type": "message_received",
                "content": human,
                "from": "alice",
                "channel": "chat",
                "meta": {"thread_id": thread_id, "from_type": "human"}
            }),
            json!({
                "ts": reply_ts,
                "type": "response_sent",
                "content": reply,
                "to": "alice",
                "channel": "chat",
                "ctx": "chat",
                "meta": {"thread_id": thread_id}
            }),
        ]
    }

    fn feed_contents(feed: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for item in feed["items"].as_array().unwrap() {
            if item["kind"] == "message" {
                out.push(
                    item["message"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
        out
    }

    fn bg_kind_count(feed: &Value, kind: &str) -> usize {
        feed["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["kind"] == "bg_group")
            .map(|item| item["kinds"][kind].as_u64().unwrap_or(0) as usize)
            .sum()
    }

    #[test]
    fn chat_rewind_hides_removed_entries_and_preserves_pagination() {
        let mut entries = Vec::new();
        entries.extend(chat_pair(
            "default",
            "2026-12-20T09:00:00+09:00",
            "2026-12-20T09:00:01+09:00",
            "h1",
            "r1",
        ));
        entries.extend(chat_pair(
            "default",
            "2026-12-20T09:01:00+09:00",
            "2026-12-20T09:01:01+09:00",
            "h2",
            "r2",
        ));
        entries.extend(chat_pair(
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:02:01+09:00",
            "h3 hidden",
            "r3 hidden",
        ));
        entries.push(json!({
            "ts": "2026-12-20T09:02:02+09:00",
            "type": "tool_use",
            "content": "hidden tool",
            "tool": "Bash",
            "ctx": "chat",
            "meta": {"thread_id": "default", "tool_use_id": "t1", "args": {"command": "ls"}}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:03+09:00",
            "type": "tool_result",
            "content": "hidden tool output",
            "tool": "Bash",
            "ctx": "chat",
            "meta": {"thread_id": "default", "tool_use_id": "t1"}
        }));
        entries.extend(chat_pair(
            "default",
            "2026-12-20T09:02:30+09:00",
            "2026-12-20T09:02:31+09:00",
            "h4 hidden",
            "r4 hidden",
        ));
        entries.extend(chat_pair(
            "default",
            "2026-12-20T09:04:00+09:00",
            "2026-12-20T09:04:01+09:00",
            "h5",
            "r5",
        ));
        let (_dir, reader) = test_reader(&entries);
        crate::rt::chat_rewinds::record_rewind(
            &reader.anima_dir,
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:03:00+09:00",
        )
        .unwrap();

        let page1 = reader.conversation_feed("default", None, 2, false);
        assert_eq!(feed_contents(&page1), vec!["h5", "r5"]);
        assert_eq!(page1["has_more"], true);
        assert_eq!(page1["next_before"], "2026-12-20T09:04:00+09:00");
        assert!(!page1.to_string().contains("hidden tool"));

        let before1 = page1["next_before"].as_str().unwrap();
        let page2 = reader.conversation_feed("default", Some(before1), 2, false);
        assert_eq!(feed_contents(&page2), vec!["h2", "r2"]);
        assert_eq!(page2["has_more"], true);
        assert_eq!(page2["next_before"], "2026-12-20T09:01:00+09:00");

        let before2 = page2["next_before"].as_str().unwrap();
        let page3 = reader.conversation_feed("default", Some(before2), 2, false);
        assert_eq!(feed_contents(&page3), vec!["h1", "r1"]);
        assert_eq!(page3["has_more"], false);
        assert_eq!(page3["next_before"], Value::Null);
    }

    #[test]
    fn chat_rewind_keeps_heartbeat_cron_inbox_and_notifications_in_range() {
        let mut entries = chat_pair(
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:02:01+09:00",
            "hidden chat",
            "hidden reply",
        );
        entries.push(json!({
            "ts": "2026-12-20T09:02:10+09:00",
            "type": "heartbeat_start",
            "summary": "heartbeat body",
            "ctx": "heartbeat",
            "meta": {"thread_id": "default"}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:15+09:00",
            "type": "heartbeat_end",
            "summary": "heartbeat done",
            "ctx": "heartbeat",
            "meta": {"thread_id": "default"}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:18+09:00",
            "type": "conversation_rewound",
            "summary": "rewound summary row",
            "ctx": "chat",
            "meta": {"thread_id": "default", "removed": 2}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:20+09:00",
            "type": "cron_executed",
            "content": "cron body",
            "ctx": "cron",
            "meta": {"thread_id": "default", "task_name": "daily"}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:30+09:00",
            "type": "human_notify",
            "content": "notify body",
            "ctx": "chat",
            "meta": {"thread_id": "default", "subject": "notice"}
        }));
        entries.push(json!({
            "ts": "2026-12-20T09:02:40+09:00",
            "type": "message_received",
            "content": "inbox body",
            "from": "alice",
            "channel": "inbox",
            "ctx": "inbox",
            "meta": {"thread_id": "inbox", "from_type": "human"}
        }));
        let (_dir, reader) = test_reader(&entries);
        crate::rt::chat_rewinds::record_rewind(
            &reader.anima_dir,
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:03:00+09:00",
        )
        .unwrap();
        crate::rt::chat_rewinds::record_rewind(
            &reader.anima_dir,
            "inbox",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:03:00+09:00",
        )
        .unwrap();

        let feed = reader.conversation_feed("default", None, 50, false);
        assert_eq!(feed_contents(&feed), vec!["notify body"]);
        assert!(!feed.to_string().contains("rewound summary row"));
        assert_eq!(bg_kind_count(&feed, "heartbeat"), 2);
        assert!(bg_kind_count(&feed, "cron") >= 1);
        assert!(!feed.to_string().contains("hidden chat"));
        assert!(!feed.to_string().contains("hidden reply"));

        let inbox_feed = reader.conversation_feed("inbox", None, 50, false);
        assert_eq!(feed_contents(&inbox_feed), vec!["inbox body"]);
    }

    #[test]
    fn chat_rewind_missing_or_corrupt_state_behaves_as_before() {
        let entries = chat_pair(
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:02:01+09:00",
            "still visible",
            "still replied",
        );
        let (_dir, reader) = test_reader(&entries);
        let baseline = feed_contents(&reader.conversation_feed("default", None, 10, false));
        assert_eq!(baseline, vec!["still visible", "still replied"]);

        let state_dir = reader.anima_dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let path = state_dir.join("chat_rewinds.json");
        fs::write(&path, "{not json").unwrap();
        assert_eq!(
            feed_contents(&reader.conversation_feed("default", None, 10, false)),
            baseline
        );
        fs::write(
            &path,
            json!({"default": {"from": "bad", "until": "2026-12-20T09:03:00+09:00"}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            feed_contents(&reader.conversation_feed("default", None, 10, false)),
            baseline
        );
        fs::write(
            &path,
            json!({"default": {
                "from": "2026-12-20T09:03:00+09:00",
                "until": "2026-12-20T09:02:00+09:00"
            }})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            feed_contents(&reader.conversation_feed("default", None, 10, false)),
            baseline
        );
    }

    #[test]
    fn chat_rewind_filters_queue_and_transcript_entries() {
        let (_dir, reader) = test_reader(&[]);
        crate::rt::chat_rewinds::record_rewind(
            &reader.anima_dir,
            "default",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:03:00+09:00",
        )
        .unwrap();
        crate::rt::chat_rewinds::record_rewind(
            &reader.anima_dir,
            "named",
            "2026-12-20T09:02:00+09:00",
            "2026-12-20T09:03:00+09:00",
        )
        .unwrap();

        let mut queue = vec![
            json!({"role": "user", "content": "old", "ts": "2026-12-20 00:01:00"}),
            json!({"role": "assistant", "content": "old reply", "ts": "2026-12-20 00:01:05"}),
            json!({"role": "user", "content": "rewound", "ts": "2026-12-20 00:02:00"}),
            json!({"role": "assistant", "content": "rewound reply", "ts": "2026-12-20 00:02:05"}),
            json!({"role": "user", "content": "local offset", "ts": "2026-12-20T09:02:30+09:00"}),
            json!({"role": "user", "content": "new", "ts": "2026-12-20 00:04:00"}),
            json!({"role": "system", "content": "system in range", "ts": "2026-12-20 00:02:30"}),
        ];
        crate::rt::chat_rewinds::retain_visible_queue_history(
            &reader.anima_dir,
            "default",
            &mut queue,
        );
        let queue_contents: Vec<&str> = queue
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(queue_contents, vec!["old", "old reply", "new", "system in range"]);

        let mut transcripts = vec![
            json!({"ts": "2026-12-20T09:02:10+09:00", "role": "human", "content": "default rewound"}),
            json!({"ts": "2026-12-20T09:01:00+09:00", "role": "human", "content": "default old"}),
            json!({"ts": "2026-12-20T09:02:10+09:00", "role": "human", "content": "named rewound", "thread_id": "named"}),
            json!({"ts": "2026-12-20T09:02:10+09:00", "role": "human", "content": "other thread", "thread_id": "other"}),
            json!({"role": "human", "content": "no timestamp"}),
        ];
        crate::rt::chat_rewinds::retain_visible_transcript_entries(
            &reader.anima_dir,
            &mut transcripts,
        );
        let transcript_contents: Vec<&str> = transcripts
            .iter()
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            transcript_contents,
            vec!["default old", "other thread", "no timestamp"]
        );
    }

    #[test]
    fn chat_rewind_record_is_concurrent_safe() {
        let dir = tempfile::tempdir().unwrap();
        let anima_dir = dir.path().join("animas/sora");
        fs::create_dir_all(&anima_dir).unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let dir = anima_dir.clone();
                scope.spawn(move || {
                    let thread_id = format!("thread-{i}");
                    for round in 0..5 {
                        crate::rt::chat_rewinds::record_rewind(
                            &dir,
                            &thread_id,
                            "2026-12-20T09:00:00+09:00",
                            &format!("2026-12-20T09:00:{:02}+09:00", round),
                        )
                        .unwrap();
                    }
                });
            }
        });
        let raw = fs::read_to_string(anima_dir.join("state/chat_rewinds.json")).unwrap();
        let map: Value = serde_json::from_str(&raw).unwrap();
        for i in 0..8 {
            let thread_id = format!("thread-{i}");
            let entry = &map[&thread_id];
            assert_eq!(entry["from"], "2026-12-20T09:00:00+09:00");
            assert_eq!(entry["needs_history"], true);
            assert!(crate::rt::chat_rewinds::hidden_range(&anima_dir, &thread_id).is_some());
        }
        assert!(map.as_object().unwrap().len() == 8);
    }
}
