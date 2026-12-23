//! Timeline routes: `GET /api/internal/timeline` and
//! `POST /api/internal/timeline/add`, ported from v1
//! `server/routes/timeline.py`.
use super::{ApiError, InternalApiState, RequestCaller};
use crate::rt::assets::t;
use crate::rt::internal_auth::Caller;
use crate::rt::paths::animas_dir_in;
use crate::rt::timeline::{
    TimelineAppend, append_item_at, decorate_items, hub_timeline, is_read_by_human, list_items_at,
    load_timeline_reads, read_anima_company,
};
use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Extension, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::collections::HashMap;

fn validation(details: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": details})),
    )
        .into_response()
}

fn invalid_json() -> Response {
    validation(vec![json!({
        "type": "json_invalid",
        "loc": ["body"],
        "msg": "JSON decode error",
        "input": {},
    })])
}

fn error_response(error: ApiError) -> Response {
    error.into_response()
}

fn detail(status: u16, message: String) -> Response {
    ApiError::detail(status, message).into_response()
}

/// `GET /api/internal/timeline`.
pub async fn internal_timeline(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = match query.get("limit") {
        None => 50,
        Some(raw) => match raw.parse::<i64>() {
            Ok(limit) => limit,
            Err(_) => match raw.parse::<i128>() {
                Ok(value) => value.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
                Err(_) => {
                    return validation(vec![json!({
                        "type": "int_parsing",
                        "loc": ["query", "limit"],
                        "msg": "Input should be a valid integer, unable to parse string as an integer",
                        "input": raw,
                    })]);
                }
            },
        },
    };
    if limit < 1 {
        return detail(
            400,
            t(
                "server.timeline_invalid_request",
                &[("detail", "limit must be positive")],
            ),
        );
    }
    let hub = hub_timeline(&state.data_dir).unwrap_or_default();
    if !hub.timeline_enabled {
        return Json(json!({"enabled": false, "items": [], "unread": 0})).into_response();
    }
    let now = state.now();
    let animas_dir = animas_dir_in(&state.data_dir);
    let mut company = hub.company.clone();
    if let Some(Caller::Anima(name)) = caller.as_ref() {
        let (readable, company_value) = read_anima_company(&animas_dir, name);
        if !readable || company_value.as_deref() != Some(hub.company.as_str()) {
            return detail(403, t("server.timeline_company_mismatch", &[]));
        }
        if let Some(value) = company_value {
            company = value;
        }
    }
    let shared_dir = state.data_dir.join("shared");
    let since = query
        .get("since")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let items = list_items_at(&shared_dir, &company, since, Some(limit), now);
    let reads = load_timeline_reads(&shared_dir);
    let mut decorated = decorate_items(&items, &reads, "", None);
    for item in &mut decorated {
        let read_by_human = item
            .get("read_by_human")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(obj) = item.as_object_mut() {
            obj.insert("read".into(), Value::Bool(read_by_human));
        }
    }
    let all_items = list_items_at(&shared_dir, &company, since, Some(100_000), now);
    let unread = all_items
        .iter()
        .filter(|item| {
            item.get("kind").and_then(Value::as_str) != Some("activity")
                && !is_read_by_human(item, &reads)
        })
        .count();
    Json(json!({
        "enabled": true,
        "company": company,
        "items": decorated,
        "unread": unread,
    }))
    .into_response()
}

