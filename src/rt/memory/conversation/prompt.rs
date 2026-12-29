//! Prompt building for conversation memory, ported from v1
//! `core/memory/conversation/prompt.py` (and chat notification draining).

use super::models::{
    ConversationState, MAX_DISPLAY_TURNS, MAX_HUMAN_CHARS_IN_HISTORY, MAX_RENDERED_TOOL_RECORDS,
    MAX_RESPONSE_CHARS_IN_HISTORY, sanitize_tool_id,
};
use crate::rt::assets::{prompt, t};
use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use std::fs;
use std::path::Path;

fn truncate_with_ellipsis(text: &str, limit: usize) -> String {
    if text.chars().count() > limit {
        format!("{}...", text.chars().take(limit).collect::<String>())
    } else {
        text.to_string()
    }
}

/// v1 `_format_history`: the prompt-injection history block.
pub fn format_history(state: &ConversationState) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !state.compressed_summary.is_empty() {
        let count = state.compressed_turn_count.to_string();
        let header = t("conversation.history_summary_header", &[("count", &count)]);
        parts.push(format!("{header}\n\n{}", state.compressed_summary));
    }
    if !state.turns.is_empty() {
        let start = state.turns.len().saturating_sub(MAX_DISPLAY_TURNS);
        let mut turn_lines = Vec::new();
        for turn in &state.turns[start..] {
            // Goal turns are internal briefs persisted for their own thread; they are
            // marked role "goal" and never quoted back as a human's history.
            if turn.role == "goal" {
                continue;
            }
            let ts: String = if turn.timestamp.chars().count() >= 16 {
                turn.timestamp.chars().skip(11).take(5).collect()
            } else {
                turn.timestamp.clone()
            };
            let role_label = if turn.role == "assistant" {
                t("conversation.role_you", &[])
            } else {
                turn.role.clone()
            };
            let mut display = if turn.role == "assistant" {
                truncate_with_ellipsis(&turn.content, MAX_RESPONSE_CHARS_IN_HISTORY)
            } else {
                truncate_with_ellipsis(&turn.content, MAX_HUMAN_CHARS_IN_HISTORY)
            };
            if turn.role == "assistant" && !turn.tool_records.is_empty() {
                let tool_names = turn
                    .tool_records
                    .iter()
                    .map(|record| record.tool_name.as_str())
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

/// v1 `build_chat_prompt`.
pub fn build_chat_prompt(
    state: &ConversationState,
    content: &str,
    from_person: &str,
) -> Result<String> {
    let history_block = format_history(state);
    if !history_block.is_empty() {
        prompt(
            "chat_message_with_history",
            &[
                ("conversation_history", &history_block),
                ("from_person", from_person),
                ("content", content),
            ],
        )
        .ok_or_else(|| anyhow!("missing chat_message_with_history template"))
    } else {
        prompt(
            "chat_message",
            &[("from_person", from_person), ("content", content)],
        )
        .ok_or_else(|| anyhow!("missing chat_message template"))
    }
}

/// v1 `build_structured_messages(..., fmt="openai")`.
pub fn build_structured_messages(state: &ConversationState, content: &str) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::new();
    if !state.compressed_summary.is_empty() {
        let count = state.compressed_turn_count.to_string();
        let label = t("conversation.summary_label", &[("count", &count)]);
        messages.push(json_message(
            "user",
            Value::String(format!("{label}\n\n{}", state.compressed_summary)),
        ));
        messages.push(json_message(
            "assistant",
            Value::String(t("conversation.summary_ack", &[])),
        ));
    }

    let mut rendered_tool_count = 0usize;
    let start = state.turns.len().saturating_sub(MAX_DISPLAY_TURNS);
    for turn in &state.turns[start..] {
        if turn.role == "human" {
            let display = truncate_with_ellipsis(&turn.content, MAX_HUMAN_CHARS_IN_HISTORY);
            messages.push(json_message("user", Value::String(display)));
        } else if turn.role == "assistant" {
            let display = truncate_with_ellipsis(&turn.content, MAX_RESPONSE_CHARS_IN_HISTORY);
            let has_tools =
                !turn.tool_records.is_empty() && rendered_tool_count < MAX_RENDERED_TOOL_RECORDS;
            if has_tools {
                let mut tool_calls: Vec<Value> = Vec::new();
                let mut used_records = 0usize;
                for record in &turn.tool_records {
                    if rendered_tool_count >= MAX_RENDERED_TOOL_RECORDS {
                        break;
                    }
                    let raw_id = if record.tool_id.is_empty() {
                        format!("hist_{rendered_tool_count}")
                    } else {
                        record.tool_id.clone()
                    };
                    let id = sanitize_tool_id(&raw_id);
                    let summary_json = serde_json::to_string(&record.input_summary)
                        .unwrap_or_else(|_| "\"\"".into());
                    let arguments = format!("{{\"_summary\": {summary_json}}}");
                    let mut call = Map::new();
                    call.insert("id".into(), Value::String(id.clone()));
                    call.insert("type".into(), Value::String("function".into()));
                    let mut function = Map::new();
                    function.insert("name".into(), Value::String(record.tool_name.clone()));
                    function.insert("arguments".into(), Value::String(arguments));
                    call.insert("function".into(), Value::Object(function));
                    tool_calls.push(Value::Object(call));
                    rendered_tool_count += 1;
                    used_records += 1;
                }
                let mut assistant = Map::new();
                assistant.insert("role".into(), Value::String("assistant".into()));
                assistant.insert("content".into(), Value::Null);
                assistant.insert("tool_calls".into(), Value::Array(tool_calls.clone()));
                messages.push(Value::Object(assistant));
                for (i, tc) in tool_calls.iter().enumerate() {
                    let result_text = if i < used_records {
                        turn.tool_records
                            .get(i)
                            .map(|r| r.result_summary.as_str())
                            .unwrap_or("")
                    } else {
                        ""
                    };
                    let content_text = if result_text.is_empty() {
                        "(completed)".to_string()
                    } else {
                        result_text.to_string()
                    };
                    let mut tool = Map::new();
                    tool.insert("role".into(), Value::String("tool".into()));
                    tool.insert(
                        "tool_call_id".into(),
                        tc.get("id").cloned().unwrap_or(Value::Null),
                    );
                    tool.insert("content".into(), Value::String(content_text));
                    messages.push(Value::Object(tool));
                }
            } else {
                messages.push(json_message("assistant", Value::String(display)));
            }
        }
    }

    messages.push(json_message("user", Value::String(content.to_string())));
    messages
}

fn json_message(role: &str, content: Value) -> Value {
    let mut map = Map::new();
    map.insert("role".into(), Value::String(role.to_string()));
    map.insert("content".into(), content);
    Value::Object(map)
}

/// v1 StateWriter `consume_background_notifications("chat")`: sorted `.md`,
/// excluding cron_health_/cron_guard_/token_budget_, deleted after reading.
pub fn consume_chat_notifications(anima_dir: &Path) -> Vec<String> {
    let dir = anima_dir.join("state").join("background_notifications");
    if !dir.is_dir() {
        return Vec::new();
    }
    let excluded = ["cron_health_", "cron_guard_", "token_budget_"];
    let mut paths: Vec<std::path::PathBuf> = match fs::read_dir(&dir) {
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

/// v1 `_build_chat_background_notification_context_async`.
pub fn background_notification_context(anima_dir: &Path) -> Option<String> {
    let notifications = consume_chat_notifications(anima_dir);
    if notifications.is_empty() {
        return None;
    }
    prompt("fragments/bg_task_notification", &[])
        .map(|header| format!("{header}\n\n{}", notifications.join("\n\n")))
}
