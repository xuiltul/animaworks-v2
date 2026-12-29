//! MCP `update_goal` tool for continuous-mode goals.
use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::rt::comms::interactive::{
    ServerConfig, ServerResponse, post_server_json, response_json,
};
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::state::{format_iso, now_local, serialize_json};

pub fn tools() -> Vec<(&'static str, Handler)> {
    vec![("update_goal", handle_update_goal)]
}

const ALLOWED_REPORT_KEYS: &[&str] = &[
    "outcome",
    "summary",
    "evidence",
    "waits",
    "next_wake_at",
    "new_title",
    "new_objective",
    "new_done_when",
    "action",
];

fn error_result(error_type: &str, message: &str, suggestion: &str) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json(&Value::Object(map), None, false)
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_str_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("'{k}': {}", py_str_value(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn response_detail(response: &ServerResponse) -> String {
    let payload = match response_json(response) {
        Some(value) => value,
        None => {
            if !response.body.is_empty() {
                return response.body.clone();
            }
            return format!("HTTP {}", response.status);
        }
    };
    let detail = match &payload {
        Value::Object(map) => map
            .get("detail")
            .or_else(|| map.get("error"))
            .cloned()
            .unwrap_or_else(|| payload.clone()),
        _ => payload.clone(),
    };
    py_str_value(&detail)
}

fn derive_goal_id(ctx: &ToolCtx, args: &Value) -> Option<String> {
    if let Some(id) = args.get("goal_id").and_then(Value::as_str) {
        let id = id.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    let trigger = ctx.trigger.trim();
    if let Some(rest) = trigger.strip_prefix("goal:") {
        let id = rest.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    let thread = ctx.thread_id.trim();
    if let Some(rest) = thread.strip_prefix("goal-") {
        let id = rest.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

pub fn handle_update_goal(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let Some(goal_id) = derive_goal_id(ctx, args) else {
        return Ok(error_result(
            "InvalidArguments",
            "goal_id is required (or derive it from a goal trigger/thread)",
            "",
        ));
    };
    let mut payload = Map::new();
    payload.insert("anima".into(), Value::String(ctx.anima.clone()));
    payload.insert("goal_id".into(), Value::String(goal_id));
    if let Some(obj) = args.as_object() {
        for key in ALLOWED_REPORT_KEYS {
            if let Some(value) = obj.get(*key) {
                payload.insert((*key).to_string(), value.clone());
            }
        }
    }
    let env: BTreeMap<String, String> = ctx.env.clone();
    let server = ServerConfig::from_ctx(&ctx.data_dir, &env);
    let response = match post_server_json(
        &server,
        "/api/internal/goals/report",
        &Value::Object(payload),
        30.0,
    ) {
        Ok(response) => response,
        Err(err) => {
            return Ok(error_result(
                "HostAPIError",
                &format!("Failed to update goal through root API: {err}"),
                "",
            ));
        }
    };
    if response.status >= 400 {
        let error_type = match response.status {
            400 | 422 => "InvalidArguments",
            403 => "PermissionDenied",
            404 => "GoalNotFound",
            409 => "Conflict",
            _ => "HostAPIError",
        };
        return Ok(error_result(error_type, &response_detail(&response), ""));
    }
    let result = response_json(&response).ok_or_else(|| {
        anyhow!(
            "Invalid update_goal response: invalid JSON {}",
            response.body
        )
    })?;
    let goal_value = result.get("goal").cloned().unwrap_or(result.clone());
    let goal: crate::rt::goals::Goal = serde_json::from_value(goal_value)
        .map_err(|err| anyhow!("Invalid update_goal goal payload: {err}"))?;
    let now = ctx.fixed_now.unwrap_or_else(now_local);
    let config = crate::rt::goals::continuous_mode_config(&ctx.data_dir);
    let next_look = crate::rt::goals::runner::next_look_at(&goal, &config, now);
    let mut out = Map::new();
    out.insert("id".into(), Value::String(goal.id.clone()));
    out.insert("status".into(), Value::String(goal.status.as_str().to_string()));
    out.insert(
        "status_reason".into(),
        Value::String(goal.status_reason.clone()),
    );
    out.insert(
        "next_look_at".into(),
        next_look
            .map(|dt| Value::String(format_iso(&dt)))
            .unwrap_or(Value::Null),
    );
    out.insert(
        "waits".into(),
        Value::Array(goal.waits.iter().map(short_wait).collect()),
    );
    Ok(serialize_json(&Value::Object(out), Some(2), false))
}

fn short_wait(wait: &crate::rt::goals::Wait) -> Value {
    let mut map = Map::new();
    map.insert("id".into(), Value::String(wait.id.clone()));
    map.insert("what".into(), Value::String(wait.what.clone()));
    if !wait.who.trim().is_empty() {
        map.insert("who".into(), Value::String(wait.who.clone()));
    }
    map.insert(
        "due_at".into(),
        wait.due_at
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    if !wait.on_due.trim().is_empty() {
        map.insert("on_due".into(), Value::String(wait.on_due.clone()));
    }
    map.insert("for_human".into(), Value::Bool(wait.for_human));
    let mut wake = Map::new();
    wake.insert("type".into(), Value::String(wait.wake.kind.clone()));
    if let Some(from) = &wait.wake.from {
        wake.insert(
            "from".into(),
            Value::Array(from.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(task_id) = &wait.wake.task_id {
        wake.insert("task_id".into(), Value::String(task_id.clone()));
    }
    if let Some(at) = &wait.wake.at {
        wake.insert("at".into(), Value::String(at.clone()));
    }
    if let Some(path) = &wait.wake.path {
        wake.insert("path".into(), Value::String(path.clone()));
    }
    map.insert("wake".into(), Value::Object(wake));
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn derives_goal_id_from_goal_trigger_and_goal_thread_only() {
        let data = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                data.path()
                    .join("animas/alice")
                    .to_string_lossy()
                    .to_string(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                data.path().to_string_lossy().to_string(),
            ),
            (
                "ANIMAWORKS_TRIGGER".to_string(),
                "goal:g0123456789".to_string(),
            ),
        ]);
        let ctx = ToolCtx::from_map(env).unwrap();
        assert_eq!(
            derive_goal_id(&ctx, &json!({})).as_deref(),
            Some("g0123456789")
        );
        assert_eq!(
            derive_goal_id(&ctx, &json!({"goal_id": "gabcdef0123"})).as_deref(),
            Some("gabcdef0123")
        );
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                data.path()
                    .join("animas/alice")
                    .to_string_lossy()
                    .to_string(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                data.path().to_string_lossy().to_string(),
            ),
            (
                "ANIMAWORKS_TRIGGER".to_string(),
                "message:kaito".to_string(),
            ),
            (
                "ANIMAWORKS_THREAD_ID".to_string(),
                "goal-gabcdef0123".to_string(),
            ),
        ]);
        let ctx = ToolCtx::from_map(env).unwrap();
        assert_eq!(
            derive_goal_id(&ctx, &json!({})).as_deref(),
            Some("gabcdef0123")
        );
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                data.path()
                    .join("animas/alice")
                    .to_string_lossy()
                    .to_string(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                data.path().to_string_lossy().to_string(),
            ),
            ("ANIMAWORKS_TRIGGER".to_string(), "chat".to_string()),
            ("ANIMAWORKS_THREAD_ID".to_string(), "not-a-goal".to_string()),
        ]);
        let other = ToolCtx::from_map(env).unwrap();
        assert!(derive_goal_id(&other, &json!({})).is_none());
    }
}
