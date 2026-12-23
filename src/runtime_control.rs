//! SRV-3a: anima lifecycle routes in runtime mode, on the in-process `RuntimeHandle`.
//! v1 `server/routes/animas.py`: enable 643-670, disable 671-696, start 863-901, stop 902-916,
//! restart 917-933. The preview server keeps its own read-only routes (`control::lifecycle_routes`
//! and `admin::enable_routes`); `web::routers_with` mounts these instead in runtime mode.
use crate::rt::runtime::lanes::PROCESS_ROLE_ROOT;
use crate::rt::runtime::supervisor::handle::RuntimeHandle;
use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// v1 `core/schemas.py` 75-109 `ModelConfig.model_fields`, in order: the fields
/// `reload_config` compares (digital_anima.py 525). The Rust struct has more fields; they are
/// not v1 fields and are not reported.
const V1_MODEL_FIELDS: &[&str] = &[
    "model",
    "fallback_model",
    "fallback_models",
    "max_tokens",
    "credential",
    "credential_type",
    "api_key",
    "api_key_env",
    "api_base_url",
    "context_threshold",
    "context_absolute_ceiling",
    "task_compaction_tokens",
    "task_compaction_max",
    "max_session_age_hours",
    "conversation_history_threshold",
    "execution_mode",
    "supervisor",
    "speciality",
    "resolved_mode",
    "thinking",
    "thinking_effort",
    "background_model",
    "background_credential",
    "background_thinking_effort",
    "voice_thinking_effort",
    "heartbeat_enabled",
    "token_budget_monthly",
    "extra_keys",
    "mode_s_auth",
    "frequency_penalty",
    "presence_penalty",
    "extra_mcp_servers",
];

/// The in-process supervisor operations used by `RuntimeControl`. The real server uses
/// `RuntimeHandle`; golden replay tests substitute a recording fake.
pub(crate) trait RuntimeBackend: Send + Sync {
    fn is_running(&self, name: &str) -> bool;
    fn running_animas(&self) -> Vec<String>;
    fn is_bootstrapping(&self, _name: &str) -> bool {
        false
    }
    fn interrupt(&self, name: &str, thread_id: Option<&str>) -> Option<bool>;
    fn trigger<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<()>> + Send + 'a>>;
    fn start_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
    fn stop_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
    fn restart_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
}

impl RuntimeBackend for RuntimeHandle {
    fn is_running(&self, name: &str) -> bool {
        RuntimeHandle::anima(self, name).is_some()
    }

    fn running_animas(&self) -> Vec<String> {
        RuntimeHandle::running_animas(self)
    }

    fn is_bootstrapping(&self, name: &str) -> bool {
        RuntimeHandle::is_bootstrapping(self, name)
    }

    fn interrupt(&self, name: &str, thread_id: Option<&str>) -> Option<bool> {
        RuntimeHandle::interrupt(self, name, thread_id)
    }

    fn trigger<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<()>> + Send + 'a>> {
        Box::pin(async move { RuntimeHandle::trigger(self, name).await })
    }

    fn start_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move { RuntimeHandle::start_anima(self, name).await.map(|_| ()) })
    }

    fn stop_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let _ = RuntimeHandle::stop_anima(self, name).await;
            Ok(())
        })
    }

    fn restart_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move { RuntimeHandle::restart_anima(self, name).await.map(|_| ()) })
    }
}

fn load_bootstrap_retry_counts(data_dir: &FsPath) -> HashMap<String, i64> {
    let path = crate::rt::paths::animas_dir_in(data_dir).join(".bootstrap_retries.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return HashMap::new();
    };
    let mut counts = HashMap::new();
    for (name, value) in map {
        let parsed = match value {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|value| value as i64)),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            Value::Bool(value) => Some(i64::from(value)),
            _ => None,
        };
        let Some(count) = parsed else {
            return HashMap::new();
        };
        counts.insert(name, count);
    }
    counts
}

/// v1 `app.state.supervisor` plus `app.state.anima_names` (the enabled animas found at startup,
/// then kept by enable/disable/start).
#[derive(Clone)]
pub struct RuntimeControl {
    backend: Arc<dyn RuntimeBackend>,
    data_dir: PathBuf,
    names: Arc<Mutex<Vec<String>>>,
    /// The model config each anima last loaded (v1 `DigitalAnima.model_config`): at start and at
    /// each reload. The Rust lanes read the config fresh for every cycle, so this only feeds the
    /// `changes` list `reload` reports.
    model_configs: Arc<Mutex<HashMap<String, Value>>>,
    /// `rt::system::run` is spawned by the server and clears this when it exits.
    scheduler_running: Arc<AtomicBool>,
    /// v1 `app.state.slack_socket_manager` presence plus `external_messaging.slack.enabled`.
    slack_socket_mode: String,
    /// v1 `_zoom_gateway_status`; the Rust server has no Zoom RTMS manager, so `missing`.
    zoom_gateway: Value,
    /// Browser WebSocket hub for v1 `ws_manager.active_connections`.
    events: crate::web_events::EventHub,
    /// In-process anima start times (v1 `ProcessHandle.stats.started_at`), for `uptime_sec`.
    started: Arc<Mutex<HashMap<String, Instant>>>,
    /// v1 `supervisor._bootstrap_retry_counts`; loaded from `.bootstrap_retries.json`.
    bootstrap_retry_counts: Arc<Mutex<HashMap<String, i64>>>,
}

impl RuntimeControl {
    pub fn new(
        handle: RuntimeHandle,
        data_dir: PathBuf,
        scheduler_running: Arc<AtomicBool>,
        slack_socket_mode: String,
        zoom_gateway: Value,
        events: crate::web_events::EventHub,
    ) -> Self {
        Self::with_backend(
            Arc::new(handle),
            data_dir,
            scheduler_running,
            slack_socket_mode,
            zoom_gateway,
            events,
        )
    }

    pub(crate) fn with_backend(
        backend: Arc<dyn RuntimeBackend>,
        data_dir: PathBuf,
        scheduler_running: Arc<AtomicBool>,
        slack_socket_mode: String,
        zoom_gateway: Value,
        events: crate::web_events::EventHub,
    ) -> Self {
        let names = crate::rt::paths::enabled_anima_names_in(&data_dir);
        let started = backend
            .running_animas()
            .into_iter()
            .map(|name| (name, Instant::now()))
            .collect();
        let control = Self {
            backend,
            data_dir: data_dir.clone(),
            names: Arc::new(Mutex::new(Vec::new())),
            model_configs: Arc::new(Mutex::new(HashMap::new())),
            scheduler_running,
            slack_socket_mode,
            zoom_gateway,
            events,
            started: Arc::new(Mutex::new(started)),
            bootstrap_retry_counts: Arc::new(Mutex::new(load_bootstrap_retry_counts(&data_dir))),
        };
        for name in &names {
            control.remember_model_config(name);
        }
        *control.names.lock().unwrap() = names;
        control
    }

