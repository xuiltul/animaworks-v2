//! Port of v1 `server/routes/chat.py` streaming chat endpoints.
use super::*;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Extension, Path, Query, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use chrono::{DateTime, FixedOffset};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::auth::RequestUser;
use crate::rt::assets::t;
use crate::rt::paths::enabled_anima_names_in;
use crate::rt::state::now_local;
use crate::web_events::EventHub;
use crate::web_stream_registry::{
    ResponseStream, StreamRegistry, format_sse_no_id, format_sse_with_id,
};

pub const MAX_CHAT_MESSAGE_SIZE: usize = 10 * 1024 * 1024;
pub const MAX_IMAGE_PAYLOAD_SIZE: usize = 20 * 1024 * 1024;
pub const MAX_CHAT_FILE_SIZE: usize = 25 * 1024 * 1024;
pub const MAX_CHAT_FILE_COUNT: usize = 10;
pub const MAX_CHAT_FILES_SIZE: usize = 50 * 1024 * 1024;
const SUPPORTED_IMAGE_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// A parsed item from the anima IPC stream.
#[derive(Clone, Debug)]
pub enum IpcItem {
    /// Parsed JSON chunk (v1 `IPCResponse.chunk`). A plain string is treated as
    /// the v1 non-JSON raw-text fallback.
    Chunk(Value),
    /// Final result (v1 `IPCResponse.done`, `result` dict with `response`/`cycle_result`).
    Done(Value),
    /// Error payload (v1 `IPCResponse.error`, e.g. `{"message": "..."}`).
    Error(Value),
}

/// Hook implemented by the anima half. The callback receives anima name, the
/// v1-compatible `ipc_params` object, and a channel for `IpcItem`s.
pub type ChatBackend = Arc<
    dyn Fn(String, String, Value, mpsc::Sender<IpcItem>) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

#[derive(Debug)]
pub enum ChatBackendError {
    Timeout,
    Runtime(String),
    Ipc(String),
    AnimaNotFound,
    Other(String),
}

impl std::fmt::Display for ChatBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "IPC timeout"),
            Self::Runtime(s) => write!(f, "{s}"),
            Self::Ipc(s) => write!(f, "{s}"),
            Self::AnimaNotFound => write!(f, "Anima not found"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}
impl std::error::Error for ChatBackendError {}

pub type IsBootstrappingHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// v1 `supervisor.get_process_status(name)` as the runtime answers it.
pub type ProcessStatusHook = Arc<dyn Fn(&str) -> Value + Send + Sync>;

#[derive(Clone)]
pub struct ChatState {
    pub registry: Arc<StreamRegistry>,
    pub backend: Option<ChatBackend>,
    pub clock: Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>,
    /// Route-level v1 `supervisor.is_bootstrapping(name)` hook (plan 2026-12-21).
    pub is_bootstrapping: Option<IsBootstrappingHook>,
    /// Runtime mode builds `App` before the supervisor exists; the server installs the
    /// runtime backend here once it started (CY5a-2c).
    installed: Arc<std::sync::OnceLock<ChatBackend>>,
    installed_bootstrapping: Arc<std::sync::OnceLock<IsBootstrappingHook>>,
    /// The runtime's per-anima process status; unset in the preview, whose animas never run.
    installed_process_status: Arc<std::sync::OnceLock<ProcessStatusHook>>,
    received: Arc<ReceivedSends>,
}

/// Sends already accepted, by request ID. A phone that lost the line before the first
/// byte of the answer cannot tell whether its message arrived, so it sends it again.
#[derive(Default)]
struct ReceivedSends(std::sync::Mutex<std::collections::HashMap<SendKey, (std::time::Instant, String)>>);

type SendKey = (String, String, String);

const RECEIVED_SEND_TTL: Duration = Duration::from_secs(24 * 3600);

