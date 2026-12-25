//! Host-side task routes and sandbox permission fallback (`server/routes/internal.py`).
use crate::rt::board::dispatch::{self, ValidationError};
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::store::{AttemptIdentity, Board};
use crate::rt::internal_auth;
use crate::rt::mcp::tasks::UpdateError;
use crate::rt::state::serialize_json_compact;
use anyhow::{Context, Result};
use indexmap::IndexMap;
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// HTTP-shaped host error: status code plus exact JSON body.
#[derive(Debug, Clone)]
pub struct HostError {
    pub status: u16,
    pub body: serde_json::Value,
}

impl HostError {
    fn detail(status: u16, detail: impl Into<String>) -> Self {
        let mut map = serde_json::Map::new();
        map.insert("detail".into(), serde_json::Value::String(detail.into()));
        Self {
            status,
            body: serde_json::Value::Object(map),
        }
    }

    fn typed(status: u16, error_type: &str, field: &str, value: serde_json::Value) -> Self {
        let mut map = serde_json::Map::new();
        map.insert(
            "error_type".into(),
            serde_json::Value::String(error_type.into()),
        );
        map.insert(field.into(), value);
        Self {
            status,
            body: serde_json::Value::Object(map),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.body.get("detail").and_then(serde_json::Value::as_str) {
            Some(detail) => f.write_str(detail),
            None => write!(f, "HTTP {}", self.status),
        }
    }
}

impl std::error::Error for HostError {}

fn field_error(
    kind: &str,
    field: &str,
    msg: &str,
    input: serde_json::Value,
    expected: Option<&str>,
) -> HostError {
    let mut item = serde_json::Map::new();
    item.insert("type".into(), serde_json::Value::String(kind.into()));
    item.insert(
        "loc".into(),
        serde_json::Value::Array(vec![
            serde_json::Value::String("body".into()),
            serde_json::Value::String(field.into()),
        ]),
    );
    item.insert("msg".into(), serde_json::Value::String(msg.into()));
    item.insert("input".into(), input);
    if let Some(expected) = expected {
        let mut ctx = serde_json::Map::new();
        ctx.insert(
            "expected".into(),
            serde_json::Value::String(expected.into()),
        );
        item.insert("ctx".into(), serde_json::Value::Object(ctx));
    }
    let mut map = serde_json::Map::new();
    map.insert(
        "detail".into(),
        serde_json::Value::Array(vec![serde_json::Value::Object(item)]),
    );
    HostError {
        status: 422,
        body: serde_json::Value::Object(map),
    }
}

fn missing_field(payload: &serde_json::Value, field: &str) -> HostError {
    field_error("missing", field, "Field required", payload.clone(), None)
}

fn required_string(payload: &serde_json::Value, field: &str) -> Result<String, HostError> {
    match payload.get(field) {
        None => Err(missing_field(payload, field)),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(field_error(
            "string_type",
            field,
            "Input should be a valid string",
            other.clone(),
            None,
        )),
    }
}

fn optional_string(
    payload: &serde_json::Value,
    field: &str,
    default: &str,
) -> Result<String, HostError> {
    match payload.get(field) {
        None => Ok(default.to_string()),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(field_error(
            "string_type",
            field,
            "Input should be a valid string",
            other.clone(),
            None,
        )),
    }
}

fn optional_nullable_string(
    payload: &serde_json::Value,
    field: &str,
) -> Result<Option<String>, HostError> {
    match payload.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(field_error(
            "string_type",
            field,
            "Input should be a valid string",
            other.clone(),
            None,
        )),
    }
}

fn optional_bool(payload: &serde_json::Value, field: &str) -> Result<bool, HostError> {
    match payload.get(field) {
        None => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(serde_json::Value::Number(value)) => match value.as_i64() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(field_error(
                "bool_parsing",
                field,
                "Input should be a valid boolean, unable to interpret input",
                serde_json::Value::Number(value.clone()),
                None,
            )),
        },
        Some(serde_json::Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "t" | "y" => Ok(true),
            "false" | "0" | "no" | "off" | "f" | "n" => Ok(false),
            _ => Err(field_error(
                "bool_parsing",
                field,
                "Input should be a valid boolean, unable to interpret input",
                serde_json::Value::String(text.clone()),
                None,
            )),
        },
        Some(other) => Err(field_error(
            "bool_type",
            field,
            "Input should be a valid boolean",
            other.clone(),
            None,
        )),
    }
}