    fn load_model_value(&self, name: &str) -> anyhow::Result<Value> {
        let config =
            crate::rt::config::load_model_config_in(&self.data_dir, &self.anima_dir(name))?;
        Ok(serde_json::to_value(config)?)
    }

    /// A (re)started anima loads its config afresh, like a new v1 anima process.
    fn remember_model_config(&self, name: &str) {
        if let Ok(value) = self.load_model_value(name) {
            self.model_configs
                .lock()
                .unwrap()
                .insert(name.to_string(), value);
        }
    }

    /// v1 `supervisor.send_request(name, "reload_config")` → runner `_handle_reload_config` →
    /// `DigitalAnima.reload_config()`. `Err` carries v1's exception text (the routes answer 500).
    pub fn reload(&self, name: &str) -> Result<Value, String> {
        if !self.backend.is_running(name) {
            return Err(format!("Anima not found: {name}"));
        }
        let new = self
            .load_model_value(name)
            .map_err(|err| format!("Request failed: {err:#}"))?;
        let old = self
            .model_configs
            .lock()
            .unwrap()
            .insert(name.to_string(), new.clone())
            .unwrap_or_else(|| new.clone());
        let changes: Vec<Value> = V1_MODEL_FIELDS
            .iter()
            .filter(|field| old.get(**field) != new.get(**field))
            .map(|field| Value::String((*field).to_string()))
            .collect();
        eprintln!(
            "reload_config: model={}, changes={changes:?}",
            new.get("model").and_then(Value::as_str).unwrap_or_default()
        );
        Ok(json!({
            "status": "ok",
            "model": new.get("model").cloned().unwrap_or(Value::Null),
            "changes": changes,
        }))
    }

    fn anima_dir(&self, name: &str) -> PathBuf {
        crate::rt::paths::animas_dir_in(&self.data_dir).join(name)
    }

    /// v1 `anima_dir.exists() and (anima_dir / IDENTITY_FILE).exists()`.
    fn on_disk(&self, name: &str) -> bool {
        let dir = self.anima_dir(name);
        dir.exists() && dir.join("IDENTITY.md").exists()
    }

    fn known(&self, name: &str) -> bool {
        self.names.lock().unwrap().iter().any(|n| n == name)
    }

    fn add_name(&self, name: &str) {
        let mut names = self.names.lock().unwrap();
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }

    fn remove_name(&self, name: &str) {
        self.names.lock().unwrap().retain(|n| n != name);
    }

    fn mark_started(&self, name: &str) {
        self.started
            .lock()
            .unwrap()
            .insert(name.to_string(), Instant::now());
    }

    fn clear_started(&self, name: &str) {
        self.started.lock().unwrap().remove(name);
    }

    /// v1 `get_process_status` for one anima: a running in-process anima or the `not_found`
    /// bootstrap entry. Rust has no per-anima child process, restart snapshot, ping loop, or
    /// busy-health memory; those fields use fixed values.
    pub(crate) fn process_status(&self, name: &str) -> Value {
        if self.backend.is_running(name) {
            let dir = self.anima_dir(name);
            let bs = crate::api::bootstrap_status(&dir);
            let uptime = self
                .started
                .lock()
                .unwrap()
                .get(name)
                .map(|since| since.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let bootstrapping = self.backend.is_bootstrapping(name);
            let mut status = Map::new();
            status.insert(
                "status".into(),
                json!(if bootstrapping {
                    "bootstrapping"
                } else {
                    "running"
                }),
            );
            status.insert("error".into(), Value::Null);
            status.insert("pid".into(), json!(std::process::id()));
            status.insert("process_count".into(), json!(1));
            status.insert("subprocesses".into(), json!([]));
            status.insert("uptime_sec".into(), json!(uptime));
            status.insert("missed_pings".into(), json!(0));
            status.insert("last_busy_since".into(), Value::Null);
            status.insert("bootstrapping".into(), json!(bootstrapping));
            status.insert("bootstrap_state".into(), bs.clone());
            for flag in [
                "needs_bootstrap",
                "needs_user_input",
                "needs_repair",
                "needs_background_bootstrap",
            ] {
                status.insert(
                    flag.into(),
                    bs.get(flag).cloned().unwrap_or_else(|| json!(false)),
                );
            }
            status.insert("last_ping_at".into(), Value::Null);
            Value::Object(status)
        } else {
            crate::api::process_status(&self.anima_dir(name))
        }
    }
}

pub fn router<S>(control: RuntimeControl) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/animas/{name}/state", get(state))
        .route("/api/animas/{name}/interrupt", post(interrupt))
        .route("/api/animas/{name}/trigger", post(trigger))
        .route("/api/animas/{name}/start", post(start))
        .route("/api/animas/{name}/stop", post(stop))
        .route("/api/animas/{name}/restart", post(restart))
        .route("/api/animas/{name}", delete(delete_anima))
        .route("/api/animas/{name}/rename", post(rename))
        .route("/api/animas/{name}/bootstrap/repair", post(repair))
        .route("/api/animas/{name}/enable", post(enable))
        .route("/api/animas/{name}/disable", post(disable))
        .route("/api/animas/{name}/reload", post(reload))
        .route("/api/animas/reload-all", post(reload_all))
        .route("/api/system/status", get(system_status))
        .route("/api/system/connections", get(system_connections))
        .with_state(control)
}

/// v1 `GET /api/system/status` (`server/routes/system.py` 362-388), keys in v1's order.
///
/// W1c-3a (skeleton by the PdM): `animas` is v1's `len(app.state.anima_names)`. The other
/// values are placeholders the W1c-3a session replaces, one at a time, from v1:
/// - `processes`: `supervisor.get_all_status()` (manager.py 1193-1300), one entry per running
///   anima in sorted order. For an in-process Rust anima: `status` "running", `pid` the server
///   pid, `process_count` 1 + engine children if known else 1, `subprocesses` [],
///   `uptime_sec` since `start_anima`, restart snapshot keys only if Rust keeps them,
///   `missed_pings` 0, `last_busy_since`, `bootstrapping`, `bootstrap_state` and the four
///   `needs_*` flags from `get_bootstrap_status` (check `src/api.rs` `apply_bootstrap_flags`
///   before porting it again), `last_ping_at` null. Animas not running: v1's `not_found` entry.
/// - `scheduler_running`: whether the runtime's system scheduler (`rt::system::run`) is up.
/// - `slack_socket_mode`: "running" when the Socket Mode gateway started, "failed" when
///   `external_messaging.slack.enabled` but it did not, else "disabled".
/// - `zoom_gateway`: v1 `_zoom_gateway_status(request)`.
/// - `enclave` / `enclaves`: v1 `_collect_enclave_status()`.
async fn system_status(State(control): State<RuntimeControl>) -> Response {
    let animas = control.names.lock().unwrap().len();
    let processes: Map<String, Value> = control
        .backend
        .running_animas()
        .into_iter()
        .map(|name| {
            let status = control.process_status(&name);
            (name, status)
        })
        .collect();
    let (enclave, enclaves) = collect_enclave_status(&control.data_dir).await;
    ok(json!({
        "animas": animas,
        "processes": processes,
        "scheduler_running": control.scheduler_running.load(Ordering::SeqCst),
        "slack_socket_mode": control.slack_socket_mode,
        "zoom_gateway": control.zoom_gateway,
        "enclave": enclave,
        "enclaves": enclaves,
    }))
}

