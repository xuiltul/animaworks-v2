//! Per-anima inbox and task loops (L5b-2): v1 `core/runtime/inbox_rate_limiter.py`
//! `inbox_watcher_loop` and `core/tasks/pending_executor.py` `watcher_loop`.
//!
//! One pass of [`run_inbox_loop`], in order:
//! 1. observe `rt.heartbeat_running` (v1 `SchedulerManager.heartbeat_running`) and tell the
//!    rate limiter whether it is busy, or call `on_lock_released` when it became free. Cron
//!    runs do not set it (v1 runs them in their own task-runner processes);
//! 2. ask the limiter for the next due time; if due now, claim `heartbeat_running` (as v1's
//!    inbox run does), let `begin` claim the single-flight run, then
//!    `InboxLane::process_inbox_message` runs under `rt.locks.inbox` and `finish` records the
//!    outcome (success/action/reason -> provider-failure backoff or re-arm); the flag is
//!    released afterwards;
//! 3. otherwise wait for `rt.inbox_wake`, the next due time, or shutdown. While a heartbeat
//!    runs the wait is capped at the limiter's 2 s deferral recheck. A wait that runs out is a
//!    recheck: the next pass checks for unread messages as after a wake (v1's 45 s safety
//!    rescan). On shutdown the limiter is quiesced and the loop stops taking work.
//!
//! One pass of [`run_task_loop`], in order:
//! 1. `TaskLane::claim_pending` (on a blocking thread, like v1's `asyncio.to_thread`) recovers
//!    attempts whose runner died, delivers task wakeups, then claims up to the configured
//!    worker-pool size (v1 `pending_executor.py:506-534`);
//! 2. each claim is spawned through `TaskLane::execute`, with the task id tracked as active work;
//! 3. completed handles are pruned, then the loop waits for `rt.task_wake`, the v1 3 s poll
//!    interval, or shutdown. On shutdown it stops claiming and drains active executions for
//!    `background_task.shutdown_drain_seconds`, recording and aborting anything still running
//!    after that bound.

use super::anima::AnimaRuntime;
use crate::rt::config::{config_path, load_config};
use crate::rt::runtime::lanes::tasks::TaskLane;
use crate::rt::runtime::lanes::{InboxLane, InboxRateLimiter, InboxRunOutcome};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;

/// v1 `pending_executor._PENDING_WATCHER_POLL_INTERVAL` (seconds).
const TASK_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// v1 inbox deferred recheck delay while the anima background lock is held.
const BACKGROUND_BUSY_RECHECK: Duration = Duration::from_secs(2);

/// `background_task.shutdown_drain_seconds` from `DATA/config.json` (v1 default 600 s).
pub(crate) fn shutdown_drain_seconds(data_dir: &Path) -> Duration {
    let path = config_path(Some(data_dir));
    let seconds = match load_config(&path) {
        Ok(config) => config.background_task.shutdown_drain_seconds,
        Err(_) => 600.0,
    };
    if seconds.is_finite() && seconds > 0.0 {
        Duration::from_secs_f64(seconds)
    } else {
        Duration::ZERO
    }
}