fn optional_object(
    payload: &serde_json::Value,
    field: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, HostError> {
    match payload.get(field) {
        None => Ok(serde_json::Map::new()),
        Some(serde_json::Value::Object(value)) => Ok(value.clone()),
        Some(other) => Err(field_error(
            "dict_type",
            field,
            "Input should be a valid dictionary",
            other.clone(),
            None,
        )),
    }
}

fn optional_nullable_object(
    payload: &serde_json::Value,
    field: &str,
) -> Result<Option<serde_json::Value>, HostError> {
    match payload.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(value)) => {
            Ok(Some(serde_json::Value::Object(value.clone())))
        }
        Some(other) => Err(field_error(
            "dict_type",
            field,
            "Input should be a valid dictionary",
            other.clone(),
            None,
        )),
    }
}

fn validate_attempt_identity(payload: &serde_json::Value) -> Result<(), HostError> {
    match payload.get("attempt_identity") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(serde_json::Value::Object(map)) => {
            if map.values().all(serde_json::Value::is_string) {
                Ok(())
            } else {
                Err(field_error(
                    "string_type",
                    "attempt_identity",
                    "Input should be a valid string",
                    serde_json::Value::Object(map.clone()),
                    None,
                ))
            }
        }
        Some(other) => Err(field_error(
            "dict_type",
            "attempt_identity",
            "Input should be a valid dictionary",
            other.clone(),
            None,
        )),
    }
}

fn validate_update_payload(
    payload: &serde_json::Value,
) -> Result<(Option<String>, bool), HostError> {
    required_string(payload, "anima_name")?;
    required_string(payload, "task_id")?;
    let status = match payload.get("status") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value))
            if ["pending", "in_progress", "done", "cancelled"].contains(&value.as_str()) =>
        {
            Some(value.clone())
        }
        Some(other) => {
            return Err(field_error(
                "literal_error",
                "status",
                "Input should be 'pending', 'in_progress', 'done' or 'cancelled'",
                other.clone(),
                Some("'pending', 'in_progress', 'done' or 'cancelled'"),
            ));
        }
    };
    optional_object(payload, "meta")?;
    optional_nullable_string(payload, "summary")?;
    let resume = optional_bool(payload, "resume")?;
    optional_nullable_object(payload, "waiting_for")?;
    optional_nullable_string(payload, "scope_note")?;
    validate_attempt_identity(payload)?;
    Ok((status, resume))
}

fn validate_submit_payload(payload: &serde_json::Value) -> Result<String, HostError> {
    required_string(payload, "anima_name")?;
    match payload.get("tasks") {
        None => return Err(missing_field(payload, "tasks")),
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if !item.is_object() {
                    return Err(field_error(
                        "dict_type",
                        "tasks",
                        "Input should be a valid dictionary",
                        item.clone(),
                        None,
                    ));
                }
            }
        }
        Some(other) => {
            return Err(field_error(
                "list_type",
                "tasks",
                "Input should be a valid list",
                other.clone(),
                None,
            ));
        }
    }
    let source = match payload.get("source") {
        None => "anima".to_string(),
        Some(serde_json::Value::String(value)) if value == "human" || value == "anima" => {
            value.clone()
        }
        Some(other) => {
            return Err(field_error(
                "literal_error",
                "source",
                "Input should be 'human' or 'anima'",
                other.clone(),
                Some("'human' or 'anima'"),
            ));
        }
    };
    optional_object(payload, "meta")?;
    validate_attempt_identity(payload)?;
    Ok(source)
}

fn validate_delegate_payload(payload: &serde_json::Value) -> Result<(), HostError> {
    for field in [
        "delegator",
        "target",
        "instruction",
        "summary",
        "sub_task_id",
        "tracking_task_id",
    ] {
        required_string(payload, field)?;
    }
    for field in ["workspace", "model", "subject", "version"] {
        optional_string(payload, field, "")?;
    }
    match payload.get("acceptance_criteria") {
        None => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if !item.is_string() {
                    return Err(field_error(
                        "string_type",
                        "acceptance_criteria",
                        "Input should be a valid string",
                        item.clone(),
                        None,
                    ));
                }
            }
        }
        Some(other) => {
            return Err(field_error(
                "list_type",
                "acceptance_criteria",
                "Input should be a valid list",
                other.clone(),
                None,
            ));
        }
    }
    optional_nullable_object(payload, "execution_input")?;
    validate_attempt_identity(payload)?;
    Ok(())
}

