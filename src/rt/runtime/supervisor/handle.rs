//! Runtime supervisor entry point and handle (L5b-2).
//!
//! `Runtime::start` enforces one supervisor per DATA (v1 `runner.py:180-208,232-404`), runs the
//! per-anima startup repair hooks, and spawns the scheduler, inbox, and task loops. The handle
//! exposes wakeups, status, quiesce, and shutdown to the HTTP/IPC layer.

use super::anima::AnimaRuntime;
use super::lane_loops::{run_inbox_loop, run_task_loop, shutdown_drain_seconds};
use super::process_lock::AnimaProcessLock;
use super::scheduler_loop::run_scheduler;
use crate::rt::runtime::idle_compaction::run_idle_compaction_loop;
use crate::rt::goals::runner::run_goal_loop;
use crate::rt::goals::store::is_top_level;
use super::server_pid::{other_running_server, read_server_pid};
use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::internal_auth::InternalAuth;
use crate::rt::paths;
use crate::rt::runtime::journal::recover_orphans;
use crate::rt::runtime::lanes::{LaneClock, LaneCtx, RunCycleFn};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

/// Options for [`Runtime::start`]. Production passes the server's `InternalAuth`; tests can
/// inject `run_cycle` and a fixed `clock` without touching process environment.
#[derive(Clone, Default)]
pub struct RuntimeOptions {
    pub internal_auth: Option<Arc<InternalAuth>>,
    pub run_cycle: Option<RunCycleFn>,
    pub clock: Option<LaneClock>,
    /// Cycle dependencies of chat runs (CY5a-2c); `None` = production.
    pub chat_deps: Option<crate::rt::runtime::chat::ChatDepsFn>,
}

/// Per-anima live state reported by [`RuntimeHandle::status`].
#[derive(Debug, Clone, Serialize)]
pub struct AnimaStatus {
    pub anima: String,
    pub inbox_running: bool,
    pub active_tasks: Vec<String>,
    pub background_busy: bool,
}

/// Supervisor status snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct RuntimeStatus {
    pub animas: Vec<AnimaStatus>,
    pub shutting_down: bool,
}

/// What [`RuntimeHandle::quiesce`] stopped (or failed to stop before the drain bound).
#[derive(Debug, Clone, Default, Serialize)]
pub struct QuiesceReport {
    pub timed_out: bool,
    pub still_running: Vec<String>,
}

/// One running anima: its own shutdown signal and loops, so it can stop and start alone
/// (v1 runs one runner process per anima; `/api/animas/{name}/stop|start|restart`).
struct AnimaControl {
    shutdown_tx: watch::Sender<bool>,
    loops: JoinSet<()>,
    bootstrap: Option<tokio::task::JoinHandle<()>>,
}

const BOOTSTRAP_FILE: &str = "BOOTSTRAP.md";
const BOOTSTRAP_MAX_RETRIES: i64 = 3;
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(600);
const BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_secs(60);
const BOOTSTRAP_RETRIES_FILE: &str = ".bootstrap_retries.json";

/// Result of [`RuntimeHandle::start_anima`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum AnimaStart {
    Started,
    AlreadyRunning,
}

struct RuntimeInner {
    data_dir: PathBuf,
    opts: RuntimeOptions,
    /// Running animas, read without await by wakeups and status.
    animas: std::sync::RwLock<BTreeMap<String, Arc<AnimaRuntime>>>,
    /// Shutdown senders and loops of the running animas. Held across start/stop so two
    /// control calls for the same DATA never interleave.
    controls: Mutex<BTreeMap<String, AnimaControl>>,
    /// Animas whose background bootstrap attempt is currently running (v1 `_bootstrapping`).
    bootstrapping: std::sync::RwLock<BTreeSet<String>>,
    /// Failed background bootstrap attempts per anima (persisted in `.bootstrap_retries.json`).
    bootstrap_retry_counts: std::sync::Mutex<BTreeMap<String, i64>>,
    shutting_down: AtomicBool,
    quiesced: AtomicBool,
}

/// Cheaply cloneable handle to a running supervisor.
#[derive(Clone)]
pub struct RuntimeHandle {
    inner: Arc<RuntimeInner>,
}

/// Supervisor constructor namespace.
pub struct Runtime;

impl Runtime {
    /// Start the Rust runtime supervisor for `data_dir`.
    ///
    /// Refuses if another server owns DATA or any per-anima lock is already held. On success it
    /// writes `server.pid`, repairs interrupted heartbeat state, recovers orphan streaming
    /// journals, cleans `.tmp` files, and spawns each anima's loops.
    pub fn start(data_dir: impl Into<PathBuf>, opts: RuntimeOptions) -> Result<RuntimeHandle> {
        if tokio::runtime::Handle::try_current().is_err() {
            bail!("Runtime::start must be called from within a Tokio runtime");
        }
        let data_dir = data_dir.into();
        if let Some(pid) = other_running_server(&data_dir) {
            bail!("another server owns {} (pid={pid})", data_dir.display());
        }
        if let Some(anima) = held_anima_lock(&data_dir)? {
            bail!("anima lock is already held for {anima}");
        }

        let enabled = paths::enabled_anima_names_in(&data_dir);
        let mut locks = Vec::with_capacity(enabled.len());
        for anima in enabled {
            let lock = AnimaProcessLock::acquire(&data_dir, &anima)
                .map_err(|err| anyhow!("cannot lock anima {anima}: {err}"))?;
            locks.push((anima, lock));
        }
        let server_pid_path = data_dir.join("server.pid");
        fs::write(&server_pid_path, std::process::id().to_string())
            .with_context(|| format!("write {}", server_pid_path.display()))?;

        let mut animas = BTreeMap::new();
        let mut controls = BTreeMap::new();
        for (anima, lock) in locks {
            let (rt, control) = spawn_anima(&data_dir, &opts, &anima, lock);
            animas.insert(anima.clone(), rt);
            controls.insert(anima, control);
        }

        let retry_counts = load_bootstrap_retry_counts(&data_dir);
        let handle = RuntimeHandle {
            inner: Arc::new(RuntimeInner {
                data_dir,
                opts,
                animas: std::sync::RwLock::new(animas),
                controls: Mutex::new(controls),
                bootstrapping: std::sync::RwLock::new(BTreeSet::new()),
                bootstrap_retry_counts: std::sync::Mutex::new(retry_counts),
                shutting_down: AtomicBool::new(false),
                quiesced: AtomicBool::new(false),
            }),
        };
        let names = handle.running_animas();
        let spawned: Vec<(String, tokio::task::JoinHandle<()>)> = names
            .into_iter()
            .filter_map(|name| handle.maybe_spawn_bootstrap(&name).map(|task| (name, task)))
            .collect();
        if !spawned.is_empty() {
            let mut controls = handle
                .inner
                .controls
                .try_lock()
                .expect("controls are uncontended during Runtime::start");
            for (name, task) in spawned {
                if let Some(control) = controls.get_mut(&name) {
                    control.bootstrap = Some(task);
                }
            }
        }
        Ok(handle)
    }
}

