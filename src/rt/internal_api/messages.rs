//! Internal message notification and inbox write routes.
use super::{ApiError, InternalApiState, RequestCaller, parse_model_request};
use crate::rt::internal_auth::valid_anima_name;
use crate::rt::paths::shared_dir_in;
use crate::rt::state::{atomic_write_text, serialize_json};
use axum::Json;
use axum::extract::Request;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use std::fs;

/// POST `/api/internal/message-sent`.
pub async fn internal_message_sent(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_message_sent).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let from_person = super::json_string(&map, "from_person");
    let to_person = super::json_string(&map, "to_person");
    if let Some(error) = state.ensure_self(caller.as_ref(), &from_person) {
        return error.into_response();
    }
    state.wake(&to_person, "message");
    Json(serde_json::json!({"status": "ok"})).into_response()
}

/// POST `/api/internal/send-message`.
pub async fn internal_send_message(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_send_message).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let Some(Value::Object(raw_message)) = map.get("message") else {
        return ApiError::detail(500, "message missing after validation").into_response();
    };
    let message = match super::validation::parse_message(raw_message) {
        Ok(message) => message,
        Err(text) => {
            return ApiError::detail(400, format!("Invalid message: {text}")).into_response();
        }
    };
    let from_person = message
        .get("from_person")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(error) = state.ensure_self(caller.as_ref(), &from_person) {
        return error.into_response();
    }
    let to_person = message
        .get("to_person")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !valid_anima_name(&from_person) || !is_recipient_name(&to_person) {
        return ApiError::detail(400, "Invalid sender/recipient name").into_response();
    }
    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !is_message_id(&message_id) {
        return ApiError::detail(400, "Invalid message ID").into_response();
    }
    let thread_id = message
        .get("thread_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let target_dir = shared_dir_in(&state.data_dir)
        .join("inbox")
        .join(&to_person);
    if let Err(err) = fs::create_dir_all(&target_dir) {
        return ApiError::detail(500, err.to_string()).into_response();
    }
    let processed = target_dir
        .join("processed")
        .join(format!("{message_id}.json"));
    let mut wrote = false;
    if !processed.exists() {
        let text = serialize_json(&Value::Object(message), Some(2), false);
        let path = target_dir.join(format!("{message_id}.json"));
        if let Err(err) = atomic_write_text(&path, &text, None, false) {
            return ApiError::detail(500, err.to_string()).into_response();
        }
        wrote = true;
    }
    if wrote {
        state.wake(&to_person, "inbox");
    }
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("message_id".into(), Value::String(message_id));
    out.insert("thread_id".into(), Value::String(thread_id));
    Json(Value::Object(out)).into_response()
}

fn is_recipient_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_message_id(id: &str) -> bool {
    let count = id.chars().count();
    (1..=160).contains(&count)
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
