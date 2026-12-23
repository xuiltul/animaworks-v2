//! Ports of v1 `/api/system` endpoints whose state lives in the web server:
//! log level, token budget, and frontend logs.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Map, Value, json};

use crate::Shared;

pub const VALID_LOG_LEVELS: &[&str] = &["DEBUG", "INFO", "WARNING", "ERROR", "CRITICAL"];

/// Server-side log level state. v1 keeps this on the root logger and named
/// loggers rather than in process environment variables.
pub struct LogLevelState {
    root: String,
    loggers: BTreeMap<String, String>,
}

impl Default for LogLevelState {
    fn default() -> Self {
        Self {
            root: "INFO".to_string(),
            loggers: BTreeMap::new(),
        }
    }
}

pub struct SystemState {
    log_level: Mutex<LogLevelState>,
    frontend_logs: Mutex<()>,
}

impl Default for SystemState {
    fn default() -> Self {
        Self {
            log_level: Mutex::new(LogLevelState::default()),
            frontend_logs: Mutex::new(()),
        }
    }
}

type SysResult = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn error(status: StatusCode, value: Value) -> (StatusCode, Json<Value>) {
    (status, Json(value))
}

fn internal_error() -> (StatusCode, Json<Value>) {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"detail": "internal error"}),
    )
}

fn py_display(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(other) => other.to_string(),
    }
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/api/system/log-level",
            get(log_level_get).post(log_level_post),
        )
        .route("/api/system/token-budget", get(token_budget))
        .route(
            "/api/system/frontend-logs",
            get(frontend_logs_get).post(frontend_logs_post),
        )
}

async fn log_level_get(State(a): State<Shared>) -> SysResult {
    let state = a.system.log_level.lock().unwrap_or_else(|e| e.into_inner());
    Ok(Json(json!({"level": state.root})))
}

async fn log_level_post(State(a): State<Shared>, body: Bytes) -> SysResult {
    let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid JSON"}),
        ));
    };
    let Some(object) = parsed.as_object() else {
        return Err(internal_error());
    };
    let raw_level = object.get("level");
    let new_level = match raw_level {
        None => String::new(),
        Some(Value::String(value)) => value.to_uppercase(),
        // v1 `body.get("level", "").upper()` raises on non-string values.
        Some(_) => return Err(internal_error()),
    };
    if !VALID_LOG_LEVELS.contains(&new_level.as_str()) {
        let display = py_display(raw_level);
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({"error": format!(
                "Invalid level: {display}. Use DEBUG/INFO/WARNING/ERROR/CRITICAL"
            )}),
        ));
    }
    let logger_name = object.get("logger_name");
    let mut state = a.system.log_level.lock().unwrap_or_else(|e| e.into_inner());
    if py_truthy(logger_name) {
        let name = match logger_name {
            Some(Value::String(value)) => value.clone(),
            Some(value) => py_display(Some(value)),
            None => String::new(),
        };
        state.loggers.insert(name, new_level.clone());
        Ok(Json(json!({
            "logger": logger_name.cloned().unwrap_or(Value::Null),
            "level": new_level,
        })))
    } else {
        state.root = new_level.clone();
        Ok(Json(json!({"logger": "root", "level": new_level})))
    }
}

fn valid_anima_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return false;
    }
    Path::new(name)
        .file_name()
        .and_then(|part| part.to_str())
        .is_some_and(|part| part == name)
}

async fn token_budget(State(a): State<Shared>, req: Request) -> SysResult {
    let params = crate::web::raw_query_params(req.uri().query());
    let anima = params.get("anima").filter(|value| !value.is_empty());
    let animas_dir = a.root.join("animas");
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let month = now.format("%Y-%m").to_string();

    let mut names = Vec::new();
    if let Some(anima) = anima {
        if !valid_anima_component(anima) || !animas_dir.join(anima).is_dir() {
            return Ok(Json(json!({"error": format!("Anima '{anima}' not found")})));
        }
        names.push(anima.clone());
    } else if let Ok(entries) = std::fs::read_dir(&animas_dir) {
        let mut found: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        found.sort();
        names = found;
    }

    let mut result = Map::new();
    for name in names {
        let anima_dir = animas_dir.join(&name);
        let status =
            crate::rt::usage::token_budget::read_token_budget_status_in(&anima_dir, &a.root, now)
                .map_err(|_| internal_error())?;
        result.insert(
            name,
            json!({
                "month": month,
                "budget": status.budget,
                "consumed": status.consumed,
                "remaining": status.remaining,
                "exceeded": status.exceeded,
            }),
        );
    }
    Ok(Json(Value::Object(result)))
}