/// `POST /api/internal/timeline/add`.
pub async fn internal_timeline_add(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let bytes = match to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return invalid_json(),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return invalid_json(),
    };
    let Some(map) = value.as_object() else {
        return validation(vec![json!({
            "type": "model_attributes_type",
            "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from",
            "input": value,
        })]);
    };
    let mut errors = Vec::new();
    let kind = match map.get("kind") {
        None => {
            errors.push(json!({
                "type": "missing",
                "loc": ["body", "kind"],
                "msg": "Field required",
                "input": value,
            }));
            None
        }
        Some(Value::String(kind)) if kind == "done" || kind == "decided" => Some(kind.as_str()),
        Some(other) => {
            errors.push(json!({
                "type": "literal_error",
                "loc": ["body", "kind"],
                "msg": "Input should be 'done' or 'decided'",
                "input": other,
            }));
            None
        }
    };
    let text = match map.get("text") {
        None => {
            errors.push(json!({
                "type": "missing",
                "loc": ["body", "text"],
                "msg": "Field required",
                "input": value,
            }));
            None
        }
        Some(Value::String(text)) => Some(text.as_str()),
        Some(other) => {
            errors.push(json!({
                "type": "string_type",
                "loc": ["body", "text"],
                "msg": "Input should be a valid string",
                "input": other,
            }));
            None
        }
    };
    for field in ["from_anima", "about", "ref"] {
        if let Some(field_value) = map.get(field)
            && !field_value.is_null()
            && !field_value.is_string()
        {
            errors.push(json!({
                "type": "string_type",
                "loc": ["body", field],
                "msg": "Input should be a valid string",
                "input": field_value,
            }));
        }
    }
    let urgent = match map.get("urgent") {
        None => Some(false),
        Some(Value::Bool(value)) => Some(*value),
        Some(Value::Number(number)) => {
            if number.as_i64() == Some(1) {
                Some(true)
            } else if number.as_i64() == Some(0) {
                Some(false)
            } else {
                errors.push(json!({
                    "type": "bool_parsing",
                    "loc": ["body", "urgent"],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": number,
                }));
                None
            }
        }
        Some(Value::String(raw)) => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "t" | "y" => Some(true),
            "false" | "0" | "no" | "off" | "f" | "n" => Some(false),
            _ => {
                errors.push(json!({
                    "type": "bool_parsing",
                    "loc": ["body", "urgent"],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": raw,
                }));
                None
            }
        },
        Some(other) => {
            errors.push(json!({
                "type": "bool_type",
                "loc": ["body", "urgent"],
                "msg": "Input should be a valid boolean",
                "input": other,
            }));
            None
        }
    };
    if !errors.is_empty() {
        return validation(errors);
    }
    let kind = kind.expect("validated kind");
    let text = text.expect("validated text");
    let urgent = urgent.expect("validated urgent");
    let body_from = map
        .get("from_anima")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let claimed = body_from
        .clone()
        .or_else(|| caller.as_ref().map(|c| c.name().to_string()))
        .unwrap_or_default();
    if let Some(error) = state.ensure_self(caller.as_ref(), &claimed) {
        return error_response(error);
    }
    let hub = hub_timeline(&state.data_dir).unwrap_or_default();
    if !hub.timeline_enabled {
        return detail(409, t("server.timeline_disabled", &[]));
    }
    let animas_dir = animas_dir_in(&state.data_dir);
    let (from_name, company) = if let Some(Caller::Anima(name)) = caller.as_ref() {
        let (readable, company_value) = read_anima_company(&animas_dir, name);
        if !readable || company_value.as_deref() != Some(hub.company.as_str()) {
            return detail(403, t("server.timeline_company_mismatch", &[]));
        }
        (
            name.clone(),
            company_value.unwrap_or_else(|| hub.company.clone()),
        )
    } else {
        let from_name = body_from.clone().unwrap_or_else(|| "operator".to_string());
        if body_from.is_some() {
            let (readable, company_value) = read_anima_company(&animas_dir, &from_name);
            if !readable || company_value.as_deref() != Some(hub.company.as_str()) {
                return detail(403, t("server.timeline_company_mismatch", &[]));
            }
            (
                from_name,
                company_value.unwrap_or_else(|| hub.company.clone()),
            )
        } else {
            (from_name, hub.company.clone())
        }
    };
    let about = map.get("about").and_then(Value::as_str);
    let ref_value = map.get("ref").and_then(Value::as_str);
    let params = TimelineAppend {
        from_name: &from_name,
        company: &company,
        kind,
        text,
        source: "anima",
        about,
        urgent,
        ref_value,
        priority: None,
        delivered: None,
        to: None,
        via: None,
        label: None,
        key: None,
        callback_id: None,
    };
    let shared_dir = state.data_dir.join("shared");
    match append_item_at(&shared_dir, &params, state.now()) {
        Ok(item) => {
            if let Some(events) = state.events.as_ref() {
                events.emit("timeline.item", item.clone());
            }
            Json(json!({"ok": true, "item": item})).into_response()
        }
        Err(exc) => detail(
            400,
            t(
                "server.timeline_invalid_request",
                &[("detail", exc.as_str())],
            ),
        ),
    }
}
