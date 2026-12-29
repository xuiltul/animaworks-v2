//! MCP task-board tools (v1 `core/tooling/handler_skills.py`, `handler_delegation.py`).
use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets;
use crate::rt::board::dispatch;
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::queue::{TaskListRevision, TaskListSnapshot, TaskQueueManager};
use crate::rt::board::store::{Board, ClockFn, TokenFn, task_database_path};
use crate::rt::board::util::{py_str, py_truthy};
use crate::rt::board::waits::normalize_waiting_for;
use crate::rt::mcp::comms;
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::messenger::{Messenger, SendOptions};
use crate::rt::state::{
    format_iso, now_local, parse_iso_aware, serialize_json, serialize_json_compact,
};
use anyhow::{Result, anyhow};
use chrono::Utc;
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub fn tools() -> Vec<(&'static str, Handler)> {
    vec![
        ("list_tasks", list_tasks),
        ("update_task", update_task),
        ("submit_tasks", submit_tasks),
        ("delegate_task", delegate_task),
    ]
}

fn clock_for(ctx: &ToolCtx) -> Clock {
    let fixed = ctx.fixed_now;
    Arc::new(move || fixed.unwrap_or_else(now_local))
}

fn error_result(error_type: &str, message: &str) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    serialize_json_compact(&Value::Object(map))
}

/// Open the task manager with the frozen clock/ids when a golden test injects one.
fn manager_for(ctx: &ToolCtx, read_only: bool) -> Result<TaskQueueManager> {
    manager_for_dir(ctx, &ctx.anima_dir, read_only)
}

fn manager_for_dir(
    ctx: &ToolCtx,
    anima_dir: &std::path::Path,
    read_only: bool,
) -> Result<TaskQueueManager> {
    let board = match ctx.fixed_now {
        None => Board::open_anima_with(anima_dir, read_only)?,
        Some(fixed) => {
            let clock: ClockFn = Arc::new(move || fixed);
            let next = Arc::new(Mutex::new(0u64));
            let token: TokenFn = Arc::new(move || {
                let mut guard = next.lock().unwrap_or_else(|e| e.into_inner());
                *guard += 1;
                format!("{:012x}{:020x}", *guard, 0u64)
            });
            Board::open_with(task_database_path(anima_dir), read_only, clock, token)?
        }
    };
    Ok(TaskQueueManager::with_board(anima_dir, board))
}

fn activity_for(ctx: &ToolCtx) -> ActivityLogger {
    let logger = ActivityLogger::with_clock_arc(&ctx.anima_dir, clock_for(ctx));
    logger.bind_context(&ctx.trigger, &ctx.session_type);
    logger
}

fn preview(text: &str) -> String {
    if text.chars().count() > 96 {
        format!("{}…", text.chars().take(96).collect::<String>())
    } else {
        text.to_string()
    }
}

fn revision_to_value(revision: &TaskListRevision) -> Value {
    let mut map = Map::new();
    map.insert(
        "anima_dir".into(),
        Value::String(revision.anima_dir.to_string_lossy().into_owned()),
    );
    map.insert("session".into(), Value::String(revision.session.clone()));
    map.insert("ino".into(), Value::String(revision.ino.to_string()));
    map.insert("size".into(), Value::String(revision.size.to_string()));
    map.insert(
        "mtime_ns".into(),
        Value::String(revision.mtime_ns.to_string()),
    );
    map.insert(
        "ctime_ns".into(),
        Value::String(revision.ctime_ns.to_string()),
    );
    Value::Object(map)
}

fn snapshot_to_value(snapshot: &TaskListSnapshot) -> Result<Value> {
    let mut map = Map::new();
    let mut entries = Map::new();
    for (key, entry) in &snapshot.entries {
        entries.insert(key.clone(), serde_json::to_value(entry)?);
    }
    map.insert("entries".into(), Value::Object(entries));
    map.insert(
        "executable".into(),
        Value::Array(
            snapshot
                .executable
                .iter()
                .map(|id| Value::String(id.clone()))
                .collect(),
        ),
    );
    map.insert("complete".into(), Value::Bool(snapshot.complete));
    map.insert(
        "revision".into(),
        snapshot
            .revision
            .as_ref()
            .map(revision_to_value)
            .unwrap_or(Value::Null),
    );
    Ok(Value::Object(map))
}

fn read_u64_field(obj: &Map<String, Value>, key: &str) -> Option<u64> {
    match obj.get(key)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn read_i128_field(obj: &Map<String, Value>, key: &str) -> Option<i128> {
    match obj.get(key)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_i64().map(i128::from),
        _ => None,
    }
}

fn snapshot_from_value(value: &Value) -> Option<TaskListSnapshot> {
    let map = value.as_object()?;
    let rev = match map.get("revision") {
        Some(Value::Null) | None => None,
        Some(Value::Object(r)) => Some(TaskListRevision {
            anima_dir: PathBuf::from(r.get("anima_dir")?.as_str()?),
            session: r.get("session")?.as_str()?.to_string(),
            ino: read_u64_field(r, "ino")?,
            size: read_u64_field(r, "size")?,
            mtime_ns: read_i128_field(r, "mtime_ns")?,
            ctime_ns: read_i128_field(r, "ctime_ns")?,
        }),
        _ => return None,
    };
    let mut entries = IndexMap::new();
    for (key, raw) in map.get("entries")?.as_object()? {
        entries.insert(
            key.clone(),
            serde_json::from_value::<TaskEntry>(raw.clone()).ok()?,
        );
    }
    let mut executable = HashSet::new();
    for item in map.get("executable")?.as_array()? {
        executable.insert(item.as_str()?.to_string());
    }
    Some(TaskListSnapshot {
        entries,
        executable,
        complete: map.get("complete")?.as_bool()?,
        revision: rev,
    })
}

