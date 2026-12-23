//! Slack targeting text, annotations, markup and mention detection.

use crate::rt::assets::t;
use crate::rt::config::Config;
use fancy_regex::Regex as FancyRegex;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use super::client::SlackClient;
use super::inbound::SlackInboundState;

const CHANNEL_NAME_CACHE_MAX: usize = 200;
const USER_NAME_CACHE_MAX: usize = 500;
const PLAIN_MENTION_NAMES_TTL: f64 = 60.0;

fn mention_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<@(U[A-Z0-9]+)>").expect("mention regex"))
}

fn plain_mention_re() -> &'static FancyRegex {
    static RE: OnceLock<FancyRegex> = OnceLock::new();
    RE.get_or_init(|| {
        FancyRegex::new(r"(?<![A-Za-z0-9_.@])@([A-Za-z][A-Za-z0-9_-]{1,31})")
            .expect("plain mention regex")
    })
}

fn user_mention_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<@(U[A-Z0-9]+)>").expect("mention regex"))
}

fn channel_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<#(C[A-Z0-9]+)(?:\|([^>]*))?>").expect("channel ref regex"))
}

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<(https?://[^|>]+)(?:\|([^>]*))?>").expect("url regex"))
}

fn tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<([^>]+)>").expect("tag regex"))
}

/// v1 `_detect_slack_intent`: DMs and bot mentions are questions.
pub fn detect_slack_intent(text: &str, channel_id: &str, bot_user_id: &str) -> &'static str {
    if channel_id.starts_with('D') {
        return "question";
    }
    if !bot_user_id.is_empty() && text.contains(&format!("<@{bot_user_id}>")) {
        return "question";
    }
    ""
}

/// v1 `_detect_mention_intent`: bot or alias mentions are questions.
pub fn detect_mention_intent(
    text: &str,
    bot_user_id: &str,
    alias_user_ids: &BTreeSet<String>,
) -> &'static str {
    if !bot_user_id.is_empty() && text.contains(&format!("<@{bot_user_id}>")) {
        return "question";
    }
    for uid in alias_user_ids {
        if text.contains(&format!("<@{uid}>")) {
            return "question";
        }
    }
    ""
}

/// v1 `_mentions_registered_bot`, optionally excluding handler names.
pub fn mentions_registered_bot(
    text: &str,
    bot_user_ids: &IndexMap<String, String>,
    exclude_names: &[&str],
) -> bool {
    for (name, uid) in bot_user_ids {
        if exclude_names.contains(&name.as_str()) || uid.is_empty() {
            continue;
        }
        if text.contains(&format!("<@{uid}>")) {
            return true;
        }
    }
    false
}

/// v1 `_build_slack_annotation`.
pub fn build_slack_annotation(
    channel_id: &str,
    has_mention: bool,
    channel_name: &str,
    external_addressees: &[String],
) -> String {
    let ch_label = if channel_name.is_empty() {
        String::new()
    } else {
        format!(" #{channel_name}")
    };
    let mut parts = Vec::new();
    if channel_id.starts_with('D') {
        parts.push("[slack:DM]".to_string());
    } else if has_mention {
        parts.push(t(
            "slack.annotation.channel_mentioned",
            &[("channel", &ch_label)],
        ));
    } else {
        parts.push(t(
            "slack.annotation.channel_no_mention",
            &[("channel", &ch_label)],
        ));
    }
    if !external_addressees.is_empty() && !has_mention {
        let names = external_addressees
            .iter()
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(t(
            "slack.annotation.external_addressee",
            &[("names", &names)],
        ));
    }
    format!("{}\n", parts.join("\n"))
}

/// v1 `clean_slack_markup`.
pub fn clean_slack_markup(text: &str, cache: &IndexMap<String, String>) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = user_mention_re().replace_all(text, |caps: &regex::Captures| {
        let uid = &caps[1];
        match cache.get(uid) {
            Some(name) => format!("@{name}"),
            None => format!("@{uid}"),
        }
    });
    let text = channel_ref_re().replace_all(&text, |caps: &regex::Captures| {
        let channel_id = &caps[1];
        match caps.get(2).map(|m| m.as_str()).filter(|s| !s.is_empty()) {
            Some(name) => format!("#{name}"),
            None => format!("#{channel_id}"),
        }
    });
    let text = url_re().replace_all(&text, |caps: &regex::Captures| {
        let url = &caps[1];
        match caps.get(2).map(|m| m.as_str()).filter(|s| !s.is_empty()) {
            Some(label) => format!("{label} ({url})"),
            None => url.to_string(),
        }
    });
    let text = tag_re().replace_all(&text, "$1");
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

pub fn cache_user_name(state: &SlackInboundState, uid: &str, name: &str) {
    let mut cache = state.user_names.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= USER_NAME_CACHE_MAX && !cache.contains_key(uid) {
        cache.shift_remove_index(0);
    }
    cache.insert(uid.to_string(), name.to_string());
}

pub fn cached_user_name(state: &SlackInboundState, uid: &str) -> Option<String> {
    state
        .user_names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(uid)
        .cloned()
}

