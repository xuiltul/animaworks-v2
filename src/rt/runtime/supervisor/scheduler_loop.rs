//! Per-anima scheduler loop (L5b-1): heartbeat and cron, v1
//! `core/runtime/scheduler_manager.py`.
//!
//! The loop is the Rust replacement for v1's APScheduler-backed
//! `SchedulerManager`: it owns the in-memory schedule state, decides when the
//! heartbeat and cron jobs are due, dispatches command crons through the
//! command-cron module (including the cron-v2 bridge), dispatches LLM crons and
//! heartbeats through the background lane, and reloads the schedule when
//! `cron.md`, `HEARTBEAT.md` or `config.json` changes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Timelike};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use super::anima::AnimaRuntime;
use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::assets::t;
use crate::rt::config::{Config, config_path, load_config};
use crate::rt::runtime::command_cron::{
    Bridge, CommandCronOptions, CronLogger, ExecuteOptions, execute_command, run_cron_task,
};
use crate::rt::runtime::lanes::background::{BackgroundLane, HeartbeatContext, LaneHooks};
use crate::rt::runtime::schedule::cron_state::{
    ActivitySyncState, CronJob, ScheduleState, check_schedule_freshness, finish_cron_occurrence,
    read_cron_config, record_cron_occurrence, record_schedule_mtimes, recover_interrupted_crons,
    reschedule_heartbeat, setup_activity_schedule, setup_cron_tasks, sync_activity_level,
};
use crate::rt::runtime::schedule::heartbeat::{
    HeartbeatRuntimeConfig, HeartbeatSetupOutcome, awaiting_initial_setup, heartbeat_due,
    read_per_anima_heartbeat_interval, setup_heartbeat,
};
use crate::rt::state::{atomic_write_json, format_iso};
use crate::rt::triggers::heartbeat::heartbeat_digest_command;
use crate::rt::triggers::inbox::Env;

const DIGEST_COMMAND_TASK_NAME: &str = "heartbeat_digest_command";
const DIGEST_COMMAND_TIMEOUT_SECONDS: u64 = 120;
const DIGEST_COMMAND_TIMEOUT_MESSAGE: &str = "timed out after 120s";

/// Runs the per-anima scheduler until shutdown starts. In-flight heartbeat and
/// cron work is awaited before returning.
pub async fn run_scheduler(rt: Arc<AnimaRuntime>) {
    let options = CommandCronOptions {
        clock: rt.ctx.clock.clone(),
        root_epoch: uuid::Uuid::new_v4().to_string(),
        followup_suppress_hours: None,
        ..CommandCronOptions::default()
    };
    run_scheduler_with_options(rt, options).await;
}

/// Same loop with caller-supplied command-cron options (tests inject a fake
/// bridge binary and a deterministic root epoch/clock).
pub(crate) async fn run_scheduler_with_options(rt: Arc<AnimaRuntime>, options: CommandCronOptions) {
    run_scheduler_inner(rt, options, None).await;
}