fn list_tasks(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let obj = args.as_object();
    let arg = |key: &str| obj.and_then(|m| m.get(key));
    let status = arg("status");
    let task_id = arg("task_id");
    let ids_arg = arg("task_ids");
    let mut ids: Option<Vec<String>> = None;
    if let Some(raw_ids) = ids_arg.filter(|v| !v.is_null()) {
        let valid_shape = !task_id.is_some_and(py_truthy)
            && raw_ids
                .as_array()
                .is_some_and(|items| (1..=50).contains(&items.len()))
            && raw_ids.as_array().is_some_and(|items| {
                items
                    .iter()
                    .all(|key| key.as_str().is_some_and(|s| !s.trim().is_empty()))
            });
        if !valid_shape {
            return Ok(error_result(
                "InvalidArguments",
                &assets::t("schema.list_tasks.invalid_ids", &[]),
            ));
        }
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for key in raw_ids.as_array().expect("array") {
            let text = key.as_str().expect("string").to_string();
            if seen.insert(text.clone()) {
                unique.push(text);
            }
        }
        ids = Some(unique);
    } else if task_id.is_some_and(py_truthy) {
        ids = Some(vec![
            task_id.and_then(Value::as_str).unwrap_or("").to_string(),
        ]);
    }

    let previous = ctx
        .state
        .extra
        .get("task_snapshot")
        .and_then(snapshot_from_value);
    let snapshot = match manager_for(ctx, true) {
        Ok(manager) => {
            manager.list_for_tool(ids.as_deref(), &ctx.tool_session_id, previous.as_ref())?
        }
        Err(err) if dispatch::is_task_storage_unavailable(&err) => {
            let (entries, executable) = crate::rt::mcp::tasks_host::read_selection_via_server(
                &ctx.anima_dir,
                ids.as_deref(),
            )?;
            TaskListSnapshot {
                entries,
                executable,
                complete: ids.is_none(),
                revision: None,
            }
        }
        Err(err) => return Err(err),
    };
    if snapshot.revision.is_some() {
        ctx.state
            .extra
            .insert("task_snapshot".into(), snapshot_to_value(&snapshot)?);
    } else {
        ctx.state.extra.remove("task_snapshot");
    }

    let mut tasks: Vec<TaskEntry> = match &ids {
        Some(ids) => ids
            .iter()
            .filter_map(|key| snapshot.entries.get(key).cloned())
            .collect(),
        None => {
            let mut values: Vec<TaskEntry> = snapshot.entries.values().cloned().collect();
            if !status.is_some_and(py_truthy) {
                values.retain(|task| {
                    matches!(
                        task.status.as_str(),
                        "pending" | "in_progress" | "delegated"
                    )
                });
            }
            values
        }
    };
    if let Some(status_value) = status.filter(|value| py_truthy(value)) {
        match status_value.as_str() {
            Some(expected) => tasks.retain(|task| task.status == expected),
            None => tasks.clear(),
        }
    }
    if let Some(waiting_ref) = arg("waiting_ref").filter(|v| py_truthy(v)) {
        tasks.retain(|task| {
            let Some(wait) = task.meta.get("waiting_for") else {
                return false;
            };
            let wait_obj = match wait {
                Value::Object(m) if !m.is_empty() => m,
                _ => return false,
            };
            ["ref", "pr"]
                .iter()
                .any(|key| wait_obj.get(*key).is_some_and(|value| value == waiting_ref))
        });
    }
    if let Some(waiting) = arg("waiting").and_then(Value::as_bool) {
        tasks.retain(|task| task.meta.get("waiting_for").is_some_and(py_truthy) == waiting);
    }
    if let Some(since) = arg("updated_after").filter(|v| py_truthy(v)) {
        let since_text = py_str(since);
        let cutoff = parse_iso_aware(&since_text)
            .ok_or_else(|| anyhow!("invalid updated_after: {since_text}"))?
            .with_timezone(&Utc);
        let mut filtered = Vec::new();
        for task in tasks {
            let updated = parse_iso_aware(&task.updated_at)
                .ok_or_else(|| anyhow!("invalid updated_at: {}", task.updated_at))?
                .with_timezone(&Utc);
            if updated > cutoff {
                filtered.push(task);
            }
        }
        tasks = filtered;
    }

    let detail = task_id.is_some_and(py_truthy) || arg("detail").is_some_and(py_truthy);
    let mut result: Vec<Value> = Vec::new();
    for task in tasks {
        if detail {
            result.push(serde_json::to_value(&task)?);
            continue;
        }
        let full = serde_json::to_value(&task)?;
        let full_obj = full.as_object().expect("task object");
        let mut item = Map::new();
        for key in ["task_id", "source", "assignee", "status", "updated_at"] {
            if let Some(value) = full_obj.get(key) {
                item.insert(key.to_string(), value.clone());
            }
        }
        let summary_source = if task.summary.is_empty() {
            task.original_instruction.as_str()
        } else {
            task.summary.as_str()
        };
        item.insert("summary".into(), Value::String(preview(summary_source)));
        if let Some(wait) = task.meta.get("waiting_for").filter(|v| py_truthy(v)) {
            let mut copied = wait.clone();
            if let Some(wait_obj) = copied.as_object_mut()
                && matches!(
                    wait_obj.get("kind").and_then(Value::as_str),
                    Some("external" | "message")
                )
            {
                let raw_ref = wait_obj.get("ref").map(py_str).unwrap_or_default();
                wait_obj.insert("ref".into(), Value::String(preview(&raw_ref)));
            }
            item.insert("waiting_for".into(), copied);
        }
        let meta = Map::new();
        let mut meta_out = Map::new();
        for key in [
            "last_run_stop_kind",
            "depends_on",
            "batch_id",
            "subject",
            "version",
            "delegated_to",
            "delegated_task_id",
            "delegated_status",
        ] {
            if let Some(value) = task.meta.get(key)
                && py_truthy(value)
            {
                meta_out.insert(key.to_string(), value.clone());
            }
        }
        if !meta_out.is_empty() {
            item.insert("meta".into(), Value::Object(meta_out));
        }
        let _ = meta;
        result.push(Value::Object(item));
    }
    snapshot.mark_executability(&mut result);
    Ok(serde_json::to_string(&Value::Array(result))?)
}

