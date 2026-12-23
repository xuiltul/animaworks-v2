use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use super::settings::header_token;
use super::{ApiError, InternalApiState, RequestCaller};
use crate::rt::internal_auth::Caller;
use crate::rt::org::company::{self, SplitError};

fn require_operator(
    state: &InternalApiState,
    caller: Option<Caller>,
    header: Option<&str>,
) -> Result<(), ApiError> {
    let verified = caller.or_else(|| state.auth.verify(header));
    if matches!(verified, Some(Caller::Operator)) {
        Ok(())
    } else {
        Err(ApiError::detail(403, "Operator authentication required"))
    }
}

fn lines_response(lines: Vec<String>) -> Response {
    Json(serde_json::json!({"lines": lines})).into_response()
}

pub async fn internal_company_assign(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    let body = match super::parse_model_request(request, super::validation::validate_company_assign)
        .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_operator(&state, caller, header.as_deref()) {
        return error.into_response();
    }
    let anima_names: Vec<String> = match body.get("anima_names") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    let company_name = match body.get("company_name") {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    let unassign = body
        .get("unassign")
        .and_then(|value| super::validation::parse_bool_value(value).ok())
        .unwrap_or(false);
    let data_dir = state.data_dir.clone();
    let role = state.process_role.clone();
    let result = tokio::task::spawn_blocking(move || {
        company::assign_animas(
            &anima_names,
            company_name.as_deref(),
            unassign,
            &data_dir,
            &role,
        )
    })
    .await;
    match result {
        Ok(Ok(lines)) => lines_response(lines),
        Ok(Err(error)) => {
            let status = if error.is_unexpected() { 409 } else { 400 };
            ApiError::detail(status, error.message()).into_response()
        }
        Err(error) => ApiError::detail(409, error.to_string()).into_response(),
    }
}

pub async fn internal_company_split(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    let body = match super::parse_model_request(request, super::validation::validate_company_split)
        .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_operator(&state, caller, header.as_deref()) {
        return error.into_response();
    }
    let manifest_path = body
        .get("manifest_path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let execute = body
        .get("execute")
        .and_then(|value| super::validation::parse_bool_value(value).ok())
        .unwrap_or(false);
    let data_dir = state.data_dir.clone();
    let role = state.process_role.clone();
    let now = state.now();
    let result = tokio::task::spawn_blocking(move || {
        company::split_companies(&manifest_path, execute, &data_dir, &role, &now)
    })
    .await;
    match result {
        Ok(Ok(lines)) => lines_response(lines),
        Ok(Err(SplitError::Company(error))) => {
            let status = if error.is_unexpected() { 409 } else { 400 };
            ApiError::detail(status, error.message()).into_response()
        }
        Ok(Err(SplitError::Split(error))) => {
            let mut map = Map::new();
            map.insert(
                "detail".to_string(),
                Value::String(error.message().to_string()),
            );
            map.insert(
                "completed_lines".to_string(),
                Value::Array(
                    error
                        .completed_lines
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
            (StatusCode::CONFLICT, Json(Value::Object(map))).into_response()
        }
        Err(error) => ApiError::detail(409, error.to_string()).into_response(),
    }
}