fn animas_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("animas")
}

fn apply_attempt_identity(board: &Board, payload: &serde_json::Value) -> Result<()> {
    let identity = match payload.get("attempt_identity") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(AttemptIdentity::from_json_value(value)?),
    };
    board.set_attempt_identity(identity);
    Ok(())
}

fn clear_attempt_identity(board: &Board) {
    board.set_attempt_identity(None);
}

fn value_string(payload: &serde_json::Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn value_object(
    payload: &serde_json::Value,
    key: &str,
) -> serde_json::Map<String, serde_json::Value> {
    payload
        .get(key)
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn value_bool(payload: &serde_json::Value, key: &str) -> bool {
    match payload.get(key) {
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::String(value)) => value.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// GET `/internal/tasks`.
pub fn internal_tasks(
    data_dir: &Path,
    query: &serde_json::Value,
) -> Result<serde_json::Value, HostError> {
    let anima_name = value_string(query, "anima_name");
    if !internal_auth::valid_anima_name(&anima_name) {
        return Err(HostError::detail(400, "Invalid anima name"));
    }
    let anima_dir = animas_dir(data_dir).join(&anima_name);
    if !anima_dir.is_dir() {
        return Err(HostError::detail(404, "Anima directory not found"));
    }
    let include_archived = value_bool(query, "include_archived");
    let task_id = query
        .get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let task_ids: Option<Vec<String>> = match query.get("task_ids") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect(),
        ),
        Some(serde_json::Value::String(text)) => Some(vec![text.clone()]),
        Some(_) => return Err(HostError::detail(422, "Invalid task_ids")),
    };
    let manager = TaskQueueManager::new(&anima_dir, true)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    let result = (|| -> Result<serde_json::Value> {
        let store = &manager.store;
        if task_id.is_some() && task_ids.is_none() {
            let entry = store.get(&anima_name, task_id.as_deref().unwrap_or(""), true)?;
            let tasks = match entry {
                Some(entry) => vec![serde_json::to_value(entry)?],
                None => Vec::new(),
            };
            let mut map = serde_json::Map::new();
            map.insert("tasks".into(), serde_json::Value::Array(tasks));
            map.insert("input_ids".into(), serde_json::Value::Array(Vec::new()));
            return Ok(serde_json::Value::Object(map));
        }
        let (entries, executable) =
            store.read_selection(&anima_name, task_ids.as_deref(), include_archived)?;
        let mut ids: Vec<String> = executable.into_iter().collect();
        ids.sort();
        let input_ids =
            serde_json::Value::Array(ids.into_iter().map(serde_json::Value::String).collect());
        let mut map = serde_json::Map::new();
        if task_ids.is_some() {
            let mut selection = serde_json::Map::new();
            for (key, entry) in entries.iter() {
                selection.insert(key.clone(), serde_json::to_value(entry)?);
            }
            map.insert("selection".into(), serde_json::Value::Object(selection));
        } else {
            let mut tasks = Vec::new();
            for entry in entries.values() {
                tasks.push(serde_json::to_value(entry)?);
            }
            map.insert("tasks".into(), serde_json::Value::Array(tasks));
        }
        map.insert("input_ids".into(), input_ids);
        Ok(serde_json::Value::Object(map))
    })();
    result.map_err(|err| HostError::detail(500, err.to_string()))
}

/// POST `/internal/submit-tasks`.
pub fn internal_submit_tasks(
    data_dir: &Path,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, HostError> {
    let source_validated = validate_submit_payload(payload)?;
    let anima_name = value_string(payload, "anima_name");
    if !internal_auth::valid_anima_name(&anima_name) {
        return Err(HostError::detail(400, "Invalid anima name"));
    }
    let anima_dir = animas_dir(data_dir).join(&anima_name);
    if !anima_dir.is_dir() {
        return Err(HostError::detail(404, "Anima directory not found"));
    }
    let tasks = payload
        .get("tasks")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let source = source_validated;
    let meta = value_object(payload, "meta");
    let manager = TaskQueueManager::new(&anima_dir, false)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    apply_attempt_identity(&manager.store, payload)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    let result = dispatch::publish_tasks(&manager, &tasks, &source, Some(&meta));
    clear_attempt_identity(&manager.store);
    match result {
        Ok(entries) => {
            let mut map = serde_json::Map::new();
            map.insert("ok".into(), serde_json::Value::Bool(true));
            let values = entries
                .iter()
                .map(serde_json::to_value)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|err| HostError::detail(500, err.to_string()))?;
            map.insert("tasks".into(), serde_json::Value::Array(values));
            Ok(serde_json::Value::Object(map))
        }
        Err(err) if err.downcast_ref::<ValidationError>().is_some() => {
            Err(HostError::detail(422, err.to_string()))
        }
        Err(err) => Err(HostError::detail(500, err.to_string())),
    }
}

/// POST `/internal/delegate-task`.
pub fn internal_delegate_task(
    data_dir: &Path,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, HostError> {
    validate_delegate_payload(payload)?;
    let delegator = value_string(payload, "delegator");
    let target = value_string(payload, "target");
    if !internal_auth::valid_anima_name(&delegator) || !internal_auth::valid_anima_name(&target) {
        return Err(HostError::detail(400, "Invalid anima name"));
    }
    let animas = animas_dir(data_dir);
    let target_dir = animas.join(&target);
    let delegator_dir = animas.join(&delegator);
    if !target_dir.is_dir() || !delegator_dir.is_dir() {
        let missing = if !target_dir.is_dir() {
            &target
        } else {
            &delegator
        };
        return Err(HostError::detail(
            404,
            format!("Anima directory not found: {missing}"),
        ));
    }
    let (from_readable, from_company) =
        crate::rt::mcp::comms::checked_company_membership(&delegator, &animas);
    let (to_readable, to_company) =
        crate::rt::mcp::comms::checked_company_membership(&target, &animas);
    if !from_readable || !to_readable {
        return Err(HostError::detail(503, "Company membership unreadable"));
    }
    let cross = match (&from_company, &to_company) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    if cross {
        let display = crate::rt::mcp::comms::company_display_name(
            to_company.as_deref().unwrap_or(""),
            data_dir,
        );
        return Err(HostError::detail(
            403,
            format!("Cross-company delegation blocked: {delegator} -> {target} ({display})"),
        ));
    }
    let instruction = value_string(payload, "instruction");
    let summary = value_string(payload, "summary");
    let sub_task_id = value_string(payload, "sub_task_id");
    let tracking_task_id = value_string(payload, "tracking_task_id");
    let workspace = value_string(payload, "workspace");
    let acceptance_criteria = payload
        .get("acceptance_criteria")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|item| serde_json::Value::String(item.to_string()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let model = value_string(payload, "model");
    let subject = value_string(payload, "subject");
    let version = value_string(payload, "version");
    let submitted_at = crate::rt::state::format_iso(&chrono::Utc::now().fixed_offset());
    let mut task = serde_json::Map::new();
    task.insert("task_type".into(), serde_json::Value::String("llm".into()));
    task.insert(
        "task_id".into(),
        serde_json::Value::String(sub_task_id.clone()),
    );
    task.insert("title".into(), serde_json::Value::String(summary));
    task.insert("description".into(), serde_json::Value::String(instruction));
    task.insert("context".into(), serde_json::Value::String(String::new()));
    task.insert(
        "acceptance_criteria".into(),
        serde_json::Value::Array(acceptance_criteria),
    );
    task.insert("constraints".into(), serde_json::Value::Array(Vec::new()));
    task.insert("file_paths".into(), serde_json::Value::Array(Vec::new()));
    task.insert(
        "submitted_by".into(),
        serde_json::Value::String(delegator.clone()),
    );
    task.insert(
        "submitted_at".into(),
        serde_json::Value::String(submitted_at),
    );
    task.insert(
        "reply_to".into(),
        serde_json::Value::String(delegator.clone()),
    );
    task.insert(
        "source".into(),
        serde_json::Value::String("delegation".into()),
    );
    task.insert(
        "working_directory".into(),
        serde_json::Value::String(workspace),
    );
    task.insert("model".into(), serde_json::Value::String(model));
    task.insert("subject".into(), serde_json::Value::String(subject.clone()));
    task.insert("version".into(), serde_json::Value::String(version.clone()));
    if let Some(serde_json::Value::Object(execution_input)) = payload.get("execution_input") {
        let mut input = execution_input.clone();
        let input_task_id = input.get("task_id").and_then(serde_json::Value::as_str);
        if input_task_id != Some(sub_task_id.as_str()) {
            return Err(HostError::detail(
                422,
                "Delegated execution input task_id must match sub_task_id",
            ));
        }
        match input.get("submitted_by") {
            None => {}
            Some(serde_json::Value::String(value)) if value == &delegator => {}
            Some(_) => {
                return Err(HostError::detail(
                    422,
                    "Delegated execution input must retain its delegator",
                ));
            }
        }
        input
            .entry("submitted_by".to_string())
            .or_insert_with(|| serde_json::Value::String(delegator.clone()));
        if !subject.is_empty() && !input.contains_key("subject") {
            input.insert("subject".into(), serde_json::Value::String(subject));
        }
        if !version.is_empty() && !input.contains_key("version") {
            input.insert("version".into(), serde_json::Value::String(version));
        }
        task = input;
    }
    let target_manager = TaskQueueManager::new(&target_dir, false)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    apply_attempt_identity(&target_manager.store, payload)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    let result = dispatch::publish_delegation(
        &target_manager,
        &serde_json::Value::Object(task),
        &delegator,
        &tracking_task_id,
    );
    clear_attempt_identity(&target_manager.store);
    match result {
        Ok(published) => {
            let mut map = serde_json::Map::new();
            map.insert("ok".into(), serde_json::Value::Bool(true));
            map.insert(
                "sub_task_id".into(),
                serde_json::Value::String(published.task_id.clone()),
            );
            map.insert(
                "tracking_task_id".into(),
                serde_json::Value::String(tracking_task_id),
            );
            map.insert(
                "task_id".into(),
                serde_json::Value::String(published.task_id),
            );
            map.insert("status".into(), serde_json::Value::String(published.status));
            map.insert(
                "deduplicated".into(),
                serde_json::Value::Bool(published.deduplicated),
            );
            map.insert(
                "via_host".into(),
                serde_json::Value::Bool(published.via_host),
            );
            Ok(serde_json::Value::Object(map))
        }
        Err(err) if err.downcast_ref::<ValidationError>().is_some() => {
            Err(HostError::detail(422, err.to_string()))
        }
        Err(err) => Err(HostError::detail(500, err.to_string())),
    }
}

/// POST `/internal/update-task`.
pub fn internal_update_task(
    data_dir: &Path,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, HostError> {
    let (status, resume) = validate_update_payload(payload)?;
    let anima_name = value_string(payload, "anima_name");
    if !internal_auth::valid_anima_name(&anima_name) {
        return Err(HostError::detail(400, "Invalid anima name"));
    }
    let anima_dir = animas_dir(data_dir).join(&anima_name);
    if !anima_dir.is_dir() {
        return Err(HostError::detail(
            404,
            format!("Anima directory not found: {anima_name}"),
        ));
    }
    let task_id = value_string(payload, "task_id");
    let summary = payload
        .get("summary")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let meta = value_object(payload, "meta");
    let waiting_for = payload.get("waiting_for").filter(|v| !v.is_null()).cloned();
    let scope_note = payload
        .get("scope_note")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let meta_opt = if meta.is_empty() { None } else { Some(&meta) };
    let manager = TaskQueueManager::new(&anima_dir, false)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    apply_attempt_identity(&manager.store, payload)
        .map_err(|err| HostError::detail(500, err.to_string()))?;
    let result = dispatch::persist_task_update(
        &manager,
        &task_id,
        status.as_deref(),
        summary.as_deref(),
        resume,
        meta_opt,
        waiting_for.as_ref(),
        scope_note.as_deref(),
    );
    clear_attempt_identity(&manager.store);
    match result {
        Ok(Some(entry)) => {
            let mut map = serde_json::Map::new();
            map.insert("ok".into(), serde_json::Value::Bool(true));
            map.insert(
                "task".into(),
                serde_json::to_value(entry)
                    .map_err(|err| HostError::detail(500, err.to_string()))?,
            );
            Ok(serde_json::Value::Object(map))
        }
        Ok(None) => Err(HostError::detail(404, format!("Task not found: {task_id}"))),
        Err(err) => {
            let message = err.to_string();
            if let Some(owner) = message.strip_prefix("Task is owned by ") {
                return Err(HostError::typed(
                    409,
                    "TaskOwnedByOther",
                    "owner",
                    serde_json::Value::String(owner.to_string()),
                ));
            }
            let is_validation = err.downcast_ref::<ValidationError>().is_some();
            let invalid_condition = is_validation
                && (match status.as_deref() {
                    None => true,
                    Some("in_progress") => true,
                    _ => resume && status.as_deref() != Some("pending"),
                } || waiting_for.is_some()
                    || scope_note.is_some());
            if invalid_condition {
                Err(HostError::typed(
                    400,
                    "InvalidArguments",
                    "detail",
                    serde_json::Value::String(message),
                ))
            } else {
                Err(HostError::detail(500, message))
            }
        }
    }
}

#[derive(Debug)]
enum ProxyHttpError {
    Transport(String),
    Http { status: u16, body: String },
}

fn server_endpoint(
    data_dir: &Path,
    endpoint: &str,
) -> Result<(String, u16, String, String, String)> {
    let base_url = std::env::var("ANIMAWORKS_SERVER_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://localhost:18500".to_string());
    let rest = base_url.strip_prefix("http://").unwrap_or(&base_url);
    let (host_port, base_path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, String::new()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(80)),
        None => (host_port.to_string(), 80u16),
    };
    let token = std::env::var(internal_auth::ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string(data_dir.join("run/internal_api.auth"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    let path = format!(
        "{base_path}/api/internal/{}",
        endpoint.trim_start_matches('/')
    );
    Ok((host, port, path, token, base_url))
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, String)> {
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (headers, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b),
        None => return Err(anyhow::anyhow!("malformed HTTP response")),
    };
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let chunked = headers.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    if !chunked {
        return Ok((status, body.to_string()));
    }
    let mut decoded = String::new();
    let mut rest = body;
    while let Some((size_line, after)) = rest.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size_line.trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        if after.len() < size {
            break;
        }
        decoded.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    Ok((status, decoded))
}

fn percent_encode_query(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else if ch == ' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn proxy_get_json(
    data_dir: &Path,
    endpoint: &str,
    query: &str,
) -> std::result::Result<(u16, String), ProxyHttpError> {
    let (host, port, path, token, _) = server_endpoint(data_dir, endpoint)
        .map_err(|err| ProxyHttpError::Transport(err.to_string()))?;
    let path = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };
    let mut request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\n");
    if !token.is_empty() {
        request.push_str(&format!("{}: {token}\r\n", internal_auth::HEADER));
    }
    request.push_str("Connection: close\r\n\r\n");
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|err| ProxyHttpError::Transport(err.to_string()))?;
    let addr = addrs
        .into_iter()
        .next()
        .ok_or_else(|| ProxyHttpError::Transport("no address".to_string()))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|err| ProxyHttpError::Transport(err.to_string()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    stream
        .write_all(request.as_bytes())
        .map_err(|err| ProxyHttpError::Transport(err.to_string()))?;
    read_http_response(&mut stream).map_err(|err| ProxyHttpError::Transport(err.to_string()))
}

fn data_dir_for_anima_dir(anima_dir: &Path) -> std::path::PathBuf {
    anima_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(anima_dir)
        .to_path_buf()
}

fn parse_task_entry(value: &serde_json::Value) -> Result<TaskEntry> {
    serde_json::from_value::<TaskEntry>(value.clone())
        .map_err(|err| anyhow::anyhow!(err.to_string()))
}

fn ensure_get_ok(status: u16, body: &str) -> Result<serde_json::Value> {
    let value = parse_proxy_body(status, body);
    if (200..300).contains(&status) {
        return Ok(value);
    }
    let detail = value
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(body)
        .to_string();
    Err(anyhow::anyhow!("HTTP {status}: {detail}"))
}

/// v1 `read_selection_via_server` (`dispatch.py:272-282`).
pub(crate) fn read_selection_via_server(
    anima_dir: &Path,
    ids: Option<&[String]>,
) -> Result<(IndexMap<String, TaskEntry>, HashSet<String>)> {
    let data_dir = data_dir_for_anima_dir(anima_dir);
    let anima_name = anima_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut query = format!("anima_name={}", percent_encode_query(anima_name));
    if let Some(ids) = ids {
        for id in ids {
            query.push_str("&task_ids=");
            query.push_str(&percent_encode_query(id));
        }
    }
    let (status, body) = proxy_get_json(&data_dir, "tasks", &query).map_err(|err| match err {
        ProxyHttpError::Transport(message) => anyhow::anyhow!(message),
        ProxyHttpError::Http { body, .. } => anyhow::anyhow!(body),
    })?;
    let value = ensure_get_ok(status, &body)?;
    let mut entries = IndexMap::new();
    if ids.is_some() {
        if let Some(selection) = value
            .get("selection")
            .and_then(serde_json::Value::as_object)
        {
            for (key, row) in selection {
                entries.insert(key.clone(), parse_task_entry(row)?);
            }
        }
    } else if let Some(tasks) = value.get("tasks").and_then(serde_json::Value::as_array) {
        for row in tasks {
            let entry = parse_task_entry(row)?;
            entries.insert(entry.task_id.clone(), entry);
        }
    }
    let executable: HashSet<String> = value
        .get("input_ids")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    Ok((entries, executable))
}

/// v1 `read_tasks_via_server` (`dispatch.py:262-269`).
pub(crate) fn read_tasks_via_server(
    anima_dir: &Path,
    include_archived: bool,
    task_id: Option<&str>,
) -> Result<IndexMap<String, TaskEntry>> {
    let data_dir = data_dir_for_anima_dir(anima_dir);
    let anima_name = anima_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut query = format!(
        "anima_name={}&include_archived={}",
        percent_encode_query(anima_name),
        if include_archived { "true" } else { "false" }
    );
    if let Some(task_id) = task_id {
        query.push_str("&task_id=");
        query.push_str(&percent_encode_query(task_id));
    }
    let (status, body) = proxy_get_json(&data_dir, "tasks", &query).map_err(|err| match err {
        ProxyHttpError::Transport(message) => anyhow::anyhow!(message),
        ProxyHttpError::Http { body, .. } => anyhow::anyhow!(body),
    })?;
    let value = ensure_get_ok(status, &body)?;
    let mut entries = IndexMap::new();
    if let Some(tasks) = value.get("tasks").and_then(serde_json::Value::as_array) {
        for row in tasks {
            let entry = parse_task_entry(row)?;
            entries.insert(entry.task_id.clone(), entry);
        }
    }
    Ok(entries)
}

fn proxy_post_json(
    data_dir: &Path,
    endpoint: &str,
    payload: &serde_json::Value,
) -> std::result::Result<(u16, String), ProxyHttpError> {
    let (host, port, path, token, _) = server_endpoint(data_dir, endpoint)
        .map_err(|err| ProxyHttpError::Transport(err.to_string()))?;
    let body = serialize_json_compact(payload);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let result = (|| -> std::result::Result<(u16, String), String> {
            let mut request = format!(
                "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            );
            if !token.is_empty() {
                request.push_str(&format!("{}: {token}\r\n", internal_auth::HEADER));
            }
            request.push_str("Connection: close\r\n\r\n");
            request.push_str(&body);
            let addrs = (host.as_str(), port)
                .to_socket_addrs()
                .map_err(|err| err.to_string())?;
            let addr = addrs
                .into_iter()
                .next()
                .ok_or_else(|| "no address".to_string())?;
            let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
                .map_err(|err| err.to_string())?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            stream
                .write_all(request.as_bytes())
                .map_err(|err| err.to_string())?;
            read_http_response(&mut stream).map_err(|err| err.to_string())
        })();
        match result {
            Ok((status, response)) => {
                if status >= 500 && attempt == 1 {
                    continue;
                }
                return Ok((status, response));
            }
            Err(message) => {
                if attempt == 1 {
                    continue;
                }
                return Err(ProxyHttpError::Transport(message));
            }
        }
    }
}

/// POST an internal API route from a sandboxed tool process (v1
/// `core.internal_api.host_api.post`). Returns the status and body.
pub(crate) fn post_internal_json(
    data_dir: &Path,
    endpoint: &str,
    payload: &serde_json::Value,
) -> Result<(u16, String)> {
    proxy_post_json(data_dir, endpoint, payload).map_err(|err| match err {
        ProxyHttpError::Transport(message) => anyhow::anyhow!(message),
        ProxyHttpError::Http { status, body } => anyhow::anyhow!("HTTP {status}: {body}"),
    })
}

fn parse_proxy_body(_status: u16, body: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(body)
        .unwrap_or_else(|_| serde_json::Value::String(body.to_string()))
}

fn ensure_attempt_identity(data_dir: &Path, payload: &mut serde_json::Value) {
    ensure_attempt_identity_for(data_dir, payload, "anima_name");
}

fn ensure_attempt_identity_for(data_dir: &Path, payload: &mut serde_json::Value, key: &str) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let anima_name = obj
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let db_path =
        crate::rt::board::util::task_database_path(&data_dir.join("animas").join(anima_name));
    let identity = Board::open_with(
        db_path,
        true,
        std::sync::Arc::new(crate::rt::state::now_local),
        std::sync::Arc::new(String::new),
    )
    .ok()
    .and_then(|board| board.current_attempt_identity().ok().flatten())
    .map(|identity| {
        let mut map = serde_json::Map::new();
        map.insert("anima".into(), serde_json::Value::String(identity.anima));
        map.insert(
            "task_id".into(),
            serde_json::Value::String(identity.task_id),
        );
        map.insert("token".into(), serde_json::Value::String(identity.token));
        serde_json::Value::Object(map)
    })
    .unwrap_or(serde_json::Value::Null);
    obj.insert("attempt_identity".into(), identity);
}

/// Proxy `POST /api/internal/update-task` after a sandbox storage denial.
pub fn proxy_update_task(
    data_dir: &Path,
    payload: &serde_json::Value,
) -> Result<Option<TaskEntry>, UpdateError> {
    let mut payload = payload.clone();
    ensure_attempt_identity(data_dir, &mut payload);
    let (status, body) = proxy_post_json(data_dir, "update-task", &payload).map_err(|err| {
        UpdateError::Other(match err {
            ProxyHttpError::Transport(message) => message,
            ProxyHttpError::Http { body, .. } => body,
        })
    })?;
    let value = parse_proxy_body(status, &body);
    if status == 200 {
        if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true)
            && let Some(task) = value.get("task")
        {
            return serde_json::from_value::<TaskEntry>(task.clone())
                .map(Some)
                .map_err(|err| UpdateError::Other(err.to_string()));
        }
        return Err(UpdateError::Other(
            "Unexpected response from task update host".to_string(),
        ));
    }
    if status == 400 || status == 409 {
        if value.get("error_type").and_then(serde_json::Value::as_str) == Some("TaskOwnedByOther") {
            return Err(UpdateError::Owned(
                value
                    .get("owner")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            ));
        }
        if value.get("error_type").and_then(serde_json::Value::as_str) == Some("InvalidArguments") {
            return Err(UpdateError::Invalid(
                value
                    .get("detail")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Invalid task update")
                    .to_string(),
            ));
        }
    }
    if status == 404 {
        return Ok(None);
    }
    Err(UpdateError::Other(format!(
        "HTTP {status}: {}",
        match value.get("detail") {
            Some(serde_json::Value::String(detail)) => detail.clone(),
            _ => body,
        }
    )))
}

/// Proxy `POST /api/internal/submit-tasks`.
pub fn proxy_submit_tasks(data_dir: &Path, payload: &serde_json::Value) -> Result<Vec<TaskEntry>> {
    let mut payload = payload.clone();
    ensure_attempt_identity(data_dir, &mut payload);
    let (status, body) =
        proxy_post_json(data_dir, "submit-tasks", &payload).map_err(|err| match err {
            ProxyHttpError::Transport(message) => anyhow::anyhow!(message),
            ProxyHttpError::Http { body, .. } => anyhow::anyhow!(body),
        })?;
    let value = parse_proxy_body(status, &body);
    if status == 200 && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        let entries = value
            .get("tasks")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        return entries
            .into_iter()
            .map(|entry| serde_json::from_value::<TaskEntry>(entry).context("parse submitted task"))
            .collect();
    }
    let detail = value
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&body)
        .to_string();
    Err(anyhow::anyhow!(detail))
}

/// Proxy `POST /api/internal/delegate-task`.
pub fn proxy_delegate_task(
    data_dir: &Path,
    payload: &serde_json::Value,
) -> std::result::Result<dispatch::DelegationResult, String> {
    let mut payload = payload.clone();
    ensure_attempt_identity_for(data_dir, &mut payload, "delegator");
    let (status, body) =
        proxy_post_json(data_dir, "delegate-task", &payload).map_err(|err| match err {
            ProxyHttpError::Transport(message) => message,
            ProxyHttpError::Http { body, .. } => body,
        })?;
    let value = parse_proxy_body(status, &body);
    if status == 200 && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(dispatch::DelegationResult {
            task_id: value
                .get("task_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
            status: value
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("pending")
                .to_string(),
            deduplicated: value
                .get("deduplicated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            via_host: true,
        });
    }
    let detail = value
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&body)
        .to_string();
    Err(format!("HTTP {status}: {detail}"))
}
