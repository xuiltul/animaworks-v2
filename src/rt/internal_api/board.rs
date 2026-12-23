//! `POST /api/internal/post-channel` through the centralized Board writer.
use super::{ApiError, InternalApiState, RequestCaller, parse_model_request};
use crate::rt::assets::t;
use crate::rt::comms::channels::{
    PostOptions, Principal, PrincipalKind, post_to_board, reply_metadata_for_post,
};
use crate::rt::internal_auth::valid_anima_name;
use crate::rt::paths::animas_dir_in;
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

/// POST `/api/internal/post-channel`.
pub async fn internal_post_channel(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match parse_model_request(request, super::validation::validate_post_channel).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let from_anima = super::json_string(&map, "from_anima");
    if let Some(error) = state.ensure_self(caller.as_ref(), &from_anima) {
        return error.into_response();
    }
    let source = map
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("anima")
        .to_string();
    if caller.is_none() && source != "anima" {
        return ApiError::detail(403, t("server.internal_auth_required", &[])).into_response();
    }
    if !valid_anima_name(&from_anima) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let animas_dir = animas_dir_in(&state.data_dir);
    let principal = match caller.as_ref() {
        Some(crate::rt::internal_auth::Caller::Anima(name)) => {
            Principal::anima(name.as_str(), &animas_dir)
        }
        Some(crate::rt::internal_auth::Caller::Operator) => {
            let from_name = map
                .get("from_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            match source.as_str() {
                "anima" => Principal::anima(from_anima.as_str(), &animas_dir),
                "human" => Principal::human(from_name.unwrap_or("human")),
                "operator" => Principal::operator(from_name.unwrap_or("operator")),
                _ => return ApiError::detail(400, "Invalid post source").into_response(),
            }
        }
        None => Principal::anima(from_anima.as_str(), &animas_dir),
    };
    let triggers: Vec<Value> = map
        .get("triggers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (reply_to, trigger) = if principal.kind == PrincipalKind::Anima {
        reply_metadata_for_post(
            map.get("channel").and_then(Value::as_str).unwrap_or(""),
            &triggers,
        )
    } else {
        (None, None)
    };
    let suppress_mentions = match map.get("suppress_mentions") {
        Some(value) => {
            crate::rt::internal_api::validation::parse_bool_value(value).unwrap_or(false)
        }
        None => false,
    };
    let request_id = map
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let channel = super::json_string(&map, "channel");
    let text = super::json_string(&map, "text");
    let origin = if source == "human" && suppress_mentions {
        "mirror"
    } else {
        "internal"
    };
    let options = PostOptions {
        request_id,
        origin: origin.to_string(),
        notify: !suppress_mentions,
        reply_to,
        trigger,
        post_id: Some((state.new_post_id)()),
    };
    let runtime = state.board_runtime();
    let result = post_to_board(&runtime, &channel, &text, &principal, &options);
    if let Some(error) = result.error.as_deref() {
        return match error {
            "not_found" => ApiError::detail(404, "Channel not found"),
            "invalid_name" => ApiError::detail(400, "Invalid channel name"),
            other if other.starts_with("denied:") => ApiError::detail(403, other),
            other => ApiError::detail(500, other),
        }
        .into_response();
    }
    for target in &result.notified {
        if animas_dir.join(target).is_dir() {
            state.wake(target, "inbox");
        }
    }
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("post".into(), result.to_value());
    Json(Value::Object(out)).into_response()
}
