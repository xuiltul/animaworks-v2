//! Internal task-board routes.
use super::{
    ApiError, InternalApiState, RequestCaller, host_response, json_string, parse_model_request,
    validation,
};
use crate::rt::board::actions::{BoardActionError, run_board_action};
use crate::rt::board::store::Board;
use crate::rt::internal_auth::{Caller, valid_anima_name};
use crate::rt::mcp::tasks_host;
use crate::rt::paths::animas_dir_in;
use axum::Json;
use axum::extract::Request;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

fn query_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode_query(key), decode_query(value))
        })
        .collect()
}

fn decode_query(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &text[i + 1..i + 3];
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn last_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn all_values(pairs: &[(String, String)], key: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
        .collect()
}

fn query_error_body(error: ApiError) -> Vec<Value> {
    error
        .body
        .get("detail")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn build_query_error(errors: Vec<Value>) -> ApiError {
    ApiError {
        status: 422,
        body: validation::validation_body(errors),
    }
}

fn query_item(
    kind: &str,
    field: &str,
    msg: &str,
    input: Value,
    ctx: Option<Map<String, Value>>,
) -> Value {
    let mut item = Map::new();
    item.insert("type".into(), Value::String(kind.into()));
    item.insert(
        "loc".into(),
        Value::Array(vec![
            Value::String("query".into()),
            Value::String(field.into()),
        ]),
    );
    item.insert("msg".into(), Value::String(msg.into()));
    item.insert("input".into(), input);
    if let Some(ctx) = ctx {
        item.insert("ctx".into(), Value::Object(ctx));
    }
    Value::Object(item)
}

/// GET `/api/internal/tasks`.
pub async fn internal_tasks(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let raw_query = request.uri().query().unwrap_or("");
    let pairs = query_pairs(raw_query);
    let mut errors: Vec<Value> = Vec::new();

    let anima_name = match last_value(&pairs, "anima_name") {
        Some(value) => value.to_string(),
        None => {
            errors.extend(query_error_body(validation::query_missing("anima_name")));
            String::new()
        }
    };
    let include_archived = match last_value(&pairs, "include_archived") {
        Some(raw) => match validation::query_bool(Some(raw), "include_archived") {
            Ok(value) => value,
            Err(error) => {
                errors.extend(query_error_body(error));
                false
            }
        },
        None => false,
    };
    let task_id = last_value(&pairs, "task_id").map(str::to_string);
    let task_ids_values = all_values(&pairs, "task_ids");
    let task_ids: Option<Vec<String>> = if task_ids_values.is_empty() {
        None
    } else {
        Some(task_ids_values)
    };
    if let Some(ids) = &task_ids
        && ids.len() > 50
    {
        let mut ctx = Map::new();
        ctx.insert("field_type".into(), Value::String("List".into()));
        ctx.insert("max_length".into(), Value::Number(50.into()));
        ctx.insert(
            "actual_length".into(),
            Value::Number((ids.len() as u64).into()),
        );
        errors.push(query_item(
            "too_long",
            "task_ids",
            &format!(
                "List should have at most 50 items after validation, not {}",
                ids.len()
            ),
            Value::Array(ids.iter().cloned().map(Value::String).collect()),
            Some(ctx),
        ));
    }
    if !errors.is_empty() {
        return build_query_error(errors).into_response();
    }

    if let Some(error) = state.ensure_self_or_descendant(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    if !valid_anima_name(&anima_name) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let anima_dir = animas_dir_in(&state.data_dir).join(&anima_name);
    if !anima_dir.is_dir() {
        return ApiError::detail(404, "Anima directory not found").into_response();
    }
    let mut query = Map::new();
    query.insert("anima_name".into(), Value::String(anima_name));
    query.insert("include_archived".into(), Value::Bool(include_archived));
    if let Some(task_id) = task_id {
        query.insert("task_id".into(), Value::String(task_id));
    }
    if let Some(ids) = task_ids {
        query.insert(
            "task_ids".into(),
            Value::Array(ids.into_iter().map(Value::String).collect()),
        );
    }
    host_response(tasks_host::internal_tasks(
        &state.data_dir,
        &Value::Object(query),
    ))
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// POST `/api/internal/submit-tasks`.
pub async fn internal_submit_tasks(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, validation::validate_submit_tasks).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima_name = json_string(&map, "anima_name");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    let wake = map
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| tasks.iter().any(|task| !is_truthy(task.get("waiting_for"))))
        .unwrap_or(false);
    let payload = Value::Object(map);
    let result = tasks_host::internal_submit_tasks(&state.data_dir, &payload);
    let response = host_response(result);
    if response.status().is_success() && wake {
        state.wake(&anima_name, "tasks_submitted");
    }
    response
}

/// POST `/api/internal/delegate-task`.
pub async fn internal_delegate_task(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, validation::validate_delegate_task).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let delegator = json_string(&map, "delegator");
    let target = json_string(&map, "target");
    if let Some(error) = state.ensure_self(caller.as_ref(), &delegator) {
        return error.into_response();
    }
    if let Some(error) = state.ensure_direct_subordinate(caller.as_ref(), &delegator, &target) {
        return error.into_response();
    }
    let payload = Value::Object(map);
    let result = tasks_host::internal_delegate_task(&state.data_dir, &payload);
    let response = host_response(result);
    if response.status().is_success() {
        state.wake(&target, "delegate_task");
    }
    response
}

/// POST `/api/internal/update-task`.
pub async fn internal_update_task(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, validation::validate_update_task).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima_name = json_string(&map, "anima_name");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    let payload = Value::Object(map);
    host_response(tasks_host::internal_update_task(&state.data_dir, &payload))
}