pub fn user_name_snapshot(state: &SlackInboundState) -> IndexMap<String, String> {
    state
        .user_names
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// v1 `resolve_slack_mentions`: resolve unknown `<@U...>` via users.info then clean markup.
pub async fn resolve_slack_mentions(state: &SlackInboundState, text: &str, token: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut unknown = BTreeSet::new();
    for caps in mention_re().captures_iter(text) {
        if let Some(m) = caps.get(1) {
            let uid = m.as_str();
            if cached_user_name(state, uid).is_none() {
                unknown.insert(uid.to_string());
            }
        }
    }
    if !unknown.is_empty() && !token.is_empty() {
        let client = SlackClient::new(state, token);
        for uid in unknown {
            let display = client.resolve_user_name(&uid).await;
            cache_user_name(state, &uid, &display);
        }
    }
    clean_slack_markup(text, &user_name_snapshot(state))
}

/// v1 `_resolve_channel_name` with bounded cache.
pub async fn resolve_channel_name(
    state: &SlackInboundState,
    token: &str,
    channel_id: &str,
) -> String {
    if token.is_empty() || channel_id.is_empty() || channel_id.starts_with('D') {
        return String::new();
    }
    {
        let cache = state
            .channel_names
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(name) = cache.get(channel_id) {
            return name.clone();
        }
    }
    let client = SlackClient::new(state, token);
    let name = match client.channel_name(channel_id).await {
        Some(name) => name,
        None => return String::new(),
    };
    let mut cache = state
        .channel_names
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= CHANNEL_NAME_CACHE_MAX && !cache.contains_key(channel_id) {
        cache.shift_remove_index(0);
    }
    cache.insert(channel_id.to_string(), name.clone());
    name
}

/// v1 `_detect_external_addressees`.
pub async fn detect_external_addressees(
    state: &SlackInboundState,
    raw_text: &str,
    bot_user_ids: &IndexMap<String, String>,
    alias_user_ids: &BTreeSet<String>,
    token: &str,
) -> Vec<String> {
    if raw_text.is_empty() {
        return Vec::new();
    }
    let mentioned: BTreeSet<String> = mention_re()
        .captures_iter(raw_text)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
        .collect();
    if mentioned.is_empty() {
        return Vec::new();
    }
    let mut known = alias_user_ids.clone();
    known.extend(bot_user_ids.values().filter(|uid| !uid.is_empty()).cloned());
    let external: Vec<String> = mentioned.difference(&known).cloned().collect();
    if external.is_empty() {
        return Vec::new();
    }
    let mut names = Vec::new();
    for uid in external {
        if let Some(cached) = cached_user_name(state, &uid)
            && !cached.is_empty()
        {
            names.push(cached);
            continue;
        }
        if !token.is_empty() {
            let client = SlackClient::new(state, token);
            let display = client.resolve_user_name(&uid).await;
            cache_user_name(state, &uid, &display);
            names.push(display);
        } else {
            names.push(uid);
        }
    }
    names
}

pub fn alias_user_ids(config: &Config) -> BTreeSet<String> {
    config
        .external_messaging
        .user_aliases
        .values()
        .filter(|alias| !alias.slack_user_id.is_empty())
        .map(|alias| alias.slack_user_id.clone())
        .collect()
}

fn read_anima_enabled(anima_dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(anima_dir.join("status.json")) else {
        return true;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    match map.get("enabled") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(Value::Null) => false,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

/// v1 `_known_anima_names`, cached for 60s by injected monotonic clock.
pub fn known_anima_names(state: &SlackInboundState) -> Vec<String> {
    let now = state.monotonic_secs();
    {
        let cache = state
            .plain_anima_names
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !cache.1.is_empty() && now - cache.0 < PLAIN_MENTION_NAMES_TTL {
            return cache.1.clone();
        }
    }
    let animas_dir = state.data_dir().join("animas");
    let mut names = Vec::new();
    match fs::read_dir(&animas_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir()
                    && path.join("IDENTITY.md").exists()
                    && read_anima_enabled(&path)
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                {
                    names.push(name.to_lowercase());
                }
            }
        }
        Err(_) => {
            return {
                let cache = state
                    .plain_anima_names
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                cache.1.clone()
            };
        }
    }
    names.sort();
    let mut cache = state
        .plain_anima_names
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *cache = (now, names.clone());
    names
}

/// v1 `_detect_plain_anima_mentions`.
pub fn detect_plain_anima_mentions(state: &SlackInboundState, text: &str) -> Vec<String> {
    if text.is_empty() || !text.contains('@') {
        return Vec::new();
    }
    let names = known_anima_names(state);
    if names.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for caps in plain_mention_re().captures_iter(text).flatten() {
        if let Some(m) = caps.get(1) {
            let name = m.as_str().to_lowercase();
            if names.contains(&name) && !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found
}

/// Python truthiness for JSON values used by v1 `event.get(...) or ...`.
pub(crate) fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Extract a string field with empty default (Slack events use strings).
pub(crate) fn event_str(event: &Value, key: &str) -> String {
    event
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// v1 `_fetch_thread_context`: API summary block with parent text cleaned via cache snapshot.
pub async fn fetch_thread_context(
    state: &SlackInboundState,
    token: &str,
    channel_id: &str,
    thread_ts: &str,
) -> String {
    if thread_ts.is_empty() || token.is_empty() {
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
    let parent_text = clean_slack_markup(&parent_text_short, &user_name_snapshot(state));
    let reply_count = replies.len() - 1;
    let lines = [
        "[Thread context — this message is a reply in a Slack thread]",
        &format!("  @{parent_display}: {parent_text}"),
        &format!("  ({reply_count} replies in thread)"),
        "[/Thread context]",
        "",
    ];
    lines.join("\n")
}
