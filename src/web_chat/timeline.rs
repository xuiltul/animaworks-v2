//! Minimal port of the v1 hub timeline-human calls used by blocking chat.
use super::*;
use crate::rt::timeline::{TimelineAppend, append_item_at, hub_timeline, read_anima_company};
use serde_json::Value;

/// v1 `resolve_person(via="web"|"tui", ...)`.
pub(super) fn resolve_person(
    _via: &str,
    auth_via: Option<&str>,
    username: Option<&str>,
    client_header: &str,
) -> Option<String> {
    let _ = _via;
    let username = username.filter(|s| !s.is_empty())?;
    if auth_via == Some("session") || (auth_via == Some("localhost") && client_header == "tui") {
        return Some(username.to_string());
    }
    None
}

fn company_for_anima(root: &FsPath, anima: &str) -> Option<String> {
    let hub = hub_timeline(root)?;
    if !hub.timeline_enabled || hub.company.is_empty() {
        return None;
    }
    if anima.is_empty() {
        return Some(hub.company);
    }
    let anima_dir = root.join("animas").join(anima);
    let (readable, anima_company) = read_anima_company(&root.join("animas"), anima);
    let _ = anima_dir;
    if !readable || anima_company.as_deref() != Some(hub.company.as_str()) {
        return None;
    }
    Some(hub.company)
}

fn append_item(
    root: &FsPath,
    now: DateTime<FixedOffset>,
    params: TimelineAppend<'_>,
) -> Option<String> {
    let shared_dir = root.join("shared");
    let record = append_item_at(&shared_dir, &params, now).ok()?;
    record.get("id").and_then(Value::as_str).map(str::to_string)
}

pub(super) fn record_human(
    root: &FsPath,
    now: DateTime<FixedOffset>,
    person: &str,
    anima: &str,
    text: &str,
    via: &str,
) -> Option<String> {
    let company = company_for_anima(root, anima)?;
    let to = if anima.is_empty() { None } else { Some(anima) };
    append_item(
        root,
        now,
        TimelineAppend {
            from_name: person,
            company: &company,
            kind: "human",
            text,
            source: "human",
            about: None,
            urgent: false,
            ref_value: None,
            priority: None,
            delivered: None,
            to,
            via: Some(via),
            label: None,
            key: None,
            callback_id: None,
        },
    )
}

pub(super) fn record_answered(
    root: &FsPath,
    now: DateTime<FixedOffset>,
    anima: &str,
    person: &str,
    text: &str,
    via: &str,
    about: &str,
) -> Option<String> {
    let company = company_for_anima(root, anima)?;
    append_item(
        root,
        now,
        TimelineAppend {
            from_name: anima,
            company: &company,
            kind: "answered",
            text,
            source: "anima",
            about: Some(about),
            urgent: false,
            ref_value: None,
            priority: None,
            delivered: None,
            to: Some(person),
            via: Some(via),
            label: None,
            key: None,
            callback_id: None,
        },
    )
}
