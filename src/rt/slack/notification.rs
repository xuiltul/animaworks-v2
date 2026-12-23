//! Slack thread replies to `call_human` notifications (v1 reply_routing.py).

use serde_json::Value;
use std::sync::OnceLock;

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::config::Config;
use crate::rt::messenger::{ExternalReceive, Messenger};

use super::client::SlackClient;
use super::human;
use super::inbound::SlackInboundState;
use super::text::{cache_user_name, cached_user_name, event_str, resolve_slack_mentions};

const MAX_REPLY_LENGTH: usize = 4000;
const THREAD_CTX_SUMMARY_LIMIT: usize = 150;

fn bold_re() -> &'static fancy_regex::Regex {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    RE.get_or_init(|| fancy_regex::Regex::new(r"(?<!\w)\*([^*]+)\*(?!\w)").expect("bold regex"))
}
fn italic_re() -> &'static fancy_regex::Regex {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    RE.get_or_init(|| fancy_regex::Regex::new(r"(?<!\w)_([^_]+)_(?!\w)").expect("italic regex"))
}
fn strike_re() -> &'static fancy_regex::Regex {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    RE.get_or_init(|| fancy_regex::Regex::new(r"(?<!\w)~([^~]+)~(?!\w)").expect("strike regex"))
}
fn code_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"`([^`]+)`").expect("code regex"))
}

/// v1 `sanitize_slack_reply`.
pub async fn sanitize_slack_reply(state: &SlackInboundState, text: &str) -> String {
    let cleaned = resolve_slack_mentions(state, text, "").await;
    let cleaned = bold_re().replace_all(&cleaned, "${1}");
    let cleaned = italic_re().replace_all(&cleaned, "${1}");
    let cleaned = strike_re().replace_all(&cleaned, "${1}");
    let cleaned = code_re().replace_all(&cleaned, "$1");
    let trimmed = cleaned.trim();
    trimmed.chars().take(MAX_REPLY_LENGTH).collect()
}

pub(crate) fn notification_context(target: &str, notification_text: &str) -> String {
    let replaced = notification_text.replace('\n', " ");
    let summary: String = replaced.chars().take(THREAD_CTX_SUMMARY_LIMIT).collect();
    if summary.is_empty() {
        return String::new();
    }
    format!(
        "[Thread context — this is a reply to a call_human notification]\n  {target}: {summary}\n[/Thread context]\n\n"
    )
}

async fn fetch_thread_context_for_reply(
    state: &SlackInboundState,
    token: &str,
    channel_id: &str,
    thread_ts: &str,
) -> String {
    if token.is_empty() || thread_ts.is_empty() {
        return String::new();
    }
    let client = SlackClient::new(state, token);
    let replies = match client.thread_replies(channel_id, thread_ts).await {
        Ok(replies) => replies,
        Err(_) => return String::new(),
    };
    if replies.len() <= 1 {
        return String::new();
    }
    let parent = &replies[0];
    let parent_user = parent
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let parent_text_raw = parent
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\n', " ");
    let parent_text_short: String = parent_text_raw.chars().take(150).collect();
    if cached_user_name(state, parent_user).is_none() {
        let display = client.resolve_user_name(parent_user).await;
        cache_user_name(state, parent_user, &display);
    }
    let parent_display = cached_user_name(state, parent_user)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| parent_user.to_string());
    let parent_text = resolve_slack_mentions(state, &parent_text_short, token).await;
    let reply_count = replies.len() - 1;
    [
        "[Thread context — this message is a reply in a Slack thread]".to_string(),
        format!("  @{parent_display}: {parent_text}"),
        format!("  ({reply_count} replies in thread)"),
        "[/Thread context]".to_string(),
        String::new(),
    ]
    .join("\n")
}

