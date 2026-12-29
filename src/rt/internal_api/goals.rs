//! Internal continuous-mode goal routes: runner reports and inbox message queueing.
use super::{ApiError, InternalApiState, RequestCaller, json_string};
use crate::rt::assets::t;
use crate::rt::comms::channels::{check_company_boundary, company_display_name};
use crate::rt::goals::{GoalError, GoalReport, GoalStore};
use crate::rt::internal_auth::{Caller, valid_anima_name};
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

fn store_for(state: &InternalApiState) -> GoalStore {
    let clock = state.clock.clone();
    GoalStore::new(state.data_dir.clone(), clock)
}

async fn read_json_object(request: Request) -> Result<Map<String, Value>, ApiError> {
    let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|_| ApiError::detail(400, "Invalid JSON body"))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::detail(400, "Invalid JSON body"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::detail(400, "JSON body must be an object")),
    }
}

fn error_response(error: GoalError) -> Response {
    ApiError::detail(error.status_code(), error.detail()).into_response()
}

/// POST `/api/internal/goals/report`.
pub async fn internal_goals_report(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match read_json_object(request).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima = json_string(&map, "anima");
    if anima.trim().is_empty() || !valid_anima_name(&anima) {
        return ApiError::detail(400, "Invalid or missing anima").into_response();
    }
    if let Some(error) = state.ensure_self(caller.as_ref(), &anima) {
        return error.into_response();
    }
    let goal_id = json_string(&map, "goal_id");
    if goal_id.trim().is_empty() {
        return ApiError::detail(400, "Invalid or missing goal_id").into_response();
    }
    let report_value = match map.get("report") {
        Some(Value::Object(report)) => Value::Object(report.clone()),
        Some(_) => {
            return ApiError::detail(400, "report must be an object").into_response();
        }
        None => Value::Object(map.clone()),
    };
    let report = match GoalReport::from_value(&report_value) {
        Ok(report) => report,
        Err(error) => return error_response(error),
    };
    let actor = match &caller {
        Some(Caller::Anima(name)) => name.clone(),
        _ => "operator".to_string(),
    };
    let store = store_for(&state);
    let goal = match store.apply_report(&anima, goal_id.trim(), &actor, report) {
        Ok(goal) => goal,
        Err(error) => return error_response(error),
    };
    if let Some(events) = &state.events {
        events.emit(
            "goal.updated",
            json!({"anima": goal.anima, "id": goal.id, "status": goal.status}),
        );
    }
    Json(json!({"status": "ok", "goal": goal})).into_response()
}