/// What v1's runner does when an anima process starts (runner.py 232-404): repair the
/// interrupted heartbeat, recover orphan journals, clean `.tmp` files, then run the loops.
fn spawn_anima(
    data_dir: &Path,
    opts: &RuntimeOptions,
    anima: &str,
    lock: AnimaProcessLock,
) -> (Arc<AnimaRuntime>, AnimaControl) {
    let anima_dir = paths::animas_dir_in(data_dir).join(anima);
    repair_interrupted_heartbeat(&anima_dir, opts.clock.as_ref());
    recover_anima_journal(&anima_dir);
    cleanup_tmp_files(&anima_dir.join("state"));
    cleanup_tmp_files(&anima_dir.join("knowledge"));

    let mut ctx = LaneCtx::production(data_dir, anima);
    if let Some(run_cycle) = opts.run_cycle.clone() {
        ctx.run_cycle = run_cycle;
    }
    if let Some(clock) = opts.clock.clone() {
        ctx.clock = clock;
    }
    if let Some(auth) = opts.internal_auth.clone() {
        ctx = ctx.with_internal_auth(auth);
    }
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut runtime = AnimaRuntime::new(ctx, shutdown_rx, lock);
    runtime.chat_deps = opts.chat_deps.clone();
    let rt = Arc::new(runtime);
    let mut loops = JoinSet::new();
    loops.spawn(run_scheduler(Arc::clone(&rt)));
    loops.spawn(run_inbox_loop(Arc::clone(&rt)));
    loops.spawn(run_idle_compaction_loop(Arc::clone(&rt)));
    loops.spawn(run_task_loop(Arc::clone(&rt)));
    if is_top_level(data_dir, anima) {
        loops.spawn(run_goal_loop(Arc::clone(&rt)));
    }
    (
        rt,
        AnimaControl {
            shutdown_tx,
            loops,
            bootstrap: None,
        },
    )
}

fn load_bootstrap_retry_counts(data_dir: &Path) -> BTreeMap<String, i64> {
    let path = paths::animas_dir_in(data_dir).join(BOOTSTRAP_RETRIES_FILE);
    let Ok(text) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter_map(|(name, value)| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|f| f as i64))
                .map(|count| (name, count))
        })
        .collect()
}

fn bootstrap_needed(anima_dir: &Path, is_bootstrapping: bool) -> bool {
    let status = crate::rt::settings_store::get_bootstrap_status(anima_dir);
    let mut needed = status
        .get("needs_background_bootstrap")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            status
                .get("needs_bootstrap")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
    let state = status.get("state").and_then(Value::as_str).unwrap_or("");
    let mode = status.get("mode").and_then(Value::as_str).unwrap_or("");
    if !needed && state == "running" && mode == "character_sheet" && !is_bootstrapping {
        needed = true;
    }
    if !needed
        && state == "failed"
        && mode == "character_sheet"
        && anima_dir.join(BOOTSTRAP_FILE).exists()
    {
        needed = true;
    }
    needed
}

static BOOTSTRAP_EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

fn emit_bootstrap_event(data_dir: &Path, name: &str, data: Value) {
    let event_dir = paths::run_dir_in(data_dir).join("events").join(name);
    if fs::create_dir_all(&event_dir).is_err() {
        return;
    }
    // Event files are drained in lexical path order; prefix with a monotonically increasing
    // timestamp/sequence so `started` always drains before its terminal outcome.
    let seq = BOOTSTRAP_EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let id = format!("{nanos:020}_{seq:06}_{}", uuid::Uuid::new_v4().simple());
    let tmp = event_dir.join(format!("bt_{id}.tmp"));
    let path = event_dir.join(format!("bt_{id}.json"));
    let payload = serde_json::json!({"event": "anima.bootstrap", "data": data});
    let Ok(text) = serde_json::to_vec(&payload) else {
        return;
    };
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(tmp, path);
    }
}

fn mark_bootstrap_failed_best_effort(anima_dir: &Path, error: &str, reason: &str) {
    let _ = crate::rt::settings_store::mark_bootstrap_failed(anima_dir, error, reason);
}

async fn run_bootstrap_attempt(handle: &RuntimeHandle, name: &str, anima_dir: &Path) -> bool {
    let Some(rt) = handle.anima(name) else {
        emit_bootstrap_event(
            &handle.inner.data_dir,
            name,
            serde_json::json!({"name": name, "status": "failed"}),
        );
        return false;
    };
    let ctx = crate::rt::runtime::chat::ChatContext::from_lane_ctx(&rt.ctx);
    let outcome = tokio::time::timeout(
        BOOTSTRAP_TIMEOUT,
        crate::rt::runtime::chat::run_bootstrap_with_runner(
            &rt.chat,
            &ctx,
            rt.ctx.run_cycle.clone(),
        ),
    )
    .await;
    match outcome {
        Err(_) => {
            mark_bootstrap_failed_best_effort(anima_dir, "timeout", "bootstrap_failed");
            emit_bootstrap_event(
                &handle.inner.data_dir,
                name,
                serde_json::json!({"name": name, "status": "failed"}),
            );
            false
        }
        Ok(Err(err)) => {
            mark_bootstrap_failed_best_effort(anima_dir, &err.to_string(), "bootstrap_failed");
            emit_bootstrap_event(
                &handle.inner.data_dir,
                name,
                serde_json::json!({"name": name, "status": "failed"}),
            );
            false
        }
        Ok(Ok(result)) => {
            let mut bootstrap_status = crate::rt::settings_store::get_bootstrap_status(anima_dir);
            let leftover = bootstrap_status
                .get("validation_errors")
                .and_then(Value::as_array)
                .is_some_and(|errors| {
                    errors.len() == 1
                        && errors[0].as_str() == Some("bootstrap_file_left_after_definition")
                });
            if leftover
                && let Ok(finalized) = crate::rt::settings_store::finalize_bootstrap_run(anima_dir)
            {
                bootstrap_status = finalized;
            }
            if bootstrap_status
                .get("needs_repair")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                emit_bootstrap_event(
                    &handle.inner.data_dir,
                    name,
                    serde_json::json!({
                        "name": name,
                        "status": "needs_repair",
                        "bootstrap_state": bootstrap_status,
                    }),
                );
                return true;
            }
            let result_status = result.action.as_str();
            if bootstrap_status.get("state").and_then(Value::as_str) != Some("completed")
                && !matches!(result_status, "completed" | "complete" | "success")
            {
                emit_bootstrap_event(
                    &handle.inner.data_dir,
                    name,
                    serde_json::json!({
                        "name": name,
                        "status": "failed",
                        "bootstrap_state": bootstrap_status,
                    }),
                );
            } else {
                emit_bootstrap_event(
                    &handle.inner.data_dir,
                    name,
                    serde_json::json!({
                        "name": name,
                        "status": "completed",
                        "bootstrap_state": bootstrap_status,
                    }),
                );
            }
            true
        }
    }
}