async fn run_scheduler_inner(
    rt: Arc<AnimaRuntime>,
    mut options: CommandCronOptions,
    max_sleep: Option<Duration>,
) {
    let anima_dir = rt.ctx.anima_dir.clone();
    let anima_name = rt.anima().to_string();
    let mut config = load_config(config_path(Some(&rt.ctx.data_dir))).unwrap_or_default();
    if options.followup_suppress_hours.is_none() {
        options.followup_suppress_hours =
            Some(config.heartbeat.cron_followup_repeat_suppress_hours);
    }
    options.clock = rt.ctx.clock.clone();
    if options.env.is_none() {
        options.env = Some(anima_cron_environment(&rt, &options.root_epoch));
    }

    let mut heartbeat_enabled = rt
        .ctx
        .model_config()
        .map(|model| model.heartbeat_enabled)
        .unwrap_or(true);

    let now = rt.ctx.now();
    let mut state = ScheduleState::running();
    state.last_schedule_level = Some(config.activity_level);

    let heartbeat_setup = setup_heartbeat(&anima_dir, &anima_name, &config, heartbeat_enabled);
    apply_heartbeat_setup(&mut state, heartbeat_setup);

    let raw_cron = read_cron_config(&anima_dir);
    let _ = setup_cron_tasks(&anima_dir, &anima_name, &raw_cron, now, &mut state);
    if let Some(activity) = setup_activity_schedule(&anima_name, &config, state.scheduler_present) {
        state.activity_job = Some(activity);
    }

    let mut heartbeat_runtime = build_heartbeat_runtime(&state, heartbeat_enabled, &config, false);

    // v1 `_setup`: mtimes are recorded after initial setup/recovery.
    let recovery = recover_interrupted_crons(&anima_dir, &anima_name, now, &mut state);
    state.mtimes = record_schedule_mtimes(&anima_dir);

    let hooks = LaneHooks {
        lock_released: {
            let rt = rt.clone();
            Arc::new(move || rt.inbox_wake.notify_one())
        },
        wake_tasks: {
            let rt = rt.clone();
            Arc::new(move || rt.task_wake.notify_one())
        },
    };
    let running: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(state.cron_running.clone()));
    let mut deps = TaskDeps {
        rt: rt.clone(),
        options,
        hooks,
        running,
    };
    let heartbeat_running = rt.heartbeat_running.clone();
    let mut trigger_rx = rt
        .take_heartbeat_trigger_rx()
        .expect("heartbeat trigger receiver");
    let mut pending_triggers: Vec<tokio::sync::oneshot::Sender<()>> = Vec::new();
    let mut handles: Vec<JoinHandle<()>> = Vec::new();

    // Recovery decisions with `rerun` were marked running/recorded by the L1
    // ledger helper; launch their tasks once, respecting shutdown.
    for decision in recovery {
        if decision.decision != "rerun" {
            continue;
        }
        let Some(task) = state
            .cron_jobs
            .iter()
            .find(|job| job.task.name == decision.task_name)
            .map(|job| job.task.clone())
        else {
            continue;
        };
        if rt.is_shutting_down() {
            break;
        }
        spawn_cron_task(&deps, task, true, &mut handles);
    }

    let mut config_mtime = file_mtime(&config_path(Some(&rt.ctx.data_dir)));
    let mut interval_watch = HeartbeatIntervalWatch::new(&anima_dir, &config);
    loop {
        if rt.is_shutting_down() {
            break;
        }

        handles.retain(|handle| !handle.is_finished());
        let now = rt.ctx.now();

        // Schedule files (`cron.md` / `HEARTBEAT.md`) freshness, as v1
        // `_check_schedule_freshness`.
        let freshness = check_schedule_freshness(
            &anima_dir,
            &anima_name,
            &config,
            heartbeat_enabled,
            now,
            &mut state,
        );
        if freshness.changed
            && let Some(reload) = freshness.reload
            && reload.error.is_none()
        {
            heartbeat_runtime = build_heartbeat_runtime(&state, heartbeat_enabled, &config, false);
        }

        // `config.json` changes: sync activity level (v1 activity-schedule poll)
        // and reschedule the heartbeat when its interval/enabled state changed.
        let current_config_mtime = file_mtime(&config_path(Some(&rt.ctx.data_dir)));
        if current_config_mtime != config_mtime {
            config_mtime = current_config_mtime;
            if let Ok(new_config) = load_config(config_path(Some(&rt.ctx.data_dir))) {
                let new_heartbeat_enabled = rt
                    .ctx
                    .model_config()
                    .map(|model| model.heartbeat_enabled)
                    .unwrap_or(true);
                let mut sync_state = ActivitySyncState {
                    last_schedule_level: state.last_schedule_level,
                };
                let sync =
                    sync_activity_level(&anima_name, new_config.activity_level, &mut sync_state);
                state.last_schedule_level = sync_state.last_schedule_level;
                let heartbeat_changed = new_heartbeat_enabled != heartbeat_enabled;
                // v1 `PUT /api/system/config/value` sends `reschedule_heartbeat` for the root
                // `heartbeat.interval_minutes` (config_routes.py 198-201).
                let interval_changed = interval_watch.config_changed(&anima_dir, &new_config);
                if sync.reschedule_heartbeat || heartbeat_changed || interval_changed {
                    let reschedule = reschedule_heartbeat(
                        &anima_dir,
                        &anima_name,
                        &new_config,
                        new_heartbeat_enabled,
                        &mut state,
                    );
                    if reschedule.applied {
                        heartbeat_runtime = build_heartbeat_runtime(
                            &state,
                            new_heartbeat_enabled,
                            &new_config,
                            false,
                        );
                    }
                } else if state.heartbeat_job.is_some() {
                    let first_check_done = heartbeat_runtime
                        .as_ref()
                        .map(|runtime| runtime.first_check_done)
                        .unwrap_or(false);
                    heartbeat_runtime = build_heartbeat_runtime(
                        &state,
                        new_heartbeat_enabled,
                        &new_config,
                        first_check_done,
                    );
                }
                config = new_config;
                heartbeat_enabled = new_heartbeat_enabled;
                deps.options.followup_suppress_hours =
                    Some(config.heartbeat.cron_followup_repeat_suppress_hours);
                if let Some(activity) =
                    setup_activity_schedule(&anima_name, &config, state.scheduler_present)
                {
                    state.activity_job = Some(activity);
                }
            }
        }

        // v1 `PUT /api/system/config/value` sends `reschedule_heartbeat` for a per-anima
        // `heartbeat_interval_minutes` status write (config_routes.py 204-209). Rust has no
        // push channel, so the loop watches `status.json` and reschedules when the base
        // interval it yields changed.
        if interval_watch.status_changed(&anima_dir, &config) {
            let reschedule = reschedule_heartbeat(
                &anima_dir,
                &anima_name,
                &config,
                heartbeat_enabled,
                &mut state,
            );
            if reschedule.applied {
                heartbeat_runtime =
                    build_heartbeat_runtime(&state, heartbeat_enabled, &config, false);
            }
        }

        // Manual `POST /api/animas/{name}/trigger` requests (v1 `heartbeat_tick(None)`):
        // apply the same gates as the scheduled path, run through the background lane, and
        // answer `{"status": "completed"}` once this tick has finished or skipped.
        while let Ok(reply) = trigger_rx.try_recv() {
            pending_triggers.push(reply);
        }
        if !pending_triggers.is_empty() {
            let replies = std::mem::take(&mut pending_triggers);
            let enabled = rt
                .ctx
                .model_config()
                .map(|model| model.heartbeat_enabled)
                .unwrap_or(true);
            let awaiting = awaiting_initial_setup(&anima_dir);
            // The flag is claimed last and atomically: the inbox loop claims it too.
            let can_run = state.accepting_work
                && enabled
                && !awaiting
                && !rt.is_shutting_down()
                && heartbeat_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
            if can_run {
                let mut replies = replies.into_iter();
                let completion = replies.next();
                for reply in replies {
                    let _ = reply.send(());
                }
                spawn_heartbeat(
                    &rt,
                    &deps,
                    &heartbeat_running,
                    &mut handles,
                    Some(json!({"kind": "manual"})),
                    completion,
                );
            } else {
                for reply in replies {
                    let _ = reply.send(());
                }
            }
        }

        // Heartbeat check (v1 `_heartbeat_check` / `heartbeat_tick`).
        if !rt.is_shutting_down()
            && state.heartbeat_job.is_some()
            && let Some(runtime_config) = heartbeat_runtime.as_mut()
        {
            let decision = heartbeat_due(&anima_dir, runtime_config, now);
            if decision.should_run
                && !rt.is_shutting_down()
                && heartbeat_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                spawn_heartbeat(
                    &rt,
                    &deps,
                    &heartbeat_running,
                    &mut handles,
                    decision.wake.clone(),
                    None,
                );
            }
        }

        // Cron due jobs. APScheduler updates `next_run_time` even when a
        // callback returns early, so advance it before skip checks.
        let awaiting = awaiting_initial_setup(&anima_dir);
        let mut job_index = 0usize;
        while job_index < state.cron_jobs.len() {
            if rt.is_shutting_down() {
                break;
            }
            let due = due_and_advance(&mut state.cron_jobs[job_index], now);
            let Some((task, within_grace)) = due else {
                job_index += 1;
                continue;
            };
            if !within_grace {
                log_cron_event(&rt, &task, "skipped", "missed");
                job_index += 1;
                continue;
            }
            if awaiting {
                job_index += 1;
                continue;
            }
            let already_running = {
                let running = deps.running.lock().unwrap();
                running.contains(&task.name)
            };
            if already_running {
                log_cron_event(&rt, &task, "skipped", "already running");
                job_index += 1;
                continue;
            }
            if rt.is_shutting_down() {
                break;
            }
            log_cron_event(&rt, &task, "fired", "");
            let _ = record_cron_occurrence(&anima_dir, &anima_name, &task.name, now, false);
            deps.running.lock().unwrap().insert(task.name.clone());
            if rt.is_shutting_down() {
                // Do not leave a running occurrence with no task.
                finish_cron_occurrence(&anima_dir, &anima_name, &task.name, rt.ctx.now());
                deps.running.lock().unwrap().remove(&task.name);
                break;
            }
            spawn_cron_task(&deps, task, false, &mut handles);
            job_index += 1;
        }

        if rt.is_shutting_down() {
            break;
        }

        let now = rt.ctx.now();
        let next_tick = next_minute_after(now);
        let mut sleep_for = (next_tick - now)
            .to_std()
            .ok()
            .filter(|duration| !duration.is_zero())
            .unwrap_or_else(|| Duration::from_millis(1));
        if let Some(cap) = max_sleep {
            sleep_for = sleep_for.min(cap);
        }
        let mut arrived = None;
        tokio::select! {
            _ = tokio::time::sleep(sleep_for) => {}
            _ = rt.shutdown_started() => break,
            reply = trigger_rx.recv() => arrived = reply,
        }
        if let Some(reply) = arrived {
            pending_triggers.push(reply);
        }
    }

    for handle in handles {
        let _ = handle.await;
    }
}