/// POST `/api/internal/goals/message`.
pub async fn internal_goals_message(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let map = match read_json_object(request).await {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let anima = json_string(&map, "anima");
    if anima.trim().is_empty() || !valid_anima_name(&anima) {
        return ApiError::detail(400, "Invalid or missing anima").into_response();
    }
    let goal_id = json_string(&map, "goal_id");
    if goal_id.trim().is_empty() {
        return ApiError::detail(400, "Invalid or missing goal_id").into_response();
    }
    let message_id = json_string(&map, "message_id");
    if message_id.trim().is_empty() {
        return ApiError::detail(400, "Invalid or missing message_id").into_response();
    }
    let content = match map.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return ApiError::detail(400, "content must be a string").into_response(),
        None => return ApiError::detail(400, "Missing content").into_response(),
    };
    let sender = match &caller {
        Some(Caller::Anima(name)) => {
            if name != &anima {
                let animas_dir = state.data_dir.join("animas");
                let (cross, fail_closed, to_company) =
                    check_company_boundary(name, &anima, &animas_dir);
                if cross {
                    let detail = if fail_closed {
                        t("handler.company_boundary_unverifiable", &[])
                    } else {
                        let display = company_display_name(
                            to_company.as_deref().unwrap_or(""),
                            &state.data_dir,
                        );
                        t(
                            "handler.cross_company_message_blocked",
                            &[("display_name", display.as_str())],
                        )
                    };
                    return ApiError::detail(403, detail).into_response();
                }
            }
            name.clone()
        }
        _ => {
            let raw = json_string(&map, "sender");
            let raw = raw.trim();
            if raw.is_empty() {
                "external:operator".to_string()
            } else {
                format!("external:{raw}")
            }
        }
    };
    let store = store_for(&state);
    let (message, created) = match store.enqueue_message_status(
        &anima,
        goal_id.trim(),
        message_id.trim(),
        &content,
        &sender,
    ) {
        Ok(result) => result,
        Err(error) => return error_response(error),
    };
    if created {
        state.wake(&anima, "goal");
        if let Some(events) = &state.events {
            if let Ok(goal) = store.get(&anima, goal_id.trim()) {
                events.emit(
                    "goal.updated",
                    json!({"anima": goal.anima, "id": goal.id, "status": goal.status}),
                );
            }
        }
    }
    Json(json!({
        "ok": true,
        "goal_id": goal_id.trim(),
        "message_id": message.id,
        "sender": message.sender,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::activity::Clock;
    use crate::rt::internal_api::CallHumanKeys;
    use crate::rt::internal_auth::{Caller, InternalAuth};
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn fixed_clock() -> Clock {
        Arc::new(|| {
            chrono::DateTime::parse_from_rfc3339("2026-01-15T10:00:00+09:00")
                .unwrap()
                .with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).unwrap())
        })
    }

    fn state_with_wakes(data: &Path) -> (InternalApiState, Arc<Mutex<Vec<(String, String)>>>) {
        let wakes = Arc::new(Mutex::new(Vec::new()));
        let record = wakes.clone();
        let state = InternalApiState {
            data_dir: data.to_path_buf(),
            auth: InternalAuth::from_secret([7u8; 32]),
            auth_mode: "token".to_string(),
            process_role: "root".to_string(),
            wake: Arc::new(move |anima, reason| {
                record
                    .lock()
                    .unwrap()
                    .push((anima.to_string(), reason.to_string()));
            }),
            reload: Arc::new(|_| {}),
            notify: Arc::new(|_| {}),
            call_human_keys: Arc::new(Mutex::new(CallHumanKeys::new())),
            clock: fixed_clock(),
            new_post_id: Arc::new(|| "0123456789abcdef".to_string()),
            env: Arc::new(BTreeMap::new()),
            events: None,
        };
        (state, wakes)
    }

    fn setup() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        InternalApiState,
        Arc<Mutex<Vec<(String, String)>>>,
        GoalStore,
        crate::rt::goals::Goal,
        crate::rt::goals::Goal,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        for anima in ["alice", "bob"] {
            fs::create_dir_all(data.join("animas").join(anima)).unwrap();
            fs::write(
                data.join("animas").join(anima).join("status.json"),
                r#"{"company":"acme"}"#,
            )
            .unwrap();
        }
        let (state, wakes) = state_with_wakes(&data);
        let store = GoalStore::new(data.clone(), fixed_clock());
        let alice_goal = store.create("alice", "A", "O", "", "owner").unwrap();
        let bob_goal = store.create("bob", "B", "O", "", "owner").unwrap();
        (tmp, data, state, wakes, store, alice_goal, bob_goal)
    }

    fn request(body: Value) -> Request {
        Request::builder()
            .method("POST")
            .uri("/api/internal/goals/report")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    async fn response_json(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn report_enforces_identity_actor_and_nested_body() {
        let (_tmp, _data, state, _wakes, store, alice_goal, bob_goal) = setup();
        // Anima caller can report its own goal.
        let response = internal_goals_report(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "outcome": "continue",
                "summary": "working",
                "evidence": ["check"]
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["goal"]["stalled_turns"], 0);
        assert_eq!(body["goal"]["last_summary"], "working");
        let events = store.events("alice", &alice_goal.id).unwrap();
        assert_eq!(events[0]["type"], "progress");
        assert_eq!(events[0]["actor"], "alice");

        // Alice may not report Bob's goal.
        let response = internal_goals_report(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "bob",
                "goal_id": bob_goal.id,
                "outcome": "continue"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["detail"].as_str().is_some_and(|s| !s.is_empty()));

        // Operator can report any goal, including nested report object and achieved.
        let response = internal_goals_report(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "report": {
                    "outcome": "achieved",
                    "evidence": ["done"],
                    "summary": "complete"
                }
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["goal"]["status"], "review");
        let events = store.events("alice", &alice_goal.id).unwrap();
        assert_eq!(events[0]["actor"], "operator");

        // Invalid JSON object and invalid times are rejected.
        let bad = Request::builder()
            .method("POST")
            .uri("/api/internal/goals/report")
            .body(Body::from("[]"))
            .unwrap();
        let response = internal_goals_report(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Operator))),
            bad,
        )
        .await;
        let (status, _) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let response = internal_goals_report(
            State(state),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "outcome": "wait",
                "next_wake_at": "not-a-time"
            })),
        )
        .await;
        let (status, _) = response_json(response).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn message_sender_company_boundary_idempotent_and_wake() {
        let (_tmp, data, state, wakes, store, alice_goal, bob_goal) = setup();
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "message_id": "m1",
                "content": "hello",
                "sender": "web-user"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(body["sender"], "external:web-user");
        assert_eq!(body["message_id"], "m1");
        assert_eq!(
            *wakes.lock().unwrap(),
            vec![("alice".to_string(), "goal".to_string())]
        );

        // Idempotent retry does not wake or create a second unread message.
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "message_id": "m1",
                "content": "hello again",
                "sender": "web-user"
            })),
        )
        .await;
        let (status, _) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(wakes.lock().unwrap().len(), 1);
        assert_eq!(store.unread_count("alice", &alice_goal.id).unwrap(), 1);

        // Default operator sender.
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "message_id": "m2",
                "content": "operator"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sender"], "external:operator");

        // Anima caller sender is the authenticated name; same company allowed.
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "alice",
                "goal_id": alice_goal.id,
                "message_id": "m3",
                "content": "self"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sender"], "alice");
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "bob",
                "goal_id": bob_goal.id,
                "message_id": "m4",
                "content": "same company",
                "sender": "ignored"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sender"], "alice");

        // Cross-company rejected.
        fs::write(
            data.join("animas/bob/status.json"),
            r#"{"company":"other"}"#,
        )
        .unwrap();
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "bob",
                "goal_id": bob_goal.id,
                "message_id": "m5",
                "content": "cross"
            })),
        )
        .await;
        let (status, body) = response_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body["detail"].as_str().is_some_and(|s| !s.is_empty()));

        // Unreadable status fails closed.
        fs::remove_file(data.join("animas/bob/status.json")).unwrap();
        let response = internal_goals_message(
            State(state.clone()),
            Extension(RequestCaller(Some(Caller::Anima("alice".to_string())))),
            request(json!({
                "anima": "bob",
                "goal_id": bob_goal.id,
                "message_id": "m6",
                "content": "unknown"
            })),
        )
        .await;
        let (status, _) = response_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Invalid IDs / missing fields rejected.
        let response = internal_goals_message(
            State(state),
            Extension(RequestCaller(Some(Caller::Operator))),
            request(json!({
                "anima": "alice",
                "goal_id": "../bad",
                "message_id": "m7",
                "content": "bad id"
            })),
        )
        .await;
        let (status, _) = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