impl ReceivedSends {
    /// Start the send with `register` unless its ID is known; `Err` holds the response ID
    /// the first one got.
    fn start<T>(
        &self,
        key: Option<SendKey>,
        register: impl FnOnce() -> T,
        response_id: impl FnOnce(&T) -> String,
    ) -> Result<T, String> {
        let Some(key) = key else { return Ok(register()) };
        let mut known = self.0.lock().unwrap();
        known.retain(|_, (at, _)| at.elapsed() < RECEIVED_SEND_TTL);
        if let Some((_, id)) = known.get(&key) {
            return Err(id.clone());
        }
        let started = register();
        known.insert(key, (std::time::Instant::now(), response_id(&started)));
        Ok(started)
    }

    fn get(&self, key: &SendKey) -> Option<String> {
        self.0.lock().unwrap().get(key).map(|(_, id)| id.clone())
    }
}

impl Default for ChatState {
    fn default() -> Self {
        Self {
            registry: Arc::new(StreamRegistry::default()),
            backend: None,
            clock: Arc::new(now_local),
            is_bootstrapping: None,
            installed: Default::default(),
            installed_bootstrapping: Default::default(),
            installed_process_status: Default::default(),
            received: Default::default(),
        }
    }
}

impl ChatState {
    pub fn with_hooks(
        backend: Option<ChatBackend>,
        clock_secs: Arc<dyn Fn() -> f64 + Send + Sync>,
        new_id: Arc<dyn Fn() -> String + Send + Sync>,
        clock: Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>,
    ) -> Self {
        Self {
            registry: Arc::new(StreamRegistry::with_hooks(clock_secs, new_id)),
            backend,
            clock,
            is_bootstrapping: None,
            installed: Default::default(),
            installed_bootstrapping: Default::default(),
            installed_process_status: Default::default(),
            received: Default::default(),
        }
    }

    /// The backend given at construction, else the one the runtime installed.
    pub fn backend(&self) -> Option<ChatBackend> {
        self.backend
            .clone()
            .or_else(|| self.installed.get().cloned())
    }

    /// Install the runtime backend; `false` when one was installed already.
    pub fn install(&self, backend: ChatBackend) -> bool {
        self.installed.set(backend).is_ok()
    }

    /// `true` while a background bootstrap run is active for `name`.
    pub fn is_bootstrapping(&self, name: &str) -> bool {
        self.is_bootstrapping
            .as_ref()
            .or_else(|| self.installed_bootstrapping.get())
            .is_some_and(|hook| hook(name))
    }

    /// Install the runtime bootstrap-state hook; `false` when one was installed already.
    pub fn install_is_bootstrapping(&self, hook: IsBootstrappingHook) -> bool {
        self.installed_bootstrapping.set(hook).is_ok()
    }

    /// v1 `supervisor.get_process_status(name)` when the runtime installed its hook.
    pub fn process_status(&self, name: &str) -> Option<Value> {
        self.installed_process_status.get().map(|hook| hook(name))
    }

    /// Install the runtime process-status hook; `false` when one was installed already.
    pub fn install_process_status(&self, hook: ProcessStatusHook) -> bool {
        self.installed_process_status.set(hook).is_ok()
    }
}

mod input;
mod models;
mod producer;
#[cfg(test)]
mod tests;
mod timeline;

use input::*;
use producer::*;

pub use input::{
    ChatRequest, FileAttachment, ImageAttachment, RewindRequest, SavedFile,
    parse_chat_request_bytes, parse_compact_request_bytes, parse_greet_request_bytes,
    parse_rewind_request_bytes,
};
pub use models::{validate_chat_model, validate_chat_model_with_env};

fn sse_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-cache"),
    );
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
}

pub(crate) fn sse_response(body: Body) -> Response {
    let mut resp = Response::new(body);
    sse_headers(&mut resp);
    resp
}

fn json_error(status: StatusCode, detail: Value) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn file_error(status: StatusCode, message: String) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

