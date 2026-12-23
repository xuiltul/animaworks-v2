//! Session finalization, ported from v1
//! `core/memory/conversation/finalize.py`.

use super::compression::{format_turns_for_compression, merge_compressed_history};
use super::models::{
    ConversationState, ConversationTurn, ParsedSessionSummary, SESSION_GAP_MINUTES, truncate_chars,
};
use super::state_update::record_resolutions;
use super::{HelperCall, HelperLlm};
use crate::rt::activity::{ActivityLogger, Clock};
use crate::rt::assets::{prompt, t};
use crate::rt::state::{parse_iso_aware, read_current_state, update_current_state};
use anyhow::{Result, anyhow};
use fancy_regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

fn activity_types() -> Vec<String> {
    [
        "message_sent",
        "message_received",
        "channel_post",
        "channel_read",
        "tool_use",
        "human_notify",
        "cron_executed",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

pub fn gather_activity_context(
    anima_dir: &Path,
    turns: &[ConversationTurn],
    clock: &Clock,
) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let first_ts = &turns[0].timestamp;
    let last_ts = &turns[turns.len() - 1].timestamp;
    let logger = ActivityLogger::with_clock_arc(anima_dir, clock.clone());
    let types = activity_types();
    let entries = logger.recent(1, 30, Some(&types), None);
    let mut session_entries = Vec::new();
    for entry in entries {
        if first_ts.as_str() <= entry.ts.as_str() && entry.ts.as_str() <= last_ts.as_str() {
            session_entries.push(entry);
        }
    }
    if session_entries.is_empty() {
        return String::new();
    }
    let mut lines = vec![t("conversation.activity_context_header", &[])];
    for entry in session_entries {
        let text = if !entry.summary.is_empty() {
            entry.summary.clone()
        } else {
            let fallback = if !entry.content.is_empty() {
                entry.content.clone()
            } else {
                entry.summary.clone()
            };
            truncate_chars(&fallback, 100)
        };
        lines.push(format!("- [{}] {text}", entry.r#type));
    }
    lines.join("\n")
}

pub async fn summarize_session_with_state(
    turns: &[ConversationTurn],
    activity_context: &str,
    anima_dir: &Path,
    helper: &HelperLlm,
) -> Result<String> {
    let conversation_text = format_turns_for_compression(turns);
    let system = prompt("memory/session_summary", &[]).unwrap_or_default();
    let mut user_content = conversation_text;
    if !activity_context.is_empty() {
        user_content.push_str(&format!("\n\n{activity_context}"));
    }
    (helper)(HelperCall {
        role: "episode_summary".to_string(),
        anima_dir: anima_dir.to_path_buf(),
        system,
        user: user_content,
        max_tokens: 1000,
    })
    .await
}

fn fancy(pattern: &str) -> &'static Regex {
    static CACHE: OnceLock<std::sync::Mutex<Vec<(&'static str, &'static Regex)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let mut guard = cache.lock().expect("regex cache");
    if let Some((_, re)) = guard.iter().find(|(p, _)| *p == pattern) {
        return re;
    }
    let re: &'static Regex = Box::leak(Box::new(Regex::new(pattern).expect("valid regex")));
    let key: &'static str = Box::leak(pattern.to_string().into_boxed_str());
    guard.push((key, re));
    re
}

fn search_capture(pattern: &str, text: &str) -> Option<String> {
    let re = fancy(pattern);
    let caps = re.captures(text).ok()??;
    caps.get(1).map(|m| m.as_str().to_string())
}

fn collect_list(pattern: &str, text: &str) -> Vec<String> {
    let Some(body) = search_capture(pattern, text) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for line in body.trim().lines() {
        let item = line
            .trim()
            .trim_start_matches(['-', ' '])
            .trim()
            .to_string();
        if item.is_empty() {
            continue;
        }
        if matches!(
            item.as_str(),
            "なし" | "none" | "None" | "(なし)" | "(none)" | "(없음)"
        ) {
            continue;
        }
        items.push(item);
    }
    items
}

pub fn parse_session_summary(raw: &str) -> ParsedSessionSummary {
    let episode_pattern = r"(?s)##\s*(?:エピソード要約|Episode Summary)\s*\n(.+?)(?=##\s*(?:ステート変更|State Changes)|\z)";
    let episode_body = match search_capture(episode_pattern, raw) {
        Some(body) => body.trim().to_string(),
        None => raw.trim().to_string(),
    };

    let lines: Vec<&str> = episode_body.lines().collect();
    let title = if let Some(first) = lines.first() {
        truncate_chars(first, 50)
    } else {
        t("conversation.title_fallback", &[])
    };
    let body = if lines.len() > 1 {
        lines[1..].join("\n").trim().to_string()
    } else {
        episode_body.clone()
    };

    let state_pattern = r"(?s)##\s*(?:ステート変更|State Changes)\s*\n(.+)";
    let state_text = search_capture(state_pattern, raw);

    let mut resolved_items: Vec<String> = Vec::new();
    let mut new_tasks: Vec<String> = Vec::new();
    let mut current_status = String::new();
    if let Some(state_text) = state_text {
        let resolved_pattern = r"(?s)###\s*(?:解決済み|Resolved)\s*\n(.+?)(?=###|\z)";
        resolved_items = collect_list(resolved_pattern, &state_text);
        let tasks_pattern = r"(?s)###\s*(?:新規タスク|New Tasks)\s*\n(.+?)(?=###|\z)";
        new_tasks = collect_list(tasks_pattern, &state_text);
        let status_pattern = r"(?s)###\s*(?:現在の状態|Current State)\s*\n(.+?)(?=###|\z)";
        if let Some(status) = search_capture(status_pattern, &state_text) {
            current_status = status.trim().to_string();
        }
    }
    let has_state_changes =
        !resolved_items.is_empty() || !new_tasks.is_empty() || !current_status.is_empty();
    ParsedSessionSummary {
        title,
        episode_body: body,
        resolved_items,
        new_tasks,
        current_status,
        has_state_changes,
    }
}

pub fn normalize_current_status(status: &str) -> String {
    let value = status.trim();
    if matches!(value.to_lowercase().as_str(), "idle" | "status: idle") {
        "status: idle".to_string()
    } else {
        value.to_string()
    }
}

pub fn maybe_update_idle_current_state(anima_dir: &Path, current_status: &str) {
    let new_status = normalize_current_status(current_status);
    if new_status.is_empty() {
        return;
    }
    let current_state = read_current_state(anima_dir).trim().to_string();
    if matches!(
        current_state.to_lowercase().as_str(),
        "" | "idle" | "status: idle"
    ) {
        let _ = update_current_state(anima_dir, &new_status);
    }
}

/// v1 `finalize_session`. `state` is mutated in place and `save_fn` persists it.
pub async fn finalize_session(
    anima_dir: &Path,
    state: &mut ConversationState,
    save_fn: &(dyn Fn(&ConversationState) -> Result<()> + Sync),
    min_turns: usize,
    helper: &HelperLlm,
    data_dir: &Path,
    clock: &Clock,
) -> bool {
    let len = state.turns.len();
    let cursor = state.last_finalized_turn_index.max(0) as usize;
    let start = cursor.min(len);
    let new_turns = state.turns[start..].to_vec();
    if new_turns.len() < min_turns {
        return false;
    }

    let activity_context = gather_activity_context(anima_dir, &new_turns, clock);
    let raw_summary = match summarize_session_with_state(
        &new_turns,
        &activity_context,
        anima_dir,
        helper,
    )
    .await
    {
        Ok(summary) => summary,
        Err(_) => return false,
    };
    if raw_summary.trim().is_empty() {
        return false;
    }
    let parsed = parse_session_summary(&raw_summary);

    let now = clock();
    let time_str = now.format("%H:%M").to_string();
    let episode_entry = format!(
        "## {time_str} — {}\n\n{}\n",
        parsed.title, parsed.episode_body
    );
    let date = now.date_naive().format("%Y-%m-%d").to_string();
    let _ = crate::rt::state::append_episode(anima_dir, &date, &episode_entry);

    let retained_end = (state.last_finalized_turn_index.max(0) as usize).min(state.turns.len());
    let retained_turns = state.turns[..retained_end].to_vec();
    state.last_finalized_turn_index = state.turns.len() as i64;
    let advanced_index = state.last_finalized_turn_index;
    let _ = save_fn(state);

    if !parsed.resolved_items.is_empty() {
        record_resolutions(anima_dir, data_dir, &parsed.resolved_items, clock);
    }

    let mut session_summary = parsed.episode_body.trim().to_string();
    if !parsed.title.is_empty() && !session_summary.starts_with(&parsed.title) {
        session_summary = format!("{}\n\n{}", parsed.title, session_summary);
    }

    let previous_summary = state.compressed_summary.clone();
    let previous_turn_count = state.compressed_turn_count;
    let previous_turns = state.turns.clone();
    let merged_summary =
        merge_compressed_history(&previous_summary, &session_summary, Some(&retained_turns));
    state.compressed_summary = merged_summary;
    state.turns.clear();
    state.last_finalized_turn_index = 0;
    state.compressed_turn_count += advanced_index;
    if save_fn(state).is_err() {
        state.compressed_summary = previous_summary;
        state.turns = previous_turns;
        state.last_finalized_turn_index = advanced_index;
        state.compressed_turn_count = previous_turn_count;
    }

    if !parsed.current_status.is_empty() {
        maybe_update_idle_current_state(anima_dir, &parsed.current_status);
    }
    true
}

pub async fn finalize_if_session_ended(
    lock: &tokio::sync::Mutex<()>,
    anima_dir: &Path,
    state: &mut ConversationState,
    save_fn: &(dyn Fn(&ConversationState) -> Result<()> + Sync),
    helper: &HelperLlm,
    data_dir: &Path,
    clock: &Clock,
) -> Result<bool> {
    let _guard = lock.lock().await;
    if state.turns.is_empty() {
        return Ok(false);
    }
    if state.last_finalized_turn_index > state.turns.len() as i64 {
        state.last_finalized_turn_index = state.turns.len() as i64;
        save_fn(state)?;
    }
    let last_ts = parse_iso_aware(&state.turns[state.turns.len() - 1].timestamp)
        .ok_or_else(|| anyhow!("invalid conversation turn timestamp"))?;
    let idle_seconds = (clock() - last_ts).num_milliseconds() as f64 / 1000.0;
    let is_idle = idle_seconds >= (SESSION_GAP_MINUTES * 60) as f64;
    let start = (state.last_finalized_turn_index.max(0) as usize).min(state.turns.len());
    let new_turns_len = state.turns.len() - start;
    if new_turns_len == 0 || !is_idle {
        return Ok(false);
    }
    Ok(finalize_session(anima_dir, state, save_fn, 3, helper, data_dir, clock).await)
}