fn apply_heartbeat_setup(state: &mut ScheduleState, setup: HeartbeatSetupOutcome) {
    match setup {
        HeartbeatSetupOutcome::Registered(heartbeat) => {
            state.heartbeat_job = Some(heartbeat);
        }
        HeartbeatSetupOutcome::Disabled { .. } => {
            state.heartbeat_job = None;
        }
        HeartbeatSetupOutcome::NoHeartbeatContent { .. } => {
            state.heartbeat_job = None;
        }
    }
}

fn build_heartbeat_runtime(
    state: &ScheduleState,
    heartbeat_enabled: bool,
    config: &Config,
    first_check_done: bool,
) -> Option<HeartbeatRuntimeConfig> {
    let heartbeat = state.heartbeat_job.as_ref()?;
    Some(HeartbeatRuntimeConfig {
        heartbeat_enabled,
        accepting_work: state.accepting_work,
        effective_interval: heartbeat.effective_interval,
        active_start: heartbeat.active_start,
        active_end: heartbeat.active_end,
        first_check_offset: heartbeat.first_check_offset,
        first_check_done,
        min_next_wake_minutes: config.heartbeat.min_next_wake_minutes,
    })
}

#[derive(Clone)]
struct TaskDeps {
    rt: Arc<AnimaRuntime>,
    options: CommandCronOptions,
    hooks: LaneHooks,
    running: Arc<Mutex<BTreeSet<String>>>,
}

fn spawn_heartbeat(
    rt: &Arc<AnimaRuntime>,
    deps: &TaskDeps,
    heartbeat_running: &Arc<AtomicBool>,
    handles: &mut Vec<JoinHandle<()>>,
    wake: Option<Value>,
    completion: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let task_rt = rt.clone();
    let task_deps = deps.clone();
    let flag = heartbeat_running.clone();
    handles.push(tokio::spawn(async move {
        let digest = run_digest_command(&task_rt, &task_deps.options).await;
        let lane = BackgroundLane::new(
            task_rt.ctx.clone(),
            task_rt.locks.background.clone(),
            task_deps.hooks.clone(),
        );
        let _ = lane
            .run_heartbeat(HeartbeatContext {
                wake,
                digest_command: digest,
            })
            .await;
        flag.store(false, Ordering::SeqCst);
        if let Some(reply) = completion {
            let _ = reply.send(());
        }
    }));
}