pub async fn chat_stream(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<RequestUser>>,
    req: axum::http::Request<Body>,
) -> Response {
    let header_last_event = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let mut body = match parse_chat_request_bytes(&bytes) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Some(Extension(u)) = user.as_ref() {
        body.from_person = u.username.clone();
    }
    let enabled = enabled_anima_names_in(&a.root);
    if a.chat.backend().is_none() || !enabled.iter().any(|n| n == &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    let message_size = body.message.len();
    if message_size > MAX_CHAT_MESSAGE_SIZE {
        let size_mb = (message_size / 1024 / 1024).to_string();
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Value::String(t("chat.message_too_large", &[("size_mb", &size_mb)])),
        );
    }
    if let Some(e) = validate_chat_model_with_env(
        &a.root,
        &name,
        body.model.as_deref(),
        a.cli.as_deref().unwrap_or(&crate::rt::cli_env::PROCESS_CLI),
    ) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, Value::String(e));
    }
    if !body.images.is_empty()
        && let Some(e) = validate_images(&body.images)
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, Value::String(e));
    }
    if !body.files.is_empty()
        && let Some((msg, status)) = validate_files(&body.files)
    {
        return file_error(status, msg);
    }
    let send_key = body
        .request_id
        .clone()
        .filter(|_| body.resume.as_deref().is_none_or(str::is_empty))
        .map(|id| (name.clone(), body.from_person.clone(), id));
    if let Some(id) = send_key.as_ref().and_then(|key| a.chat.received.get(key)) {
        return repeated_send(&a, &id);
    }
    let clock = a.chat.clock.clone();
    let mut saved_paths = match save_images(&a.root, &name, &body.images, &clock) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":"Internal server error"})),
            )
                .into_response();
        }
    };
    let saved_files =
        if !body.files.is_empty() && body.resume.as_deref().map(|s| s.is_empty()).unwrap_or(true) {
            match save_files(&a.root, &name, &body.files, &clock) {
                Ok(f) => f,
                Err(_) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error":"Internal server error"})),
                    )
                        .into_response();
                }
            }
        } else {
            Vec::new()
        };
    for f in &saved_files {
        saved_paths.push(f.path.clone());
    }
    // v1 `server/routes/chat.py` 352-360: answer a running bootstrap with a single bootstrap
    // SSE frame instead of starting a stream.
    if a.chat.is_bootstrapping(&name) {
        let payload = json!({
            "status": "busy",
            "message": t("chat.bootstrap_error", &[]),
        });
        let body = async_stream::stream! {
            yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(
                format_sse_no_id("bootstrap", &payload),
            ));
        };
        return sse_response(Body::from_stream(body));
    }
    if body
        .resume
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        let last_event_id = body
            .last_event_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(header_last_event.as_str());
        let stream = a.chat.registry.get(body.resume.as_deref().unwrap());
        let Some(stream) =
            stream.filter(|s| s.anima_name() == name && s.from_person() == body.from_person)
        else {
            let payload =
                json!({"code": "STREAM_NOT_FOUND", "message": t("chat.stream_not_found", &[])});
            let body = async_stream::stream! {
                yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(format_sse_no_id("error", &payload)));
            };
            return sse_response(Body::from_stream(body));
        };
        let mut after_seq = -1i64;
        if !last_event_id.is_empty()
            && last_event_id.contains(':')
            && let Some(tail) = last_event_id.rsplit(':').next()
            && let Ok(n) = tail.parse::<i64>()
        {
            after_seq = n;
        }
        let stream_body = resume_stream(stream, after_seq);
        return sse_response(Body::from_stream(stream_body));
    }
    let started = a.chat.received.start(
        send_key,
        || {
            a.chat
                .registry
                .register(&name, &body.from_person, &body.thread_id)
        },
        |stream| stream.response_id().to_string(),
    );
    let stream = match started {
        Ok(stream) => stream,
        Err(id) => return repeated_send(&a, &id),
    };
    let backend = a.chat.backend().unwrap();
    let registry = a.chat.registry.clone();
    let root = a.root.clone();
    let s = stream.clone();
    let events = a.events.clone();
    let task = tokio::spawn(async move {
        run_producer(
            s,
            registry,
            backend,
            ProducerEnv { root, events },
            name,
            body,
            SavedAttachments {
                paths: saved_paths,
                files: saved_files,
            },
        )
        .await;
    });
    a.chat
        .registry
        .set_producer_task(stream.response_id(), task);
    let tail_stream = stream.clone();
    let body_stream = async_stream::stream! {
        let mut seq = -1i64;
        loop {
            let events = tail_stream.events_after(seq);
            if !events.is_empty() {
                for e in events {
                    yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(
                        format_sse_with_id(&e.event_id, &e.event, &e.payload)
                    ));
                    seq = e.seq;
                }
                tokio::task::yield_now().await;
                continue;
            }
            if tail_stream.complete() {
                for e in tail_stream.events_after(seq) {
                    yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(
                        format_sse_with_id(&e.event_id, &e.event, &e.payload)
                    ));
                }
                break;
            }
            let got = tail_stream.wait_new_event_buffered(Duration::from_secs(30), seq).await;
            if !got && !tail_stream.complete() {
                yield Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(b": keepalive\n\n"));
            }
        }
    };
    sse_response(Body::from_stream(body_stream))
}