#[derive(Debug)]
pub(crate) enum UpdateError {
    Owned(String),
    Invalid(String),
    Other(String),
}

fn parse_owned_message(message: &str) -> Option<String> {
    message
        .strip_prefix("Task is owned by ")
        .map(|owner| owner.to_string())
}

fn update_task(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let obj = args.as_object();
    let arg = |key: &str| obj.and_then(|m| m.get(key));
    let task_id_value = arg("task_id");
    if !task_id_value.is_some_and(py_truthy) {
        return Ok(error_result("InvalidArguments", "task_id is required"));
    }
    let task_id = py_str(task_id_value.unwrap());
    let status_value = arg("status");
    if let Some(value) = status_value.filter(|v| !v.is_null())
        && !value.is_string()
    {
        return Ok(error_result("InvalidArguments", "status must be a string"));
    }
    let status_opt = status_value
        .filter(|v| !v.is_null())
        .and_then(Value::as_str);
    let scope_note_value = arg("scope_note");
    if status_opt.unwrap_or("").is_empty() && scope_note_value.is_none() {
        return Ok(error_result(
            "InvalidArguments",
            "status is required unless scope_note is provided",
        ));
    }
    let resume_value = arg("resume");
    if let Some(value) = resume_value.filter(|v| !v.is_null())
        && !value.is_boolean()
    {
        return Ok(error_result("InvalidArguments", "resume must be a boolean"));
    }
    let resume = resume_value.and_then(Value::as_bool).unwrap_or(false);
    let result_value = arg("result");
    if let Some(value) = result_value.filter(|v| !v.is_null())
        && !value.is_string()
    {
        return Ok(error_result("InvalidArguments", "result must be a string"));
    }
    let mut summary = arg("summary").filter(|v| !v.is_null()).map(py_str);
    if let Some(result) = result_value.filter(|v| !v.is_null()) {
        summary = Some(py_str(result));
    }
    if let Some(note) = scope_note_value.filter(|v| !v.is_null())
        && (!note.is_string() || py_str(note).trim().is_empty())
    {
        return Ok(error_result(
            "InvalidArguments",
            "scope_note must be a non-empty string",
        ));
    }
    let scope_note = scope_note_value.filter(|v| !v.is_null()).map(py_str);
    let mut waiting_for_value = arg("waiting_for").filter(|v| !v.is_null()).cloned();
    if let Some(value) = &waiting_for_value {
        match normalize_waiting_for(value, status_opt) {
            Ok(normalized) => waiting_for_value = Some(normalized),
            Err(err) => return Ok(error_result("InvalidArguments", &err.to_string())),
        }
    }
    let status = status_opt.filter(|s| !s.is_empty());

    let direct = match manager_for(ctx, false) {
        Ok(manager) => dispatch::update_task(
            &manager,
            &task_id,
            status,
            summary.as_deref(),
            result_value.filter(|v| !v.is_null()).map(py_str).as_deref(),
            resume,
            waiting_for_value.as_ref(),
            scope_note.as_deref(),
        ),
        Err(err) => Err(err),
    };
    let entry = match direct {
        Ok(entry) => entry,
        Err(err) if dispatch::is_task_storage_unavailable(&err) => {
            let mut done_meta = Map::new();
            if status == Some("done") {
                done_meta.insert(
                    "completed_by".into(),
                    Value::String("agent_declaration".into()),
                );
                done_meta.insert(
                    "declared_at".into(),
                    Value::String(format_iso(&(clock_for(ctx))())),
                );
                if let Some(text) = summary.as_deref() {
                    done_meta.insert("result_note".into(), Value::String(text.to_string()));
                }
            }
            let payload = update_task_host_payload(UpdateTaskHostFields {
                anima_name: &ctx.anima,
                task_id: &task_id,
                status,
                summary: summary.as_deref(),
                meta: &done_meta,
                resume,
                waiting_for: waiting_for_value.as_ref(),
                scope_note: scope_note.as_deref(),
            });
            match crate::rt::mcp::tasks_host::proxy_update_task(&ctx.data_dir, &payload) {
                Ok(Some(entry)) => Some(entry),
                Ok(None) => None,
                Err(UpdateError::Owned(owner)) => {
                    return Ok(error_result(
                        "TaskOwnedByOther",
                        &assets::t("handler.task_owned_by_other", &[("owner", &owner)]),
                    ));
                }
                Err(UpdateError::Invalid(message)) => {
                    if invalid_args_update_condition(
                        status,
                        resume,
                        waiting_for_value.is_some(),
                        scope_note.is_some(),
                    ) {
                        return Ok(error_result("InvalidArguments", &message));
                    }
                    return Ok(error_result(
                        "PersistenceFailed",
                        &format!("Failed to update task: {message}"),
                    ));
                }
                Err(UpdateError::Other(message)) => {
                    return Ok(error_result(
                        "PersistenceFailed",
                        &format!("Failed to update task: {message}"),
                    ));
                }
            }
        }
        Err(err) => {
            let message = err.to_string();
            if let Some(owner) = parse_owned_message(&message) {
                return Ok(error_result(
                    "TaskOwnedByOther",
                    &assets::t("handler.task_owned_by_other", &[("owner", &owner)]),
                ));
            }
            if invalid_args_update_condition(
                status,
                resume,
                waiting_for_value.is_some(),
                scope_note.is_some(),
            ) {
                return Ok(error_result("InvalidArguments", &message));
            }
            return Ok(error_result(
                "PersistenceFailed",
                &format!("Failed to update task: {message}"),
            ));
        }
    };
    let Some(entry) = entry else {
        return Ok(error_result(
            "TaskNotFound",
            &format!("Task not found or invalid status: {task_id}"),
        ));
    };

    let mut meta = Map::new();
    meta.insert("task_id".into(), Value::String(task_id.clone()));
    meta.insert(
        "status".into(),
        Value::String(status.unwrap_or(&entry.status).to_string()),
    );
    meta.insert("resume".into(), Value::Bool(resume));
    meta.insert(
        "waiting_for".into(),
        waiting_for_value.clone().unwrap_or(Value::Null),
    );
    meta.insert(
        "scope_note".into(),
        scope_note
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .unwrap_or(Value::Null),
    );
    let summary_text = entry.summary.chars().take(100).collect::<String>();
    activity_for(ctx).log(
        "task_updated",
        ActivityFields {
            summary: assets::t(
                "handler.task_update_log",
                &[
                    ("summary", summary_text.as_str()),
                    ("status", entry.status.as_str()),
                ],
            ),
            meta,
            ..Default::default()
        },
    )?;
    Ok(serialize_json(
        &serde_json::to_value(&entry)?,
        Some(2),
        false,
    ))
}