fn ttl_value(map: &Map<String, Value>) -> Option<i64> {
    match map.get("ttl_seconds") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        Some(_) => None,
    }
}

/// POST `/api/internal/task-board-action`.
pub async fn internal_task_board_action(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, validation::validate_task_board_action).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let actor = json_string(&map, "actor");
    let action = json_string(&map, "action");
    let task_id = json_string(&map, "task_id");
    if actor == "human" {
        if matches!(caller, Some(Caller::Anima(_))) {
            if let Some(Caller::Anima(name)) = caller.as_ref()
                && state.auth_mode != "log"
            {
                return ApiError::detail(
                    403,
                    crate::rt::assets::t(
                        "server.internal_identity_mismatch",
                        &[("caller", name.as_str()), ("claimed", "human")],
                    ),
                )
                .into_response();
            }
        } else if let Some(error) = state.ensure_self(caller.as_ref(), &actor) {
            return error.into_response();
        }
    } else if let Some(error) = state.ensure_self(caller.as_ref(), &actor) {
        return error.into_response();
    }
    if actor != "human" && !valid_anima_name(&actor) {
        return ApiError::detail(400, "Invalid actor").into_response();
    }
    let board = match Board::open(&state.data_dir) {
        Ok(board) => board,
        Err(err) => return ApiError::detail(500, err.to_string()).into_response(),
    };
    let text = map.get("text").and_then(Value::as_str);
    let ttl = ttl_value(&map);
    let animas_dir = animas_dir_in(&state.data_dir);
    match run_board_action(
        &board,
        &animas_dir,
        &actor,
        &action,
        &task_id,
        ttl,
        text,
        None,
        false,
    ) {
        Ok(result) => {
            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(true));
            out.insert("result".into(), result);
            Json(Value::Object(out)).into_response()
        }
        Err(error) => {
            let BoardActionError {
                message,
                exit_code,
                payload,
            } = error;
            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(false));
            out.insert("error".into(), Value::String(message));
            out.insert("exit_code".into(), Value::Number(exit_code.into()));
            out.insert("payload".into(), payload.unwrap_or(Value::Null));
            Json(Value::Object(out)).into_response()
        }
    }
}