async fn run_bootstrap_task(handle: RuntimeHandle, name: String) {
    let anima_dir = paths::animas_dir_in(&handle.inner.data_dir).join(&name);
    loop {
        let retry_count = handle.bootstrap_retry_count(&name);
        if retry_count >= BOOTSTRAP_MAX_RETRIES {
            let bootstrap_file = anima_dir.join(BOOTSTRAP_FILE);
            if bootstrap_file.exists() {
                let failed_file = anima_dir.join(format!("{BOOTSTRAP_FILE}.failed"));
                if fs::rename(&bootstrap_file, &failed_file).is_ok() {
                    mark_bootstrap_failed_best_effort(
                        &anima_dir,
                        "max_retries_exceeded",
                        "max_retries_exceeded",
                    );
                }
            }
            emit_bootstrap_event(
                &handle.inner.data_dir,
                &name,
                serde_json::json!({"name": name, "status": "max_retries_exceeded"}),
            );
            break;
        }

        handle
            .inner
            .bootstrapping
            .write()
            .unwrap()
            .insert(name.clone());
        emit_bootstrap_event(
            &handle.inner.data_dir,
            &name,
            serde_json::json!({"name": name, "status": "started"}),
        );
        let success = run_bootstrap_attempt(&handle, &name, &anima_dir).await;
        handle.inner.bootstrapping.write().unwrap().remove(&name);
        if success {
            handle
                .inner
                .bootstrap_retry_counts
                .lock()
                .unwrap()
                .remove(&name);
        } else {
            handle
                .inner
                .bootstrap_retry_counts
                .lock()
                .unwrap()
                .insert(name.clone(), retry_count + 1);
        }
        handle.save_bootstrap_retries();
        if success {
            break;
        }
        tokio::time::sleep(BOOTSTRAP_RETRY_DELAY).await;
        if handle.is_bootstrapping(&name)
            || !anima_dir.join(BOOTSTRAP_FILE).exists()
            || handle.anima(&name).is_none()
        {
            break;
        }
    }
}

fn spawn_bootstrap_task(handle: RuntimeHandle, name: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_bootstrap_task(handle, name))
}

/// Signal one anima's loops to stop and wait for them up to `deadline`. Returns whether the
/// deadline passed with loops still running.
async fn drain_anima(rt: &AnimaRuntime, control: &mut AnimaControl, deadline: Instant) -> bool {
    let _ = control.shutdown_tx.send(true);
    rt.inbox_wake.notify_one();
    rt.task_wake.notify_one();
    rt.goal_wake.notify_one();
    while !control.loops.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        match tokio::time::timeout(remaining, control.loops.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => return true,
        }
    }
    false
}

impl RuntimeHandle {
    /// Whether `anima` currently has a background bootstrap attempt running (v1
    /// `_bootstrapping`). Chat routes and status endpoints use this live set.
    pub fn is_bootstrapping(&self, anima: &str) -> bool {
        self.inner.bootstrapping.read().unwrap().contains(anima)
    }

    fn bootstrap_retry_count(&self, anima: &str) -> i64 {
        self.inner
            .bootstrap_retry_counts
            .lock()
            .unwrap()
            .get(anima)
            .copied()
            .unwrap_or(0)
    }

    fn reload_bootstrap_retries(&self) {
        let counts = load_bootstrap_retry_counts(&self.inner.data_dir);
        *self.inner.bootstrap_retry_counts.lock().unwrap() = counts;
    }

    fn save_bootstrap_retries(&self) {
        let map: Map<String, Value> = self
            .inner
            .bootstrap_retry_counts
            .lock()
            .unwrap()
            .iter()
            .map(|(name, count)| (name.clone(), Value::from(*count)))
            .collect();
        let path = paths::animas_dir_in(&self.inner.data_dir).join(BOOTSTRAP_RETRIES_FILE);
        let opts = crate::rt::state::JsonWriteOptions {
            indent: Some(2),
            trailing_newline: false,
            ..Default::default()
        };
        let _ = crate::rt::state::atomic_write_json_opts(&path, &Value::Object(map), &opts);
    }

    fn maybe_spawn_bootstrap(&self, name: &str) -> Option<tokio::task::JoinHandle<()>> {
        self.anima(name)?;
        let anima_dir = paths::animas_dir_in(&self.inner.data_dir).join(name);
        if !bootstrap_needed(&anima_dir, self.is_bootstrapping(name)) {
            return None;
        }
        Some(spawn_bootstrap_task(self.clone(), name.to_string()))
    }

    /// v1 runner `_handle_interrupt` → `TaskRunnerSupervisor.interrupt_chat`: only active
    /// **chat** jobs (on `thread_id`, or every thread when `None`) are signalled; heartbeat,
    /// inbox, cron and task cycles are never interrupted. Returns `None` when the anima is not
    /// running, otherwise whether a chat job was signalled.
    ///
    /// CY5a-2c forwards this to the anima's chat state: only runs currently holding a chat
    /// thread lock are active, filtered to `thread_id` when given.
    pub fn interrupt(&self, anima: &str, thread_id: Option<&str>) -> Option<bool> {
        self.anima(anima)
            .map(|rt| rt.chat.interrupt_active(thread_id))
    }

    /// Run a manual heartbeat tick for `anima` (v1 runner `_handle_run_heartbeat`). Returns
    /// `None` when the anima is not running, when the scheduler loop has stopped.
    pub async fn trigger(&self, anima: &str) -> Option<()> {
        let rt = self.anima(anima)?;
        if rt.trigger_heartbeat().await {
            Some(())
        } else {
            None
        }
    }