/// Answer a send that was accepted before: with its reply from the start, or, once that
/// stream is forgotten, by saying that the conversation already holds it.
fn repeated_send(a: &Shared, response_id: &str) -> Response {
    match a.chat.registry.get(response_id) {
        Some(stream) => sse_response(Body::from_stream(resume_stream(stream, -1))),
        None => (
            StatusCode::CONFLICT,
            Json(json!({"code": "ALREADY_RECEIVED"})),
        )
            .into_response(),
    }
}

fn resume_stream(
    stream: Arc<ResponseStream>,
    after_seq: i64,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::convert::Infallible>> {
    async_stream::stream! {
        let mut current_seq = after_seq;
        for e in stream.events_after(after_seq) {
            yield Ok(axum::body::Bytes::from(format_sse_with_id(&e.event_id, &e.event, &e.payload)));
            current_seq = e.seq;
        }
        while !stream.complete() {
            let got = stream.wait_new_event_buffered(Duration::from_secs(30), current_seq).await;
            if !got {
                yield Ok(axum::body::Bytes::from_static(b": keepalive\n\n"));
                continue;
            }
            let events = stream.events_after(current_seq);
            for e in events {
                yield Ok(axum::body::Bytes::from(format_sse_with_id(&e.event_id, &e.event, &e.payload)));
                current_seq = e.seq;
            }
        }
    }
}

/// Explicit steer: inject a message into the active Claude chat on a thread.
pub async fn chat_steer(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<RequestUser>>,
    req: axum::http::Request<Body>,
) -> Response {
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let mut body = match parse_chat_request_bytes(&bytes) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Some(Extension(u)) = user.as_ref() {
        body.from_person = u.username.clone();
    }
    if backend_unavailable(&a, &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    let message_size = body.message.len();
    if message_size > MAX_CHAT_MESSAGE_SIZE {
        let size_mb = (message_size / 1024 / 1024).to_string();
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Value::String(t("chat.message_too_large", &[("size_mb", &size_mb)])),
        );
    }
    if let Some(e) = validate_chat_model_with_env(
        &a.root,
        &name,
        body.model.as_deref(),
        a.cli.as_deref().unwrap_or(&crate::rt::cli_env::PROCESS_CLI),
    ) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, Value::String(e));
    }
    if !body.images.is_empty()
        && let Some(e) = validate_images(&body.images)
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, Value::String(e));
    }
    let mut params = Map::new();
    params.insert("message".into(), Value::String(body.message.clone()));
    params.insert(
        "from_person".into(),
        Value::String(body.from_person.clone()),
    );
    params.insert("intent".into(), Value::String(body.intent.clone()));
    params.insert("thread_id".into(), Value::String(body.thread_id.clone()));
    params.insert(
        "images".into(),
        Value::Array(
            body.images
                .iter()
                .map(|img| {
                    json!({"data": img.data.clone(), "media_type": img.media_type.clone()})
                })
                .collect(),
        ),
    );
    let backend = a.chat.backend().unwrap();
    match call_unary(
        backend,
        name,
        "steer",
        Value::Object(params),
        60.0,
    )
    .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(UnaryCallError::Timeout) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            Value::String("Request timed out".into()),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            Value::String(err.display_message()),
        ),
    }
}