/// v1 `GET /api/system/connections` (`server/routes/system.py` 536-552): the active
/// WebSocket client count plus `supervisor.get_process_status(name)` for every `anima_names`
/// entry. Disabled animas leave the list; stopped ones remain with the `not_found` status.
async fn system_connections(State(control): State<RuntimeControl>) -> Response {
    let names = control.names.lock().unwrap().clone();
    let mut processes = Map::new();
    for name in names {
        let status = control.process_status(&name);
        processes.insert(name, status);
    }
    ok(json!({
        "websocket": {"connected_clients": control.events.client_count()},
        "processes": processes,
    }))
}

/// Preview-mode `GET /api/system/status`: no runtime scheduler/supervisor, so the disk-derived
/// v1 answer (`animas`, empty processes, disabled scheduler/Slack, missing Zoom, enclave state).
pub(crate) async fn disk_system_status(data_dir: &FsPath) -> Value {
    let animas = crate::rt::paths::enabled_anima_names_in(data_dir).len();
    let (enclave, enclaves) = collect_enclave_status(data_dir).await;
    json!({
        "animas": animas,
        "processes": {},
        "scheduler_running": false,
        "slack_socket_mode": "disabled",
        "zoom_gateway": zoom_gateway_missing(),
        "enclave": enclave,
        "enclaves": enclaves,
    })
}

/// Preview-mode `GET /api/system/connections`: every enabled anima is not running in the
/// preview server, so each gets the v1 `not_found` bootstrap status.
pub(crate) fn disk_system_connections(data_dir: &FsPath, connected_clients: usize) -> Value {
    let mut processes = Map::new();
    for name in crate::rt::paths::enabled_anima_names_in(data_dir) {
        let dir = crate::rt::paths::animas_dir_in(data_dir).join(&name);
        processes.insert(name, crate::api::process_status(&dir));
    }
    json!({
        "websocket": {"connected_clients": connected_clients},
        "processes": processes,
    })
}

fn zoom_gateway_missing() -> Value {
    json!({"status": "missing", "active_meetings": 0})
}

/// v1 `_collect_enclave_status` (`server/routes/system.py` 283-342): configured enclave mode
/// plus each enclave client's socket health, and today's UTC egress audit counts.
async fn collect_enclave_status(data_dir: &FsPath) -> (Value, Value) {
    let dir = data_dir.to_path_buf();
    let (today, config) = tokio::task::spawn_blocking(move || {
        let today = count_today_egress_audits(&dir);
        let config = crate::rt::config::load_config(Some(dir.as_path())).ok();
        (today, config)
    })
    .await
    .unwrap_or((json!({"ok": 0, "blocked": 0}), None));
    let Some(config) = config else {
        return (
            json!({"enabled": false, "name": "", "socket_ok": false, "today": today}),
            json!({}),
        );
    };
    let enabled = config.enclave.enabled;
    let socket_ok = if enabled && !config.enclave.socket_path.is_empty() {
        crate::rt::system::enclave_delivery::check_gateway_health(&config.enclave.socket_path).await
    } else {
        false
    };
    let mut clients: Vec<(&String, &crate::rt::config::EnclaveClientConfig)> =
        config.enclaves.iter().collect();
    clients.sort_by(|left, right| left.0.cmp(right.0));
    let checks = clients.iter().map(|(_, client)| {
        crate::rt::system::enclave_delivery::check_gateway_health(&client.socket_path)
    });
    let reachable = futures_util::future::join_all(checks).await;
    let mut enclaves = Map::new();
    for ((name, _), reachable) in clients.into_iter().zip(reachable) {
        enclaves.insert(name.clone(), json!({"reachable": reachable}));
    }
    (
        json!({
            "enabled": enabled,
            "name": config.enclave.name,
            "socket_ok": socket_ok,
            "today": today,
        }),
        Value::Object(enclaves),
    )
}

/// v1 `count_today_egress_audits` (`core/enclave/ops.py` 43-67): UTC `YYYYMMDD.jsonl` under
/// `DATA/enclave/audit/egress/`; skips blank/malformed/non-object records and counts only
/// boolean `blocked` values.
fn count_today_egress_audits(data_dir: &FsPath) -> Value {
    let date = chrono::Utc::now().format("%Y%m%d");
    let path = data_dir
        .join("enclave/audit/egress")
        .join(format!("{date}.jsonl"));
    let mut ok_count = 0usize;
    let mut blocked_count = 0usize;
    if let Ok(bytes) = std::fs::read(&path) {
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match record.get("blocked") {
                Some(Value::Bool(true)) => blocked_count += 1,
                Some(Value::Bool(false)) => ok_count += 1,
                _ => {}
            }
        }
    }
    json!({"ok": ok_count, "blocked": blocked_count})
}

fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"detail": text.into()}))).into_response()
}

/// FastAPI's answer to an unhandled exception in a route.
fn unhandled() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        "Internal Server Error",
    )
        .into_response()
}

fn ok(body: Value) -> Response {
    Json(body).into_response()
}

/// v1 `update_status(anima_dir, cb)`; errors become 409 with the i18n text.
async fn write_enabled(control: &RuntimeControl, name: &str, enabled: bool) -> Option<Response> {
    let anima_dir = control.anima_dir(name);
    let data_dir = control.data_dir.clone();
    let written = tokio::task::spawn_blocking(move || {
        crate::rt::settings_store::update_status(&anima_dir, &data_dir, PROCESS_ROLE_ROOT, |s| {
            s.insert("enabled".into(), Value::Bool(enabled));
        })
    })
    .await;
    match written {
        Ok(Ok(_)) => None,
        Ok(Err(_)) => Some(detail(
            StatusCode::CONFLICT,
            crate::rt::assets::t("anima.status_json_invalid", &[("name", name)]),
        )),
        Err(_) => Some(unhandled()),
    }
}

/// v1 `server/routes/animas.py` 269-288: the current-state document for the chat pane.
async fn state(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !crate::data::valid(&name) {
        return detail(StatusCode::BAD_REQUEST, "Invalid anima name");
    }
    let dir = control.anima_dir(&name);
    if !dir.is_dir() || dir.is_symlink() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    ok(json!({"state": crate::rt::state::read_current_state(&dir)}))
}