    /// Wake the inbox loop for `anima`. Returns whether the anima exists.
    pub fn wake_inbox(&self, anima: &str) -> bool {
        if let Some(rt) = self.anima(anima) {
            rt.inbox_wake.notify_one();
            true
        } else {
            false
        }
    }

    /// Wake the task loop for `anima`. Returns whether the anima exists.
    pub fn wake_tasks(&self, anima: &str) -> bool {
        if let Some(rt) = self.anima(anima) {
            rt.task_wake.notify_one();
            true
        } else {
            false
        }
    }

    /// Wake the goal loop for `anima`. Returns whether the anima exists.
    pub fn wake_goals(&self, anima: &str) -> bool {
        if let Some(rt) = self.anima(anima) {
            rt.goal_wake.notify_one();
            true
        } else {
            false
        }
    }

    /// Snapshot live inbox/task work and lock state for each anima.
    pub fn status(&self) -> RuntimeStatus {
        let animas = self
            .running()
            .iter()
            .map(|rt| {
                let (inbox_running, active_tasks) = rt.activity.snapshot();
                AnimaStatus {
                    anima: rt.anima().to_string(),
                    inbox_running,
                    active_tasks,
                    background_busy: rt.locks.background.try_lock().is_err(),
                }
            })
            .collect();
        RuntimeStatus {
            animas,
            shutting_down: self.inner.shutting_down.load(Ordering::SeqCst),
        }
    }

    /// Stop taking new work, wake the loops, and wait for running work/loops up to
    /// `background_task.shutdown_drain_seconds`. Reports work still active after that bound.
    pub async fn quiesce(&self) -> QuiesceReport {
        let drain = shutdown_drain_seconds(&self.inner.data_dir);
        let animas = self.running();
        for rt in &animas {
            rt.activity.clear_leftover();
        }
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        let mut controls = self.inner.controls.lock().await;
        // Signal every anima first, so they drain together, then wait for each.
        for (name, control) in controls.iter() {
            let _ = control.shutdown_tx.send(true);
            if let Some(rt) = animas.iter().find(|rt| rt.anima() == name) {
                rt.inbox_wake.notify_one();
                rt.task_wake.notify_one();
                rt.goal_wake.notify_one();
            }
        }
        let deadline = Instant::now() + drain;
        let mut timed_out = false;
        for rt in &animas {
            if let Some(control) = controls.get_mut(rt.anima())
                && drain_anima(rt, control, deadline).await
            {
                timed_out = true;
            }
        }
        drop(controls);

        let mut still_running = Vec::new();
        for rt in &animas {
            still_running.extend(rt.activity.leftover_labels());
            still_running.extend(rt.activity.running_labels(rt.anima()));
        }
        still_running.sort();
        still_running.dedup();
        let timed_out = timed_out || !still_running.is_empty();
        self.inner.quiesced.store(true, Ordering::SeqCst);
        QuiesceReport {
            timed_out,
            still_running,
        }
    }

    /// Quiesce (if not already), abort any loops left running after the drain bound, release
    /// all per-anima locks/pid files, and remove `DATA/server.pid`.
    pub async fn shutdown(&self) {
        if !self.inner.quiesced.load(Ordering::SeqCst) {
            let _ = self.quiesce().await;
        }
        {
            let mut controls = self.inner.controls.lock().await;
            for control in controls.values_mut() {
                if let Some(task) = control.bootstrap.take() {
                    task.abort();
                    let _ = task.await;
                }
                if !control.loops.is_empty() {
                    control.loops.abort_all();
                    while control.loops.join_next().await.is_some() {}
                }
            }
            self.inner.bootstrapping.write().unwrap().clear();
        }
        for rt in self.running() {
            rt.release_process_lock();
        }
        remove_server_pid_if_ours(&self.inner.data_dir);
    }

    /// The running anima `name`, if any.
    pub fn anima(&self, name: &str) -> Option<Arc<AnimaRuntime>> {
        self.inner.animas.read().unwrap().get(name).cloned()
    }

    /// Names of the running animas, sorted.
    pub fn running_animas(&self) -> Vec<String> {
        self.inner.animas.read().unwrap().keys().cloned().collect()
    }

    fn running(&self) -> Vec<Arc<AnimaRuntime>> {
        self.inner
            .animas
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    /// Start one anima (v1 `ProcessSupervisor.start_anima`): take its lock, run the startup
    /// repairs, spawn its loops. Refused once the server is shutting down.
    pub async fn start_anima(&self, name: &str) -> Result<AnimaStart> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            bail!("server is shutting down");
        }
        let mut controls = self.inner.controls.lock().await;
        if controls.contains_key(name) {
            return Ok(AnimaStart::AlreadyRunning);
        }
        let lock = AnimaProcessLock::acquire(&self.inner.data_dir, name)
            .map_err(|err| anyhow!("cannot lock anima {name}: {err}"))?;
        let (rt, mut control) = spawn_anima(&self.inner.data_dir, &self.inner.opts, name, lock);
        self.inner
            .animas
            .write()
            .unwrap()
            .insert(name.to_string(), rt);
        self.reload_bootstrap_retries();
        if let Some(task) = self.maybe_spawn_bootstrap(name) {
            control.bootstrap = Some(task);
        }
        controls.insert(name.to_string(), control);
        Ok(AnimaStart::Started)
    }

    /// Stop one anima (v1 `ProcessSupervisor.stop_anima`: quiesce, then shutdown): stop taking
    /// work, wait for its loops up to `background_task.shutdown_drain_seconds`, abort what is
    /// left, release its lock. `None` when it was not running.
    pub async fn stop_anima(&self, name: &str) -> Option<QuiesceReport> {
        let mut controls = self.inner.controls.lock().await;
        let mut control = controls.remove(name)?;
        self.inner.bootstrapping.write().unwrap().remove(name);
        if let Some(task) = control.bootstrap.take() {
            task.abort();
            let _ = task.await;
        }
        let rt = self.inner.animas.write().unwrap().remove(name)?;
        rt.activity.clear_leftover();
        let deadline = Instant::now() + shutdown_drain_seconds(&self.inner.data_dir);
        let mut timed_out = drain_anima(&rt, &mut control, deadline).await;
        if !control.loops.is_empty() {
            control.loops.abort_all();
            while control.loops.join_next().await.is_some() {}
        }
        let mut still_running = rt.activity.leftover_labels();
        still_running.extend(rt.activity.running_labels(rt.anima()));
        still_running.sort();
        still_running.dedup();
        timed_out = timed_out || !still_running.is_empty();
        rt.release_process_lock();
        Some(QuiesceReport {
            timed_out,
            still_running,
        })
    }

    /// Stop then start one anima (v1 `restart_anima`).
    pub async fn restart_anima(&self, name: &str) -> Result<AnimaStart> {
        let _ = self.stop_anima(name).await;
        self.start_anima(name).await
    }
}

