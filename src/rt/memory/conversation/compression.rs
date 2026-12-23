//! Conversation compression, ported from v1
//! `core/memory/conversation/compression.py`.

use super::models::{
    ConversationState, ConversationTurn, MAX_DISPLAY_TURNS, char_len, truncate_chars,
};
use super::{HelperCall, HelperLlm};
use crate::rt::assets::{prompt, t};
use crate::rt::config::ModelConfig;
use crate::rt::prompt::context::resolve_context_window_in;
use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const DETERMINISTIC_SUMMARY_MAX_CHARS: usize = 12_000;
pub const DETERMINISTIC_TURN_EXCERPT_CHARS: usize = 500;
pub const MAX_COMPRESSED_SUMMARY_CHARS: usize = 12_000;
pub const MAX_RETAINED_TURNS_EXCERPT_CHARS: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompressionResult {
    pub status: String,
    pub performed: bool,
    pub fallback_used: String,
    pub raw_turns_before: usize,
    pub raw_turns_after: usize,
    pub compressed_turns: usize,
    pub summary_chars: usize,
    pub error: String,
}

impl CompressionResult {
    fn skipped(status: &str, turns: usize) -> Self {
        Self {
            status: status.to_string(),
            performed: false,
            fallback_used: String::new(),
            raw_turns_before: turns,
            raw_turns_after: turns,
            compressed_turns: 0,
            summary_chars: 0,
            error: String::new(),
        }
    }
}

/// v1 `_call_llm`: the injectable helper stands in for
/// `one_shot_helper_completion`; `None` corresponds to an `Err`.
pub async fn call_llm(
    helper: &HelperLlm,
    anima_dir: &Path,
    system: &str,
    user_content: &str,
    max_tokens: usize,
) -> Result<String> {
    (helper)(HelperCall {
        role: "episode_summary".to_string(),
        anima_dir: anima_dir.to_path_buf(),
        system: system.to_string(),
        user: user_content.to_string(),
        max_tokens,
    })
    .await
}

pub fn format_turns_for_compression(turns: &[ConversationTurn]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        let role = if turn.role == "assistant" {
            t("conversation.role_you", &[])
        } else {
            turn.role.clone()
        };
        let mut text = format!("[{}] {}: {}", turn.timestamp, role, turn.content);
        if !turn.tool_records.is_empty() {
            let tools = turn
                .tool_records
                .iter()
                .map(|tr| tr.tool_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str("\n  ");
            text.push_str(&t("conversation.tools_used", &[("tools", &tools)]));
        }
        lines.push(text);
    }
    lines.join("\n\n")
}

pub async fn call_compression_llm(
    old_summary: &str,
    new_turns: &str,
    anima_dir: &Path,
    helper: &HelperLlm,
) -> Result<String> {
    let system = prompt("memory/conversation_compression", &[]).unwrap_or_default();
    let mut user_content = String::new();
    if !old_summary.is_empty() {
        user_content.push_str(&format!(
            "{}\n\n{}\n\n---\n\n",
            t("conversation.existing_summary_header", &[]),
            old_summary
        ));
    }
    user_content.push_str(&format!(
        "{}\n\n{}\n\n",
        t("conversation.new_turns_header", &[]),
        new_turns
    ));
    user_content.push_str(&t("conversation.integrate_instruction", &[]));
    call_llm(helper, anima_dir, &system, &user_content, 2000).await
}

/// v1 `_truncate_text`, preserving character counts.
pub fn truncate_text(text: &str, limit: i64) -> String {
    if limit <= 0 {
        return String::new();
    }
    let limit = limit as usize;
    if char_len(text) <= limit {
        return text.to_string();
    }
    let marker = " ...[truncated]";
    let marker_len = char_len(marker);
    if limit <= marker_len {
        return truncate_chars(text, limit);
    }
    let head = truncate_chars(text, limit - marker_len)
        .trim_end()
        .to_string();
    format!("{head}{marker}")
}

