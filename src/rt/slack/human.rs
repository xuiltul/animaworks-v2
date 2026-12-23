//! Slack alias mirror activity + human timeline delivery records (v1 306-360).

use chrono::Datelike;
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::board::activity::{append_jsonl_locked, py_dumps_spaced};
use crate::rt::config::Config;
use crate::rt::model::Message;
use crate::rt::state::format_iso;

use super::inbound::SlackInboundState;

fn thread_context_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?s)\[Thread context[^\]]*\].*?\[/Thread context\]\s*")
            .expect("thread context regex")
    })
}

fn annotation_line_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?m)^\s*\[(?:slack:|宛先注意:|Addressee notice:|슬랙:)[^\]]*\]\s*$")
            .expect("annotation line regex")
    })
}

/// v1 `strip_thread_context`.
pub fn strip_thread_context(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let value = thread_context_re().replacen(text, 1, "");
    let value = annotation_line_re().replace_all(&value, "");
    value.trim().to_string()
}

/// v1 `aliased_slack_users`: Slack user id -> configured alias.
pub fn aliased_slack_users(config: &Config) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for (name, alias) in &config.external_messaging.user_aliases {
        let uid = alias.slack_user_id.trim();
        if !uid.is_empty() {
            map.insert(uid.to_string(), name.clone());
        }
    }
    map
}

/// v1 `resolve_person(via="slack", ...)`.
pub fn resolve_slack_person(config: &Config, external_user_id: &str) -> Option<String> {
    if external_user_id.is_empty() {
        return None;
    }
    aliased_slack_users(config).get(external_user_id).cloned()
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn hub_company(config: &Config) -> Option<String> {
    let hub = config.extra.get("hub")?;
    let hub = hub.as_object()?;
    let enabled = hub.get("timeline_enabled").map(py_truthy).unwrap_or(false);
    if !enabled {
        return None;
    }
    let company = hub
        .get("company")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if company.is_empty() {
        None
    } else {
        Some(company.to_string())
    }
}

fn company_for_anima(state: &SlackInboundState, config: &Config, anima: &str) -> Option<String> {
    let company = hub_company(config)?;
    if anima.is_empty() {
        return Some(company);
    }
    let anima_dir = state.data_dir().join("animas").join(anima);
    if !anima_dir.is_dir() {
        return None;
    }
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return None;
    }
    let text = fs::read_to_string(&status_path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    let Value::Object(map) = data else {
        return None;
    };
    let anima_company = match map.get("company") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => None,
        None => None,
    };
    if anima_company.as_deref() == Some(company.as_str()) {
        Some(company)
    } else {
        None
    }
}

fn find_notified(
    state: &SlackInboundState,
    config: &Config,
    key: Option<&str>,
    callback_id: Option<&str>,
) -> Option<String> {
    let key = key.filter(|s| !s.is_empty());
    let callback_id = callback_id.filter(|s| !s.is_empty());
    if key.is_none() && callback_id.is_none() {
        return None;
    }
    let company = hub_company(config)?;
    for path in timeline_month_paths(state) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines().rev() {
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if item.get("company").and_then(Value::as_str) != Some(company.as_str())
                || item.get("kind").and_then(Value::as_str) != Some("notified")
            {
                continue;
            }
            if let Some(want) = key
                && item.get("key").and_then(Value::as_str) != Some(want)
            {
                continue;
            }
            if let Some(want) = callback_id
                && item.get("callback_id").and_then(Value::as_str) != Some(want)
            {
                continue;
            }
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// Expose callback-id timeline lookup for interactive resolution.
pub(crate) fn find_notified_callback(
    state: &SlackInboundState,
    config: &Config,
    callback_id: &str,
) -> Option<String> {
    find_notified(state, config, None, Some(callback_id))
}

fn approval_non_human_names(state: &SlackInboundState) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    names.insert("system".to_string());
    names.insert("anima".to_string());
    names.insert("hub".to_string());
    let animas_dir = state.data_dir().join("animas");
    if let Ok(entries) = fs::read_dir(&animas_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                names.insert(name.to_lowercase());
            }
        }
    }
    let members_dir = state.data_dir().join("shared").join("hub").join("members");
    if let Ok(entries) = fs::read_dir(&members_dir) {
        for entry in entries.flatten() {
            if !entry.path().is_file() {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if let Some(id) = value.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                names.insert(id.to_lowercase());
            }
        }
    }
    names
}