fn invalid_args_update_condition(
    status: Option<&str>,
    resume: bool,
    has_waiting: bool,
    has_scope_note: bool,
) -> bool {
    matches!(status, Some("blocked" | "failed" | "in_progress"))
        || (resume && status != Some("pending"))
        || has_waiting
        || has_scope_note
}

struct UpdateTaskHostFields<'a> {
    anima_name: &'a str,
    task_id: &'a str,
    status: Option<&'a str>,
    summary: Option<&'a str>,
    meta: &'a Map<String, Value>,
    resume: bool,
    waiting_for: Option<&'a Value>,
    scope_note: Option<&'a str>,
}

fn update_task_host_payload(fields: UpdateTaskHostFields<'_>) -> Value {
    let mut payload = Map::new();
    payload.insert(
        "anima_name".into(),
        Value::String(fields.anima_name.to_string()),
    );
    payload.insert("task_id".into(), Value::String(fields.task_id.to_string()));
    payload.insert(
        "status".into(),
        fields
            .status
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "summary".into(),
        fields
            .summary
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    payload.insert("meta".into(), Value::Object(fields.meta.clone()));
    payload.insert("resume".into(), Value::Bool(fields.resume));
    payload.insert(
        "waiting_for".into(),
        fields.waiting_for.cloned().unwrap_or(Value::Null),
    );
    payload.insert(
        "scope_note".into(),
        fields
            .scope_note
            .map(|value| Value::String(value.to_string()))
            .unwrap_or(Value::Null),
    );
    Value::Object(payload)
}

fn error_result_extras(
    error_type: &str,
    message: &str,
    context: Option<Value>,
    suggestion: Option<&str>,
) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if let Some(context) = context {
        map.insert("context".into(), context);
    }
    if let Some(suggestion) = suggestion {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json_compact(&Value::Object(map))
}

fn validation_message(err: &anyhow::Error) -> Option<String> {
    err.downcast_ref::<dispatch::ValidationError>()
        .map(|v| v.0.clone())
}

fn submit_tasks(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let obj = args.as_object();
    let arg = |key: &str| obj.and_then(|m| m.get(key));
    let batch_id = match arg("batch_id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Ok(error_result("InvalidArguments", "batch_id is required"));
        }
    };
    let tasks_value = arg("tasks");
    let tasks: Vec<&Map<String, Value>> = match tasks_value {
        Some(Value::Array(items)) if !items.is_empty() => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_object() {
                    Some(map) => out.push(map),
                    None => {
                        return Ok(error_result(
                            "InvalidArguments",
                            "tasks must contain at least one task",
                        ));
                    }
                }
            }
            out
        }
        _ => {
            return Ok(error_result(
                "InvalidArguments",
                "tasks must contain at least one task",
            ));
        }
    };
    let trigger = ctx.trigger.as_str();
    if trigger.split(':').next().unwrap_or("") == "cron"
        && tasks.iter().any(|task| {
            task.get("resume") != Some(&Value::Bool(true))
                && !task.get("waiting_for").map(py_truthy).unwrap_or(false)
        })
    {
        return Ok(error_result(
            "InvalidArguments",
            "Cron already records this run. Finish current work here. Only submit remaining work with a real waiting_for condition (time, task, message or external). Delegate team work with delegate_task.",
        ));
    }
    let source = if ctx.session_origin == crate::rt::triggers::trust::ORIGIN_HUMAN {
        "human"
    } else {
        "anima"
    };
    let submitted_at = format_iso(&(clock_for(ctx))());
    let mut payloads: Vec<Value> = Vec::with_capacity(tasks.len());
    for task in &tasks {
        if task.get("resume") == Some(&Value::Bool(true)) {
            payloads.push(Value::Object((*task).clone()));
            continue;
        }
        let mut payload = Map::new();
        payload.insert("task_type".into(), Value::String("llm".into()));
        if let Some(waiting) = task.get("waiting_for") {
            payload.insert("waiting_for".into(), waiting.clone());
        }
        payload.insert(
            "task_id".into(),
            task.get("task_id").cloned().unwrap_or(Value::Null),
        );
        payload.insert("batch_id".into(), Value::String(batch_id.clone()));
        payload.insert(
            "title".into(),
            task.get("title").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "description".into(),
            task.get("description").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "parallel".into(),
            task.get("parallel").cloned().unwrap_or(Value::Bool(false)),
        );
        payload.insert(
            "depends_on".into(),
            task.get("depends_on")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        );
        payload.insert(
            "context".into(),
            task.get("context")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        payload.insert(
            "acceptance_criteria".into(),
            task.get("acceptance_criteria")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        );
        payload.insert(
            "constraints".into(),
            task.get("constraints")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        );
        payload.insert(
            "file_paths".into(),
            task.get("file_paths")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        );
        payload.insert("submitted_by".into(), Value::String(ctx.anima.clone()));
        payload.insert("submitted_at".into(), Value::String(submitted_at.clone()));
        payload.insert(
            "reply_to".into(),
            task.get("reply_to")
                .cloned()
                .unwrap_or_else(|| Value::String(ctx.anima.clone())),
        );
        payload.insert(
            "workspace".into(),
            task.get("workspace")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        payload.insert(
            "model".into(),
            task.get("model")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        payloads.push(Value::Object(payload));
    }
    let entries = match manager_for(ctx, false)
        .and_then(|manager| dispatch::publish_tasks(&manager, &payloads, source, None))
    {
        Ok(entries) => entries,
        Err(err) => {
            if let Some(message) = validation_message(&err) {
                return Ok(error_result("InvalidArguments", &message));
            }
            if dispatch::is_task_storage_unavailable(&err) {
                let prepared = match dispatch::validate_task_payloads(
                    &ctx.anima_dir,
                    &payloads,
                    None,
                    false,
                ) {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        if let Some(message) = validation_message(&err) {
                            return Ok(error_result("InvalidArguments", &message));
                        }
                        return Ok(error_result("PersistenceFailed", &err.to_string()));
                    }
                };
                let mut payload = Map::new();
                payload.insert("anima_name".into(), Value::String(ctx.anima.clone()));
                payload.insert("tasks".into(), Value::Array(prepared));
                payload.insert("source".into(), Value::String(source.into()));
                payload.insert("meta".into(), Value::Object(Map::new()));
                match crate::rt::mcp::tasks_host::proxy_submit_tasks(
                    &ctx.data_dir,
                    &Value::Object(payload),
                ) {
                    Ok(entries) => entries,
                    Err(err) => {
                        return Ok(error_result("PersistenceFailed", &err.to_string()));
                    }
                }
            } else {
                return Ok(error_result("PersistenceFailed", &err.to_string()));
            }
        }
    };
    if payloads
        .iter()
        .any(|task| !task.get("waiting_for").map(py_truthy).unwrap_or(false))
    {
        crate::rt::board::wake::request_wake(&ctx.anima);
    }
    let mut result = Map::new();
    result.insert("status".into(), Value::String("submitted".into()));
    result.insert("batch_id".into(), Value::String(batch_id.clone()));
    result.insert("task_count".into(), Value::Number(entries.len().into()));
    result.insert(
        "task_ids".into(),
        Value::Array(
            entries
                .iter()
                .map(|entry| Value::String(entry.task_id.clone()))
                .collect(),
        ),
    );
    result.insert(
        "message".into(),
        Value::String(format!(
            "Batch '{batch_id}' submitted with {} tasks. Tasks wait for declared conditions and dependencies.",
            entries.len()
        )),
    );
    Ok(serialize_json_compact(&Value::Object(result)))
}

fn delegation_id(ctx: &ToolCtx) -> String {
    if ctx.fixed_now.is_some() {
        return "d00000000001".to_string();
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:012x}",
        now.rotate_left(13) ^ seq.wrapping_mul(0x9e37_79b9)
    )
}

