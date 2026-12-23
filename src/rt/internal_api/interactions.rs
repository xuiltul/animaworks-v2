//! Interaction create and message-ts routes backed by the shared interaction store.
use super::{ApiError, InternalApiState, RequestCaller, parse_model_request};
use crate::rt::comms::interaction_store::InteractionRouter;
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::response::{IntoResponse, Response};
use indexmap::IndexMap;
use serde_json::{Map, Value};

/// POST `/api/internal/interaction/create`.
pub async fn internal_interaction_create(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map =
        match parse_model_request(request, super::validation::validate_interaction_create).await {
            Ok(map) => map,
            Err(error) => return error.into_response(),
        };
    let anima_name = super::json_string(&map, "anima_name");
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima_name) {
        return error.into_response();
    }
    let category = map
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("approval")
        .to_string();
    let options: Vec<String> = map
        .get("options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut allowed_users = IndexMap::new();
    if let Some(Value::Object(values)) = map.get("allowed_users") {
        for (platform, users) in values {
            let list = users
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            allowed_users.insert(platform.clone(), list);
        }
    }
    let callback_id = super::json_string(&map, "callback_id");
    let store = InteractionRouter::with_clock_arc(&state.data_dir, state.clock.clone());
    let result = store.create(
        &anima_name,
        &category,
        options,
        allowed_users,
        Map::new(),
        (!callback_id.is_empty()).then_some(callback_id.as_str()),
    );
    let request = match result {
        Ok(request) => request,
        Err(error) => {
            let text = error.to_string();
            if text.starts_with("callback_id already in use:") {
                return ApiError::detail(409, text).into_response();
            }
            return ApiError::detail(500, text).into_response();
        }
    };
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("request".into(), request.to_value());
    Json(Value::Object(out)).into_response()
}

/// POST `/api/internal/interaction/message-ts`.
pub async fn internal_interaction_message_ts(
    State(state): State<InternalApiState>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_interaction_message_ts)
        .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let callback_id = super::json_string(&map, "callback_id");
    let platform = map
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("slack");
    let ts = super::json_string(&map, "ts");
    let store = InteractionRouter::with_clock_arc(&state.data_dir, state.clock.clone());
    if let Err(error) = store.update_message_ts(&callback_id, platform, &ts) {
        return ApiError::detail(500, error.to_string()).into_response();
    }
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    Json(Value::Object(out)).into_response()
}