/// v1 `resolve_person(via="approval")`.
pub(crate) fn resolve_approval_person(
    state: &SlackInboundState,
    actor: &str,
    anima: Option<&str>,
) -> Option<String> {
    let name = actor.trim();
    if name.is_empty() {
        return None;
    }
    let lower = name.to_lowercase();
    if approval_non_human_names(state).contains(&lower) {
        return None;
    }
    if let Some(anima) = anima
        && !anima.is_empty()
        && lower == anima.to_lowercase()
    {
        return None;
    }
    Some(name.to_string())
}

fn valid_timeline_via(value: &str) -> bool {
    let mut chars = value.chars();
    let count = chars.clone().count();
    if count == 0 || count > 32 {
        return false;
    }
    chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_timeline_about(value: &str) -> bool {
    value.len() == 19
        && value.starts_with("tl_")
        && value[3..]
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
}

fn timeline_month_paths(state: &SlackInboundState) -> Vec<PathBuf> {
    let now = (state.clock())();
    let current = now.format("%Y-%m").to_string();
    let first_day = now
        .date_naive()
        .with_day(1)
        .unwrap_or_else(|| now.date_naive());
    let previous = (first_day - chrono::Duration::days(1))
        .format("%Y-%m")
        .to_string();
    vec![
        timeline_month_path(state.data_dir(), &current),
        timeline_month_path(state.data_dir(), &previous),
    ]
}

fn timeline_item_exists(state: &SlackInboundState, item_id: &str) -> bool {
    for path in timeline_month_paths(state) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if item.get("id").and_then(Value::as_str) == Some(item_id) {
                return true;
            }
        }
    }
    false
}

/// Input for [`record_human`] (v1 keyword-only arguments).
pub struct HumanRecord<'a> {
    pub person: &'a str,
    pub anima: &'a str,
    pub text: &'a str,
    pub via: &'a str,
    pub about: Option<&'a str>,
    pub reference: Option<&'a str>,
}