fn mapping_lookup(state: &SlackInboundState, thread_ts: &str) -> Option<Value> {
    let path = state.data_dir().join("run").join("notification_map.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let entry = data.get(thread_ts)?;
    // v1 `lookup_notification_mapping` indexes `entry["anima"]` and
    // `entry["channel"]`; malformed entries raise and the handler falls through.
    if !entry.get("anima").is_some_and(Value::is_string)
        || !entry.get("channel").is_some_and(Value::is_string)
    {
        return None;
    }
    Some(entry.clone())
}

fn entry_string(entry: &Value, key: &str) -> String {
    entry
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Result of v1 `route_thread_reply` routing for one Slack event.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ThreadReplyRoute {
    pub routed: bool,
    pub message_id: Option<String>,
}

/// v1 `route_thread_reply`: routed=true when the event was consumed by notification routing.
pub async fn route_thread_reply(
    state: &SlackInboundState,
    config: &Config,
    token: &str,
    event: &Value,
) -> ThreadReplyRoute {
    let thread_ts = event_str(event, "thread_ts");
    if thread_ts.is_empty() {
        return ThreadReplyRoute::default();
    }
    let Some(mapping) = mapping_lookup(state, &thread_ts) else {
        return ThreadReplyRoute::default();
    };
    let anima_target = entry_string(&mapping, "anima");
    let callback_id = entry_string(&mapping, "callback_id").trim().to_string();
    let notification_key = entry_string(&mapping, "notification_key")
        .trim()
        .to_string();
    let user_id = event_str(event, "user");
    let actor = cached_user_name(state, &user_id)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| user_id.clone());

    // SL1 does not own interactive payload resolution; when no interactive
    // router request exists v1 falls through to a normal free-form reply.
    let _ = &callback_id;

    let text = sanitize_slack_reply(state, &event_str(event, "text")).await;
    if text.is_empty() {
        return ThreadReplyRoute::default();
    }
    let channel_id = event_str(event, "channel");
    let mut thread_ctx = String::new();
    if !token.is_empty() && !channel_id.is_empty() {
        thread_ctx = fetch_thread_context_for_reply(state, token, &channel_id, &thread_ts).await;
    }
    if thread_ctx.is_empty() {
        let notification_text = entry_string(&mapping, "notification_text");
        if !notification_text.is_empty() {
            thread_ctx = notification_context(&anima_target, &notification_text);
        }
    }
    if anima_target.is_empty() {
        return ThreadReplyRoute {
            routed: true,
            message_id: None,
        };
    }
    let content = format!("{thread_ctx}{text}");
    let shared_dir = state.data_dir().join("shared");
    let message = match Messenger::with_clock_arc(&shared_dir, &anima_target, state.clock().clone())
    {
        Ok(messenger) => messenger
            .receive_external(ExternalReceive {
                content: &content,
                source: "slack",
                source_message_id: &event_str(event, "ts"),
                external_user_id: &user_id,
                external_channel_id: &channel_id,
                external_thread_ts: &thread_ts,
                intent: "question",
            })
            .ok()
            .flatten(),
        Err(_) => None,
    };
    let message_id = message.as_ref().map(|msg| msg.id.clone());
    if message.is_some() {
        let about =
            human::find_notified_for_notification(state, config, &notification_key, &callback_id);
        human::record_human_slack_thread(
            state,
            config,
            message.as_ref(),
            &anima_target,
            &text,
            &user_id,
            about.as_deref(),
        );
    }
    let anima_dir = state.data_dir().join("animas").join(&anima_target);
    let logger = ActivityLogger::with_clock_arc(&anima_dir, state.clock().clone());
    let mut meta = serde_json::Map::new();
    if !thread_ts.is_empty() {
        meta.insert("thread_ts".into(), Value::String(thread_ts));
    }
    if !callback_id.is_empty() {
        meta.insert("callback_id".into(), Value::String(callback_id));
    }
    let from_person = if !actor.is_empty() {
        actor
    } else if !user_id.is_empty() {
        user_id
    } else {
        "human".to_string()
    };
    let fields = ActivityFields {
        content: text,
        from_person,
        via: "slack".into(),
        ctx: Some("chat".into()),
        meta,
        safe: true,
        ..ActivityFields::default()
    };
    let _ = logger.log("human_reply", fields);
    ThreadReplyRoute {
        routed: true,
        message_id,
    }
}
