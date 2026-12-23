//! Resolution side effects, ported from v1
//! `core/memory/conversation/state_update.py`.

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets::t;
use crate::rt::config::load_config;
use crate::rt::memory::paths::read_company;
use crate::rt::state::{append_jsonl_locked, format_iso};
use serde_json::{Map, Value};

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

fn hub_timeline_company(data_dir: &std::path::Path) -> Option<String> {
    let config = load_config(Some(data_dir)).ok()?;
    let hub = config.extra.get("hub")?.as_object()?;
    if !hub.get("timeline_enabled").map(py_truthy).unwrap_or(false) {
        return None;
    }
    let company = hub
        .get("company")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if company.is_empty() {
        None
    } else {
        Some(company)
    }
}

/// v1 `core/hub/timeline.py` `MAX_TEXT_CHARS`.
const TIMELINE_MAX_TEXT_CHARS: usize = 4000;

/// v1 `core.hub.timeline_activity.record_activity` without the `failed` prefix (no Rust
/// caller passes `failed=True` yet).
pub fn record_timeline_activity(
    anima_dir: &std::path::Path,
    data_dir: &std::path::Path,
    via: &str,
    text: &str,
    label: Option<&str>,
    clock: &Clock,
) -> Option<String> {
    let name = anima_dir.file_name()?.to_string_lossy().trim().to_string();
    if name.is_empty() {
        return None;
    }
    let body = text.trim();
    if body.is_empty() {
        return None;
    }
    let company = hub_timeline_company(data_dir)?;
    let anima_company = read_company(anima_dir)?;
    if anima_company != company {
        return None;
    }
    let shared_dir = data_dir.join("shared");
    let now = clock();
    let params = crate::rt::timeline::TimelineAppend {
        from_name: &name,
        company: &company,
        kind: "activity",
        text: body,
        source: "anima",
        about: None,
        urgent: false,
        ref_value: None,
        priority: None,
        delivered: None,
        to: None,
        via: Some(via),
        label,
        key: None,
        callback_id: None,
    };
    crate::rt::timeline::append_item_at(&shared_dir, &params, now)
        .ok()
        .and_then(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
}

/// v1 `_record_resolutions`: activity log, hub timeline, shared/resolutions.jsonl.
pub fn record_resolutions(
    anima_dir: &std::path::Path,
    data_dir: &std::path::Path,
    resolved_items: &[String],
    clock: &Clock,
) {
    if resolved_items.is_empty() {
        return;
    }
    let anima_name = anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let logger = ActivityLogger::with_clock_arc(anima_dir, clock.clone());
    for item in resolved_items {
        let summary_item = item.chars().take(100).collect::<String>();
        let summary = t(
            "conversation.resolution_summary",
            &[("item", &summary_item)],
        );
        let fields = ActivityFields {
            content: item.clone(),
            summary,
            ..ActivityFields::default()
        };
        let _ = logger.log("issue_resolved", fields);
        let _ = record_timeline_activity(anima_dir, data_dir, "issue", item, None, clock);
        let mut record = Map::new();
        record.insert("ts".into(), Value::String(format_iso(&clock())));
        record.insert("issue".into(), Value::String(item.clone()));
        record.insert("resolver".into(), Value::String(anima_name.clone()));
        let path = data_dir.join("shared").join("resolutions.jsonl");
        let _ = append_jsonl_locked(&path, Some(&Value::Object(record)), None, false, false);
    }
}
