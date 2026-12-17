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
        .route("/api/animas/{name}/start", post(manage))
        .route("/api/animas/{name}/stop", post(manage))
        .route("/api/animas/{name}/restart", post(manage))
        .route("/api/animas/{name}/reload", post(manage))
}
