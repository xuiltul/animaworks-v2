//! Notification, mapping and call-human confirmation routes.
use super::{ApiError, InternalApiState, RequestCaller, parse_model_request};
use crate::rt::internal_auth::valid_anima_name;
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

/// POST `/api/internal/notify-web`.
pub async fn internal_notify_web(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_notify_web).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima = super::json_string(&map, "anima");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima) {
        return error.into_response();
    }
    if !valid_anima_name(&anima) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let subject = super::json_string(&map, "subject");
    let body = super::json_string(&map, "body");
    let priority = map
        .get("priority")
        .and_then(Value::as_str)
        .unwrap_or("normal")
        .to_string();
    let timestamp = map
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut payload = Map::new();
    payload.insert("anima".into(), Value::String(anima));
    payload.insert("subject".into(), Value::String(subject));
    payload.insert("body".into(), Value::String(body));
    payload.insert("priority".into(), Value::String(priority));
    payload.insert("timestamp".into(), Value::String(timestamp));
    (state.notify)(Value::Object(payload));
    Json(serde_json::json!({"ok": true})).into_response()
}

/// POST `/api/internal/notification-mapping`.
pub async fn internal_notification_mapping(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_notification_mapping)
        .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima_name = super::json_string(&map, "anima_name");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    let ts = super::json_string(&map, "ts");
    let channel = super::json_string(&map, "channel");
    let notification_text = map
        .get("notification_text")
        .and_then(Value::as_str)
        .unwrap_or("");
    let callback_id = map.get("callback_id").and_then(Value::as_str).unwrap_or("");
    let notification_key = map
        .get("notification_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mapping = crate::rt::comms::interactive::NotificationMapping {
        ts: &ts,
        channel: &channel,
        anima_name: &anima_name,
        notification_text,
        callback_id,
        notification_key,
    };
    let ok = crate::rt::comms::interactive::save_notification_mapping_local(
        &state.data_dir,
        state.now(),
        &mapping,
    );
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(ok));
    Json(Value::Object(out)).into_response()
}

/// POST `/api/internal/call-human/confirm`.
pub async fn internal_call_human_confirm(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map =
        match parse_model_request(request, super::validation::validate_call_human_confirm).await {
            Ok(map) => map,
            Err(error) => return error.into_response(),
        };
    let anima_name = super::json_string(&map, "anima_name");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    let session_id = super::json_string(&map, "session_id");
    let sha = map.get("sha").and_then(Value::as_str).unwrap_or("");
    let issued = {
        let mut keys = state
            .call_human_keys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        keys.check(&anima_name, &session_id, sha)
    };
    let (ok, value) = match issued {
        None => (true, String::new()),
        Some(key) => (false, key),
    };
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(ok));
    out.insert("sha".into(), Value::String(value));
    Json(Value::Object(out)).into_response()
}