#[derive(serde::Deserialize)]
struct InterruptQuery {
    thread_id: Option<String>,
}

/// v1 `server/routes/animas.py` 979-1014: ask the runner to interrupt chat (all threads when no
/// `thread_id` query is given).
async fn interrupt(
    State(control): State<RuntimeControl>,
    Path(name): Path<String>,
    Query(query): Query<InterruptQuery>,
) -> Response {
    if !control.known(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let thread_id = query.thread_id.as_deref().filter(|id| !id.is_empty());
    let Some(interrupted) = control.backend.interrupt(&name, thread_id) else {
        return ok(json!({"status": "not_running", "name": name}));
    };
    ok(json!({
        "status": if interrupted { "interrupted" } else { "idle" },
        "name": name,
    }))
}

/// v1 `POST /api/animas/{name}/trigger` → runner `_handle_run_heartbeat`: a manual
/// `heartbeat_tick()`; its `{"status": "completed"}` is the route body even when the tick is
/// skipped or fails internally (v1 `heartbeat_tick` logs failures and returns).
/// v1 `trigger_heartbeat` IPC timeout (`server/routes/animas.py` 297).
const TRIGGER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

async fn trigger(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.known(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    // v1 `send_request(..., timeout=120.0)`: past that the route answers 504 while the
    // heartbeat tick keeps running in the anima.
    match tokio::time::timeout(TRIGGER_TIMEOUT, control.backend.trigger(&name)).await {
        Ok(Some(())) => ok(json!({"status": "completed"})),
        Ok(None) => detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}")),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error": "Request timed out"})),
        )
            .into_response(),
    }
}

async fn enable(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.on_disk(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima '{name}' not found"));
    }
    if let Some(err) = write_enabled(&control, &name, true).await {
        return err;
    }
    if !control.backend.is_running(&name) {
        // v1 `supervisor.start_anima` logs a refused start and returns; the route still
        // answers with the written flag.
        if let Err(err) = control.backend.start_anima(&name).await {
            eprintln!("runtime: enable could not start anima {name}: {err:#}");
        }
        if control.backend.is_running(&name) {
            control.mark_started(&name);
        }
        control.remember_model_config(&name);
        control.add_name(&name);
    }
    ok(json!({"name": name, "enabled": true}))
}

async fn disable(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.on_disk(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima '{name}' not found"));
    }
    if let Some(err) = write_enabled(&control, &name, false).await {
        return err;
    }
    // v1 always calls stop_anima (a no-op when it is not running).
    let _ = control.backend.stop_anima(&name).await;
    control.clear_started(&name);
    control.remove_name(&name);
    ok(json!({"name": name, "enabled": false}))
}