pub fn format_retained_turns_for_summary(turns: &[ConversationTurn]) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        let content = turn
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let excerpt = truncate_text(&content, DETERMINISTIC_TURN_EXCERPT_CHARS as i64);
        lines.push(format!("- [{}] {}: {}", turn.timestamp, turn.role, excerpt));
        if !turn.tool_records.is_empty() {
            let tools = turn
                .tool_records
                .iter()
                .take(5)
                .map(|tr| tr.tool_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  Tools: {tools}"));
        }
    }
    truncate_text(&lines.join("\n"), MAX_RETAINED_TURNS_EXCERPT_CHARS as i64)
}

pub fn merge_compressed_history(
    previous_summary: &str,
    session_summary: &str,
    retained_turns: Option<&[ConversationTurn]>,
) -> String {
    let current = truncate_text(session_summary.trim(), MAX_COMPRESSED_SUMMARY_CHARS as i64);
    let retained = format_retained_turns_for_summary(retained_turns.unwrap_or(&[]));
    let history = [previous_summary.trim().to_string(), retained]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let remaining = MAX_COMPRESSED_SUMMARY_CHARS as i64 - char_len(&current) as i64 - 2;
    if remaining <= 0 || history.is_empty() {
        return current;
    }
    let history_chars: Vec<char> = history.chars().collect();
    let start = if remaining as usize >= history_chars.len() {
        0
    } else {
        history_chars.len() - remaining as usize
    };
    let tail = history_chars[start..].iter().collect::<String>();
    [tail.trim_start().to_string(), current]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn build_deterministic_summary(old_summary: &str, turns: &[ConversationTurn]) -> String {
    let mut lines: Vec<String> = Vec::new();
    if !old_summary.trim().is_empty() {
        lines.push("## Previous summary".to_string());
        lines.push(truncate_text(
            old_summary.trim(),
            (DETERMINISTIC_SUMMARY_MAX_CHARS / 2) as i64,
        ));
        lines.push(String::new());
    }
    lines.push("## Deterministic compression fallback".to_string());
    lines.push(format!(
        "Compressed {} older turns because LLM compression was unavailable.",
        turns.len()
    ));
    lines.push(String::new());
    for turn in turns {
        let role = if turn.role.is_empty() {
            "unknown"
        } else {
            turn.role.as_str()
        };
        let content = turn
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let excerpt = truncate_text(&content, DETERMINISTIC_TURN_EXCERPT_CHARS as i64);
        lines.push(format!("- [{}] {role}: {excerpt}", turn.timestamp));
        if !turn.tool_records.is_empty() {
            let tools = turn
                .tool_records
                .iter()
                .take(5)
                .map(|tr| tr.tool_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("  Tools: {tools}"));
        }
    }
    let summary = lines.join("\n").trim().to_string();
    truncate_text(&summary, DETERMINISTIC_SUMMARY_MAX_CHARS as i64)
}

pub async fn generate_compression_summary(
    old_summary: &str,
    turn_text: &str,
    turns: &[ConversationTurn],
    model_config: &ModelConfig,
    anima_dir: &Path,
    helper: &HelperLlm,
) -> (String, String, String, String) {
    let _ = model_config;
    match call_compression_llm(old_summary, turn_text, anima_dir, helper).await {
        Ok(summary) if !summary.trim().is_empty() => (
            summary,
            "llm_primary".to_string(),
            String::new(),
            String::new(),
        ),
        Ok(_) => (
            build_deterministic_summary(old_summary, turns),
            "deterministic_fallback".to_string(),
            "deterministic".to_string(),
            "helper model returned empty summary".to_string(),
        ),
        Err(err) => (
            build_deterministic_summary(old_summary, turns),
            "deterministic_fallback".to_string(),
            "deterministic".to_string(),
            format!("helper model failed: RuntimeError: {err}"),
        ),
    }
}

pub fn needs_compression(
    state: &ConversationState,
    model_config: &ModelConfig,
    data_dir: &Path,
    load_context_window_overrides_fn: &(dyn Fn() -> Option<BTreeMap<String, i64>> + Send + Sync),
) -> bool {
    if state.turns.len() < 4 {
        return false;
    }
    let overrides = load_context_window_overrides_fn();
    let window = resolve_context_window_in(data_dir, &model_config.model, overrides.as_ref());
    let configured = model_config.conversation_history_threshold;
    let effective_threshold = if window < 64_000 {
        let auto_threshold = (window as f64 / 64_000.0 * 0.30).max(0.10);
        configured.min(auto_threshold)
    } else {
        configured
    };
    let threshold_tokens = (window as f64 * effective_threshold) as i64;
    state.total_token_estimate() > threshold_tokens
}

pub async fn compress(
    state: &mut ConversationState,
    model_config: &ModelConfig,
    save_fn: &(dyn Fn(&ConversationState) -> Result<()> + Send + Sync),
    anima_name: &str,
    anima_dir: &Path,
    helper: &HelperLlm,
) -> Result<CompressionResult> {
    let raw_turns_before = state.turns.len();
    if state.turns.len() < 4 {
        return Ok(CompressionResult::skipped(
            "skipped_too_few_turns",
            raw_turns_before,
        ));
    }
    let keep_count = MAX_DISPLAY_TURNS.min(state.turns.len() - 1);
    let split_at = state.turns.len() - keep_count;
    let to_compress = state.turns[..split_at].to_vec();
    let to_keep = state.turns[split_at..].to_vec();

    let old_summary = state.compressed_summary.clone();
    let turn_text = format_turns_for_compression(&to_compress);
    let (summary, status, fallback_used, error) = generate_compression_summary(
        &old_summary,
        &turn_text,
        &to_compress,
        model_config,
        anima_dir,
        helper,
    )
    .await;

    let removed_count = to_compress.len();
    state.turns = to_keep;
    state.compressed_summary = summary.clone();
    state.compressed_turn_count += removed_count as i64;
    if state.last_finalized_turn_index > 0 {
        state.last_finalized_turn_index =
            (state.last_finalized_turn_index - removed_count as i64).max(0);
    }
    save_fn(state)?;
    let _ = anima_name;
    Ok(CompressionResult {
        status,
        performed: true,
        fallback_used,
        raw_turns_before,
        raw_turns_after: state.turns.len(),
        compressed_turns: removed_count,
        summary_chars: char_len(&summary),
        error,
    })
}

pub async fn compress_if_needed_detailed(
    state: &mut ConversationState,
    model_config: &ModelConfig,
    data_dir: &Path,
    load_context_window_overrides_fn: &(dyn Fn() -> Option<BTreeMap<String, i64>> + Send + Sync),
    save_fn: &(dyn Fn(&ConversationState) -> Result<()> + Send + Sync),
    anima_dir: &Path,
    helper: &HelperLlm,
) -> Result<CompressionResult> {
    if !needs_compression(
        state,
        model_config,
        data_dir,
        load_context_window_overrides_fn,
    ) {
        return Ok(CompressionResult::skipped(
            "skipped_no_compression_needed",
            state.turns.len(),
        ));
    }
    compress(state, model_config, save_fn, "", anima_dir, helper).await
}

pub async fn compress_if_needed(
    state: &mut ConversationState,
    model_config: &ModelConfig,
    data_dir: &Path,
    load_context_window_overrides_fn: &(dyn Fn() -> Option<BTreeMap<String, i64>> + Send + Sync),
    save_fn: &(dyn Fn(&ConversationState) -> Result<()> + Send + Sync),
    anima_dir: &Path,
    helper: &HelperLlm,
) -> Result<bool> {
    Ok(compress_if_needed_detailed(
        state,
        model_config,
        data_dir,
        load_context_window_overrides_fn,
        save_fn,
        anima_dir,
        helper,
    )
    .await?
    .performed)
}