/// v1 `record_human`: append a `human` timeline item (returns its id).
pub fn record_human(
    state: &SlackInboundState,
    config: &Config,
    record: HumanRecord<'_>,
) -> Option<String> {
    let HumanRecord {
        person,
        anima,
        text,
        via,
        about,
        reference,
    } = record;
    if person.is_empty() || text.trim().is_empty() {
        return None;
    }
    if !valid_timeline_via(via) {
        return None;
    }
    let about_value = match about {
        Some(raw) => {
            let trimmed = raw.trim();
            if !valid_timeline_about(trimmed) || !timeline_item_exists(state, trimmed) {
                return None;
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let company = company_for_anima(state, config, anima)?;
    let trimmed = text.trim();
    let text_value: String = trimmed.chars().take(4000).collect();
    let ts = format_iso(&(state.clock())());
    let id = format!("tl_{}", state.next_id());
    let mut item = Map::new();
    item.insert("id".into(), Value::String(id.clone()));
    item.insert("ts".into(), Value::String(ts.clone()));
    item.insert("from".into(), Value::String(person.to_string()));
    item.insert("company".into(), Value::String(company));
    item.insert("kind".into(), Value::String("human".into()));
    item.insert("text".into(), Value::String(text_value));
    item.insert(
        "about".into(),
        about_value.map_or(Value::Null, Value::String),
    );
    item.insert("urgent".into(), Value::Bool(false));
    item.insert(
        "ref".into(),
        reference.map_or(Value::Null, |s| Value::String(s.to_string())),
    );
    item.insert("source".into(), Value::String("human".into()));
    item.insert("priority".into(), Value::Null);
    item.insert("delivered".into(), Value::Null);
    item.insert(
        "to".into(),
        if anima.is_empty() {
            Value::Null
        } else {
            Value::String(anima.to_string())
        },
    );
    item.insert("via".into(), Value::String(via.to_string()));
    item.insert("label".into(), Value::Null);
    item.insert("key".into(), Value::Null);
    item.insert("callback_id".into(), Value::Null);
    let payload = py_dumps_spaced(&Value::Object(item)).ok()?;
    let month: String = ts.chars().take(7).collect();
    let timeline_dir = state.data_dir().join("shared").join("timeline");
    let path = timeline_dir.join(format!("{month}.jsonl"));
    append_jsonl_locked(&path, &format!("{payload}\n"), false).ok()?;
    Some(id)
}

/// v1 `_record_human_slack_delivery`.
pub fn record_human_slack_delivery(
    state: &SlackInboundState,
    config: &Config,
    message: Option<&Message>,
    anima_name: &str,
    text: &str,
    slack_user_id: &str,
) {
    let Some(message) = message else {
        return;
    };
    let Some(person) = resolve_slack_person(config, slack_user_id) else {
        return;
    };
    let reference = if message.id.is_empty() {
        None
    } else {
        Some(message.id.as_str())
    };
    let _ = record_human(
        state,
        config,
        HumanRecord {
            person: &person,
            anima: anima_name,
            text,
            via: "slack",
            about: None,
            reference,
        },
    );
}

/// v1 `record_human` call from `deliver_notification_reply` (via slack_thread).
pub fn record_human_slack_thread(
    state: &SlackInboundState,
    config: &Config,
    message: Option<&Message>,
    target: &str,
    reply: &str,
    slack_user_id: &str,
    about: Option<&str>,
) {
    let person = resolve_slack_person(config, slack_user_id);
    let Some(person) = person else {
        return;
    };
    let reference = message.and_then(|m| {
        if m.id.is_empty() {
            None
        } else {
            Some(m.id.as_str())
        }
    });
    let _ = record_human(
        state,
        config,
        HumanRecord {
            person: &person,
            anima: target,
            text: reply,
            via: "slack_thread",
            about,
            reference,
        },
    );
}

/// Input for [`record_inbound_slack_mirror`].
pub struct MirrorRecord<'a> {
    pub anima_name: &'a str,
    pub text: &'a str,
    pub slack_user_id: &'a str,
    pub channel_id: &'a str,
    pub thread_ts: &'a str,
    pub source_message_id: &'a str,
}

/// v1 `_record_inbound_slack_mirror` / `record_inbound_slack_reply`.
pub fn record_inbound_slack_mirror(
    state: &SlackInboundState,
    config: &Config,
    record: MirrorRecord<'_>,
) {
    let MirrorRecord {
        anima_name,
        text,
        slack_user_id,
        channel_id,
        thread_ts,
        source_message_id,
    } = record;
    let aliases = aliased_slack_users(config);
    if !aliases.contains_key(slack_user_id) {
        return;
    }
    let content = strip_thread_context(text);
    if content.trim().is_empty() {
        return;
    }
    let anima_dir = state.data_dir().join("animas").join(anima_name);
    let logger = ActivityLogger::with_clock_arc(&anima_dir, state.clock().clone());
    let mut meta = Map::new();
    let thread_value = if thread_ts.is_empty() {
        source_message_id
    } else {
        thread_ts
    };
    meta.insert("thread_ts".into(), Value::String(thread_value.to_string()));
    meta.insert(
        "external_channel_id".into(),
        Value::String(channel_id.to_string()),
    );
    meta.insert("mirror".into(), Value::String("slack_inbound".into()));
    let fields = ActivityFields {
        content,
        from_person: slack_user_id.to_string(),
        via: "slack".into(),
        channel: "slack".into(),
        ctx: Some("chat".into()),
        meta,
        safe: true,
        ..ActivityFields::default()
    };
    let _ = logger.log("human_reply", fields);
}

pub(crate) fn find_notified_for_notification(
    state: &SlackInboundState,
    config: &Config,
    key: &str,
    callback_id: &str,
) -> Option<String> {
    find_notified(state, config, Some(key), Some(callback_id))
}

/// Exposed for tests and SL2: path helper matching v1 timeline month file.
pub fn timeline_month_path(data_dir: &Path, ts: &str) -> std::path::PathBuf {
    let month: String = ts.chars().take(7).collect();
    data_dir
        .join("shared")
        .join("timeline")
        .join(format!("{month}.jsonl"))
}
