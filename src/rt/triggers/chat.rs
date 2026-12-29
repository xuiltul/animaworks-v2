//! Port of v1 chat prompt rendering (`core/memory/conversation/prompt.py`,
//! `core/anima/messaging.py:860-950`).

use super::inbox::Env;
use crate::rt::assets::{prompt, t};
use crate::rt::prompt_inputs::fsutil::py_str;
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

const MAX_DISPLAY_TURNS: usize = 15;
const MAX_HUMAN_CHARS_IN_HISTORY: usize = 800;
const MAX_RESPONSE_CHARS_IN_HISTORY: usize = 2500;

/// Format `state/conversation.json` like v1 `_format_history` for prompt injection.
pub fn chat_history(env: &Env<'_>) -> String {
    let path = env.anima_dir.join("state").join("conversation.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return String::new();
    };
    let Ok(state) = serde_json::from_str::<Value>(&raw) else {
        return String::new();
    };
    format_history(&state)
}

fn format_history(state: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();

    let compressed_summary = state
        .get("compressed_summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !compressed_summary.is_empty() {
        let count = state
            .get("compressed_turn_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .to_string();
        let header = t("conversation.history_summary_header", &[("count", &count)]);
        parts.push(format!("{header}\n\n{compressed_summary}"));
    }

    let turns = state
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !turns.is_empty() {
        let start = turns.len().saturating_sub(MAX_DISPLAY_TURNS);
        let mut turn_lines: Vec<String> = Vec::new();
        for turn in &turns[start..] {
            let role = turn.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "goal" {
                continue;
            }
            let content = turn.get("content").and_then(Value::as_str).unwrap_or("");
            let timestamp = turn.get("timestamp").and_then(Value::as_str).unwrap_or("");
            let ts: String = if timestamp.chars().count() >= 16 {
                timestamp.chars().skip(11).take(5).collect()
            } else {
                timestamp.to_string()
            };
            let role_label = if role == "assistant" {
                t("conversation.role_you", &[])
            } else {
                role.to_string()
            };
            let mut display = content.to_string();
            let char_count = display.chars().count();
            if role == "assistant" && char_count > MAX_RESPONSE_CHARS_IN_HISTORY {
                display = format!(
                    "{}...",
                    display
                        .chars()
                        .take(MAX_RESPONSE_CHARS_IN_HISTORY)
                        .collect::<String>()
                );
            } else if role != "assistant" && char_count > MAX_HUMAN_CHARS_IN_HISTORY {
                display = format!(
                    "{}...",
                    display
                        .chars()
                        .take(MAX_HUMAN_CHARS_IN_HISTORY)
                        .collect::<String>()
                );
            }
            if role == "assistant"
                && let Some(records) = turn
                    .get("tool_records")
                    .and_then(Value::as_array)
                    .filter(|records| !records.is_empty())
            {
                let tool_names = records
                    .iter()
                    .map(|record| record.get("tool_name").map(py_str).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(", ");
                display.push('\n');
                display.push_str(&t(
                    "conversation.tools_executed",
                    &[("tool_names", &tool_names)],
                ));
            }
            turn_lines.push(format!("**[{ts}] {role_label}:**\n{display}"));
        }
        let joined = turn_lines.join("\n\n");
        if parts.is_empty() {
            parts.push(joined);
        } else {
            let header = t("conversation.recent_conversation_header", &[]);
            parts.push(format!("{header}\n\n{joined}"));
        }
    }

    parts.join("\n\n---\n\n")
}

fn consume_chat_notifications(env: &Env<'_>) -> Vec<String> {
    let dir = env.anima_dir.join("state").join("background_notifications");
    if !dir.is_dir() {
        return Vec::new();
    }
    let excluded = ["cron_health_", "cron_guard_", "token_budget_"];
    let mut paths: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| {
                        name.ends_with(".md")
                            && !excluded.iter().any(|prefix| name.starts_with(prefix))
                    })
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return Vec::new(),
    };
    paths.sort();
    let mut notifications = Vec::new();
    for path in paths {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if fs::remove_file(&path).is_err() {
            continue;
        }
        notifications.push(content);
    }
    notifications
}

/// Build the chat user prompt, using the history template when a non-empty
/// preformatted history block is supplied, and prepend consumed background
/// task notifications exactly as v1 messaging does.
pub fn chat_prompt(
    env: &Env<'_>,
    from_person: &str,
    content: &str,
    history: Option<&str>,
) -> Result<String> {
    let base = match history {
        Some(history) if !history.is_empty() => prompt(
            "chat_message_with_history",
            &[
                ("conversation_history", history),
                ("from_person", from_person),
                ("content", content),
            ],
        )
        .ok_or_else(|| anyhow!("missing chat_message_with_history template"))?,
        _ => prompt(
            "chat_message",
            &[("from_person", from_person), ("content", content)],
        )
        .ok_or_else(|| anyhow!("missing chat_message template"))?,
    };
    let notifications = consume_chat_notifications(env);
    if notifications.is_empty() {
        return Ok(base);
    }
    let header = prompt("fragments/bg_task_notification", &[])
        .ok_or_else(|| anyhow!("missing fragments/bg_task_notification template"))?;
    Ok(format!(
        "{header}\n\n{}\n\n{base}",
        notifications.join("\n\n")
    ))
}