pub async fn get_active_stream(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let thread_id = q.get("thread_id").map(String::as_str);
    let Some(stream) = a.chat.registry.get_active(&name, thread_id) else {
        return (StatusCode::OK, Json(json!({"active": false}))).into_response();
    };
    let mut m = Map::new();
    m.insert("active".into(), Value::Bool(true));
    m.insert(
        "response_id".into(),
        Value::String(stream.response_id().into()),
    );
    m.insert("status".into(), Value::String(stream.status().into()));
    m.insert("full_text".into(), Value::String(stream.full_text()));
    m.insert(
        "active_tool".into(),
        stream
            .active_tool()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("tool_history".into(), Value::Array(stream.tool_history()));
    m.insert(
        "last_event_id".into(),
        stream
            .last_event_id()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("event_count".into(), Value::from(stream.event_count()));
    m.insert("emotion".into(), stream.emotion().unwrap_or(Value::Null));
    (StatusCode::OK, Json(Value::Object(m))).into_response()
}

pub async fn get_stream_progress(
    State(a): State<Shared>,
    Path((name, response_id)): Path<(String, String)>,
) -> Response {
    let Some(stream) = a.chat.registry.get(&response_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Stream not found"})),
        )
            .into_response();
    };
    if stream.anima_name() != name {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Stream not found"})),
        )
            .into_response();
    }
    let mut m = Map::new();
    m.insert(
        "response_id".into(),
        Value::String(stream.response_id().into()),
    );
    m.insert(
        "anima_name".into(),
        Value::String(stream.anima_name().into()),
    );
    m.insert("status".into(), Value::String(stream.status().into()));
    m.insert("full_text".into(), Value::String(stream.full_text()));
    m.insert(
        "active_tool".into(),
        stream
            .active_tool()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("tool_history".into(), Value::Array(stream.tool_history()));
    m.insert(
        "last_event_id".into(),
        stream
            .last_event_id()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("event_count".into(), Value::from(stream.event_count()));
    m.insert("emotion".into(), stream.emotion().unwrap_or(Value::Null));
    (StatusCode::OK, Json(Value::Object(m))).into_response()
}

// ── Blocking chat / greet / compact (v1 `server/routes/chat.py`) ──────────

enum UnaryCallError {
    Timeout,
    AnimaNotFound,
    Ipc(String),
    Runtime(String),
    Other(String),
}

impl UnaryCallError {
    fn from_anyhow(err: &anyhow::Error) -> Self {
        match err.downcast_ref::<ChatBackendError>() {
            Some(ChatBackendError::Timeout) => Self::Timeout,
            Some(ChatBackendError::AnimaNotFound) => Self::AnimaNotFound,
            Some(ChatBackendError::Ipc(msg)) => Self::Ipc(msg.clone()),
            Some(ChatBackendError::Runtime(msg)) => Self::Runtime(msg.clone()),
            Some(ChatBackendError::Other(msg)) => Self::Other(msg.clone()),
            None => Self::Other(err.to_string()),
        }
    }

    fn display_message(&self) -> String {
        match self {
            Self::Timeout => "IPC timeout".into(),
            Self::AnimaNotFound => "Anima not found".into(),
            Self::Ipc(msg) | Self::Runtime(msg) | Self::Other(msg) => msg.clone(),
        }
    }
}

async fn call_unary(
    backend: ChatBackend,
    name: String,
    method: &'static str,
    params: Value,
    timeout_secs: f64,
) -> Result<Value, UnaryCallError> {
    let (tx, mut rx) = mpsc::channel::<IpcItem>(64);
    let mut task = Some(tokio::spawn(backend(name, method.to_string(), params, tx)));
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.0));
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(IpcItem::Chunk(_))) => continue,
            Ok(Some(IpcItem::Done(result))) => {
                if let Some(task) = task.take() {
                    task.abort();
                }
                return Ok(result);
            }
            Ok(Some(IpcItem::Error(err_val))) => {
                if let Some(task) = task.take() {
                    task.abort();
                }
                let msg = match err_val.get("message") {
                    Some(v) => producer::py_str(v),
                    None => "Unknown error".to_string(),
                };
                return Err(UnaryCallError::Ipc(format!("Request failed: {msg}")));
            }
            Ok(None) => {
                if let Some(task) = task.take() {
                    return match task.await {
                        Ok(Ok(())) => Err(UnaryCallError::Other("stream incomplete".into())),
                        Ok(Err(e)) => Err(UnaryCallError::from_anyhow(&e)),
                        Err(e) => Err(UnaryCallError::Other(e.to_string())),
                    };
                }
                return Err(UnaryCallError::Other("stream incomplete".into()));
            }
            Err(_) => {
                // Only the answer is given up. A chat run keeps its thread until it has ended;
                // aborting it here would free the thread while the engine still works on it.
                if let Some(task) = task.take()
                    && method != "process_message"
                {
                    task.abort();
                }
                return Err(UnaryCallError::Timeout);
            }
        }
    }
}