pub async fn run_inbox_loop(rt: Arc<AnimaRuntime>) {
    let lane = InboxLane::new(rt.ctx.clone(), rt.locks.inbox.clone())
        .with_goal_wake(Arc::clone(&rt.goal_wake));
    let mut limiter = InboxRateLimiter::from_ctx(&rt.ctx);
    let mut shutdown = rt.shutdown.clone();
    let mut was_busy = false;

    while !rt.is_shutting_down() {
        let now = rt.ctx.now();
        // v1 defers the inbox only while `heartbeat_running` is set (`inbox_rate_limiter.py`
        // 193-196); a cron run never holds it back.
        let busy_now = rt.heartbeat_running.load(Ordering::SeqCst);
        if busy_now {
            limiter.set_anima_lock_busy(true);
            was_busy = true;
        } else if was_busy {
            limiter.on_lock_released(now);
            was_busy = false;
        }

        let Some(due) = limiter.next_due(now) else {
            // Only possible if the limiter was quiesced or a run is in flight (neither should
            // happen here); wait for wake/shutdown rather than spin.
            tokio::select! {
                _ = rt.inbox_wake.notified() => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || rt.is_shutting_down() {
                        break;
                    }
                }
            }
            continue;
        };
        if due <= now {
            // v1 holds `heartbeat_running` for the whole inbox run (199-218), so no heartbeat
            // starts meanwhile. A heartbeat that claimed it first defers this run.
            if rt
                .heartbeat_running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                limiter.set_anima_lock_busy(true);
                was_busy = true;
                tokio::select! {
                    _ = tokio::time::sleep(BACKGROUND_BUSY_RECHECK) => {}
                    changed = shutdown.changed() => {
                        if changed.is_err() || rt.is_shutting_down() {
                            break;
                        }
                    }
                }
                continue;
            }
            if limiter.begin(now) {
                let _running = rt.activity.inbox_started();
                let outcome = match lane.process_inbox_message().await {
                    Ok(result) => InboxRunOutcome {
                        success: true,
                        action: result.action,
                        reason: result.reason,
                    },
                    Err(err) => InboxRunOutcome {
                        success: false,
                        action: "error".to_string(),
                        reason: err.to_string(),
                    },
                };
                limiter.finish(&outcome, rt.ctx.now());
            }
            rt.heartbeat_running.store(false, Ordering::SeqCst);
            continue;
        }

        let mut wait = (due - now).to_std().unwrap_or(Duration::ZERO);
        if busy_now {
            wait = wait.min(BACKGROUND_BUSY_RECHECK);
        }
        tokio::select! {
            _ = rt.inbox_wake.notified() => {
                limiter.on_message(rt.ctx.now());
            }
            _ = tokio::time::sleep(wait) => {
                limiter.on_recheck(rt.ctx.now());
            }
            changed = shutdown.changed() => {
                if changed.is_err() || rt.is_shutting_down() {
                    break;
                }
            }
        }
    }
    limiter.quiesce();
}

pub async fn run_task_loop(rt: Arc<AnimaRuntime>) {
    let lane = match TaskLane::new(rt.ctx.clone()) {
        Ok(lane) => Arc::new(lane),
        Err(err) => {
            eprintln!("Task loop for {} failed to initialize: {err}", rt.anima());
            rt.shutdown_started().await;
            return;
        }
    };
    let mut active = JoinSet::new();
    let mut shutdown = rt.shutdown.clone();

    while !rt.is_shutting_down() {
        // v1 `_claim_canonical_pending_tasks` (pending_executor.py:506-534) recovers dead
        // attempts, delivers task wakeups, then claims, all off the event loop
        // (`asyncio.to_thread`). `claim_pending` does the same three steps on a blocking thread.
        let claim_lane = Arc::clone(&lane);
        let claimed = match tokio::task::spawn_blocking(move || claim_lane.claim_pending()).await {
            Ok(result) => result,
            Err(err) => Err(anyhow::anyhow!("task claim thread failed: {err}")),
        };
        match claimed {
            Ok(tasks) => {
                for task in tasks {
                    let task_id = task
                        .get("task_id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let guard = rt.activity.task_started(task_id.clone());
                    let lane = Arc::clone(&lane);
                    let anima = rt.anima().to_string();
                    active.spawn(async move {
                        let _guard = guard;
                        if let Err(err) = lane.execute(task).await {
                            eprintln!("Task {task_id} failed for {anima}: {err}");
                        }
                    });
                }
            }
            Err(err) => eprintln!("Task claim failed for {}: {err}", rt.anima()),
        }
        while active.try_join_next().is_some() {}

        tokio::select! {
            _ = rt.task_wake.notified() => {}
            _ = tokio::time::sleep(TASK_POLL_INTERVAL) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || rt.is_shutting_down() {
                    break;
                }
            }
        }
    }

    let drain = shutdown_drain_seconds(&rt.ctx.data_dir);
    let deadline = Instant::now() + drain;
    while !active.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, active.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    if !active.is_empty() {
        let labels: Vec<String> = rt
            .activity
            .active_task_labels()
            .into_iter()
            .map(|id| format!("{}:task:{id}", rt.anima()))
            .collect();
        rt.activity.record_leftover(labels);
        active.abort_all();
        while active.join_next().await.is_some() {}
    }
}