fn delegate_task(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let obj = args.as_object();
    let arg = |key: &str| obj.and_then(|m| m.get(key));
    let config_result = crate::rt::config::load_config(ctx.data_dir.join("config.json"));
    let config_opt = config_result.as_ref().ok();
    let raw_name = arg("name").and_then(Value::as_str).unwrap_or("");
    let target_name = comms::resolve_anima_name(raw_name, config_opt);

    let empty_instruction = Value::String(String::new());
    let instruction_value = arg("instruction").unwrap_or(&empty_instruction);
    let instruction = if py_truthy(instruction_value) {
        py_str(instruction_value)
    } else {
        String::new()
    };
    let summary_value = arg("summary").unwrap_or(&Value::Null);
    let summary = if py_truthy(summary_value) {
        py_str(summary_value)
    } else {
        instruction.chars().take(100).collect()
    };
    let acceptance: Vec<Value> = match arg("acceptance_criteria") {
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => items.clone(),
        _ => Vec::new(),
    };
    let workspace_raw = match arg("workspace") {
        Some(Value::String(s)) if py_truthy(&Value::String(s.clone())) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) if py_truthy(other) => Some(py_str(other)),
        _ => None,
    };
    let working_directory = if let Some(workspace) = &workspace_raw {
        match dispatch::resolve_workspace_with_config(&ctx.data_dir, workspace) {
            Ok(path) => path,
            Err(err) => {
                let detail = validation_message(&err).unwrap_or_else(|| err.to_string());
                let message = format!("Workspace resolution failed: {detail}");
                return Ok(error_result_extras(
                    "InvalidArguments",
                    &message,
                    None,
                    Some(&detail),
                ));
            }
        }
    } else {
        std::path::PathBuf::new()
    };
    let model = match arg("model") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Ok(error_result("InvalidArguments", "model must be a string"));
        }
    };
    let subject = match arg("subject") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Ok(error_result("InvalidArguments", "subject must be a string"));
        }
    };
    let version = match arg("version") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Ok(error_result("InvalidArguments", "version must be a string"));
        }
    };
    if target_name.is_empty() {
        return Ok(error_result("InvalidArguments", "name is required"));
    }
    if instruction.is_empty() {
        return Ok(error_result("InvalidArguments", "instruction is required"));
    }
    if target_name == ctx.anima {
        return Ok(error_result(
            "PermissionDenied",
            &assets::t("handler.self_operation_denied", &[]),
        ));
    }
    let config = match &config_result {
        Ok(config) => config,
        Err(err) => {
            return Ok(error_result(
                "ConfigError",
                &assets::t(
                    "handler.config_load_failed",
                    &[("e", err.to_string().as_str())],
                ),
            ));
        }
    };
    let target_cfg = match config.animas.get(&target_name) {
        Some(cfg) => cfg,
        None => {
            return Ok(error_result(
                "AnimaNotFound",
                &assets::t(
                    "handler.anima_not_found",
                    &[("target_name", target_name.as_str())],
                ),
            ));
        }
    };
    if target_cfg.supervisor.as_deref() != Some(ctx.anima.as_str()) {
        let supervisor = target_cfg
            .supervisor
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .unwrap_or_else(|| Value::String(assets::t("handler.none_value", &[])));
        let mut context = Map::new();
        context.insert("supervisor".into(), supervisor);
        return Ok(error_result_extras(
            "PermissionDenied",
            &assets::t(
                "handler.not_direct_subordinate",
                &[("target_name", target_name.as_str())],
            ),
            Some(Value::Object(context)),
            None,
        ));
    }
    if !model.is_empty()
        && let Some(error) = dispatch::validate_model_override(&ctx.data_dir, &target_name, &model)
    {
        return Ok(error_result(
            "InvalidArguments",
            &assets::t("tooling.model_list_hint", &[("error", error.as_str())]),
        ));
    }
    let animas_dir = crate::rt::paths::animas_dir_in(&ctx.data_dir);
    let (from_readable, from_company) =
        comms::read_anima_company_checked(&animas_dir.join(&ctx.anima));
    let (to_readable, to_company) =
        comms::read_anima_company_checked(&animas_dir.join(&target_name));
    if from_readable && to_readable {
        if from_company.is_some() && to_company.is_some() && from_company != to_company {
            let display =
                comms::company_display_name(to_company.as_deref().unwrap_or(""), &ctx.data_dir);
            return Ok(assets::t(
                "handler.cross_company_delegation_blocked",
                &[("display_name", display.as_str())],
            ));
        }
    } else {
        return Ok(assets::t("handler.company_boundary_unverifiable", &[]));
    }

    let sub_task_id = delegation_id(ctx);
    let tracking_task_id = sub_task_id.clone();
    let fixed = (clock_for(ctx))();
    let utc = fixed.with_timezone(&Utc).fixed_offset();
    let submitted_at = format_iso(&utc);
    let mut task_desc = Map::new();
    task_desc.insert("task_type".into(), Value::String("llm".into()));
    task_desc.insert("task_id".into(), Value::String(sub_task_id.clone()));
    task_desc.insert("title".into(), Value::String(summary.clone()));
    task_desc.insert("description".into(), Value::String(instruction.clone()));
    task_desc.insert("context".into(), Value::String(String::new()));
    task_desc.insert(
        "acceptance_criteria".into(),
        Value::Array(acceptance.clone()),
    );
    task_desc.insert("constraints".into(), Value::Array(vec![]));
    task_desc.insert("file_paths".into(), Value::Array(vec![]));
    task_desc.insert("submitted_by".into(), Value::String(ctx.anima.clone()));
    task_desc.insert("submitted_at".into(), Value::String(submitted_at));
    task_desc.insert("reply_to".into(), Value::String(ctx.anima.clone()));
    task_desc.insert("source".into(), Value::String("delegation".into()));
    let goal_thread = crate::rt::goals::goal_id_from_trigger(&ctx.trigger)
        .map(crate::rt::goals::goal_thread_id)
        .or_else(|| {
            crate::rt::goals::goal_id_from_thread(&ctx.thread_id).map(|_| ctx.thread_id.clone())
        });
    if let Some(thread) = goal_thread {
        task_desc.insert("thread_id".into(), Value::String(thread));
    }
    task_desc.insert(
        "working_directory".into(),
        Value::String(if working_directory.as_os_str().is_empty() {
            String::new()
        } else {
            working_directory.to_string_lossy().into_owned()
        }),
    );
    task_desc.insert("model".into(), Value::String(model.clone()));
    task_desc.insert("subject".into(), Value::String(subject.clone()));
    task_desc.insert("version".into(), Value::String(version.clone()));
    let task_desc_value = Value::Object(task_desc);
    let target_dir = animas_dir.join(&target_name);
    let published = match manager_for_dir(ctx, &target_dir, false).and_then(|manager| {
        dispatch::publish_delegation(&manager, &task_desc_value, &ctx.anima, &tracking_task_id)
    }) {
        Ok(result) => result,
        Err(err) => {
            if let Some(message) = validation_message(&err) {
                return Ok(error_result("InvalidArguments", &message));
            }
            if dispatch::is_task_storage_unavailable(&err) {
                let prepared = match dispatch::validate_task_payloads(
                    &target_dir,
                    std::slice::from_ref(&task_desc_value),
                    None,
                    true,
                ) {
                    Ok(prepared) => prepared
                        .into_iter()
                        .next()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default(),
                    Err(err) => {
                        if let Some(message) = validation_message(&err) {
                            return Ok(error_result("InvalidArguments", &message));
                        }
                        return Ok(error_result("PersistenceFailed", &err.to_string()));
                    }
                };
                let mut prepared = prepared;
                if !prepared.contains_key("relay_chain") {
                    prepared.insert(
                        "relay_chain".into(),
                        Value::Array(vec![Value::String(ctx.anima.clone())]),
                    );
                }
                let mut payload = Map::new();
                payload.insert("delegator".into(), Value::String(ctx.anima.clone()));
                payload.insert("target".into(), Value::String(target_name.clone()));
                payload.insert(
                    "instruction".into(),
                    prepared
                        .get("description")
                        .cloned()
                        .unwrap_or_else(|| Value::String(instruction.clone())),
                );
                payload.insert(
                    "summary".into(),
                    prepared
                        .get("title")
                        .cloned()
                        .unwrap_or_else(|| Value::String(summary.clone())),
                );
                payload.insert("sub_task_id".into(), Value::String(sub_task_id.clone()));
                payload.insert(
                    "tracking_task_id".into(),
                    Value::String(tracking_task_id.clone()),
                );
                payload.insert(
                    "workspace".into(),
                    prepared
                        .get("working_directory")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
                payload.insert(
                    "acceptance_criteria".into(),
                    prepared
                        .get("acceptance_criteria")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(vec![])),
                );
                payload.insert(
                    "model".into(),
                    prepared
                        .get("model")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new())),
                );
                payload.insert("subject".into(), Value::String(subject.clone()));
                payload.insert("version".into(), Value::String(version.clone()));
                payload.insert("execution_input".into(), Value::Object(prepared));
                match crate::rt::mcp::tasks_host::proxy_delegate_task(
                    &ctx.data_dir,
                    &Value::Object(payload),
                ) {
                    Ok(result) => result,
                    Err(err) => {
                        return Ok(error_result("PersistenceFailed", &err));
                    }
                }
            } else {
                return Ok(error_result("PersistenceFailed", &err.to_string()));
            }
        }
    };
    let sub_task_id = published.task_id.clone();
    let tracking_task_id = published.task_id.clone();
    let deduplicated = published.deduplicated;
    let mut notified = false;
    let dm_result = if deduplicated {
        assets::t(
            "handler.delegation_deduplicated",
            &[("task_id", sub_task_id.as_str())],
        )
    } else {
        let shared = crate::rt::paths::shared_dir_in(&ctx.data_dir);
        let messenger = Messenger::with_clock_arc(&shared, &ctx.anima, clock_for(ctx)).ok();
        match messenger {
            None => assets::t("handler.messenger_not_set", &[]),
            Some(messenger) => {
                let dm_enabled = config_result
                    .as_ref()
                    .map(|c| c.heartbeat.delegation_dm_enabled)
                    .unwrap_or(true);
                if !dm_enabled {
                    assets::t("handler.delegation_dm_skipped", &[])
                } else {
                    let content = assets::t(
                        "handler.delegation_dm_content",
                        &[
                            ("instruction", instruction.as_str()),
                            ("task_id", sub_task_id.as_str()),
                        ],
                    );
                    let mut meta = Map::new();
                    meta.insert("task_id".into(), Value::String(sub_task_id.clone()));
                    let origin_chain = comms::build_outgoing_origin_chain(
                        &ctx.session_origin,
                        &ctx.session_origin_chain,
                    );
                    let options = SendOptions {
                        intent: "delegation".into(),
                        origin_chain,
                        meta,
                        ..SendOptions::default()
                    };
                    match messenger.send_with(&target_name, &content, options) {
                        Ok(_) => {
                            notified = true;
                            assets::t("handler.dm_sent", &[])
                        }
                        Err(err) => {
                            assets::t("handler.dm_send_failed", &[("e", err.to_string().as_str())])
                        }
                    }
                }
            }
        }
    };
    let summary_preview: String = summary.chars().take(80).collect();
    let mut warning: Option<String> = None;
    let sock = ctx
        .data_dir
        .join("run")
        .join("sockets")
        .join(format!("{target_name}.sock"));
    if !sock.exists() {
        let status_path = target_dir.join("status.json");
        if let Ok(text) = std::fs::read_to_string(&status_path)
            && let Ok(Value::Object(status)) = serde_json::from_str::<Value>(&text)
            && !status.get("enabled").map(py_truthy).unwrap_or(true)
        {
            warning = Some(assets::t(
                "handler.subordinate_disabled_warning",
                &[("target_name", target_name.as_str())],
            ));
        }
    }
    let mut meta = Map::new();
    meta.insert("target".into(), Value::String(target_name.clone()));
    meta.insert(
        "own_task_id".into(),
        Value::String(tracking_task_id.clone()),
    );
    meta.insert("sub_task_id".into(), Value::String(sub_task_id.clone()));
    meta.insert("deduplicated".into(), Value::Bool(deduplicated));
    let activity_summary = if deduplicated {
        assets::t(
            "handler.delegate_dedup_log",
            &[
                ("target_name", target_name.as_str()),
                ("task_id", sub_task_id.as_str()),
                ("summary", summary_preview.as_str()),
            ],
        )
    } else {
        assets::t(
            "handler.delegate_log",
            &[
                ("target_name", target_name.as_str()),
                ("summary", summary_preview.as_str()),
            ],
        )
    };
    activity_for(ctx).log(
        "tool_use",
        ActivityFields {
            tool: "delegate_task".into(),
            summary: activity_summary,
            meta,
            ..ActivityFields::default()
        },
    )?;
    let mut note = if deduplicated {
        assets::t(
            "handler.delegation_deduplicated_note",
            &[
                ("target_name", target_name.as_str()),
                ("task_id", sub_task_id.as_str()),
            ],
        )
    } else {
        assets::t(
            "handler.delegated_success",
            &[
                ("target_name", target_name.as_str()),
                ("sub_id", sub_task_id.as_str()),
                ("own_id", tracking_task_id.as_str()),
                ("dm_result", dm_result.as_str()),
            ],
        )
    };
    if let Some(warning) = warning {
        note.push_str(&warning);
    }
    let mut result = Map::new();
    result.insert("task_id".into(), Value::String(sub_task_id));
    result.insert("status".into(), Value::String(published.status));
    result.insert("deduplicated".into(), Value::Bool(deduplicated));
    result.insert("notified".into(), Value::Bool(notified));
    result.insert("note".into(), Value::String(note));
    Ok(serialize_json_compact(&Value::Object(result)))
}