fn truthy_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn result_list(result: &Value, primary: &str, cycle_keys: &[&str]) -> Value {
    if truthy_value(result.get(primary)) {
        return result
            .get(primary)
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
    }
    if let Some(cycle) = result.get("cycle_result").and_then(Value::as_object) {
        for key in cycle_keys {
            if truthy_value(cycle.get(*key)) {
                return cycle
                    .get(*key)
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new()));
            }
        }
    }
    Value::Array(Vec::new())
}

fn backend_unavailable(a: &App, name: &str) -> bool {
    a.chat.backend().is_none() || !enabled_anima_names_in(&a.root).iter().any(|n| n == name)
}

fn chat_greet_error(err: UnaryCallError, name: &str) -> Response {
    match err {
        UnaryCallError::Timeout => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error": "Request timed out"})),
        )
            .into_response(),
        UnaryCallError::AnimaNotFound => json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        ),
        UnaryCallError::Ipc(msg) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, Value::String(msg))
        }
        UnaryCallError::Runtime(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Internal server error: {msg}")})),
        )
            .into_response(),
        UnaryCallError::Other(msg) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, Value::String(msg))
        }
    }
}

fn app_now_local(a: &App) -> DateTime<FixedOffset> {
    let offset = chrono::FixedOffset::east_opt(9 * 3600).expect("valid JST offset");
    (a.now)().with_timezone(&offset)
}