fn held_anima_lock(data_dir: &Path) -> Result<Option<String>> {
    let dir = AnimaProcessLock::lock_dir(data_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("lock") {
            continue;
        }
        let Some(anima) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(Some(anima.to_string())),
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("lock {}", path.display()));
            }
        }
    }
    Ok(None)
}

/// v1 `runner.py:209-231`: if the newest heartbeat activity is `heartbeat_start` without its
/// terminal `heartbeat_end`, append the interrupted end marker.
fn repair_interrupted_heartbeat(anima_dir: &Path, clock: Option<&LaneClock>) {
    let logger = match clock {
        Some(clock) => ActivityLogger::with_clock_arc(anima_dir, Arc::clone(clock)),
        None => ActivityLogger::new(anima_dir),
    };
    let types = vec!["heartbeat_start".to_string(), "heartbeat_end".to_string()];
    let page = logger.recent_page(0, Some(24.0), 1, 0, Some(&types), None);
    let Some(last) = page.entries.first() else {
        return;
    };
    if last.r#type != "heartbeat_start" {
        return;
    }
    let mut meta = Map::new();
    meta.insert(
        "status".to_string(),
        Value::String("interrupted".to_string()),
    );
    meta.insert(
        "reason".to_string(),
        Value::String("no terminal event (restart?)".to_string()),
    );
    let _ = logger.log(
        "heartbeat_end",
        ActivityFields {
            summary: "Heartbeat interrupted".to_string(),
            meta,
            safe: true,
            ..Default::default()
        },
    );
}

/// v1 `runner.py:405-585`: recover and confirm orphaned streaming journals.
fn recover_anima_journal(anima_dir: &Path) {
    if let Err(err) = recover_orphans(anima_dir) {
        eprintln!(
            "Orphan streaming journal recovery failed for {}: {err}",
            anima_dir.display()
        );
    }
}

/// v1 `atomic_io.py:188-199`: remove `.*.tmp` files in the anima's state/knowledge dirs.
fn cleanup_tmp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') && name.ends_with(".tmp") && path.is_file() {
            let _ = fs::remove_file(path);
        }
    }
}

