//! Event-scoped priming context engine (`core/memory/priming/engine.py`).

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::config::load_config;
use crate::rt::paths;
use crate::rt::prompt::priming::channel_a::channel_a_sender_profile;
use crate::rt::prompt::priming::channel_e::{channel_e_pending_task_items, render_task_notices};
use crate::rt::prompt::priming::items::{render_items, select_within_budget};
use crate::rt::prompt::priming::outbound::{
    collect_pending_human_notifications, collect_recent_outbound,
};
use crate::rt::prompt::priming::result::EventContext;
use crate::rt::prompt::priming::utils::{truncate_head, truncate_tail};

const BUDGET_PENDING_TASKS: usize = 500;
const BUDGET_RECENT_OUTBOUND: usize = 250;

/// v1 `core/memory/priming/engine.py:24` `_is_human_sender`.
fn is_human_sender(anima_dir: &Path, sender_name: &str) -> bool {
    let name = sender_name.trim();
    if name.is_empty() || name == "goal" {
        return false;
    }
    let candidate = anima_dir.parent().unwrap_or(Path::new("")).join(name);
    match fs::metadata(candidate) {
        Ok(meta) => !meta.is_dir(),
        Err(_) => true,
    }
}

/// v1 `core/execution/session/session_types.py:25` `resolve_runtime_session_type`.
pub(crate) fn resolve_runtime_session_type(trigger: &str) -> &'static str {
    if trigger.is_empty()
        || trigger.starts_with("chat")
        || trigger.starts_with("message")
        || trigger.starts_with("goal:") {
        return "chat";
    }
    if trigger == "inbox" || trigger.starts_with("inbox:") {
        return "inbox";
    }
    if trigger == "heartbeat" || trigger.starts_with("heartbeat:") {
        return "heartbeat";
    }
    if trigger.starts_with("cron:") {
        return "cron";
    }
    if trigger.starts_with("task:") {
        return "task";
    }
    if matches!(trigger, "manual" | "bootstrap" | "greet:user") {
        return "chat";
    }
    "task"
}

/// Collect event-scoped context using an explicit data directory.
pub fn collect_event_context_with_data_dir(
    data_dir: &Path,
    anima_dir: &Path,
    sender_name: &str,
    channel: &str,
    max_tokens: Option<i64>,
    now: DateTime<FixedOffset>,
) -> EventContext {
    let priming = load_config(Some(data_dir))
        .map(|config| config.priming)
        .unwrap_or_default();
    let token_budget = max_tokens.unwrap_or(priming.max_tokens);
    let absolute_now = now;

    let pending_human_notifications = if channel == "chat" || channel == "heartbeat" {
        collect_pending_human_notifications(data_dir, anima_dir, channel, absolute_now)
    } else {
        String::new()
    };
    let recent_outbound = if channel == "heartbeat" || channel == "inbox" {
        collect_recent_outbound(anima_dir, absolute_now, 3)
    } else {
        String::new()
    };
    let sender_profile = if channel == "chat" && is_human_sender(anima_dir, sender_name) {
        channel_a_sender_profile(data_dir, anima_dir, sender_name).unwrap_or_default()
    } else {
        String::new()
    };

    let budget = token_budget.max(0) as usize;
    let pending_tasks_budget = budget.min(BUDGET_PENDING_TASKS);
    let pending_tasks = if channel == "heartbeat" {
        match channel_e_pending_task_items(anima_dir, absolute_now) {
            Ok(items) => render_task_notices(&select_within_budget(&items, pending_tasks_budget)),
            Err(_) => String::new(),
        }
    } else {
        truncate_head("", pending_tasks_budget)
    };

    let _ = render_items;
    let recent_outbound = truncate_tail(&recent_outbound, BUDGET_RECENT_OUTBOUND);
    EventContext {
        sender_profile,
        pending_tasks,
        recent_outbound,
        pending_human_notifications,
    }
}

/// Derive the data root from a standard `<data>/animas/<name>` anima dir.
fn data_dir_from_anima(anima_dir: &Path) -> PathBuf {
    let resolved = if let Ok(canon) = fs::canonicalize(anima_dir) {
        canon
    } else {
        anima_dir.to_path_buf()
    };
    let parent = resolved.parent().unwrap_or(Path::new(""));
    if parent.file_name().and_then(|n| n.to_str()) == Some("animas") {
        parent.parent().unwrap_or(parent).to_path_buf()
    } else {
        parent.to_path_buf()
    }
}

/// v1 `core/memory/priming/engine.py:39` `collect_event_context` (async there,
/// synchronous here), using the configured runtime data directory.
pub fn collect_event_context(
    anima_dir: &Path,
    sender_name: &str,
    channel: &str,
    now: DateTime<FixedOffset>,
) -> Result<EventContext> {
    let data_dir = data_dir_from_anima(anima_dir);
    Ok(collect_event_context_with_data_dir(
        &data_dir,
        anima_dir,
        sender_name,
        channel,
        None,
        now,
    ))
}

/// Runtime data root configured through `ANIMAWORKS_DATA_DIR`, matching v1
/// global `get_data_dir()` behavior when no explicit data dir is supplied.
pub fn configured_data_dir() -> PathBuf {
    paths::data_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn runtime_session_types_match_v1() {
        assert_eq!(resolve_runtime_session_type(""), "chat");
        assert_eq!(resolve_runtime_session_type("message:boss"), "chat");
        assert_eq!(resolve_runtime_session_type("chat"), "chat");
        assert_eq!(resolve_runtime_session_type("greet:user"), "chat");
        assert_eq!(resolve_runtime_session_type("inbox:boss"), "inbox");
        assert_eq!(resolve_runtime_session_type("heartbeat"), "heartbeat");
        assert_eq!(resolve_runtime_session_type("cron:daily"), "cron");
        assert_eq!(resolve_runtime_session_type("task:t1"), "task");
        assert_eq!(resolve_runtime_session_type("unknown"), "task");
    }

    #[test]
    fn human_sender_detects_sibling_anima() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/alpha");
        fs::create_dir_all(&anima).unwrap();
        fs::create_dir_all(dir.path().join("animas/bob")).unwrap();
        assert!(is_human_sender(&anima, "human"));
        assert!(!is_human_sender(&anima, "bob"));
        assert!(!is_human_sender(&anima, "  "));
    }

    #[test]
    fn chat_event_context_includes_sender_and_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let anima = data.join("animas/alpha");
        fs::create_dir_all(&anima).unwrap();
        fs::create_dir_all(data.join("shared/users/bob")).unwrap();
        fs::write(data.join("shared/users/bob/index.md"), "x").unwrap();
        let now = FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 12, 0, 0)
            .unwrap();
        let ctx = collect_event_context_with_data_dir(data, &anima, "bob", "chat", None, now);
        assert!(ctx.sender_profile.contains("shared/users/bob/index.md"));
        assert!(ctx.pending_tasks.is_empty());
    }
}
