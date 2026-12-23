//! One anima inside the Rust server: what v1's per-anima runner process holds
//! (`core/runtime/runner.py` AnimaRunner, `core/anima/digital_anima.py:116-131` locks).
//! The scheduler loop (`scheduler_loop.rs`) and the
//! inbox/task loops (`lane_loops.rs`) take an `Arc<AnimaRuntime>`; `handle.rs` creates them.

use super::process_lock::AnimaProcessLock;
use crate::rt::runtime::lanes::LaneCtx;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, Notify, watch};

/// Live inbox/task work for one anima, observed by `RuntimeHandle::status` and
/// `quiesce` while the loops own the actual futures.
#[derive(Default)]
pub struct AnimaActivity {
    inbox_running: AtomicBool,
    active_tasks: std::sync::Mutex<Vec<String>>,
    leftover: std::sync::Mutex<Vec<String>>,
}

/// Clears the inbox-running flag even if the loop task is aborted mid-cycle.
pub struct InboxRunGuard<'a> {
    activity: &'a AnimaActivity,
}

impl Drop for InboxRunGuard<'_> {
    fn drop(&mut self) {
        self.activity.inbox_running.store(false, Ordering::SeqCst);
    }
}

/// Removes a task id when its spawned execution finishes or is aborted.
pub struct TaskRunGuard {
    activity: Arc<AnimaActivity>,
    task_id: String,
}

impl Drop for TaskRunGuard {
    fn drop(&mut self) {
        let mut tasks = self.activity.active_tasks.lock().unwrap();
        if let Some(pos) = tasks.iter().position(|id| id == &self.task_id) {
            tasks.swap_remove(pos);
        }
    }
}

impl AnimaActivity {
    pub fn inbox_started(&self) -> InboxRunGuard<'_> {
        self.inbox_running.store(true, Ordering::SeqCst);
        InboxRunGuard { activity: self }
    }

    pub fn task_started(self: &Arc<Self>, task_id: impl Into<String>) -> TaskRunGuard {
        let task_id = task_id.into();
        self.active_tasks.lock().unwrap().push(task_id.clone());
        TaskRunGuard {
            activity: Arc::clone(self),
            task_id,
        }
    }

    pub fn snapshot(&self) -> (bool, Vec<String>) {
        let inbox_running = self.inbox_running.load(Ordering::SeqCst);
        let active_tasks = self.active_tasks.lock().unwrap().clone();
        (inbox_running, active_tasks)
    }

    pub fn running_labels(&self, anima: &str) -> Vec<String> {
        let mut labels = Vec::new();
        if self.inbox_running.load(Ordering::SeqCst) {
            labels.push(format!("{anima}:inbox"));
        }
        for task_id in self.active_tasks.lock().unwrap().iter() {
            labels.push(format!("{anima}:task:{task_id}"));
        }
        labels
    }

    pub fn active_task_labels(&self) -> Vec<String> {
        self.active_tasks.lock().unwrap().clone()
    }

    /// Remember tasks that outlived a loop's drain bound (before aborting them).
    pub fn record_leftover(&self, labels: Vec<String>) {
        if !labels.is_empty() {
            self.leftover.lock().unwrap().extend(labels);
        }
    }

    pub fn leftover_labels(&self) -> Vec<String> {
        self.leftover.lock().unwrap().clone()
    }

    pub fn clear_leftover(&self) {
        self.leftover.lock().unwrap().clear();
    }
}

/// v1 `DigitalAnima` locks. Chat's per-thread conversation locks live with the chat module.
#[derive(Clone, Default)]
pub struct AnimaLocks {
    /// `_inbox_lock`: one inbox run at a time.
    pub inbox: Arc<Mutex<()>>,
    /// `_background_lock` of the heartbeat. Each cron run (LLM cron or command-cron follow-up)
    /// takes a lock of its own, as every v1 cron runs in its own task-runner process with its
    /// own `_background_lock` (`task_runner_supervisor.py` `_run_isolated_job`).
    pub background: Arc<Mutex<()>>,
    /// `_agent_session_locks["chat"]`: chat turns, across threads.
    pub chat_session: Arc<Mutex<()>>,
    /// `_taskexec_session_lock`.
    pub taskexec_session: Arc<Mutex<()>>,
}