/// Track delegated tasks (`handler_delegation.py:263-313`), exposed for the web/CLI layer.
pub fn task_tracker(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let obj = args.as_object();
    let status_value = obj
        .and_then(|m| m.get("status"))
        .cloned()
        .unwrap_or_else(|| Value::String("active".into()));
    let status_filter = match status_value.as_str() {
        Some(text) => text.to_string(),
        None => py_str(&status_value),
    };
    let include_archived = status_value != Value::String("active".into());
    let tasks = match manager_for(ctx, true) {
        Ok(manager) => manager.load_all(include_archived)?,
        Err(err) if dispatch::is_task_storage_unavailable(&err) => {
            crate::rt::mcp::tasks_host::read_tasks_via_server(
                &ctx.anima_dir,
                include_archived,
                None,
            )?
            .into_values()
            .collect::<Vec<_>>()
        }
        Err(err) => return Err(err),
    };
    let delegated: Vec<&TaskEntry> = tasks
        .iter()
        .filter(|task| {
            task.meta
                .get("delegated_to")
                .map(py_truthy)
                .unwrap_or(false)
        })
        .collect();
    if delegated.is_empty() {
        return Ok(assets::t("handler.no_delegated_tasks", &[]));
    }
    let mut results: Vec<Value> = Vec::new();
    for task in delegated {
        let meta = &task.meta;
        let delegated_to = meta
            .get("delegated_to")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let subordinate_status = meta
            .get("delegated_status")
            .cloned()
            .unwrap_or_else(|| Value::String(task.status.clone()));
        let mut entry = Map::new();
        entry.insert("my_task_id".into(), Value::String(task.task_id.clone()));
        entry.insert("delegated_to".into(), delegated_to);
        entry.insert("summary".into(), Value::String(task.summary.clone()));
        entry.insert("delegated_at".into(), Value::String(task.ts.clone()));
        entry.insert("subordinate_status".into(), subordinate_status.clone());
        entry.insert(
            "last_updated".into(),
            Value::String(task.updated_at.clone()),
        );
        if let Some(waiting) = meta.get("waiting_for")
            && py_truthy(waiting)
        {
            entry.insert("waiting_for".into(), waiting.clone());
        }
        if let Some(deps) = meta.get("depends_on")
            && py_truthy(deps)
        {
            entry.insert("depends_on".into(), deps.clone());
        }
        let terminal = matches!(
            subordinate_status.as_str(),
            Some("done") | Some("cancelled")
        );
        if status_filter == "active" && terminal {
            continue;
        }
        if status_filter == "completed" && !terminal {
            continue;
        }
        results.push(Value::Object(entry));
    }
    activity_for(ctx).log(
        "tool_use",
        ActivityFields {
            tool: "task_tracker".into(),
            summary: assets::t(
                "handler.task_tracker_log",
                &[
                    ("status", status_filter.as_str()),
                    ("count", results.len().to_string().as_str()),
                ],
            ),
            ..ActivityFields::default()
        },
    )?;
    if results.is_empty() {
        return Ok(assets::t(
            "handler.no_matching_delegated",
            &[("status", status_filter.as_str())],
        ));
    }
    Ok(serialize_json(&Value::Array(results), Some(2), false))
}