fn spawn_cron_task(
    deps: &TaskDeps,
    task: crate::rt::runtime::command_cron::CronTask,
    rerun: bool,
    handles: &mut Vec<JoinHandle<()>>,
) {
    let deps = deps.clone();
    handles.push(tokio::spawn(async move {
        execute_cron_task(deps, task, rerun).await;
    }));
}

fn is_command_task(task: &crate::rt::runtime::command_cron::CronTask) -> bool {
    // v1: `task.type == "command" and (task.command or not task.tool)`.
    let has_command = task
        .command
        .as_deref()
        .is_some_and(|command| !command.is_empty());
    task.r#type == "command" && (has_command || task.tool.is_none())
}

fn cycle_success(result: &crate::rt::runtime::cycle::CycleResult) -> bool {
    // v1 task_runner: `success = result.action not in {"error", "cancelled", "failed"}`.
    !matches!(result.action.as_str(), "error" | "cancelled" | "failed")
}

fn log_cron_event(
    rt: &AnimaRuntime,
    task: &crate::rt::runtime::command_cron::CronTask,
    event: &str,
    reason: &str,
) {
    let logger = CronLogger::with_clock_arc(&rt.ctx.anima_dir, rt.ctx.clock.clone());
    let _ = logger.append_cron_event(&task.name, event, reason, &task.schedule);
}

fn log_llm_cron_rerun(rt: &AnimaRuntime, task: &crate::rt::runtime::command_cron::CronTask) {
    let logger = ActivityLogger::with_clock_arc(&rt.ctx.anima_dir, rt.ctx.clock.clone());
    let mut meta = Map::new();
    meta.insert("task_name".into(), json!(task.name));
    meta.insert("rerun".into(), json!(true));
    let fields = ActivityFields {
        summary: t("activity.cron_rerun", &[("task_name", &task.name)]),
        ctx: Some(format!("cron:{}", task.name)),
        meta,
        ..ActivityFields::default()
    };
    let _ = logger.log("cron_rerun", fields);
}

async fn execute_cron_task(
    deps: TaskDeps,
    task: crate::rt::runtime::command_cron::CronTask,
    rerun: bool,
) {
    let rt = deps.rt.clone();
    let anima_dir = rt.ctx.anima_dir.clone();
    let anima_name = rt.anima().to_string();

    if is_command_task(&task) {
        match run_cron_task(&anima_dir, &task, rerun, &deps.options).await {
            Ok(outcome) => {
                let mut success = outcome.success;
                if let Some(followup) = outcome.followup {
                    // v1 runs the follow-up in its own task-runner process with its own
                    // `_background_lock`: it never waits for the heartbeat or the inbox.
                    let lane = BackgroundLane::new(
                        rt.ctx.clone(),
                        Arc::new(tokio::sync::Mutex::new(())),
                        deps.hooks.clone(),
                    );
                    let followup_result = lane
                        .run_cron_task(
                            &followup.task.name,
                            &followup.task.description,
                            Some(followup.command_output),
                            followup.task.skills.clone(),
                        )
                        .await;
                    let followup_success =
                        followup_result.as_ref().map(cycle_success).unwrap_or(false);
                    if let Some(pending) = outcome.pending {
                        pending.complete(followup_success).await;
                    } else if !(success && followup_success) {
                        log_cron_event(&rt, &task, "failed", "execution failed");
                    }
                    success = success && followup_success;
                }
                let _ = success;
            }
            Err(_) => {
                log_cron_event(&rt, &task, "failed", "execution failed");
            }
        }
    } else {
        // LLM cron, with the same v1 bridge reserve/finish wrapper as command
        // crons (bridge exec is only used for commands).
        let bridge =
            deps.options.bridge_binary.as_deref().and_then(|binary| {
                Bridge::for_owner(&anima_dir, binary, deps.options.bridge_timeout)
            });
        let mut claim: Option<String> = None;
        if let Some(bridge) = &bridge {
            if rerun {
                log_cron_event(
                    &rt,
                    &task,
                    "skipped",
                    "interrupted dispatch requires reconciliation",
                );
                log_cron_event(&rt, &task, "failed", "execution failed");
                finish_cron_occurrence(&anima_dir, &anima_name, &task.name, rt.ctx.now());
                deps.running.lock().unwrap().remove(&task.name);
                return;
            }
            match bridge.reserve(&task).await {
                Ok(receipt) if receipt == "duplicate" => {
                    log_cron_event(&rt, &task, "skipped", "duplicate scheduled minute");
                    finish_cron_occurrence(&anima_dir, &anima_name, &task.name, rt.ctx.now());
                    deps.running.lock().unwrap().remove(&task.name);
                    return;
                }
                Ok(receipt) => claim = Some(receipt),
                Err(_) => {
                    log_cron_event(&rt, &task, "failed", "execution failed");
                    finish_cron_occurrence(&anima_dir, &anima_name, &task.name, rt.ctx.now());
                    deps.running.lock().unwrap().remove(&task.name);
                    return;
                }
            }
        }
        if rerun {
            log_llm_cron_rerun(&rt, &task);
        }
        // Own lock: v1 runs each LLM cron in its own task-runner process (see above).
        let lane = BackgroundLane::new(
            rt.ctx.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            deps.hooks.clone(),
        );
        let result = lane
            .run_cron_task(&task.name, &task.description, None, task.skills.clone())
            .await;
        let success = result.as_ref().map(cycle_success).unwrap_or(false);
        if let Some((bridge, claim)) = bridge.zip(claim) {
            let _ = bridge.finish(&claim, success, false).await;
        }
        if !success {
            log_cron_event(&rt, &task, "failed", "execution failed");
        }
    }

    finish_cron_occurrence(&anima_dir, &anima_name, &task.name, rt.ctx.now());
    deps.running.lock().unwrap().remove(&task.name);
}