pub async fn blocking_chat(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<RequestUser>>,
    req: axum::http::Request<Body>,
) -> Response {
    let client_header = req
        .headers()
        .get("x-animaworks-client")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let mut body = match parse_chat_request_bytes(&bytes) {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if let Some(Extension(u)) = user.as_ref() {
        body.from_person = u.username.clone();
    }
    // v1 `server/routes/chat.py` 120-124: blocking chat rejects while bootstrap is running.
    if a.chat.is_bootstrapping(&name) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": t("chat.bootstrap_error", &[])})),
        )
            .into_response();
    }
    let message_size = body.message.len();
    if message_size > MAX_CHAT_MESSAGE_SIZE {
        let size_mb = (message_size / 1024 / 1024).to_string();
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            Value::String(t("chat.message_too_large", &[("size_mb", &size_mb)])),
        );
    }
    if let Some(e) = validate_chat_model_with_env(
        &a.root,
        &name,
        body.model.as_deref(),
        a.cli.as_deref().unwrap_or(&crate::rt::cli_env::PROCESS_CLI),
    ) {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, Value::String(e));
    }
    if !body.images.is_empty()
        && let Some(e) = validate_images(&body.images)
    {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, Value::String(e));
    }
    if !body.files.is_empty()
        && let Some((msg, status)) = validate_files(&body.files)
    {
        return file_error(status, msg);
    }
    let via = if client_header == "tui" { "tui" } else { "web" };
    let auth_via = user.as_ref().map(|Extension(u)| u.auth_via.as_str());
    let username = user.as_ref().map(|Extension(u)| u.username.as_str());
    let person = timeline::resolve_person(via, auth_via, username, &client_header);
    let timeline_now = app_now_local(&a);
    let human_id = match person.as_deref() {
        Some(p) => timeline::record_human(&a.root, timeline_now, p, &name, &body.message, via),
        None => None,
    };
    let clock = a.chat.clock.clone();
    let mut saved_paths = match save_images(&a.root, &name, &body.images, &clock) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };
    let saved_files = match save_files(&a.root, &name, &body.files, &clock) {
        Ok(f) => f,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };
    for f in &saved_files {
        saved_paths.push(f.path.clone());
    }
    let mut status_map = Map::new();
    status_map.insert("name".into(), Value::String(name.clone()));
    status_map.insert("status".into(), Value::String("thinking".into()));
    a.events.emit("anima.status", Value::Object(status_map));
    if backend_unavailable(&a, &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    let mut ipc_params = Map::new();
    ipc_params.insert(
        "message".into(),
        Value::String(build_file_message(&body.message, &saved_files)),
    );
    ipc_params.insert(
        "from_person".into(),
        Value::String(body.from_person.clone()),
    );
    ipc_params.insert("intent".into(), Value::String(body.intent.clone()));
    ipc_params.insert(
        "images".into(),
        Value::Array(
            body.images
                .iter()
                .map(|img| {
                    let mut m = Map::new();
                    m.insert("data".into(), Value::String(img.data.clone()));
                    m.insert("media_type".into(), Value::String(img.media_type.clone()));
                    Value::Object(m)
                })
                .collect(),
        ),
    );
    ipc_params.insert(
        "attachment_paths".into(),
        Value::Array(
            saved_paths
                .iter()
                .map(|p| Value::String(p.clone()))
                .collect(),
        ),
    );
    ipc_params.insert("thread_id".into(), Value::String(body.thread_id.clone()));
    ipc_params.insert(
        "model".into(),
        body.model.clone().map(Value::String).unwrap_or(Value::Null),
    );
    if let Some(effort) = &body.effort {
        ipc_params.insert("effort".into(), Value::String(effort.clone()));
    }
    if !saved_files.is_empty() {
        ipc_params.insert(
            "display_message".into(),
            Value::String(body.message.clone()),
        );
        ipc_params.insert(
            "files".into(),
            Value::Array(saved_files.iter().map(SavedFile::to_value).collect()),
        );
    }
    let timeout_secs = crate::rt::config::load_config(Some(a.root.as_path()))
        .map(|c| c.server.ipc_stream_timeout as f64)
        .unwrap_or(60.0);
    let backend = a.chat.backend().unwrap();
    let result = match call_unary(
        backend,
        name.clone(),
        "process_message",
        Value::Object(ipc_params),
        timeout_secs,
    )
    .await
    {
        Ok(r) => r,
        Err(err) => return chat_greet_error(err, &name),
    };
    let response_text = result.get("response").and_then(Value::as_str).unwrap_or("");
    let (clean_response, _) = producer::extract_emotion(response_text);
    if let (Some(human_id), Some(person)) = (human_id.as_deref(), person.as_deref()) {
        let _ = timeline::record_answered(
            &a.root,
            app_now_local(&a),
            &name,
            person,
            &clean_response,
            via,
            human_id,
        );
    }
    if let Some(Value::Array(notifications)) = result.get("notifications") {
        for notif in notifications {
            a.events.emit_notification(notif.clone());
        }
    }
    let mut idle_map = Map::new();
    idle_map.insert("name".into(), Value::String(name.clone()));
    idle_map.insert("status".into(), Value::String("idle".into()));
    a.events.emit("anima.status", Value::Object(idle_map));
    let images = result_list(&result, "images", &["images", "artifacts"]);
    let files = result_list(&result, "files", &["files"]);
    let mut resp = Map::new();
    resp.insert("response".into(), Value::String(clean_response));
    resp.insert("anima".into(), Value::String(name));
    resp.insert("images".into(), images);
    resp.insert("files".into(), files);
    (StatusCode::OK, Json(Value::Object(resp))).into_response()
}

