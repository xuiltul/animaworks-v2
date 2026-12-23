//! Internal meeting routes: `meeting-chat`, `meeting-board` and `meeting-leave`.
//!
//! Ported from v1 `server/routes/internal.py` (lines 396-450) and backed by
//! `crate::rt::voice::meeting`.
use super::{ApiError, InternalApiState, RequestCaller, parse_model_request, validation};
use crate::rt::assets::t;
use crate::rt::internal_auth::Caller;
use crate::rt::voice::meeting::{leave_meeting, post_meeting_chat, show_meeting_board};
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

const ROUTE_AUTH_REQUIRED: &str = "Internal authentication is required";

fn enforce_denied(caller: Option<&Caller>, state: &InternalApiState) -> bool {
    caller.is_none() && state.auth_mode == "enforce"
}

fn auth_required_enforce() -> Response {
    let detail = t("server.internal_auth_required", &[]);
    ApiError::detail(401, detail).into_response()
}

fn auth_required_route() -> Response {
    ApiError::detail(401, ROUTE_AUTH_REQUIRED).into_response()
}

fn is_json_syntax_error(error: &ApiError) -> bool {
    error
        .body
        .get("detail")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("type"))
        .and_then(Value::as_str)
        == Some("json_invalid")
}

fn anima_for_caller(caller: Option<&Caller>, body_anima: Option<String>) -> String {
    match caller {
        Some(Caller::Anima(name)) => name.clone(),
        _ => body_anima.unwrap_or_default(),
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn result_response(result: Value, flag: &str) -> Response {
    let success = result.get(flag).is_some_and(python_truthy);
    let status = if success {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    (status, Json(result)).into_response()
}

fn map_string(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_string)
}

/// `POST /api/internal/voice/meeting-chat`.
pub async fn internal_meeting_chat(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let denied = enforce_denied(caller.as_ref(), &state);
    let parsed = parse_model_request(request, validation::validate_meeting_chat).await;
    let map = match parsed {
        Err(error) => {
            if is_json_syntax_error(&error) || !denied {
                return error.into_response();
            }
            return auth_required_enforce();
        }
        Ok(map) => {
            if denied {
                return auth_required_enforce();
            }
            if caller.is_none() {
                return auth_required_route();
            }
            map
        }
    };
    let anima = anima_for_caller(caller.as_ref(), map_string(&map, "anima"));
    if anima.is_empty() {
        return ApiError::detail(400, "anima is required").into_response();
    }
    let text = map_string(&map, "text").unwrap_or_default();
    let result = post_meeting_chat(&anima, &text).await;
    result_response(result, "posted")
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

fn query_anima(raw_query: Option<&str>) -> Option<String> {
    let mut found = None;
    for part in raw_query.unwrap_or_default().split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        if decode_query(key) == "anima" {
            found = Some(decode_query(value));
        }
    }
    found
}

fn board_json_error() -> Response {
    ApiError::detail(422, r#"JSON {"text": "…"} is expected"#).into_response()
}

/// `POST /api/internal/voice/meeting-board`.
pub async fn internal_meeting_board(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    if caller.is_none() {
        if enforce_denied(caller.as_ref(), &state) {
            return auth_required_enforce();
        }
        return auth_required_route();
    }
    let content_type = request
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let query_anima = query_anima(request.uri().query());
    let bytes = to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap_or_default();
    let (text, body_anima) = if content_type == "application/json" {
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return board_json_error(),
        };
        let map = match value {
            Value::Object(map) => map,
            _ => return board_json_error(),
        };
        let mut errors = Vec::new();
        validation::validate_meeting_board(&map, &mut errors);
        if !errors.is_empty() {
            return board_json_error();
        }
        (
            map_string(&map, "text").unwrap_or_default(),
            map_string(&map, "anima"),
        )
    } else {
        (String::from_utf8_lossy(&bytes).into_owned(), query_anima)
    };
    let anima = anima_for_caller(caller.as_ref(), body_anima);
    if anima.is_empty() {
        return ApiError::detail(400, "anima is required").into_response();
    }
    let result = show_meeting_board(&anima, &text).await;
    result_response(result, "ok")
}

/// `POST /api/internal/voice/meeting-leave`.
pub async fn internal_meeting_leave(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let denied = enforce_denied(caller.as_ref(), &state);
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let is_none_body = bytes.is_empty()
        || serde_json::from_slice::<Value>(&bytes)
            .map(|value| value.is_null())
            .unwrap_or(false);
    let body_anima = if is_none_body {
        if denied {
            return auth_required_enforce();
        }
        if caller.is_none() {
            return auth_required_route();
        }
        None
    } else {
        let request = Request::from_parts(parts, Body::from(bytes));
        match parse_model_request(request, validation::validate_meeting_leave).await {
            Err(error) => {
                if is_json_syntax_error(&error) || !denied {
                    return error.into_response();
                }
                return auth_required_enforce();
            }
            Ok(map) => {
                if denied {
                    return auth_required_enforce();
                }
                if caller.is_none() {
                    return auth_required_route();
                }
                map_string(&map, "anima")
            }
        }
    };
    let anima = anima_for_caller(caller.as_ref(), body_anima);
    if anima.is_empty() {
        return ApiError::detail(400, "anima is required").into_response();
    }
    let result = leave_meeting(&anima).await;
    result_response(result, "leaving")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::internal_auth::{HEADER, InternalAuth};
    use crate::rt::voice::meeting::tests::REGISTRY_TEST_LOCK;
    use crate::rt::voice::meeting::{MeetingClock, MeetingSettings, PageAsk, VoiceMeeting};
    use axum::Router;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    fn state(auth: InternalAuth) -> InternalApiState {
        InternalApiState {
            data_dir: tempfile::tempdir().unwrap().path().to_path_buf(),
            auth,
            auth_mode: "enforce".to_string(),
            process_role: "root".to_string(),
            wake: Arc::new(|_, _| {}),
            reload: Arc::new(|_| {}),
            notify: Arc::new(|_| {}),
            call_human_keys: Arc::new(Mutex::new(super::super::CallHumanKeys::new())),
            clock: Arc::new(|| {
                chrono::DateTime::parse_from_rfc3339("2026-01-01T09:00:00+09:00").unwrap()
            }),
            new_post_id: Arc::new(|| "0123456789abcdef".to_string()),
            env: Default::default(),
            events: None,
        }
    }

    async fn call(
        router: &Router,
        token: Option<&str>,
        path: &str,
        content_type: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, Value) {
        let mut builder = axum::http::Request::builder().method("POST").uri(path);
        if let Some(token) = token {
            builder = builder.header(HEADER, token);
        }
        if let Some(content_type) = content_type {
            builder = builder.header("content-type", content_type);
        }
        let request = builder.body(Body::from(body)).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn meeting_routes_call_page_and_return_success_json() {
        let _registry_guard = REGISTRY_TEST_LOCK.lock().await;
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let page: PageAsk = {
            let requests = Arc::clone(&requests);
            Arc::new(move |request: Value, _wait: f64| {
                requests.lock().unwrap().push(request.clone());
                let answer = match request["type"].as_str().unwrap() {
                    "meeting_board" => json!({"ok": true, "shared": true}),
                    "meeting_chat" => json!({"posted": true}),
                    _ => json!({"leaving": true}),
                };
                let future: futures_util::future::BoxFuture<'static, Option<Value>> =
                    Box::pin(async move { Some(answer) });
                future
            })
        };
        let mut params = HashMap::new();
        params.insert("meeting_id".to_string(), "unit".to_string());
        let settings = MeetingSettings::from_query("alpha", &params, None);
        let clock: MeetingClock =
            Arc::new(|| chrono::DateTime::parse_from_rfc3339("2026-01-01T09:00:00+09:00").unwrap());
        let (meeting, resumed) = VoiceMeeting::attach(settings, None, clock, None);
        assert!(!resumed);
        meeting.set_page(Some(page), true);

        let auth = InternalAuth::from_secret([7u8; 32]);
        let operator = auth.operator_token();
        let anima = auth.token_for_anima("alpha");
        let router = super::super::router(state(auth.clone()));

        let (status, body) = call(
            &router,
            Some(&operator),
            "/api/internal/voice/meeting-chat",
            Some("application/json"),
            serde_json::to_vec(&json!({"text": "チャットです", "anima": "alpha"})).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"posted": true}));

        let (status, body) = call(
            &router,
            Some(&anima),
            "/api/internal/voice/meeting-board?anima=beta",
            Some("text/markdown"),
            "ボードです".as_bytes().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "shared": true}));

        let (status, body) = call(
            &router,
            Some(&anima),
            "/api/internal/voice/meeting-leave",
            None,
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"leaving": true}));

        assert_eq!(
            requests.lock().unwrap().clone(),
            vec![
                json!({"type": "meeting_chat", "text": "チャットです"}),
                json!({"type": "meeting_board", "text": "ボードです"}),
                json!({"type": "meeting_leave"}),
            ]
        );
        meeting.close().await;
    }
}
