//! Goals HTTP API for continuous mode (GET/POST/PATCH + actions).
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;

use crate::rt::goals::{Goal, GoalEdit, GoalError, GoalStatus, GoalStore, usage_today};
use crate::{App, Shared};

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn detail(code: StatusCode, text: String) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"detail": text})))
}

fn error_from_goal(err: GoalError) -> (StatusCode, Json<Value>) {
    let code = StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    detail(code, err.detail())
}

fn human_actor(user: Option<Extension<crate::auth::RequestUser>>) -> String {
    user.and_then(|Extension(u)| {
        let username = u.username.trim();
        if username.is_empty() {
            None
        } else {
            Some(username.to_string())
        }
    })
    .unwrap_or_else(|| "local_user".to_string())
}

fn store_for(a: &App) -> GoalStore {
    let now_fn = a.now;
    GoalStore::new(
        a.root.clone(),
        Arc::new(move || (now_fn)().with_timezone(&crate::rt::state::app_offset())),
    )
}

fn goal_view(
    store: &GoalStore,
    goal: &Goal,
    runnable: Option<&HashSet<String>>,
    enabled: bool,
    today: &str,
) -> Value {
    let mut value = serde_json::to_value(goal).unwrap_or_else(|_| json!({}));
    let queued = if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
        if enabled {
            runnable.is_some_and(|set| !set.contains(&goal.id))
        } else {
            true
        }
    } else {
        false
    };
    let unread = store.unread_count(&goal.anima, &goal.id).unwrap_or(0);
    let questions = goal.waits.iter().filter(|wait| wait.for_human).count();
    let usage = usage_today(goal, today).and_then(|day| serde_json::to_value(day).ok());
    if let Value::Object(map) = &mut value {
        map.insert("queued".into(), Value::Bool(queued));
        map.insert("unread".into(), Value::from(unread));
        map.insert("questions".into(), Value::from(questions));
        map.insert("usage_today".into(), usage.unwrap_or(Value::Null));
    }
    value
}

fn view_for_goal(a: &App, store: &GoalStore, goal: &Goal) -> Result<GoalViewContext, GoalError> {
    let config = crate::rt::goals::continuous_mode_config(&a.root);
    let today = store.today_key();
    let runnable = if config.enabled {
        let ids: HashSet<String> = store
            .runnable(&goal.anima)?
            .into_iter()
            .map(|g| g.id)
            .collect();
        Some(ids)
    } else {
        None
    };
    Ok(GoalViewContext {
        value: goal_view(store, goal, runnable.as_ref(), config.enabled, &today),
    })
}

struct GoalViewContext {
    value: Value,
}

fn parse_body(body: &Bytes) -> Result<Map<String, Value>, (StatusCode, Json<Value>)> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| detail(StatusCode::BAD_REQUEST, "Invalid JSON body".into()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(detail(
            StatusCode::BAD_REQUEST,
            "JSON body must be an object".into(),
        )),
    }
}

fn optional_string(
    map: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(detail(
            StatusCode::BAD_REQUEST,
            format!("{key} must be a string"),
        )),
    }
}

pub(crate) async fn list_goals(
    State(a): State<Shared>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let store = store_for(&a);
    let owners = crate::rt::goals::top_level_owners(&a.root);
    let enabled = crate::rt::goals::continuous_mode_config(&a.root).enabled;
    let today = store.today_key();
    let mut goals = Vec::new();
    for anima in &owners {
        let list = store.list(anima).map_err(error_from_goal)?;
        let runnable: HashSet<String> = if enabled {
            store
                .runnable(anima)
                .map_err(error_from_goal)?
                .into_iter()
                .map(|g| g.id)
                .collect()
        } else {
            HashSet::new()
        };
        for goal in list {
            goals.push(goal_view(&store, &goal, Some(&runnable), enabled, &today));
        }
    }
    Ok(Json(json!({
        "enabled": enabled,
        "owners": owners,
        "goals": goals,
    })))
}