async fn frontend_logs_post(State(a): State<Shared>, body: Bytes) -> SysResult {
    let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid JSON"}),
        ));
    };
    let Some(entries) = parsed.as_array() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({"error": "Expected a JSON array"}),
        ));
    };
    if entries.len() > 500 {
        return Err(error(
            StatusCode::BAD_REQUEST,
            json!({"error": format!(
                "Too many entries: {}. Maximum is 500.",
                entries.len()
            )}),
        ));
    }

    // The read-only preview shares production's DATA: it answers as v1 but writes nothing.
    if a.read_only {
        return Ok(Json(json!({"ok": true, "count": entries.len()})));
    }
    let path = a.root.join("logs/frontend/frontend.jsonl");
    let _guard = a
        .system
        .frontend_logs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| internal_error())?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|_| internal_error())?;
    for entry in entries {
        if entry.is_object() {
            let line = crate::rt::state::serialize_json(entry, None, false);
            file.write_all(line.as_bytes())
                .map_err(|_| internal_error())?;
            file.write_all(b"\n").map_err(|_| internal_error())?;
        }
    }
    file.flush().map_err(|_| internal_error())?;
    Ok(Json(json!({"ok": true, "count": entries.len()})))
}

async fn frontend_logs_get(State(a): State<Shared>, req: Request) -> SysResult {
    let params = crate::web::raw_query_params(req.uri().query());
    let limit = match params.get("limit") {
        None => 100,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) => value.clamp(1, 1000),
            Err(_) => {
                return Err(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({"detail": [{
                        "loc": ["query", "limit"],
                        "msg": "Input should be a valid integer",
                        "type": "int_parsing"
                    }]}),
                ));
            }
        },
    };
    let now = (a.now)().with_timezone(&crate::rt::state::app_offset());
    let today = now.format("%Y%m%d").to_string();
    let target_date = params
        .get("date")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| today.clone());
    let log_dir = a.root.join("logs/frontend");
    let path = if target_date == today {
        log_dir.join("frontend.jsonl")
    } else {
        let rotated = log_dir.join(format!("frontend.jsonl.{target_date}"));
        if rotated.exists() {
            rotated
        } else {
            log_dir.join(format!("{target_date}.jsonl"))
        }
    };
    if !path.exists() {
        return Ok(Json(json!({
            "entries": [],
            "date": target_date,
            "total": 0,
        })));
    }
    let text = std::fs::read_to_string(&path).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": format!("Failed to read log file for {target_date}")}),
        )
    })?;
    let level_filter = params
        .get("level")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_uppercase());
    let module_filter = params
        .get("module")
        .filter(|value| !value.is_empty())
        .cloned();
    let mut entries: Vec<Value> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(want) = &level_filter {
            let actual = entry
                .as_object()
                .and_then(|object| object.get("level"))
                .map(|value| py_display(Some(value)).to_uppercase());
            if actual.as_deref() != Some(want.as_str()) {
                continue;
            }
        }
        if let Some(want) = &module_filter {
            let actual = entry
                .as_object()
                .and_then(|object| object.get("module"))
                .and_then(Value::as_str);
            if actual != Some(want.as_str()) {
                continue;
            }
        }
        entries.push(entry);
    }
    entries.reverse();
    let total = entries.len();
    entries.truncate(limit as usize);
    Ok(Json(json!({
        "entries": entries,
        "date": target_date,
        "total": total,
        "limit": limit,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request, header};
    use std::fs;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn frozen_now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    fn test_app(root: &Path, read_only: bool) -> Shared {
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        Arc::new(crate::App {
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
            now: frozen_now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
        })
    }

    async fn request(
        router: &Router,
        method: Method,
        uri: &str,
        body: &str,
        content_type: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(content_type) = content_type {
            builder = builder.header(header::CONTENT_TYPE, content_type);
        }
        let req = builder.body(Body::from(body.to_string())).unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn log_level_matches_v1_state_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), false);
        let router = routes().with_state(app);

        let (status, body) = request(&router, Method::GET, "/api/system/log-level", "", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"level": "INFO"}));

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/log-level",
            "not json",
            Some("text/plain"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error": "Invalid JSON"}));

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/log-level",
            r#"{"level":"verbose"}"#,
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"error": "Invalid level: verbose. Use DEBUG/INFO/WARNING/ERROR/CRITICAL"})
        );

        let (status, body) =
            request(&router, Method::POST, "/api/system/log-level", "{}", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"error": "Invalid level: None. Use DEBUG/INFO/WARNING/ERROR/CRITICAL"})
        );

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/log-level",
            r#"{"level":"debug"}"#,
            Some("text/plain"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"logger": "root", "level": "DEBUG"}));

        let (_, body) = request(&router, Method::GET, "/api/system/log-level", "", None).await;
        assert_eq!(body, json!({"level": "DEBUG"}));

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/log-level",
            r#"{"level":"warning","logger_name":"app"}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"logger": "app", "level": "WARNING"}));

        let (_, body) = request(&router, Method::GET, "/api/system/log-level", "", None).await;
        assert_eq!(body, json!({"level": "DEBUG"}));

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/log-level",
            r#"{"level":"error","logger_name":""}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"logger": "root", "level": "ERROR"}));

        let (_, body) = request(&router, Method::GET, "/api/system/log-level", "", None).await;
        assert_eq!(body, json!({"level": "ERROR"}));
    }

    #[tokio::test]
    async fn token_budget_matches_v1_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("animas/alice")).unwrap();
        fs::create_dir_all(root.join("animas/bob")).unwrap();
        let app = test_app(root, false);
        let router = routes().with_state(app);

        let (status, body) = request(
            &router,
            Method::GET,
            "/api/system/token-budget?anima=alice",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({"alice": {
                "month": "2026-12",
                "budget": null,
                "consumed": 0,
                "remaining": null,
                "exceeded": false
            }})
        );

        let (status, body) =
            request(&router, Method::GET, "/api/system/token-budget", "", None).await;
        assert_eq!(status, StatusCode::OK);
        let object = body.as_object().unwrap();
        assert_eq!(
            object.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["alice", "bob"]
        );

        let (status, body) = request(
            &router,
            Method::GET,
            "/api/system/token-budget?anima=ghost",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"error": "Anima 'ghost' not found"}));

        let (status, body) = request(
            &router,
            Method::GET,
            "/api/system/token-budget?anima=..%2Falice",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"error": "Anima '../alice' not found"}));
    }

    #[tokio::test]
    async fn frontend_logs_match_v1_post_and_filtering() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let log_dir = root.join("logs/frontend");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("frontend.jsonl"),
            "{\"ts\": \"2026-12-20T01:00:00+00:00\", \"level\": \"error\", \"module\": \"app\", \"msg\": \"sample error\"}\nnot-json\n\n",
        )
        .unwrap();
        fs::write(
            log_dir.join("frontend.jsonl.20261219"),
            "{\"level\":\"warning\",\"module\":\"web\",\"msg\":\"rotated\"}\n",
        )
        .unwrap();
        fs::write(
            log_dir.join("20261218.jsonl"),
            "{\"level\":\"debug\",\"module\":\"web\",\"msg\":\"legacy\"}\n",
        )
        .unwrap();
        let app = test_app(root, false);
        let router = routes().with_state(app);

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/frontend-logs",
            "[",
            Some("text/plain"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error": "Invalid JSON"}));

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/frontend-logs",
            r#"{"level":"info"}"#,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error": "Expected a JSON array"}));

        let too_many = serde_json::to_string(&vec![json!({}); 501]).unwrap();
        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/frontend-logs",
            &too_many,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"error": "Too many entries: 501. Maximum is 500."})
        );

        let (status, body) = request(
            &router,
            Method::POST,
            "/api/system/frontend-logs",
            r#"[{"ts":"2026-12-20T02:00:00+00:00","level":"info","module":"app","msg":"hello"},42]"#,
            Some("text/plain"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"ok": true, "count": 2}));

        let (status, body) =
            request(&router, Method::GET, "/api/system/frontend-logs", "", None).await;
        assert_eq!(status, StatusCode::OK);
        let entries = body["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["msg"], "hello");
        assert_eq!(entries[1]["msg"], "sample error");
        assert_eq!(body["date"], "20261220");
        assert_eq!(body["total"], 2);
        assert_eq!(body["limit"], 100);

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?level=error",
            "",
            None,
        )
        .await;
        assert_eq!(body["total"], 1);
        assert_eq!(body["entries"][0]["msg"], "sample error");

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?module=web",
            "",
            None,
        )
        .await;
        assert_eq!(body["total"], 0);
        assert_eq!(body["entries"], json!([]));

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?limit=1",
            "",
            None,
        )
        .await;
        assert_eq!(body["entries"].as_array().unwrap().len(), 1);
        assert_eq!(body["total"], 2);
        assert_eq!(body["limit"], 1);

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?date=20261219",
            "",
            None,
        )
        .await;
        assert_eq!(body["entries"][0]["msg"], "rotated");
        assert_eq!(body["date"], "20261219");
        assert_eq!(body["total"], 1);

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?date=20261218",
            "",
            None,
        )
        .await;
        assert_eq!(body["entries"][0]["msg"], "legacy");

        let (_, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?date=20261217",
            "",
            None,
        )
        .await;
        assert_eq!(body, json!({"entries": [], "date": "20261217", "total": 0}));

        let (status, body) = request(
            &router,
            Method::GET,
            "/api/system/frontend-logs?limit=abc",
            "",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["detail"][0]["loc"], json!(["query", "limit"]));
    }
}