fn remove_server_pid_if_ours(data_dir: &Path) {
    let own = i32::try_from(std::process::id()).ok();
    if read_server_pid(data_dir) == own {
        let _ = fs::remove_file(data_dir.join("server.pid"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::board::queue::TaskQueueManager;
    use crate::rt::board::store::Board;
    use crate::rt::board::util::task_database_path;
    use crate::rt::runtime::cycle::{CycleResult, CycleSpec};
    use crate::rt::runtime::lanes::testing::{fixed_clock, lane_data};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::sync::Notify;

    fn configure_data(data_dir: &Path, drain_seconds: f64, worker_pool_size: u32) {
        let path = data_dir.join("config.json");
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("config")).expect("config json");
        value["background_task"] = json!({
            "enabled": true,
            "shutdown_drain_seconds": drain_seconds,
            "worker_pool_size": worker_pool_size,
        });
        value["inbox"] = json!({
            "inbox_quiet_seconds": 0.0,
            "inbox_quiet_max_wait_seconds": 0.0,
        });
        fs::write(
            &path,
            serde_json::to_string_pretty(&value).expect("config json"),
        )
        .expect("write config");
    }

    fn ok_cycle() -> RunCycleFn {
        Arc::new(|spec| {
            Box::pin(async move {
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        })
    }

    fn options(ctx: &LaneCtx, run: RunCycleFn) -> RuntimeOptions {
        RuntimeOptions {
            internal_auth: None,
            run_cycle: Some(run),
            clock: Some(ctx.clock.clone()),
            chat_deps: None,
        }
    }

    fn write_inbox_message(data_dir: &Path) {
        let dir = data_dir.join("shared/inbox/hina");
        fs::create_dir_all(&dir).expect("inbox dir");
        let message = json!({
            "id": "20261220_010000_000001",
            "thread_id": "thr-hina-1",
            "reply_to": "",
            "from_person": "mika",
            "to_person": "hina",
            "type": "message",
            "content": "hello from the inbox",
            "attachments": [],
            "intent": "report",
            "timestamp": "2026-12-20T10:00:00+09:00",
            "source": "human",
            "source_message_id": "",
            "external_user_id": "",
            "external_channel_id": "",
            "external_thread_ts": "",
            "origin_chain": [],
            "meta": {}
        });
        fs::write(
            dir.join("20261220_010000_000001.json"),
            serde_json::to_string_pretty(&message).expect("message json"),
        )
        .expect("write inbox message");
    }

    fn submit_llm_task(anima_dir: &Path, task_id: &str, title: &str) {
        let db_path = task_database_path(anima_dir);
        let board = Board::open_with(
            &db_path,
            false,
            fixed_clock("2026-12-20T10:00:00+09:00"),
            Arc::new(|| "test-token".to_string()),
        )
        .expect("board");
        let manager = TaskQueueManager::with_board(anima_dir, board);
        let payload = json!({
            "task_id": task_id,
            "title": title,
            "description": format!("Run {task_id}."),
            "task_type": "llm",
            "submitted_by": "human",
            "context": "Context body.",
            "reply_to": {"name": "hina"}
        });
        let map = payload.as_object().expect("payload object").clone();
        manager
            .submit(&map, "human", None, false)
            .expect("submit task");
    }

    async fn wait_until<F>(mut check: F)
    where
        F: FnMut() -> bool,
    {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if check() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("condition timed out");
    }

    #[tokio::test]
    async fn inbox_message_is_processed_after_wake_inbox() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let seen: Arc<StdMutex<Vec<CycleSpec>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen = Arc::clone(&seen_run);
            Box::pin(async move {
                let trigger = spec.trigger.clone();
                seen.lock().unwrap().push(spec);
                Ok(CycleResult {
                    trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        write_inbox_message(&data);
        assert!(handle.wake_inbox("hina"));
        wait_until(|| {
            seen.lock()
                .unwrap()
                .iter()
                .any(|spec| spec.trigger.starts_with("inbox:"))
        })
        .await;
        handle.shutdown().await;
    }

    /// v1's watcher rescans the inbox after its 45 s timeout, so a message whose wake was lost
    /// is still read.
    #[tokio::test(start_paused = true)]
    async fn inbox_message_without_a_wake_is_processed_on_the_recheck() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let seen: Arc<StdMutex<Vec<String>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen = Arc::clone(&seen_run);
            Box::pin(async move {
                seen.lock().unwrap().push(spec.trigger.clone());
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let inbox_ran = |seen: &StdMutex<Vec<String>>| {
            seen.lock()
                .unwrap()
                .iter()
                .any(|trigger| trigger.starts_with("inbox:"))
        };
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        // Let the startup check find the empty inbox, then drop a message in without a wake.
        tokio::time::sleep(Duration::from_millis(500)).await;
        write_inbox_message(&data);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !inbox_ran(&seen),
            "inbox ran without a wake or a recheck: {seen:?}"
        );

        tokio::time::advance(Duration::from_secs(46)).await;
        wait_until(|| inbox_ran(&seen)).await;
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn pending_task_runs_after_wake_tasks() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let seen: Arc<StdMutex<Vec<CycleSpec>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen = Arc::clone(&seen_run);
            Box::pin(async move {
                let trigger = spec.trigger.clone();
                seen.lock().unwrap().push(spec);
                Ok(CycleResult {
                    trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        submit_llm_task(&ctx.anima_dir, "task-one", "Task One");
        assert!(handle.wake_tasks("hina"));
        wait_until(|| {
            seen.lock()
                .unwrap()
                .iter()
                .any(|spec| spec.trigger == "task:task-one")
        })
        .await;
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn two_tasks_with_pool_size_one_run_one_after_another() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let seen: Arc<StdMutex<Vec<String>>> = Arc::default();
        let current = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let seen_run = Arc::clone(&seen);
        let current_run = Arc::clone(&current);
        let max_run = Arc::clone(&max_seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen = Arc::clone(&seen_run);
            let current = Arc::clone(&current_run);
            let max_seen = Arc::clone(&max_run);
            Box::pin(async move {
                let trigger = spec.trigger.clone();
                let active = current.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(active, Ordering::SeqCst);
                seen.lock().unwrap().push(trigger.clone());
                tokio::time::sleep(Duration::from_millis(50)).await;
                current.fetch_sub(1, Ordering::SeqCst);
                Ok(CycleResult {
                    trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        submit_llm_task(&ctx.anima_dir, "task-one", "Task One");
        submit_llm_task(&ctx.anima_dir, "task-two", "Task Two");
        assert!(handle.wake_tasks("hina"));
        wait_until(|| {
            let triggers = seen.lock().unwrap();
            triggers.iter().any(|t| t == "task:task-one")
                && triggers.iter().any(|t| t == "task:task-two")
        })
        .await;
        assert_eq!(max_seen.load(Ordering::SeqCst), 1);
        handle.shutdown().await;
    }

    /// v1 defers an inbox run only while `heartbeat_running` is set; each cron runs in its own
    /// task-runner process, so a cron never holds the inbox back (production 12/21: 133 inbox
    /// runs started inside a cron task).
    #[tokio::test]
    async fn inbox_waits_for_the_heartbeat_flag_but_not_for_a_cron_lock() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let seen: Arc<StdMutex<Vec<String>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen = Arc::clone(&seen_run);
            Box::pin(async move {
                seen.lock().unwrap().push(spec.trigger.clone());
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        let rt = handle
            .running()
            .into_iter()
            .find(|rt| rt.anima() == "hina")
            .expect("hina runtime");
        let inbox_ran = |seen: &StdMutex<Vec<String>>| {
            seen.lock()
                .unwrap()
                .iter()
                .any(|trigger| trigger.starts_with("inbox:"))
        };

        // A heartbeat holds the flag: the message stays unread.
        rt.heartbeat_running.store(true, Ordering::SeqCst);
        write_inbox_message(&data);
        assert!(handle.wake_inbox("hina"));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!inbox_ran(&seen), "inbox ran during a heartbeat: {seen:?}");

        // A cron run holds a background lock (here even the heartbeat's): the inbox still runs
        // once the heartbeat flag clears.
        let cron_lock = Arc::clone(&rt.locks.background).lock_owned().await;
        rt.heartbeat_running.store(false, Ordering::SeqCst);
        wait_until(|| inbox_ran(&seen)).await;
        drop(cron_lock);
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn start_refuses_when_a_second_start_holds_the_lock() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let opts = options(&ctx, ok_cycle());
        let first = Runtime::start(&data, opts.clone()).expect("first start");
        let err = match Runtime::start(&data, opts) {
            Ok(_) => panic!("second start on the same DATA should fail"),
            Err(err) => err,
        };
        assert!(
            format!("{err:#}").contains("hina"),
            "error should name the held anima: {err:#}"
        );
        first.shutdown().await;
    }

    #[tokio::test]
    async fn quiesce_waits_for_a_running_fake_cycle() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 5.0, 1);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_run = Arc::clone(&started);
        let release_run = Arc::clone(&release);
        let run: RunCycleFn = Arc::new(move |spec| {
            let started = Arc::clone(&started_run);
            let release = Arc::clone(&release_run);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        write_inbox_message(&data);
        assert!(handle.wake_inbox("hina"));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("fake cycle started");

        let quiesce_handle = handle.clone();
        let quiesce_task = tokio::spawn(async move { quiesce_handle.quiesce().await });
        wait_until(|| handle.status().shutting_down).await;
        assert!(
            !quiesce_task.is_finished(),
            "quiesce returned before cycle ended"
        );
        release.notify_one();
        let report = tokio::time::timeout(Duration::from_secs(5), quiesce_task)
            .await
            .expect("quiesce returned")
            .expect("quiesce task");
        assert!(!report.timed_out, "report: {report:?}");
        assert!(report.still_running.is_empty(), "report: {report:?}");
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn quiesce_returns_within_drain_bound_when_cycle_does_not_finish() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 0.1, 1);
        let started = Arc::new(Notify::new());
        let started_run = Arc::clone(&started);
        let run: RunCycleFn = Arc::new(move |spec| {
            let started = Arc::clone(&started_run);
            Box::pin(async move {
                started.notify_one();
                std::future::pending::<()>().await;
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        write_inbox_message(&data);
        assert!(handle.wake_inbox("hina"));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("fake cycle started");

        let report = tokio::time::timeout(Duration::from_secs(5), handle.quiesce())
            .await
            .expect("quiesce returned within timeout");
        assert!(report.timed_out, "report: {report:?}");
        assert!(
            report
                .still_running
                .iter()
                .any(|label| label == "hina:inbox"),
            "report: {report:?}"
        );
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_removes_pid_files() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        configure_data(&data, 1.0, 1);
        let opts = options(&ctx, ok_cycle());
        let handle = Runtime::start(&data, opts.clone()).expect("start runtime");
        let anima_pid = data.join("run/animas/hina.pid");
        let server_pid = data.join("server.pid");
        assert!(anima_pid.exists());
        assert!(server_pid.exists());

        handle.shutdown().await;
        assert!(!anima_pid.exists());
        assert!(!server_pid.exists());

        let restarted = Runtime::start(&data, opts).expect("restart after shutdown");
        restarted.shutdown().await;
    }
    fn bootstrap_event_statuses(data_dir: &Path, name: &str) -> Vec<String> {
        let dir = data_dir.join("run/events").join(name);
        let mut statuses = Vec::new();
        let Ok(entries) = fs::read_dir(&dir) else {
            return statuses;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("event").and_then(Value::as_str) == Some("anima.bootstrap")
                && let Some(status) = value["data"]["status"].as_str()
            {
                statuses.push(status.to_string());
            }
        }
        statuses
    }

    async fn run_bootstrap_start_case(
        files: &[(&str, &str)],
        state: Option<Value>,
        expected: bool,
    ) {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        let anima_dir = ctx.anima_dir.clone();
        configure_data(&data, 1.0, 1);
        for (name, contents) in files {
            fs::write(anima_dir.join(name), contents).expect("write bootstrap fixture");
        }
        if let Some(state) = state {
            fs::create_dir_all(anima_dir.join("state")).expect("state dir");
            fs::write(
                anima_dir.join("state/bootstrap_state.json"),
                state.to_string(),
            )
            .expect("write bootstrap state");
        }
        let seen: Arc<StdMutex<Vec<String>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let seen_run = Arc::clone(&seen_run);
            Box::pin(async move {
                let trigger = spec.trigger.clone();
                if trigger == "bootstrap" {
                    seen_run.lock().unwrap().push(trigger.clone());
                    let anima_dir = spec.anima_dir.clone();
                    fs::write(anima_dir.join("AGENTS.md"), "# agents\n").ok();
                    fs::remove_file(anima_dir.join("BOOTSTRAP.md")).ok();
                }
                Ok(CycleResult {
                    trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        if expected {
            wait_until(|| seen.lock().unwrap().iter().any(|t| t == "bootstrap")).await;
            wait_until(|| !handle.is_bootstrapping("hina")).await;
        } else {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                !seen.lock().unwrap().iter().any(|t| t == "bootstrap"),
                "unexpected bootstrap start for {files:?}"
            );
            assert!(!handle.is_bootstrapping("hina"));
        }
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn bootstrap_runs_for_background_and_resume_start_conditions() {
        run_bootstrap_start_case(
            &[
                ("IDENTITY.md", "# hina\n"),
                ("BOOTSTRAP.md", "# bootstrap\n"),
                ("character_sheet.md", "# sheet\n"),
            ],
            None,
            true,
        )
        .await;
        run_bootstrap_start_case(
            &[
                ("IDENTITY.md", "# hina\n"),
                ("BOOTSTRAP.md", "# bootstrap\n"),
                ("character_sheet.md", "# sheet\n"),
            ],
            Some(json!({
                "version": 1,
                "state": "running",
                "mode": "character_sheet",
                "reason": "background_bootstrap_running",
                "retry_count": 0,
            })),
            true,
        )
        .await;
        run_bootstrap_start_case(
            &[
                ("IDENTITY.md", "# hina\n"),
                ("BOOTSTRAP.md", "# bootstrap\n"),
            ],
            Some(json!({
                "version": 1,
                "state": "failed",
                "mode": "character_sheet",
                "reason": "bootstrap_failed",
                "retry_count": 1,
            })),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn bootstrap_skips_quiet_start_conditions() {
        run_bootstrap_start_case(&[("IDENTITY.md", "# hina\n")], None, false).await;
        run_bootstrap_start_case(
            &[
                ("IDENTITY.md", "# hina\n"),
                ("BOOTSTRAP.md", "# bootstrap\n"),
            ],
            None,
            false,
        )
        .await;
        run_bootstrap_start_case(
            &[
                ("IDENTITY.md", "# hina\n"),
                ("BOOTSTRAP.md", "# bootstrap\n"),
            ],
            Some(json!({
                "version": 1,
                "state": "running",
                "mode": "interactive",
                "reason": "background_bootstrap_running",
                "retry_count": 0,
            })),
            false,
        )
        .await;
        run_bootstrap_start_case(
            &[("IDENTITY.md", "# hina\n")],
            Some(json!({
                "version": 1,
                "state": "failed",
                "mode": "character_sheet",
                "reason": "bootstrap_failed",
                "retry_count": 1,
            })),
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn bootstrap_completion_marks_completed_and_emits_events() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        let anima_dir = ctx.anima_dir.clone();
        configure_data(&data, 1.0, 1);
        fs::write(anima_dir.join("BOOTSTRAP.md"), "# bootstrap\n").unwrap();
        fs::write(anima_dir.join("character_sheet.md"), "# sheet\n").unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_run = Arc::clone(&entered);
        let release_run = Arc::clone(&release);
        let seen: Arc<StdMutex<Vec<CycleSpec>>> = Arc::default();
        let seen_run = Arc::clone(&seen);
        let run: RunCycleFn = Arc::new(move |spec| {
            let entered_run = Arc::clone(&entered_run);
            let release_run = Arc::clone(&release_run);
            let seen_run = Arc::clone(&seen_run);
            Box::pin(async move {
                if spec.trigger == "bootstrap" {
                    seen_run.lock().unwrap().push(spec.clone());
                    entered_run.notify_one();
                    release_run.notified().await;
                    let anima_dir = spec.anima_dir.clone();
                    fs::write(anima_dir.join("AGENTS.md"), "# agents\n").unwrap();
                    fs::remove_file(anima_dir.join("BOOTSTRAP.md")).unwrap();
                }
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("bootstrap started");
        assert!(handle.is_bootstrapping("hina"));
        release.notify_one();
        wait_until(|| {
            !handle.is_bootstrapping("hina")
                && crate::rt::settings_store::get_bootstrap_status(&anima_dir)
                    .get("state")
                    .and_then(Value::as_str)
                    == Some("completed")
        })
        .await;
        assert!(!anima_dir.join("BOOTSTRAP.md").exists());
        assert!(anima_dir.join("AGENTS.md").exists());
        assert!(!anima_dir.join("character_sheet.md").exists());
        assert!(anima_dir.join("state/bootstrap_archive").is_dir());
        let statuses = bootstrap_event_statuses(&data, "hina");
        assert!(statuses.iter().any(|s| s == "started"), "{statuses:?}");
        assert!(statuses.iter().any(|s| s == "completed"), "{statuses:?}");
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].trigger, "bootstrap");
            assert_eq!(seen[0].thread_id, "default");
            assert!(seen[0].prompt.contains("BOOTSTRAP.md"));
        }
        let retries = fs::read_to_string(data.join("animas/.bootstrap_retries.json")).unwrap();
        assert!(!retries.contains("hina"), "{retries}");
        handle.shutdown().await;
    }

    #[tokio::test]
    async fn bootstrap_failure_marks_failed_and_persists_retry_count() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        let anima_dir = ctx.anima_dir.clone();
        configure_data(&data, 1.0, 1);
        fs::write(anima_dir.join("BOOTSTRAP.md"), "# bootstrap\n").unwrap();
        fs::write(anima_dir.join("character_sheet.md"), "# sheet\n").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_run = Arc::clone(&calls);
        let run: RunCycleFn = Arc::new(move |spec| {
            let calls_run = Arc::clone(&calls_run);
            Box::pin(async move {
                if spec.trigger == "bootstrap" {
                    calls_run.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("boom");
                }
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        wait_until(|| {
            bootstrap_event_statuses(&data, "hina")
                .iter()
                .any(|s| s == "failed")
                && !handle.is_bootstrapping("hina")
        })
        .await;
        let state = crate::rt::settings_store::get_bootstrap_status(&anima_dir);
        assert_eq!(state["state"], json!("failed"));
        assert_eq!(state["reason"], json!("bootstrap_failed"));
        assert_eq!(state["last_error"], json!("boom"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let retries: Value = serde_json::from_str(
            &fs::read_to_string(data.join("animas/.bootstrap_retries.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(retries["hina"], json!(1));
        handle.shutdown().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bootstrap_retry_limit_renames_bootstrap_and_skips_engine() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        let anima_dir = ctx.anima_dir.clone();
        configure_data(&data, 1.0, 1);
        fs::create_dir_all(data.join("animas")).unwrap();
        fs::write(
            data.join("animas/.bootstrap_retries.json"),
            json!({"hina": 3}).to_string(),
        )
        .unwrap();
        fs::write(anima_dir.join("BOOTSTRAP.md"), "# bootstrap\n").unwrap();
        fs::write(anima_dir.join("character_sheet.md"), "# sheet\n").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_run = Arc::clone(&calls);
        let run: RunCycleFn = Arc::new(move |spec| {
            let calls_run = Arc::clone(&calls_run);
            Box::pin(async move {
                if spec.trigger == "bootstrap" {
                    calls_run.fetch_add(1, Ordering::SeqCst);
                }
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        wait_until(|| {
            bootstrap_event_statuses(&data, "hina")
                .iter()
                .any(|s| s == "max_retries_exceeded")
        })
        .await;
        assert!(!handle.is_bootstrapping("hina"));
        assert!(anima_dir.join("BOOTSTRAP.md.failed").exists());
        assert!(!anima_dir.join("BOOTSTRAP.md").exists());
        let state: Value = serde_json::from_str(
            &fs::read_to_string(anima_dir.join("state/bootstrap_state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["state"], json!("failed"));
        assert_eq!(state["reason"], json!("max_retries_exceeded"));
        assert_eq!(state["last_error"], json!("max_retries_exceeded"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let retries: Value = serde_json::from_str(
            &fs::read_to_string(data.join("animas/.bootstrap_retries.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(retries["hina"], json!(3));
        handle.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_timeout_marks_failed_and_uses_retry_budget() {
        let (_tmp, ctx, _lane_seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        let data = ctx.data_dir.clone();
        let anima_dir = ctx.anima_dir.clone();
        configure_data(&data, 1.0, 1);
        fs::create_dir_all(data.join("animas")).unwrap();
        fs::write(
            data.join("animas/.bootstrap_retries.json"),
            json!({"hina": 2}).to_string(),
        )
        .unwrap();
        fs::write(anima_dir.join("BOOTSTRAP.md"), "# bootstrap\n").unwrap();
        fs::write(anima_dir.join("character_sheet.md"), "# sheet\n").unwrap();
        let entered = Arc::new(Notify::new());
        let entered_run = Arc::clone(&entered);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_run = Arc::clone(&calls);
        let run: RunCycleFn = Arc::new(move |spec| {
            let calls_run = Arc::clone(&calls_run);
            let entered_run = Arc::clone(&entered_run);
            Box::pin(async move {
                if spec.trigger == "bootstrap" {
                    calls_run.fetch_add(1, Ordering::SeqCst);
                    entered_run.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(CycleResult {
                    trigger: spec.trigger,
                    action: "responded".to_string(),
                    summary: "fake ok".to_string(),
                    ..Default::default()
                })
            })
        });
        let handle = Runtime::start(&data, options(&ctx, run)).expect("start runtime");
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("bootstrap started");
        assert!(handle.is_bootstrapping("hina"));
        tokio::time::advance(Duration::from_secs(600)).await;
        wait_until(|| {
            bootstrap_event_statuses(&data, "hina")
                .iter()
                .any(|s| s == "failed")
                && !handle.is_bootstrapping("hina")
        })
        .await;
        tokio::time::advance(Duration::from_secs(60)).await;
        wait_until(|| {
            bootstrap_event_statuses(&data, "hina")
                .iter()
                .any(|s| s == "max_retries_exceeded")
        })
        .await;
        let statuses = bootstrap_event_statuses(&data, "hina");
        assert!(statuses.iter().any(|s| s == "failed"), "{statuses:?}");
        assert!(
            statuses.iter().any(|s| s == "max_retries_exceeded"),
            "{statuses:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(anima_dir.join("BOOTSTRAP.md.failed").exists());
        let state: Value = serde_json::from_str(
            &fs::read_to_string(anima_dir.join("state/bootstrap_state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["state"], json!("failed"));
        assert_eq!(state["reason"], json!("max_retries_exceeded"));
        handle.shutdown().await;
    }
}