/// Per-anima state shared by its loops for the process lifetime.
pub struct AnimaRuntime {
    pub ctx: LaneCtx,
    pub locks: AnimaLocks,
    /// Nudge for the inbox loop (v1 inbox watcher / `on_message_sent` / lock released).
    pub inbox_wake: Arc<Notify>,
    /// Nudge for the task loop (v1 `PendingTaskExecutor.wake`, `register_wake`).
    pub task_wake: Arc<Notify>,
    /// `true` once shutdown started: loops stop taking new work.
    pub shutdown: watch::Receiver<bool>,
    /// Held for the process lifetime (`run/animas/<name>.lock` + `.pid`, v1 runner.py:180-208).
    pub process_lock: std::sync::Mutex<Option<AnimaProcessLock>>,
    /// Inbox/task work currently owned by this anima's loops.
    pub activity: Arc<AnimaActivity>,
    /// Chat state v1 keeps on the DigitalAnima (thread locks, interrupt flags, active
    /// conversations), sharing `locks.chat_session` (CY5a-2c).
    pub chat: Arc<crate::rt::runtime::chat::AnimaChat>,
    /// v1 `SchedulerManager.heartbeat_running`: set by a heartbeat (`scheduler_manager.py`
    /// 744-747) and by an inbox run (`inbox_rate_limiter.py` 193-199), so neither starts while
    /// the other runs. Cron runs do not set it, so they never hold back the inbox.
    pub heartbeat_running: Arc<std::sync::atomic::AtomicBool>,
    /// Manual heartbeat requests (`POST /api/animas/{name}/trigger`), answered when the
    /// scheduler has finished the (possibly skipped) heartbeat tick.
    heartbeat_trigger_tx: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
    heartbeat_trigger_rx: std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>>>,
    >,
}

impl AnimaRuntime {
    pub fn new(ctx: LaneCtx, shutdown: watch::Receiver<bool>, lock: AnimaProcessLock) -> Self {
        let (heartbeat_trigger_tx, heartbeat_trigger_rx) = tokio::sync::mpsc::unbounded_channel();
        let locks = AnimaLocks::default();
        let chat = Arc::new(
            crate::rt::runtime::chat::AnimaChat::new(Arc::clone(&locks.chat_session))
                .with_chat_limit(crate::rt::runtime::chat::resolve_chat_max_concurrency(
                    &ctx.anima_dir,
                    &ctx.data_dir,
                )),
        );
        Self {
            ctx,
            locks,
            chat,
            inbox_wake: Arc::new(Notify::new()),
            task_wake: Arc::new(Notify::new()),
            shutdown,
            process_lock: std::sync::Mutex::new(Some(lock)),
            activity: Arc::new(AnimaActivity::default()),
            heartbeat_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            heartbeat_trigger_tx,
            heartbeat_trigger_rx: std::sync::Mutex::new(Some(heartbeat_trigger_rx)),
        }
    }

    /// The scheduler loop takes the receiver once at startup.
    pub fn take_heartbeat_trigger_rx(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<()>>> {
        self.heartbeat_trigger_rx.lock().unwrap().take()
    }

    pub fn anima(&self) -> &str {
        &self.ctx.anima
    }

    /// Ask the scheduler loop to run `heartbeat_tick()` now and wait until that tick answers.
    pub async fn trigger_heartbeat(&self) -> bool {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.heartbeat_trigger_tx.send(tx).is_err() {
            return false;
        }
        rx.await.is_ok()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Wait until shutdown starts.
    pub async fn shutdown_started(&self) {
        let mut rx = self.shutdown.clone();
        while !*rx.borrow() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Release the runner lock and remove the pid file (v1 runner.py cleanup 1056-1123).
    pub fn release_process_lock(&self) {
        if let Some(lock) = self.process_lock.lock().unwrap().take() {
            lock.release();
        }
    }
}