pub(crate) async fn create_goal(
    State(a): State<Shared>,
    user: Option<Extension<crate::auth::RequestUser>>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let map = parse_body(&body)?;
    let anima = map
        .get("anima")
        .and_then(Value::as_str)
        .ok_or_else(|| detail(StatusCode::BAD_REQUEST, "anima must be a string".into()))?;
    let title = match map.get("title") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(detail(
                StatusCode::BAD_REQUEST,
                "title must be a string".into(),
            ));
        }
        None => String::new(),
    };
    let objective = match map.get("objective") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(detail(
                StatusCode::BAD_REQUEST,
                "objective must be a string".into(),
            ));
        }
        None => String::new(),
    };
    let done_when = optional_string(&map, "done_when")
        .map_err(|(code, json)| (code, json))?
        .unwrap_or_default();
    let actor = human_actor(user);
    let store = store_for(&a);
    let goal = store
        .create(anima, &title, &objective, &done_when, &actor)
        .map_err(error_from_goal)?;
    let view = view_for_goal(&a, &store, &goal).map_err(error_from_goal)?;
    let _ = a.events.emit(
        "goal.updated",
        json!({"anima": goal.anima, "id": goal.id, "status": goal.status}),
    );
    Ok((StatusCode::CREATED, Json(view.value)))
}

pub(crate) async fn get_goal(
    State(a): State<Shared>,
    Path((anima, id)): Path<(String, String)>,
) -> Out {
    let store = store_for(&a);
    let goal = store.get(&anima, &id).map_err(error_from_goal)?;
    let view = view_for_goal(&a, &store, &goal).map_err(error_from_goal)?;
    let events = store
        .recent_events(&anima, &id, 200)
        .map_err(error_from_goal)?;
    let messages = store
        .recent_messages(&anima, &id, 100)
        .map_err(error_from_goal)?
        .into_iter()
        .map(|message| serde_json::to_value(&message).unwrap_or_else(|_| json!({})))
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "goal": view.value,
        "events": events,
        "messages": messages,
    })))
}

pub(crate) async fn patch_goal(
    State(a): State<Shared>,
    Path((anima, id)): Path<(String, String)>,
    user: Option<Extension<crate::auth::RequestUser>>,
    body: Bytes,
) -> Out {
    let map = parse_body(&body)?;
    let revision = map.get("revision").and_then(Value::as_i64).ok_or_else(|| {
        detail(
            StatusCode::BAD_REQUEST,
            "revision must be an integer".into(),
        )
    })?;
    let title = optional_string(&map, "title")?;
    let objective = optional_string(&map, "objective")?;
    let done_when = optional_string(&map, "done_when")?;
    if title.is_none() && objective.is_none() && done_when.is_none() {
        return Err(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "No editable fields provided".into(),
        ));
    }
    let actor = human_actor(user);
    let store = store_for(&a);
    let goal = store
        .edit(
            &anima,
            &id,
            revision,
            GoalEdit {
                title,
                objective,
                done_when,
            },
            &actor,
        )
        .map_err(error_from_goal)?;
    let view = view_for_goal(&a, &store, &goal).map_err(error_from_goal)?;
    let _ = a.events.emit(
        "goal.updated",
        json!({"anima": goal.anima, "id": goal.id, "status": goal.status}),
    );
    Ok(Json(view.value))
}