pub async fn greet(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<RequestUser>>,
    req: axum::http::Request<Body>,
) -> Response {
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let mode = match parse_greet_request_bytes(&bytes) {
        Ok(mode) => mode,
        Err(resp) => return resp,
    };
    // v1 `server/routes/chat.py` 249-253: greet rejects while bootstrap is running.
    if a.chat.is_bootstrapping(&name) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": t("chat.bootstrap_error", &[])})),
        )
            .into_response();
    }
    let (user_id, user_name) = match user.as_ref() {
        Some(Extension(u)) => {
            let user_id = u.username.clone();
            let user_name = if u.display_name.is_empty() {
                user_id.clone()
            } else {
                u.display_name.clone()
            };
            (user_id, user_name)
        }
        None => (String::new(), String::new()),
    };
    if backend_unavailable(&a, &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    let mut params = Map::new();
    params.insert("mode".into(), Value::String(mode));
    params.insert("user_name".into(), Value::String(user_name));
    params.insert("user_id".into(), Value::String(user_id));
    let backend = a.chat.backend().unwrap();
    let result =
        match call_unary(backend, name.clone(), "greet", Value::Object(params), 120.0).await {
            Ok(r) => r,
            Err(err) => return chat_greet_error(err, &name),
        };
    let mut resp = Map::new();
    resp.insert(
        "response".into(),
        result
            .get("response")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    resp.insert(
        "emotion".into(),
        result
            .get("emotion")
            .cloned()
            .unwrap_or_else(|| Value::String("neutral".into())),
    );
    resp.insert("cached".into(), Value::Bool(false));
    resp.insert("anima".into(), Value::String(name));
    (StatusCode::OK, Json(Value::Object(resp))).into_response()
}

pub async fn chat_compact(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: axum::http::Request<Body>,
) -> Response {
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let thread_id = match parse_compact_request_bytes(&bytes) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if backend_unavailable(&a, &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    if a.chat
        .registry
        .get_active(&name, Some(thread_id.as_str()))
        .is_some()
    {
        return json_error(
            StatusCode::CONFLICT,
            Value::String("chat in progress".into()),
        );
    }
    let mut params = Map::new();
    params.insert("thread_id".into(), Value::String(thread_id));
    let backend = a.chat.backend().unwrap();
    match call_unary(
        backend,
        name.clone(),
        "compact_session",
        Value::Object(params),
        // Longer than the engine's own limit (300 s) plus the wait for the thread (30 s).
        360.0,
    )
    .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(UnaryCallError::Timeout) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            Value::String("Request timed out".into()),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            Value::String(err.display_message()),
        ),
    }
}

pub async fn chat_rewind(
    State(a): State<Shared>,
    Path(name): Path<String>,
    req: axum::http::Request<Body>,
) -> Response {
    let bytes = match to_bytes(req.into_body(), 100 << 20).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                Value::String("Request body too large".into()),
            );
        }
    };
    let request = match parse_rewind_request_bytes(&bytes) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if backend_unavailable(&a, &name) {
        return json_error(
            StatusCode::NOT_FOUND,
            Value::String(format!("Anima not found: {name}")),
        );
    }
    if a.chat
        .registry
        .get_active(&name, Some(request.thread_id.as_str()))
        .is_some()
    {
        return (StatusCode::CONFLICT, Json(json!({"code": "busy"}))).into_response();
    }
    let mut params = Map::new();
    params.insert("thread_id".into(), Value::String(request.thread_id));
    params.insert("ts".into(), Value::String(request.ts));
    params.insert("text".into(), Value::String(request.text));
    let backend = a.chat.backend().unwrap();
    match call_unary(backend, name.clone(), "rewind", Value::Object(params), 90.0).await {
        Ok(result) => {
            let status = match result.get("code").and_then(Value::as_str) {
                Some("busy" | "too_old") => StatusCode::CONFLICT,
                Some("not_found") => StatusCode::NOT_FOUND,
                _ => StatusCode::OK,
            };
            (status, Json(result)).into_response()
        }
        Err(UnaryCallError::Timeout) => json_error(
            StatusCode::GATEWAY_TIMEOUT,
            Value::String("Request timed out".into()),
        ),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            Value::String(err.display_message()),
        ),
    }
}

#[cfg(test)]
mod unary_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn a_chat_run_outlives_the_answer_that_timed_out() {
        for (method, survives) in [("process_message", true), ("greet", false)] {
            let ended = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&ended);
            let backend: ChatBackend = Arc::new(move |_, _, _, out| {
                let flag = Arc::clone(&flag);
                Box::pin(async move {
                    let _out = out;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
            });
            let result = call_unary(backend, "a".into(), method, json!({}), 0.05).await;
            assert!(matches!(result, Err(UnaryCallError::Timeout)));
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(ended.load(Ordering::SeqCst), survives, "{method}");
        }
    }
}
