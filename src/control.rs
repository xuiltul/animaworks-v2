// Workers are shared. "Stop" pauses intake for one profile without killing other jobs.
use super::*;
use axum::http::Uri;
use rusqlite::params;
use std::sync::LazyLock;
use tokio::sync::oneshot;
struct Active {
    owner: String,
    thread: String,
    cancel: oneshot::Sender<()>,
}
static CHATS: LazyLock<Mutex<BTreeMap<String, Active>>> = LazyLock::new(Default::default);
pub async fn run_chat(a: &App, e: &Event) -> Result<(String, usize)> {
    let (tx, rx) = oneshot::channel();
    CHATS.lock().unwrap().insert(
        e.id.clone(),
        Active {
            owner: e.name.clone(),
            thread: e.thread.clone(),
            cancel: tx,
        },
    );
    let result = tokio::select! {
        biased;
        _=rx=>Err(anyhow::anyhow!("interrupted")),
        r=run(a,e)=>r
    };
    CHATS.lock().unwrap().remove(&e.id);
    result
}
#[derive(Deserialize)]
struct Filter {
    thread_id: Option<String>,
}
async fn interrupt(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Query(filter): Query<Filter>,
) -> Api {
    a.current(&name)?;
    let mut chats = CHATS.lock().unwrap();
    let mut count = 0;
    let ids = chats
        .iter()
        .filter(|(_, v)| {
            v.owner == name && filter.thread_id.as_ref().is_none_or(|t| *t == v.thread)
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for id in ids {
        if let Some(v) = chats.remove(&id)
            && v.cancel.send(()).is_ok()
        {
            count += 1
        }
    }
    Ok(Json(
        json!({"name":name,"status":if count>0{"interrupted"}else{"not_running"},"count":count}),
    ))
}
pub fn paused(a: &App, name: &str) -> bool {
    a.state
        .join(format!("pause-{name}"))
        .try_exists()
        .unwrap_or(true)
}
async fn manage(State(a): State<Shared>, Path(name): Path<String>, uri: Uri) -> Api {
    let p = a.current(&name)?;
    let action = uri.path().rsplit('/').next().ok_or(BAD)?;
    let marker = a.state.join(format!("pause-{name}"));
    let db = a.db.lock().unwrap();
    let busy: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE name=? AND status IN ('running','queued'))",
            params![name],
            |r| r.get(0),
        )
        .map_err(|_| ERR)?;
    let status = match action {
        "stop" | "restart" if busy => return Err(StatusCode::CONFLICT),
        "stop" => {
            if !paused(&a, &name) {
                fs::File::create_new(marker).map_err(|_| ERR)?;
            }
            "stopped"
        }
        "start" | "restart" if !p.enabled => return Err(StatusCode::FORBIDDEN),
        "start" | "restart" => {
            let inactive = paused(&a, &name);
            if inactive {
                fs::remove_file(marker).map_err(|_| ERR)?;
            }
            if action == "restart" {
                "restarted"
            } else if inactive {
                "started"
            } else {
                "already_running"
            }
        }
        "reload" => "reloaded",
        _ => return Err(BAD),
    };
    Ok(Json(json!({"name":name,"status":status})))
}
async fn trigger(State(a): State<Shared>, Path(name): Path<String>) -> Api {
    let p = a.current(&name)?;
    let message = data::read(&p.dir, "HEARTBEAT.md").map_err(|_| StatusCode::NOT_FOUND)?;
    submit(
        State(a),
        Path((name, "heartbeat".into())),
        Json(Input {
            message,
            thread_id: default_thread(),
            request_id: None,
        }),
    )
    .await
}
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/interrupt", post(interrupt))
        .route("/api/animas/{name}/trigger", post(trigger))
}
/// Start/stop/restart/reload for the preview server. Runtime mode mounts `runtime_control`
/// instead.
pub fn lifecycle_routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/reload", post(manage))
        .route("/api/animas/{name}/start", post(manage))
        .route("/api/animas/{name}/stop", post(manage))
        .route("/api/animas/{name}/restart", post(manage))
        .route("/api/animas/{name}", axum::routing::delete(delete_anima))
}