/// The env every command cron and digest command child gets. v1 runs them inside the anima's
/// runner, whose env is the server env plus the anima's own internal API token
/// (`server/supervisor/process_handle.py:166-167`), so the tools they start can call the server.
fn anima_cron_environment(rt: &AnimaRuntime, root_epoch: &str) -> BTreeMap<String, String> {
    let mut base: BTreeMap<String, String> = std::env::vars().collect();
    base.extend(rt.ctx.child_env());
    crate::rt::runtime::command_cron::exec::build_cron_environment_from(
        &rt.ctx.anima_dir,
        root_epoch,
        &base,
    )
}

async fn run_digest_command(rt: &AnimaRuntime, options: &CommandCronOptions) -> Option<Value> {
    let env = Env {
        data_dir: &rt.ctx.data_dir,
        anima_dir: &rt.ctx.anima_dir,
        now: rt.ctx.now(),
    };
    let command = heartbeat_digest_command(&env).ok().flatten()?;
    let execute_options = ExecuteOptions {
        timeout: Duration::from_secs(600),
        clock: options.clock.clone(),
        env: Some(
            options
                .env
                .clone()
                .unwrap_or_else(|| anima_cron_environment(rt, &options.root_epoch)),
        ),
        dispatcher: None,
        serialize: false,
        background_lock: None,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(DIGEST_COMMAND_TIMEOUT_SECONDS),
        execute_command(
            &rt.ctx.anima_dir,
            DIGEST_COMMAND_TASK_NAME,
            Some(&command),
            None,
            None,
            &execute_options,
        ),
    )
    .await;
    let (exit_code, stdout, stderr) = match result {
        Ok(Ok(result)) => (result.exit_code, result.stdout, result.stderr),
        Ok(Err(_)) => (1, String::new(), String::new()),
        Err(_) => (
            124,
            String::new(),
            DIGEST_COMMAND_TIMEOUT_MESSAGE.to_string(),
        ),
    };
    Some(build_digest_value(
        &rt.ctx.anima_dir,
        &command,
        exit_code,
        &stdout,
        &stderr,
        rt.ctx.now(),
    ))
}

fn build_digest_value(
    anima_dir: &Path,
    command: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    checked_at: DateTime<FixedOffset>,
) -> Value {
    let output = stdout.trim().to_string();
    let digest = format!(
        "{:x}",
        Sha256::digest(format!("{exit_code}\n{output}").as_bytes())
    );
    let state_path = anima_dir
        .join("state")
        .join("heartbeat_digest_command.json");
    let previous = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let checked_at_iso = format_iso(&checked_at);
    let changed = previous.get("sha256").and_then(Value::as_str) != Some(digest.as_str())
        || previous.get("command").and_then(Value::as_str) != Some(command);
    let since = if changed {
        checked_at_iso.clone()
    } else {
        previous
            .get("since")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| checked_at_iso.clone())
    };
    let _ = atomic_write_json(
        &state_path,
        &json!({
            "command": command,
            "sha256": digest,
            "checked_at": checked_at_iso,
            "since": since,
        }),
    );
    let stderr: String = stderr.trim().chars().take(300).collect();
    json!({
        "command": command,
        "exit_code": exit_code,
        "output": output,
        "stderr": stderr,
        "changed": changed,
        "checked_at": checked_at_iso,
        "unchanged_since": since,
    })
}

/// Returns the task and whether its scheduled time is within misfire grace
/// after advancing `next_run_time` to the next future fire time.
fn due_and_advance(
    job: &mut CronJob,
    now: DateTime<FixedOffset>,
) -> Option<(crate::rt::runtime::command_cron::CronTask, bool)> {
    let scheduled = job.next_run_time?;
    if scheduled > now {
        return None;
    }
    let within_grace = now <= scheduled + chrono::Duration::seconds(job.misfire_grace_time);
    let mut next = job.trigger.next_fire_time(Some(scheduled), now);
    let mut guard = 0usize;
    while let Some(candidate) = next {
        if candidate > now {
            break;
        }
        next = job.trigger.next_fire_time(Some(candidate), now);
        guard += 1;
        if guard > 10_000 {
            break;
        }
    }
    job.next_run_time = next;
    Some((job.task.clone(), within_grace))
}

/// The base heartbeat interval in effect (`status.json` `heartbeat_interval_minutes`, else
/// the root `heartbeat.interval_minutes`) and the `status.json` mtime last seen.
struct HeartbeatIntervalWatch {
    base_interval: i64,
    status_mtime: f64,
}

impl HeartbeatIntervalWatch {
    fn new(anima_dir: &Path, config: &Config) -> Self {
        Self {
            base_interval: read_per_anima_heartbeat_interval(anima_dir, config),
            status_mtime: file_mtime(&anima_dir.join("status.json")),
        }
    }

    /// After a `config.json` reload: did the base interval change?
    fn config_changed(&mut self, anima_dir: &Path, config: &Config) -> bool {
        self.status_mtime = file_mtime(&anima_dir.join("status.json"));
        self.update(read_per_anima_heartbeat_interval(anima_dir, config))
    }

    /// On every tick: did `status.json` change and with it the base interval?
    fn status_changed(&mut self, anima_dir: &Path, config: &Config) -> bool {
        let mtime = file_mtime(&anima_dir.join("status.json"));
        if mtime == self.status_mtime {
            return false;
        }
        self.status_mtime = mtime;
        self.update(read_per_anima_heartbeat_interval(anima_dir, config))
    }