pub(crate) async fn goal_action(
    State(a): State<Shared>,
    Path((anima, id)): Path<(String, String)>,
    user: Option<Extension<crate::auth::RequestUser>>,
    body: Bytes,
) -> Out {
    let map = parse_body(&body)?;
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| detail(StatusCode::BAD_REQUEST, "action must be a string".into()))?;
    let note = optional_string(&map, "note")?;
    let actor = human_actor(user);
    let store = store_for(&a);
    let goal = store
        .action(&anima, &id, action, note.as_deref(), &actor)
        .map_err(error_from_goal)?;
    let view = view_for_goal(&a, &store, &goal).map_err(error_from_goal)?;
    let _ = a.events.emit(
        "goal.updated",
        json!({"anima": goal.anima, "id": goal.id, "status": goal.status}),
    );
    Ok(Json(view.value))
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/goals", get(list_goals).post(create_goal))
        .route("/api/goals/{anima}/{id}", get(get_goal).patch(patch_goal))
        .route("/api/goals/{anima}/{id}/action", post(goal_action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::StaticConfig;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tower::ServiceExt;

    fn fixed_now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-01-15T10:00:00+09:00")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn test_app(root: &Path, read_only: bool) -> Shared {
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        Arc::new(App {
            c1b: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(root)),
            voice: Default::default(),
            root: root.to_path_buf(),
            state,
            people: Default::default(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: fixed_now,
            static_config: StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
        })
    }

    fn auth_fixture() -> &'static str {
        r#"{
  "auth_mode": "local_trust",
  "trust_localhost": true,
  "owner": {
    "username": "owner",
    "display_name": "Owner User",
    "bio": "bio",
    "password_hash": null,
    "role": "owner",
    "created_at": "2026-01-01T00:00:00+09:00"
  },
  "users": [],
  "token_version": 1,
  "sessions": {},
  "secret_key": "goal-web-test-secret"
}"#
    }

    fn setup_data(read_only: bool) -> (tempfile::TempDir, PathBuf, Shared) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("animas/alice")).unwrap();
        fs::create_dir_all(root.join("animas/bob")).unwrap();
        fs::write(
            root.join("animas/bob/status.json"),
            r#"{"supervisor":"alice"}"#,
        )
        .unwrap();
        fs::write(root.join("auth.json"), auth_fixture()).unwrap();
        let mut config = crate::rt::config::Config::default().to_value();
        config["setup_complete"] = json!(true);
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        let app = test_app(&root, read_only);
        (temp, root, app)
    }

    fn request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:18500");
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };
        let mut request = builder.body(body).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                50000,
            ))));
        request
    }

    async fn call(app: &Shared, method: Method, uri: &str, body: Option<Value>) -> (u16, Value) {
        let (browser, _private) = crate::web::routers(app.clone(), 18500, Router::new());
        let response = browser.oneshot(request(method, uri, body)).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn web_goal_crud_actions_and_errors() {
        let (_tmp, root, app) = setup_data(false);
        let (status, goal) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({
                "anima": "alice",
                "title": "Ship it",
                "objective": "Deliver store API",
                "done_when": "tests pass"
            })),
        )
        .await;
        assert_eq!(status, 201);
        assert_eq!(goal["anima"], "alice");
        assert_eq!(goal["status"], "active");
        assert_eq!(goal["revision"], 1);
        assert_eq!(goal["created_by"], "local_user");
        assert_eq!(goal["title"], "Ship it");
        assert_eq!(goal["queued"], false);
        assert_eq!(goal["unread"], 0);
        assert_eq!(goal["questions"], 0);
        assert_eq!(goal["usage_today"], Value::Null);
        let id = goal["id"].as_str().unwrap().to_string();
        assert!(super::super::rt::goals::is_valid_goal_id(&id));
        assert!(
            root.join("goals/alice")
                .join(&id)
                .join("goal.json")
                .is_file()
        );

        // non-top-level and empty field errors
        let (status, body) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "bob", "title": "x", "objective": "y"})),
        )
        .await;
        assert_eq!(status, 422);
        assert!(body["detail"].as_str().is_some());
        let (status, _) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "alice", "title": " ", "objective": "y"})),
        )
        .await;
        assert_eq!(status, 422);
        let (status, _) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "alice", "title": "x", "objective": ""})),
        )
        .await;
        assert_eq!(status, 422);

        // second goal is queued because default max_active_goals is 1
        let (status, second) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "alice", "title": "Second", "objective": "Wait"})),
        )
        .await;
        assert_eq!(status, 201);
        let id2 = second["id"].as_str().unwrap().to_string();
        let (status, list) = call(&app, Method::GET, "/api/goals", None).await;
        assert_eq!(status, 200);
        assert_eq!(list["enabled"], true);
        assert_eq!(list["owners"], json!(["alice"]));
        assert_eq!(list["goals"].as_array().unwrap().len(), 2);
        let queued_count = list["goals"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|g| g["queued"] == true)
            .count();
        assert_eq!(queued_count, 1);

        let (status, detail) =
            call(&app, Method::GET, &format!("/api/goals/alice/{id}"), None).await;
        assert_eq!(status, 200);
        assert_eq!(detail["goal"]["id"], id);
        let events = detail["events"].as_array().unwrap();
        assert_eq!(events[0]["type"], "created");
        assert_eq!(events[0]["actor"], "local_user");
        assert_eq!(detail["messages"], json!([]));

        // PATCH stale and valid
        let (status, body) = call(
            &app,
            Method::PATCH,
            &format!("/api/goals/alice/{id}"),
            Some(json!({"title": "Stale", "revision": 99})),
        )
        .await;
        assert_eq!(status, 409);
        assert!(body["detail"].as_str().is_some());
        let (status, patched) = call(
            &app,
            Method::PATCH,
            &format!("/api/goals/alice/{id}"),
            Some(json!({"title": "Ship it now", "revision": 1})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(patched["title"], "Ship it now");
        assert_eq!(patched["revision"], 2);

        // actions: pause, invalid pause, resume, invalid send_back, close
        let (status, paused) = call(
            &app,
            Method::POST,
            &format!("/api/goals/alice/{id}/action"),
            Some(json!({"action": "pause", "note": "hold"})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(paused["status"], "paused");
        assert_eq!(paused["status_reason"], "hold");
        let (status, body) = call(
            &app,
            Method::POST,
            &format!("/api/goals/alice/{id}/action"),
            Some(json!({"action": "pause"})),
        )
        .await;
        assert_eq!(status, 409);
        assert!(body["detail"].as_str().is_some());
        let (status, resumed) = call(
            &app,
            Method::POST,
            &format!("/api/goals/alice/{id}/action"),
            Some(json!({"action": "resume"})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(resumed["status"], "active");
        let (status, _) = call(
            &app,
            Method::POST,
            &format!("/api/goals/alice/{id}/action"),
            Some(json!({"action": "send_back"})),
        )
        .await;
        assert_eq!(status, 409);
        let (status, closed) = call(
            &app,
            Method::POST,
            &format!("/api/goals/alice/{id}/action"),
            Some(json!({"action": "close"})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(closed["status"], "closed");

        // invalid path traversal IDs reject before path
        let (status, _) = call(&app, Method::GET, "/api/goals/alice/..%2F..%2Fetc", None).await;
        assert_eq!(status, 400);
        let _ = id2;
    }

    #[tokio::test]
    async fn web_goals_read_only_rejects_writes_and_list_reports_disabled() {
        let (_tmp, root, app) = setup_data(true);
        let (status, list) = call(&app, Method::GET, "/api/goals", None).await;
        assert_eq!(status, 200);
        assert_eq!(list["enabled"], true);
        let (status, body) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "alice", "title": "x", "objective": "y"})),
        )
        .await;
        assert_eq!(status, 403);
        let _ = body;
        // disable continuous mode -> enabled false
        let mut config = crate::rt::config::Config::default().to_value();
        config["setup_complete"] = json!(true);
        config["continuous_mode"] = json!({"enabled": false});
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        let (status, list) = call(&app, Method::GET, "/api/goals", None).await;
        assert_eq!(status, 200);
        assert_eq!(list["enabled"], false);
    }

    #[tokio::test]
    async fn web_goals_emit_goal_updated_event() {
        let (_tmp, _root, app) = setup_data(false);
        let (_id, mut rx) = app.events.connect();
        let (status, goal) = call(
            &app,
            Method::POST,
            "/api/goals",
            Some(json!({"anima": "alice", "title": "Notify", "objective": "Emit"})),
        )
        .await;
        assert_eq!(status, 201);
        let frame = rx.try_recv().expect("goal.updated frame");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["type"], "goal.updated");
        assert_eq!(frame["data"]["anima"], "alice");
        assert_eq!(frame["data"]["id"], goal["id"]);
        assert_eq!(frame["data"]["status"], "active");
    }
}