async fn delete_anima(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: axum::extract::Request,
) -> axum::response::Response {
    crate::rt::anima_delete::preview_delete(&a.root, &name, req.uri().query()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use rusqlite::Connection;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    fn test_app(root: &Path, read_only: bool) -> Shared {
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        Arc::new(App {
            c1b: Default::default(),
            system: Default::default(),
            voice: Default::default(),
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(root)),
            root: root.to_path_buf(),
            state,
            people: Default::default(),
            db: Mutex::new(Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            media_proxy: Default::default(),
        })
    }

    fn write_config(root: &Path, animas: Value) {
        let mut config = crate::rt::config::Config::default().to_value();
        config["setup_complete"] = json!(true);
        config["animas"] = animas;
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    fn write_anima(root: &Path, name: &str) {
        let dir = root.join("animas").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("IDENTITY.md"), format!("# {name}\n")).unwrap();
    }

    fn request(method: Method, uri: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:18500")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000))));
        request
    }

    async fn delete(app: &Shared, uri: &str) -> (u16, Value) {
        let (browser, _private) = crate::web::routers(app.clone(), 18500, Router::new());
        let response = browser.oneshot(request(Method::DELETE, uri)).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn preview_data(read_only: bool) -> (tempfile::TempDir, PathBuf, Shared) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("animas")).unwrap();
        write_config(&root, json!({"alice": {}, "bob": {}}));
        write_anima(&root, "alice");
        fs::create_dir_all(root.join("animas/bob")).unwrap();
        fs::write(
            root.join("animas/bob/status.json"),
            r#"{"supervisor":"alice"}"#,
        )
        .unwrap();
        let app = test_app(&root, read_only);
        (temp, root, app)
    }

    #[tokio::test]
    async fn preview_delete_archives_unregisters_and_reports_supervisor_warning() {
        let (_temp, root, app) = preview_data(false);
        let (status, body) = delete(&app, "/api/animas/alice").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "deleted");
        assert_eq!(body["name"], "alice");
        assert_eq!(
            body["supervisor_warnings"],
            json!(["Anima 'bob' has deleted anima 'alice' as supervisor"])
        );
        let archive_path = body["archive_path"].as_str().unwrap();
        assert!(Path::new(archive_path).is_file());
        assert!(archive_path.starts_with(&root.join("archive").to_string_lossy().into_owned()));
        assert!(!root.join("animas/alice").exists());
        let config: Value =
            serde_json::from_str(&fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert!(!config["animas"].as_object().unwrap().contains_key("alice"));
    }

    #[tokio::test]
    async fn preview_delete_without_archive_removes_directory() {
        let (_temp, root, app) = preview_data(false);
        fs::write(root.join("animas/alice/extra.txt"), b"keep?").unwrap();
        let (status, body) = delete(&app, "/api/animas/alice?archive=false").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["archive_path"], Value::Null);
        assert!(!root.join("animas/alice").exists());
        assert!(!root.join("archive").exists());
    }

    #[tokio::test]
    async fn preview_delete_invalid_archive_query_returns_422() {
        let (_temp, _root, app) = preview_data(false);
        let (status, body) = delete(&app, "/api/animas/alice?archive=maybe").await;
        assert_eq!(status, 422);
        assert_eq!(body["detail"][0]["type"], "bool_parsing");
        assert_eq!(body["detail"][0]["loc"], json!(["query", "archive"]));
    }

    #[tokio::test]
    async fn preview_delete_invalid_name_returns_400() {
        let (_temp, _root, app) = preview_data(false);
        let (status, body) = delete(&app, "/api/animas/a..b").await;
        assert_eq!(status, 400);
        assert_eq!(body, json!({"detail": "Invalid anima name"}));
    }

    #[tokio::test]
    async fn preview_delete_missing_anima_returns_404() {
        let (_temp, _root, app) = preview_data(false);
        let (status, body) = delete(&app, "/api/animas/ghost").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Anima not found: ghost"}));
    }

    #[tokio::test]
    async fn preview_delete_encoded_slash_returns_404() {
        let (_temp, _root, app) = preview_data(false);
        let (status, body) = delete(&app, "/api/animas/a%2Fb").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Not Found"}));
    }

    #[tokio::test]
    async fn preview_delete_archive_error_returns_500_and_keeps_anima() {
        let (_temp, root, app) = preview_data(false);
        fs::write(root.join("archive"), b"not a directory").unwrap();
        let (status, body) = delete(&app, "/api/animas/alice").await;
        assert_eq!(status, 500);
        let detail = body["detail"].as_str().unwrap();
        assert!(
            detail.starts_with("Failed to delete anima 'alice': "),
            "{detail}"
        );
        assert!(root.join("animas/alice/IDENTITY.md").is_file());
    }

    #[tokio::test]
    async fn preview_delete_is_refused_in_read_only_mode() {
        let (_temp, root, app) = preview_data(true);
        let (status, body) = delete(&app, "/api/animas/alice").await;
        assert_eq!(status, 403);
        assert_eq!(body, Value::Null);
        assert!(root.join("animas/alice/IDENTITY.md").is_file());
    }
}