    fn update(&mut self, interval: i64) -> bool {
        let changed = interval != self.base_interval;
        self.base_interval = interval;
        changed
    }
}

fn file_mtime(path: &Path) -> f64 {
    if !path.is_file() {
        return 0.0;
    }
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| {
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs_f64())
        })
        .unwrap_or(0.0)
}

fn next_minute_after(now: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
    let nanos = now.timestamp_subsec_nanos();
    if now.second() == 0 && nanos == 0 {
        return now + chrono::Duration::minutes(1);
    }
    let seconds_to_add = if now.second() == 0 {
        60
    } else {
        60 - now.second() as i64
    };
    now + chrono::Duration::seconds(seconds_to_add) - chrono::Duration::nanoseconds(nanos as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::runtime::cycle::CycleSpec;
    use crate::rt::runtime::lanes::testing::{lane_data, recording_run_cycle};
    use crate::rt::runtime::lanes::{LaneClock, LaneCtx};
    use crate::rt::runtime::supervisor::process_lock::AnimaProcessLock;
    use std::os::unix::fs::PermissionsExt;
    use tokio::sync::watch;

    fn advancing_clock(base: &str) -> LaneClock {
        let base = DateTime::parse_from_rfc3339(base).expect("rfc3339");
        let start = tokio::time::Instant::now();
        Arc::new(move || {
            base + chrono::Duration::from_std(start.elapsed())
                .unwrap_or_else(|_| chrono::Duration::zero())
        })
    }

    fn runtime_from_ctx(ctx: LaneCtx) -> (Arc<AnimaRuntime>, watch::Sender<bool>) {
        let lock = AnimaProcessLock::acquire(&ctx.data_dir, &ctx.anima).expect("process lock");
        let (tx, rx) = watch::channel(false);
        (Arc::new(AnimaRuntime::new(ctx, rx, lock)), tx)
    }

    async fn wait_until<F: FnMut() -> bool>(mut condition: F) {
        // Scheduler ticks and command-cron bridge children can take seconds to start on a
        // loaded machine; this is a hang guard, not the thing under test.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if condition() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("condition timed out");
    }

    fn write_heartbeat(ctx: &LaneCtx, active_hours: Option<&str>) {
        let mut text = "# heartbeat\n\n## 目標\n- keep going\n".to_string();
        if let Some(hours) = active_hours {
            text.push_str(&format!("\n## 活動時間\n{hours}\n"));
        }
        std::fs::write(ctx.anima_dir.join("HEARTBEAT.md"), text).expect("HEARTBEAT.md");
    }

    fn write_cron(ctx: &LaneCtx, content: &str) {
        std::fs::write(ctx.anima_dir.join("cron.md"), content).expect("cron.md");
    }

    fn fake_cycle_ctx(ctx: &mut LaneCtx) -> Arc<Mutex<Vec<CycleSpec>>> {
        let (run, seen) = recording_run_cycle(|spec| {
            Ok(crate::rt::runtime::cycle::CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "ok".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        seen
    }

    fn occurrences(ctx: &LaneCtx) -> Map<String, Value> {
        crate::rt::runtime::schedule::cron_state::read_cron_occurrences(&ctx.anima_dir, &ctx.anima)
    }

    #[test]
    fn interval_watch_follows_status_and_root_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let anima_dir = tmp.path();
        let status = anima_dir.join("status.json");
        let mut config = Config::default();
        config.heartbeat.interval_minutes = 30;
        let mut watch = HeartbeatIntervalWatch::new(anima_dir, &config);
        assert_eq!(watch.base_interval, 30);
        assert!(!watch.status_changed(anima_dir, &config));

        let set_status = |text: &str, secs: u64| {
            std::fs::write(&status, text).unwrap();
            std::fs::File::open(&status)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        // A status write that does not touch the interval: no reschedule.
        set_status(r#"{"model": "x"}"#, 1_000);
        assert!(!watch.status_changed(anima_dir, &config));
        // The per-anima interval: reschedule once.
        set_status(r#"{"heartbeat_interval_minutes": 15}"#, 2_000);
        assert!(watch.status_changed(anima_dir, &config));
        assert_eq!(watch.base_interval, 15);
        assert!(!watch.status_changed(anima_dir, &config));
        // A root interval change is shadowed by the status value.
        config.heartbeat.interval_minutes = 45;
        assert!(!watch.config_changed(anima_dir, &config));
        // Removing the status value falls back to the root interval.
        set_status("{}", 3_000);
        assert!(watch.status_changed(anima_dir, &config));
        assert_eq!(watch.base_interval, 45);
        // A root change with no status value: reschedule.
        config.heartbeat.interval_minutes = 60;
        assert!(watch.config_changed(anima_dir, &config));
        assert_eq!(watch.base_interval, 60);
    }

    #[tokio::test]
    async fn heartbeat_fires_when_due_and_respects_active_hours() {
        // Inside active hours, first check is due immediately.
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        ctx.clock = advancing_clock("2026-12-20T10:00:00+09:00");
        write_heartbeat(&ctx, Some("09:00-18:00"));
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let handle = tokio::spawn(run_scheduler(rt.clone()));

        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        assert_eq!(seen.lock().unwrap()[0].trigger, "heartbeat");
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();

        // Outside active hours no heartbeat runs.
        let (_tmp2, mut ctx2, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        ctx2.clock = advancing_clock("2026-12-20T10:00:00+09:00");
        write_heartbeat(&ctx2, Some("11:00-12:00"));
        let seen2 = fake_cycle_ctx(&mut ctx2);
        let (rt2, shutdown_tx2) = runtime_from_ctx(ctx2.clone());
        let handle2 = tokio::spawn(run_scheduler(rt2.clone()));
        // Let setup and the first scheduler tick run, then stop.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = shutdown_tx2.send(true);
        handle2.await.unwrap();
        assert!(seen2.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn heartbeat_digest_command_runs_and_persists_state() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        std::fs::write(
            ctx.anima_dir.join("HEARTBEAT.md"),
            "# heartbeat\n\n## 目標\n- keep going\n\ndigest_command: echo digest-out\n",
        )
        .expect("HEARTBEAT.md");
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let handle = tokio::spawn(run_scheduler(rt.clone()));

        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        wait_until(|| {
            ctx.anima_dir
                .join("state")
                .join("heartbeat_digest_command.json")
                .exists()
        })
        .await;
        {
            let specs = seen.lock().unwrap();
            assert!(
                specs[0].prompt.contains("digest-out"),
                "heartbeat prompt should contain the digest output: {}",
                specs[0].prompt
            );
        }
        let state: Value = serde_json::from_str(
            &std::fs::read_to_string(
                ctx.anima_dir
                    .join("state")
                    .join("heartbeat_digest_command.json"),
            )
            .expect("digest state"),
        )
        .expect("digest json");
        assert_eq!(state["command"], "echo digest-out");
        let expected_sha = format!("{:x}", Sha256::digest("0\ndigest-out"));
        assert_eq!(state["sha256"], expected_sha);
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn editing_heartbeat_md_reloads_active_hours() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_heartbeat(&ctx, Some("11:00-12:00"));
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let options = CommandCronOptions {
            clock: ctx.clock.clone(),
            root_epoch: "test-epoch".into(),
            ..CommandCronOptions::default()
        };
        let handle = tokio::spawn(run_scheduler_inner(
            rt.clone(),
            options,
            Some(Duration::from_millis(10)),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(seen.lock().unwrap().is_empty());
        std::thread::sleep(Duration::from_millis(5));
        write_heartbeat(&ctx, Some("09:00-18:00"));
        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        assert_eq!(seen.lock().unwrap()[0].trigger, "heartbeat");
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn llm_cron_fires_once_at_its_minute_and_records_ledger() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_cron(
            &ctx,
            "## morning\nschedule: * * * * *\ntype: llm\ndescription: check things\n",
        );
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let handle = tokio::spawn(run_scheduler(rt.clone()));

        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        {
            let specs = seen.lock().unwrap();
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].trigger, "cron:morning");
        }
        wait_until(|| {
            occurrences(&ctx)
                .get("morning")
                .and_then(|row| row.get("status"))
                .and_then(Value::as_str)
                == Some("finished")
        })
        .await;
        assert_eq!(seen.lock().unwrap().len(), 1);
        let row = occurrences(&ctx).remove("morning").expect("ledger row");
        assert_eq!(row["status"], "finished");
        assert!(row.get("finished_at").is_some());
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn command_cron_child_gets_the_anima_internal_api_token() {
        // v1 runs command crons inside the anima's runner, whose env carries the anima's
        // ANIMAWORKS_INTERNAL_AUTH (server/supervisor/process_handle.py:166-167).
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        let auth = Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([3; 32]));
        let mut ctx = ctx.with_internal_auth(auth.clone());
        write_cron(
            &ctx,
            "## token-task\nschedule: * * * * *\ntype: command\ncommand: printf 'token=%s role=%s' \"$ANIMAWORKS_INTERNAL_AUTH\" \"$ANIMAWORKS_PROCESS_ROLE\"\ntrigger_heartbeat: true\n",
        );
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let handle = tokio::spawn(run_scheduler(rt.clone()));

        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        {
            let specs = seen.lock().unwrap();
            // v1's runner also sets ANIMAWORKS_PROCESS_ROLE=anima (core/runtime/runner.py:1178).
            let want = format!("token={} role=anima", auth.token_for_anima(&ctx.anima));
            assert!(
                specs[0].prompt.contains(&want),
                "followup prompt should contain the child's token: {}",
                specs[0].prompt
            );
        }
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn command_cron_runs_and_runs_followup() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_cron(
            &ctx,
            "## echo-task\nschedule: * * * * *\ntype: command\ncommand: echo cmd-output\ntrigger_heartbeat: true\n",
        );
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let handle = tokio::spawn(run_scheduler(rt.clone()));

        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        wait_until(|| {
            occurrences(&ctx)
                .get("echo-task")
                .and_then(|row| row.get("status"))
                .and_then(Value::as_str)
                == Some("finished")
        })
        .await;
        {
            let specs = seen.lock().unwrap();
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].trigger, "cron:echo-task");
            assert!(
                specs[0].prompt.contains("cmd-output"),
                "followup prompt should contain command output: {}",
                specs[0].prompt
            );
        }
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn bridge_marker_reserves_executes_and_finishes() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_cron(
            &ctx,
            "## bridged\nschedule: * * * * *\ntype: command\ncommand: echo bridged\ntrigger_heartbeat: false\n",
        );
        let marker = ctx
            .data_dir
            .join("run")
            .join("cron-v2")
            .join("enabled")
            .join("hina");
        std::fs::create_dir_all(marker.parent().unwrap()).expect("marker dir");
        std::fs::write(&marker, "1").expect("marker");
        let script = ctx.data_dir.join("fake-bridge.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '{\"argv\":[\"bridge\",\"%s\",\"%s\",\"%s\",\"%s\",\"%s\"]}\\n' \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" >> \"$3/fake-bridge-calls.jsonl\"\nif [ \"$2\" = \"claim\" ]; then\n  while read line; do :; done\n  printf '0123456789abcdef0123456789abcdef'\nelif [ \"$2\" = \"exec\" ]; then\n  printf 'bridged-output\\n'\nfi\n",
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let options = CommandCronOptions {
            bridge_binary: Some(script.clone()),
            clock: ctx.clock.clone(),
            root_epoch: "test-epoch".into(),
            followup_suppress_hours: Some(0.0),
            ..CommandCronOptions::default()
        };
        let handle = tokio::spawn(run_scheduler_with_options(rt.clone(), options));

        wait_until(|| {
            occurrences(&ctx)
                .get("bridged")
                .and_then(|row| row.get("status"))
                .and_then(Value::as_str)
                == Some("finished")
        })
        .await;
        let calls = crate::rt::runtime::command_cron::bridge::read_bridge_calls(&ctx.data_dir);
        let verbs: Vec<String> = calls
            .iter()
            .filter_map(|call| {
                call.get("argv")
                    .and_then(Value::as_array)
                    .and_then(|argv| argv.get(2))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(verbs, vec!["claim", "exec", "finish"]);
        assert_eq!(
            calls[2]["argv"][4],
            Value::String("0123456789abcdef0123456789abcdef".into())
        );
        assert_eq!(calls[2]["argv"][5], Value::String("done".into()));
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
        let _ = script;
        assert!(seen.lock().unwrap().is_empty());
    }

    fn manual_clock(base: &str) -> (LaneClock, Arc<Mutex<DateTime<FixedOffset>>>) {
        let current = Arc::new(Mutex::new(
            DateTime::parse_from_rfc3339(base).expect("rfc3339"),
        ));
        let clock_current = current.clone();
        let clock: LaneClock = Arc::new(move || *clock_current.lock().unwrap());
        (clock, current)
    }

    #[tokio::test]
    async fn editing_cron_md_reloads_and_runs_new_task() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, _current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_cron(
            &ctx,
            "## old\nschedule: 0 0 * * *\ntype: llm\ndescription: old\n",
        );
        let seen = fake_cycle_ctx(&mut ctx);
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let options = CommandCronOptions {
            clock: ctx.clock.clone(),
            root_epoch: "test-epoch".into(),
            ..CommandCronOptions::default()
        };
        let handle = tokio::spawn(run_scheduler_inner(
            rt.clone(),
            options,
            Some(Duration::from_millis(10)),
        ));

        wait_until(|| {
            ctx.anima_dir
                .join("state")
                .join("cron_registration.json")
                .exists()
        })
        .await;
        std::thread::sleep(Duration::from_millis(5));
        write_cron(
            &ctx,
            "## fresh\nschedule: * * * * *\ntype: llm\ndescription: fresh\n",
        );
        // The loop polls freshness; at 10:00:00 the reloaded always-on task is
        // due immediately.
        wait_until(|| !seen.lock().unwrap().is_empty()).await;
        {
            let specs = seen.lock().unwrap();
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].trigger, "cron:fresh");
        }
        let registration =
            std::fs::read_to_string(ctx.anima_dir.join("state").join("cron_registration.json"))
                .expect("registration");
        assert!(registration.contains("fresh"));
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_stops_new_work_and_waits_for_in_flight() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let (clock, current) = manual_clock("2026-12-20T10:00:00+09:00");
        ctx.clock = clock;
        write_heartbeat(&ctx, None);
        write_cron(
            &ctx,
            "## later\nschedule: 1 10 * * *\ntype: llm\ndescription: later\n",
        );
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let seen: Arc<Mutex<Vec<CycleSpec>>> = Arc::default();
        ctx.run_cycle = {
            let started = started.clone();
            let release = release.clone();
            let seen = seen.clone();
            Arc::new(move |spec: CycleSpec| {
                let started = started.clone();
                let release = release.clone();
                let seen = seen.clone();
                Box::pin(async move {
                    if spec.trigger == "heartbeat" {
                        started.store(true, Ordering::SeqCst);
                        release.notified().await;
                    }
                    let trigger = spec.trigger.clone();
                    seen.lock().unwrap().push(spec);
                    Ok(crate::rt::runtime::cycle::CycleResult {
                        trigger,
                        action: "responded".into(),
                        summary: "ok".into(),
                        ..Default::default()
                    })
                })
            })
        };
        let (rt, shutdown_tx) = runtime_from_ctx(ctx.clone());
        let options = CommandCronOptions {
            clock: ctx.clock.clone(),
            root_epoch: "test-epoch".into(),
            ..CommandCronOptions::default()
        };
        let handle = tokio::spawn(run_scheduler_inner(
            rt.clone(),
            options,
            Some(Duration::from_millis(10)),
        ));

        wait_until(|| started.load(Ordering::SeqCst)).await;
        let _ = shutdown_tx.send(true);
        // Move the clock to the cron minute while shutdown has started: the
        // loop has left its select and must not start the cron job.
        *current.lock().unwrap() =
            DateTime::parse_from_rfc3339("2026-12-20T10:01:00+09:00").expect("rfc3339");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!handle.is_finished());
        release.notify_waiters();
        handle.await.unwrap();
        let specs = seen.lock().unwrap();
        let triggers: Vec<&str> = specs.iter().map(|spec| spec.trigger.as_str()).collect();
        assert_eq!(triggers, vec!["heartbeat"]);
        assert!(
            occurrences(&ctx).get("later").is_none(),
            "cron must not have been recorded after shutdown"
        );
    }
}