async fn start(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.on_disk(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    if !crate::rt::paths::anima_enabled(&control.anima_dir(&name)) {
        return detail(
            StatusCode::CONFLICT,
            format!("Anima '{name}' is disabled. Call POST /api/animas/{name}/enable first."),
        );
    }
    if control.backend.is_running(&name) {
        return ok(json!({"status": "already_running", "current_status": "running"}));
    }
    let _ = control.backend.start_anima(&name).await;
    if !control.backend.is_running(&name) {
        return detail(
            StatusCode::CONFLICT,
            format!(
                "Anima '{name}' was not started (disabled or refused). Call POST /api/animas/{name}/enable first."
            ),
        );
    }
    control.mark_started(&name);
    control.add_name(&name);
    control.remember_model_config(&name);
    ok(json!({"status": "started", "name": name}))
}

async fn stop(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.known(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    if !control.backend.is_running(&name) {
        return ok(json!({"status": "already_stopped", "name": name}));
    }
    let _ = control.backend.stop_anima(&name).await;
    control.clear_started(&name);
    ok(json!({"status": "stopped", "name": name}))
}

async fn restart(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.known(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    // v1 `restart_anima`: stop if running, then `start_anima`, which refuses a disabled anima
    // (and a shutting-down server) by logging and returning; the route still says "restarted".
    let _ = control.backend.stop_anima(&name).await;
    control.clear_started(&name);
    if crate::rt::paths::anima_enabled(&control.anima_dir(&name))
        && let Err(err) = control.backend.start_anima(&name).await
    {
        eprintln!("runtime: restart could not start anima {name}: {err:#}");
    }
    if control.backend.is_running(&name) {
        control.mark_started(&name);
    }
    control.remember_model_config(&name);
    // Animas run inside the server process: its pid is the one in the anima pid files.
    let pid = if control.backend.is_running(&name) {
        Value::from(std::process::id())
    } else {
        Value::Null
    };
    ok(json!({"status": "restarted", "name": name, "pid": pid}))
}

/// v1 `DELETE /api/animas/{name}` (`server/routes/animas.py` 1056-1105).
async fn delete_anima(
    State(control): State<RuntimeControl>,
    Path(name): Path<String>,
    req: axum::extract::Request,
) -> Response {
    if crate::web::has_encoded_slash(&[&name]) {
        return crate::web::route_not_found().into_response();
    }
    let archive = match crate::rt::anima_delete::archive_from_query(req.uri().query()) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if invalid_path_name(&name) {
        return detail(StatusCode::BAD_REQUEST, "Invalid anima name");
    }
    if !crate::rt::anima_delete::anima_on_disk(&control.data_dir, &name).await {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let mut stop_error: Option<anyhow::Error> = None;
    if control.backend.is_running(&name) {
        if let Err(err) = control.backend.stop_anima(&name).await {
            stop_error = Some(err);
        }
        if control.backend.is_running(&name) {
            let mut text = format!("Could not stop anima '{name}' before delete");
            if let Some(err) = stop_error {
                text = format!("{text}: {err}");
            }
            return detail(StatusCode::CONFLICT, text);
        }
        control.clear_started(&name);
    }
    let result =
        crate::rt::anima_delete::delete_anima_files(&control.data_dir, &name, archive).await;
    if result.deleted {
        control.remove_name(&name);
    }
    if let Some(error) = &result.error {
        return crate::rt::anima_delete::error_response(&name, error);
    }
    crate::rt::anima_delete::success_response(&name, &result)
}

/// v1 `_validate_anima_name` (`server/routes/animas.py` 114-120).
fn invalid_path_name(name: &str) -> bool {
    name.contains("..") || name.contains('/') || name.contains('\\')
}

fn missing_encoded_slash(name: &str) -> Option<Response> {
    crate::web::has_encoded_slash(&[name]).then(|| crate::web::route_not_found().into_response())
}

/// v1 `rename_anima_in_config` (`core/config/anima_registry.py` 243-300). Moves the anima
/// entry to the new key, then rewrites superior references in config and messaging mappings.
fn rename_anima_in_config(
    data_dir: &FsPath,
    old_name: &str,
    new_name: &str,
) -> anyhow::Result<usize> {
    let config_path = crate::rt::config::config_path(Some(data_dir));
    if !config_path.exists() {
        let message = format!("config.json not found in {}", data_dir.display());
        return Err(anyhow::anyhow!(
            "{}",
            crate::web_channels::py_repr(&message)
        ));
    }
    let mut supervisor_refs = 0usize;
    crate::rt::config::update_config_at(&config_path, |config| {
        let Some(entry) = config.animas.shift_remove(old_name) else {
            let message = format!("Anima '{old_name}' not found in config.animas");
            return Err(anyhow::anyhow!(
                "{}",
                crate::web_channels::py_repr(&message)
            ));
        };
        config.animas.insert(new_name.to_string(), entry);
        for anima in config.animas.values_mut() {
            if anima.supervisor.as_deref() == Some(old_name) {
                anima.supervisor = Some(new_name.to_string());
                supervisor_refs += 1;
            }
        }
        for channel in [
            &mut config.external_messaging.slack,
            &mut config.external_messaging.chatwork,
        ] {
            for value in channel.anima_mapping.values_mut() {
                if value == old_name {
                    *value = new_name.to_string();
                }
            }
            for value in channel.app_id_mapping.values_mut() {
                if value == old_name {
                    *value = new_name.to_string();
                }
            }
            if channel.default_anima == old_name {
                channel.default_anima = new_name.to_string();
            }
        }
        Ok(())
    })?;
    Ok(supervisor_refs)
}

/// v1 `POST /api/animas/{name}/rename` (`server/routes/animas.py` 697-819).
async fn rename(
    State(control): State<RuntimeControl>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = missing_encoded_slash(&name) {
        return response;
    }
    if invalid_path_name(&name) {
        return detail(StatusCode::BAD_REQUEST, "Invalid anima name");
    }
    let body_value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) => value,
        Err(_) => return unhandled(),
    };
    let new_name = match body_value.as_object().and_then(|data| data.get("new_name")) {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        _ => return detail(StatusCode::BAD_REQUEST, "new_name is required"),
    };
    if new_name == name {
        return detail(StatusCode::BAD_REQUEST, "Old and new names are the same");
    }
    if let Some(error) = crate::config_write::validate_anima_name(&new_name) {
        return detail(StatusCode::BAD_REQUEST, error);
    }

    let animas_dir = crate::rt::paths::animas_dir_in(&control.data_dir);
    let old_dir = animas_dir.join(&name);
    let new_dir = animas_dir.join(&new_name);
    if !old_dir.is_dir() || !old_dir.join("IDENTITY.md").is_file() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    if new_dir.exists() {
        return detail(
            StatusCode::CONFLICT,
            format!("Anima already exists: {new_name}"),
        );
    }
    let old_enabled = crate::rt::paths::anima_enabled(&old_dir);

    if let Err(err) = control.backend.stop_anima(&name).await {
        return detail(
            StatusCode::CONFLICT,
            format!("Failed to stop anima '{name}': {err}"),
        );
    }

    let old_inbox = crate::rt::paths::shared_dir_in(&control.data_dir)
        .join("inbox")
        .join(&name);
    let new_inbox = crate::rt::paths::shared_dir_in(&control.data_dir)
        .join("inbox")
        .join(&new_name);
    let sock = control
        .data_dir
        .join("run")
        .join("sockets")
        .join(format!("{name}.sock"));
    let pid = control
        .data_dir
        .join("run")
        .join("animas")
        .join(format!("{name}.pid"));
    let mut directory_renamed = false;
    let mut inbox_renamed = false;
    let disk_result: anyhow::Result<(usize, usize)> = (|| {
        std::fs::rename(&old_dir, &new_dir)?;
        directory_renamed = true;
        if old_inbox.exists() {
            if new_inbox.exists() {
                return Err(anyhow::anyhow!(
                    "Inbox already exists: {}",
                    new_inbox.display()
                ));
            }
            std::fs::rename(&old_inbox, &new_inbox)?;
            inbox_renamed = true;
        }
        for stale in [&sock, &pid] {
            match std::fs::remove_file(stale) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        let supervisor_refs = rename_anima_in_config(&control.data_dir, &name, &new_name)?;

        let mut other_dirs: Vec<PathBuf> = std::fs::read_dir(&animas_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        other_dirs.sort();
        let mut status_updated = 0usize;
        for other_dir in other_dirs {
            if !other_dir.join("status.json").is_file() {
                continue;
            }
            let mut changed = false;
            let result = crate::rt::settings_store::update_status(
                &other_dir,
                &control.data_dir,
                PROCESS_ROLE_ROOT,
                |status| {
                    let is_supervised_by =
                        status.get("supervisor").and_then(Value::as_str) == Some(name.as_str());
                    if is_supervised_by {
                        status.insert("supervisor".into(), Value::String(new_name.clone()));
                        changed = true;
                    }
                },
            );
            match result {
                Ok(_) => {
                    if changed {
                        status_updated += 1;
                    }
                }
                Err(err) => {
                    eprintln!(
                        "runtime: rename could not update status in {}: {err}",
                        other_dir.display()
                    );
                }
            }
        }
        Ok((supervisor_refs, status_updated))
    })();
    let (supervisor_refs, status_updated) = match disk_result {
        Ok(result) => result,
        Err(err) => {
            if inbox_renamed && new_inbox.exists() && !old_inbox.exists() {
                let _ = std::fs::rename(&new_inbox, &old_inbox);
            }
            if directory_renamed && new_dir.exists() && !old_dir.exists() {
                let _ = std::fs::rename(&new_dir, &old_dir);
            }
            return detail(
                StatusCode::CONFLICT,
                format!("Failed to rename anima: {err}"),
            );
        }
    };

    control.remove_name(&name);
    control.clear_started(&name);
    control.model_configs.lock().unwrap().remove(&name);
    let mut start_error = String::new();
    if old_enabled {
        control.add_name(&new_name);
        if let Err(err) = control.backend.start_anima(&new_name).await {
            start_error = err.to_string();
        } else if control.backend.is_running(&new_name) {
            control.mark_started(&new_name);
            control.remember_model_config(&new_name);
        }
    }
    let mut response = Map::new();
    response.insert("status".into(), Value::String("ok".into()));
    response.insert("old_name".into(), Value::String(name));
    response.insert("new_name".into(), Value::String(new_name));
    response.insert(
        "supervisor_references_updated".into(),
        json!(supervisor_refs),
    );
    response.insert("status_files_updated".into(), json!(status_updated));
    response.insert("start_error".into(), Value::String(start_error));
    response.insert("enabled".into(), Value::Bool(old_enabled));
    ok(Value::Object(response))
}

/// v1 `POST /api/animas/{name}/bootstrap/repair` (`server/routes/animas.py` 934-990).
async fn repair(
    State(control): State<RuntimeControl>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Some(response) = missing_encoded_slash(&name) {
        return response;
    }
    if invalid_path_name(&name) {
        return detail(StatusCode::BAD_REQUEST, "Invalid anima name");
    }
    let anima_dir = control.anima_dir(&name);
    if !anima_dir.exists() || !anima_dir.join("IDENTITY.md").exists() {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    let body_value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) => value,
        Err(_) => return unhandled(),
    };
    let action = match body_value.as_object().and_then(|data| data.get("action")) {
        Some(Value::String(action)) if action == "complete" || action == "retry" => action.clone(),
        Some(Value::Array(_) | Value::Object(_)) => return unhandled(),
        _ => {
            return detail(
                StatusCode::BAD_REQUEST,
                "action must be 'complete' or 'retry'",
            );
        }
    };
    let retries_file =
        crate::rt::paths::animas_dir_in(&control.data_dir).join(".bootstrap_retries.json");
    let dir_for_repair = anima_dir.clone();
    let complete = action == "complete";
    let repair_result = tokio::task::spawn_blocking(move || {
        if complete {
            crate::api::repair_bootstrap_complete(&dir_for_repair, Some(&retries_file))
        } else {
            crate::api::repair_bootstrap_retry(&dir_for_repair, Some(&retries_file))
        }
    })
    .await;
    let status = match repair_result {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            eprintln!("runtime: bootstrap repair failed for {name}: {err:#}");
            return unhandled();
        }
        Err(_) => return unhandled(),
    };
    if action == "complete" && status.get("state").and_then(Value::as_str) != Some("completed") {
        return detail(
            StatusCode::CONFLICT,
            crate::rt::assets::t(
                "anima.bootstrap_complete_requires_identity",
                &[("name", name.as_str())],
            ),
        );
    }
    control.bootstrap_retry_counts.lock().unwrap().remove(&name);
    if control.known(&name) {
        control.clear_started(&name);
        if control.backend.restart_anima(&name).await.is_err() {
            return unhandled();
        }
        if control.backend.is_running(&name) {
            control.mark_started(&name);
        }
        control.remember_model_config(&name);
    }
    if action == "complete" {
        control.events.emit(
            "anima.bootstrap",
            json!({
                "name": name,
                "status": "completed",
                "bootstrap_state": status.clone(),
            }),
        );
    }
    let mut response = Map::new();
    response.insert("name".into(), Value::String(name));
    response.insert("action".into(), Value::String(action));
    response.insert("bootstrap_state".into(), status);
    ok(Value::Object(response))
}

/// v1 `server/routes/animas.py` 1015-1034.
async fn reload(State(control): State<RuntimeControl>, Path(name): Path<String>) -> Response {
    if !control.known(&name) {
        return detail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"));
    }
    match tokio::task::spawn_blocking(move || control.reload(&name)).await {
        Ok(Ok(result)) => ok(result),
        Ok(Err(text)) => detail(StatusCode::INTERNAL_SERVER_ERROR, text),
        Err(err) => detail(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// v1 `server/routes/animas.py` 1036-1054: every running anima; a failure is that anima's
/// `{"status": "error", "error": text}`.
async fn reload_all(State(control): State<RuntimeControl>) -> Response {
    let results = tokio::task::spawn_blocking(move || {
        let mut results = serde_json::Map::new();
        for name in control.backend.running_animas() {
            let result = match control.reload(&name) {
                Ok(result) => result,
                Err(text) => json!({"status": "error", "error": text}),
            };
            results.insert(name, result);
        }
        results
    })
    .await
    .unwrap_or_default();
    ok(json!({"status": "ok", "results": Value::Object(results)}))
}

impl RuntimeControl {
    /// v1 `ProcessSupervisor._reconcile`: add enabled on-disk animas, refresh idle live animas,
    /// skip busy ones, and stop/remove animas that disappeared from disk.
    async fn reconcile_animas(&self) -> Result<Value, String> {
        let current_names: BTreeSet<String> =
            self.names.lock().unwrap().clone().into_iter().collect();
        let mut busy_snapshot = BTreeMap::new();
        for name in &current_names {
            busy_snapshot.insert(
                name.clone(),
                crate::config_c1b::busy_state_from_disk(&self.data_dir, name),
            );
        }
        let animas_dir = crate::rt::paths::animas_dir_in(&self.data_dir);
        let mut on_disk = BTreeSet::new();
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(read) = std::fs::read_dir(&animas_dir) {
            for entry in read.flatten() {
                let dir = entry.path();
                if !dir.is_dir() || !dir.join("IDENTITY.md").exists() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                entries.push((name, dir));
            }
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut added = Vec::new();
        let mut refreshed = Vec::new();
        let mut skipped_busy = Vec::new();
        let mut removed = Vec::new();
        for (name, dir) in entries {
            on_disk.insert(name.clone());
            if !crate::rt::paths::anima_enabled(&dir) {
                continue;
            }
            if !current_names.contains(&name) {
                if self.known(&name) {
                    continue;
                }
                let _ = self.backend.start_anima(&name).await;
                self.mark_started(&name);
                self.remember_model_config(&name);
                RuntimeControl::add_name(self, &name);
                added.push(Value::String(name));
                continue;
            }
            let busy = busy_snapshot
                .get(&name)
                .cloned()
                .unwrap_or_else(|| json!({}));
            let reasons = busy
                .get("reasons")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !reasons.is_empty() {
                skipped_busy.push(json!({
                    "name": name,
                    "reasons": reasons,
                    "status": busy.get("status").cloned().unwrap_or_else(|| Value::String(String::new())),
                    "active_label": busy.get("active_label").cloned().unwrap_or_else(|| Value::String(String::new())),
                }));
                continue;
            }
            let _ = self.backend.stop_anima(&name).await;
            self.clear_started(&name);
            if crate::rt::paths::anima_enabled(&self.anima_dir(&name))
                && let Err(err) = self.backend.start_anima(&name).await
            {
                eprintln!("runtime: reload could not start anima {name}: {err:#}");
            }
            if self.backend.is_running(&name) {
                self.mark_started(&name);
            }
            self.remember_model_config(&name);
            refreshed.push(Value::String(name));
        }
        for name in &current_names {
            if !on_disk.contains(name) {
                let _ = self.backend.stop_anima(name).await;
                self.clear_started(name);
                RuntimeControl::remove_name(self, name);
                removed.push(Value::String(name.clone()));
            }
        }
        let total = self.names.lock().unwrap().len();
        Ok(json!({
            "added": added,
            "refreshed": refreshed,
            "skipped_busy": skipped_busy,
            "removed": removed,
            "total": total,
        }))
    }
}

impl crate::config_c1b::SystemReloadBackend for RuntimeControl {
    fn names(&self) -> Vec<String> {
        self.names.lock().unwrap().clone()
    }

    fn add_name(&self, name: &str) {
        RuntimeControl::add_name(self, name);
    }

    fn remove_name(&self, name: &str) {
        RuntimeControl::remove_name(self, name);
    }

    fn busy_state<'a>(&'a self, name: &'a str) -> crate::config_c1b::DiscordFuture<'a, Value> {
        Box::pin(async move { crate::config_c1b::busy_state_from_disk(&self.data_dir, name) })
    }

    fn start_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let _ = self.backend.start_anima(name).await;
            self.mark_started(name);
            self.remember_model_config(name);
            Ok(())
        })
    }

    fn stop_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let _ = self.backend.stop_anima(name).await;
            self.clear_started(name);
            Ok(())
        })
    }

    fn restart_anima<'a>(
        &'a self,
        name: &'a str,
    ) -> crate::config_c1b::DiscordFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let _ = self.backend.stop_anima(name).await;
            self.clear_started(name);
            if crate::rt::paths::anima_enabled(&self.anima_dir(name))
                && let Err(err) = self.backend.start_anima(name).await
            {
                eprintln!("runtime: reload could not restart anima {name}: {err:#}");
            }
            if self.backend.is_running(name) {
                self.mark_started(name);
            }
            self.remember_model_config(name);
            Ok(())
        })
    }

    fn reconcile<'a>(&'a self) -> crate::config_c1b::DiscordFuture<'a, Result<Value, String>> {
        Box::pin(async move { self.reconcile_animas().await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_events::EventHub;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::LazyLock;
    use tower::ServiceExt;

    type Calls = Arc<Mutex<Vec<String>>>;

    struct RecordingBackend {
        calls: Calls,
    }

    impl RecordingBackend {
        fn new() -> (Self, Calls) {
            let calls: Calls = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    calls: calls.clone(),
                },
                calls,
            )
        }

        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl RuntimeBackend for RecordingBackend {
        fn is_running(&self, _name: &str) -> bool {
            false
        }

        fn running_animas(&self) -> Vec<String> {
            Vec::new()
        }

        fn interrupt(&self, _name: &str, _thread_id: Option<&str>) -> Option<bool> {
            None
        }

        fn trigger<'a>(
            &'a self,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Option<()>> + Send + 'a>> {
            Box::pin(async { None })
        }

        fn start_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("start:{name}"));
            Box::pin(async { Ok(()) })
        }

        fn stop_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("stop:{name}"));
            Box::pin(async { Ok(()) })
        }

        fn restart_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("restart:{name}"));
            Box::pin(async { Ok(()) })
        }
    }

    fn copy_tree(src: &FsPath, dst: &FsPath) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    fn walk_tree(base: &FsPath, root: &FsPath, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(base)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                out.push(format!("{rel}/"));
                walk_tree(&path, root, out);
            } else {
                out.push(rel);
            }
        }
    }

    fn tree_listing(root: &FsPath) -> Vec<String> {
        let mut out = Vec::new();
        walk_tree(root, root, &mut out);
        out
    }

    fn walk_files(base: &FsPath, root: &FsPath, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = fs::read_dir(base)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk_files(&path, root, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read_to_string(&path).unwrap());
            }
        }
    }

    fn file_map(root: &FsPath) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        walk_files(root, root, &mut out);
        out
    }

    fn normalize_string(value: &str, data_dir: &str) -> String {
        static ISO: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?\+09:00").unwrap()
        });
        static STAMP: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\d{8}_\d{6}").unwrap());
        let value = ISO.replace_all(value, "<NOW>");
        let value = STAMP.replace_all(&value, "<STAMP>");
        value.replace(data_dir, "<DATA>")
    }

    fn normalize_value(value: Value, data_dir: &str) -> Value {
        match value {
            Value::String(text) => Value::String(normalize_string(&text, data_dir)),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| normalize_value(item, data_dir))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(
                        normalize_string(&key, data_dir),
                        normalize_value(item, data_dir),
                    );
                }
                Value::Object(out)
            }
            other => other,
        }
    }

    #[tokio::test]
    async fn golden_anima_admin() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/anima_admin");
        let seed = fixture.join("seed/data");
        let expected: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("expected.json")).unwrap())
                .unwrap();
        let cases = expected["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 11);

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let data_dir = base.join(id).join("data");
            copy_tree(&seed, &data_dir);
            let data_dir = data_dir.canonicalize().unwrap();

            let (backend, calls) = RecordingBackend::new();
            let events = EventHub::default();
            let control = RuntimeControl::with_backend(
                Arc::new(backend),
                data_dir.clone(),
                Arc::new(AtomicBool::new(false)),
                "disabled".to_string(),
                Value::Null,
                events.clone(),
            );
            let (client_id, mut receiver) = events.connect();
            let app = router::<()>(control.clone());

            let before = file_map(&data_dir);
            let body = serde_json::to_vec(&case["request_body"]).unwrap();
            let request = Request::builder()
                .method(Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap())
                .uri(case["path"].as_str().unwrap())
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body_text = String::from_utf8(response_body.to_vec()).unwrap();

            let mut frames = Vec::new();
            while let Ok(frame) = receiver.try_recv() {
                frames.push(serde_json::from_str::<Value>(&frame).unwrap());
            }
            events.disconnect(client_id);

            let after = file_map(&data_dir);
            let changed_files: Map<String, Value> = after
                .iter()
                .filter(|(rel, text)| before.get(*rel) != Some(*text))
                .map(|(rel, text)| (rel.clone(), Value::String(text.clone())))
                .collect();
            let removed_files: Vec<Value> = before
                .keys()
                .filter(|rel| !after.contains_key(*rel))
                .map(|rel| Value::String(rel.clone()))
                .collect();
            let retry_counts: Map<String, Value> = control
                .bootstrap_retry_counts
                .lock()
                .unwrap()
                .iter()
                .map(|(name, count)| (name.clone(), json!(count)))
                .collect();

            let actual = json!({
                "id": id,
                "method": case["method"],
                "path": case["path"],
                "request_body": case["request_body"],
                "status": status,
                "content_type": content_type,
                "body_text": body_text,
                "supervisor_calls": calls.lock().unwrap().clone(),
                "events": frames,
                "retry_counts": Value::Object(retry_counts),
                "tree": tree_listing(&data_dir),
                "changed_files": Value::Object(changed_files),
                "removed_files": removed_files,
            });
            let actual = normalize_value(actual, data_dir.to_str().unwrap());
            let actual_obj = actual.as_object().unwrap();
            for key in [
                "id",
                "method",
                "path",
                "request_body",
                "status",
                "content_type",
                "body_text",
                "supervisor_calls",
                "events",
                "retry_counts",
                "tree",
                "changed_files",
                "removed_files",
            ] {
                assert_eq!(
                    actual_obj.get(key),
                    case.get(key),
                    "case {id} field {key}\nactual: {}",
                    serde_json::to_string_pretty(actual_obj.get(key).unwrap()).unwrap()
                );
            }
        }
    }

    struct DeleteBackend {
        running: Arc<Mutex<Vec<String>>>,
        calls: Calls,
        stop_clears: bool,
    }

    impl DeleteBackend {
        fn new(running: Vec<String>, stop_clears: bool) -> (Self, Calls) {
            let calls = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    running: Arc::new(Mutex::new(running)),
                    calls: calls.clone(),
                    stop_clears,
                },
                calls,
            )
        }

        fn record(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl RuntimeBackend for DeleteBackend {
        fn is_running(&self, name: &str) -> bool {
            self.running.lock().unwrap().iter().any(|item| item == name)
        }

        fn running_animas(&self) -> Vec<String> {
            self.running.lock().unwrap().clone()
        }

        fn interrupt(&self, _name: &str, _thread_id: Option<&str>) -> Option<bool> {
            None
        }

        fn trigger<'a>(
            &'a self,
            _name: &'a str,
        ) -> Pin<Box<dyn Future<Output = Option<()>> + Send + 'a>> {
            Box::pin(async { None })
        }

        fn start_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("start:{name}"));
            let mut running = self.running.lock().unwrap();
            if !running.iter().any(|item| item == name) {
                running.push(name.to_string());
            }
            Box::pin(async { Ok(()) })
        }

        fn stop_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("stop:{name}"));
            if self.stop_clears {
                self.running.lock().unwrap().retain(|item| item != name);
            }
            Box::pin(async { Ok(()) })
        }

        fn restart_anima<'a>(
            &'a self,
            name: &'a str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
            self.record(format!("restart:{name}"));
            Box::pin(async { Ok(()) })
        }
    }

    fn write_runtime_delete_config(root: &FsPath) {
        let mut config = crate::rt::config::Config::default().to_value();
        config["setup_complete"] = json!(true);
        config["animas"] = json!({"alice": {}, "bob": {}});
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    fn runtime_delete_fixture(
        stop_clears: bool,
    ) -> (tempfile::TempDir, PathBuf, RuntimeControl, Calls) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["alice", "bob"] {
            fs::create_dir_all(root.join("animas").join(name)).unwrap();
        }
        fs::write(root.join("animas/alice/IDENTITY.md"), "# Alice\n").unwrap();
        fs::write(root.join("animas/bob/IDENTITY.md"), "# Bob\n").unwrap();
        fs::write(root.join("animas/alice/status.json"), r#"{"enabled":true}"#).unwrap();
        fs::write(
            root.join("animas/bob/status.json"),
            r#"{"enabled":true,"supervisor":"alice"}"#,
        )
        .unwrap();
        write_runtime_delete_config(&root);
        let (backend, calls) = DeleteBackend::new(vec!["alice".to_string()], stop_clears);
        let control = RuntimeControl::with_backend(
            Arc::new(backend),
            root.clone(),
            Arc::new(AtomicBool::new(false)),
            "disabled".to_string(),
            Value::Null,
            EventHub::default(),
        );
        (temp, root, control, calls)
    }

    async fn runtime_delete(control: &RuntimeControl, uri: &str) -> (u16, Value) {
        let app = router::<()>(control.clone());
        let request = Request::builder()
            .method(Method::DELETE)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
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
    async fn runtime_delete_stops_archives_unregisters_and_removes_name() {
        let (_temp, root, control, calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/alice").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "deleted");
        assert_eq!(
            body["supervisor_warnings"],
            json!(["Anima 'bob' has deleted anima 'alice' as supervisor"])
        );
        assert!(FsPath::new(body["archive_path"].as_str().unwrap()).is_file());
        assert_eq!(*calls.lock().unwrap(), vec!["stop:alice".to_string()]);
        assert!(!root.join("animas/alice").exists());
        assert_eq!(*control.names.lock().unwrap(), vec!["bob".to_string()]);
        let config: Value =
            serde_json::from_str(&fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
        assert!(!config["animas"].as_object().unwrap().contains_key("alice"));
    }

    #[tokio::test]
    async fn runtime_delete_conflict_when_stop_leaves_anima_running() {
        let (_temp, root, control, calls) = runtime_delete_fixture(false);
        let (status, body) = runtime_delete(&control, "/api/animas/alice").await;
        assert_eq!(status, 409);
        assert_eq!(
            body,
            json!({"detail": "Could not stop anima 'alice' before delete"})
        );
        assert_eq!(*calls.lock().unwrap(), vec!["stop:alice".to_string()]);
        assert!(root.join("animas/alice/IDENTITY.md").is_file());
        assert!(!root.join("archive").exists());
        assert!(
            control
                .names
                .lock()
                .unwrap()
                .iter()
                .any(|name| name == "alice")
        );
    }

    #[tokio::test]
    async fn runtime_delete_without_archive_removes_directory() {
        let (_temp, root, control, _calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/alice?archive=false").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["archive_path"], Value::Null);
        assert!(!root.join("animas/alice").exists());
        assert!(!root.join("archive").exists());
    }

    #[tokio::test]
    async fn runtime_delete_invalid_archive_query_returns_422() {
        let (_temp, _root, control, _calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/alice?archive=maybe").await;
        assert_eq!(status, 422);
        assert_eq!(body["detail"][0]["type"], "bool_parsing");
    }

    #[tokio::test]
    async fn runtime_delete_invalid_name_returns_400() {
        let (_temp, _root, control, _calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/a..b").await;
        assert_eq!(status, 400);
        assert_eq!(body, json!({"detail": "Invalid anima name"}));
    }

    #[tokio::test]
    async fn runtime_delete_missing_anima_returns_404() {
        let (_temp, _root, control, _calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/ghost").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Anima not found: ghost"}));
    }

    #[tokio::test]
    async fn runtime_delete_encoded_slash_returns_404() {
        let (_temp, _root, control, _calls) = runtime_delete_fixture(true);
        let (status, body) = runtime_delete(&control, "/api/animas/a%2Fb").await;
        assert_eq!(status, 404);
        assert_eq!(body, json!({"detail": "Not Found"}));
    }

    #[tokio::test]
    async fn runtime_delete_archive_error_returns_500_and_keeps_name() {
        let (_temp, root, control, _calls) = runtime_delete_fixture(true);
        fs::write(root.join("archive"), b"not a directory").unwrap();
        let (status, body) = runtime_delete(&control, "/api/animas/alice").await;
        assert_eq!(status, 500);
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .starts_with("Failed to delete anima 'alice': ")
        );
        assert!(root.join("animas/alice/IDENTITY.md").is_file());
        assert!(
            control
                .names
                .lock()
                .unwrap()
                .iter()
                .any(|name| name == "alice")
        );
    }
}
