//! Command-cron runtime for the Rust cycle.
//!
//! Ports v1 `core/runtime/cron_followup.py`, `core/memory/maintenance/cron_logger.py`,
//! `core/anima/lifecycle.py` (`run_cron_command`), and the command-cron branch of
//! `core/runtime/scheduler_manager.py` (`_run_cron_task` / `_run_command_cron`).
//! No LLM call happens here: the lane receives a [`FollowupRequest`] and finishes
//! through [`PendingCronFinish`] once that follow-up succeeds.

pub mod bridge;
pub mod cron_log;
pub mod exec;
pub mod followup;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, oneshot};

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets::t;
use crate::rt::state::now_local;

pub use bridge::{Bridge, DEFAULT_BRIDGE_TIMEOUT};
pub use cron_log::CronLogger;
pub use exec::{DEFAULT_COMMAND_TIMEOUT, ExecuteOptions, build_cron_environment, execute_command};
pub use followup::{command_followup_output, should_suppress_cron_followup};

pub use crate::rt::runtime::schedule::parser::CronTask;

impl CronTask {
    /// Convenience constructor for a command cron task (defaults match parsing).
    pub fn command(
        name: impl Into<String>,
        schedule: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            schedule: schedule.into(),
            r#type: "command".into(),
            description: String::new(),
            command: Some(command.into()),
            tool: None,
            args: None,
            skills: Vec::new(),
            skip_pattern: None,
            trigger_heartbeat: true,
        }
    }
}

/// Result returned by `run_cron_command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub task: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: i64,
}

/// Follow-up decision for the lane.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FollowupRequest {
    pub task: CronTask,
    pub command_output: String,
}

/// Outcome of `_run_command_cron` (follow-up is not executed here).
#[derive(Debug, Clone)]
pub struct CommandRunOutcome {
    pub task_type: String,
    pub result: CommandResult,
    pub followup: Option<FollowupRequest>,
    /// Command exit success only; final success also requires the follow-up when one is requested.
    pub success: bool,
}

/// State of one scheduled command-cron invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronRunState {
    Ran,
    Duplicate,
    RerunSkipped,
    ClaimFailed,
    Failed,
    Interrupted,
}

/// Result of running one command cron task.
pub struct CronRunOutcome {
    pub state: CronRunState,
    pub result: Option<CommandResult>,
    pub followup: Option<FollowupRequest>,
    /// Command/observed success before any follow-up. `Duplicate` is success=true.
    pub success: bool,
    /// Present when a follow-up was requested; the lane must call `complete*`
    /// after running the follow-up (or when interrupted while running it).
    pub pending: Option<PendingCronFinish>,
}

/// Injected options for deterministic tests and lane wiring.
#[derive(Clone)]
pub struct CommandCronOptions {
    pub bridge_binary: Option<PathBuf>,
    pub command_timeout: Duration,
    pub bridge_timeout: Duration,
    pub clock: Clock,
    pub root_epoch: String,
    pub env: Option<BTreeMap<String, String>>,
    pub followup_suppress_hours: Option<f64>,
    pub background_lock: Option<Arc<Mutex<()>>>,
    pub serialize: bool,
}

impl Default for CommandCronOptions {
    fn default() -> Self {
        Self {
            bridge_binary: std::env::current_exe().ok(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            bridge_timeout: DEFAULT_BRIDGE_TIMEOUT,
            clock: Arc::new(now_local),
            root_epoch: uuid::Uuid::new_v4().to_string(),
            env: None,
            followup_suppress_hours: None,
            background_lock: None,
            // v1 `_run_command_cron` passes `serialize=False` to `run_cron_command`.
            serialize: false,
        }
    }
}

/// Finish a bridge dispatch and record the failed audit event after a follow-up.
pub struct PendingCronFinish {
    anima_dir: PathBuf,
    task: CronTask,
    bridge: Option<(Bridge, String)>,
    command_success: bool,
    clock: Clock,
}

impl PendingCronFinish {
    /// Complete the occurrence after the lane ran the follow-up.
    pub async fn complete(self, followup_success: bool) {
        let success = self.command_success && followup_success;
        if let Some((bridge, claim)) = &self.bridge {
            let _ = bridge.finish(claim, success, false).await;
        }
        if !success {
            log_cron_event(
                &self.anima_dir,
                &self.task,
                "failed",
                "execution failed",
                &self.clock,
            );
        }
    }

    /// Complete the occurrence when cancellation interrupted follow-up/dispatch.
    pub async fn complete_interrupted(self) {
        if let Some((bridge, claim)) = &self.bridge {
            let _ = bridge.finish(claim, false, true).await;
        }
        log_cron_event(
            &self.anima_dir,
            &self.task,
            "failed",
            "execution failed",
            &self.clock,
        );
    }
}

fn log_cron_event(anima_dir: &Path, task: &CronTask, event: &str, reason: &str, clock: &Clock) {
    let logger = CronLogger::with_clock_arc(anima_dir, clock.clone());
    let _ = logger.append_cron_event(&task.name, event, reason, &task.schedule);
}

fn log_cron_rerun(anima_dir: &Path, task: &CronTask, clock: &Clock) {
    let logger = ActivityLogger::with_clock_arc(anima_dir, clock.clone());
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

async fn run_command_cron_with_interrupt(
    anima_dir: &Path,
    task: &CronTask,
    options: &CommandCronOptions,
    dispatcher: Option<Vec<String>>,
    interrupt: Option<oneshot::Receiver<()>>,
) -> Result<Option<CommandRunOutcome>> {
    let env = options
        .env
        .clone()
        .unwrap_or_else(|| build_cron_environment(anima_dir, &options.root_epoch));
    let execute_options = ExecuteOptions {
        timeout: options.command_timeout,
        clock: options.clock.clone(),
        env: Some(env),
        dispatcher,
        serialize: options.serialize,
        background_lock: options.background_lock.clone(),
    };
    let task_args = task.args.clone().map(Value::Object);
    let result = match interrupt {
        None => Some(
            execute_command(
                anima_dir,
                &task.name,
                task.command.as_deref(),
                task.tool.as_deref(),
                task_args.as_ref(),
                &execute_options,
            )
            .await?,
        ),
        Some(mut receiver) => {
            let future = execute_command(
                anima_dir,
                &task.name,
                task.command.as_deref(),
                task.tool.as_deref(),
                task_args.as_ref(),
                &execute_options,
            );
            tokio::pin!(future);
            let mut outcome = None;
            tokio::select! {
                biased;
                _ = &mut receiver => {}
                result = &mut future => outcome = Some(result?),
            }
            outcome
        }
    };
    let Some(result) = result else {
        return Ok(None);
    };
    let success = result.exit_code == 0;
    let command_output = command_followup_output(task, &result);
    let followup = match command_output {
        None => None,
        Some(output) => {
            let now = (options.clock)();
            let suppressed = should_suppress_cron_followup(
                anima_dir,
                &task.name,
                &output,
                options.followup_suppress_hours,
                Some(now),
            );
            if suppressed {
                None
            } else {
                Some(FollowupRequest {
                    task: task.clone(),
                    command_output: output,
                })
            }
        }
    };
    Ok(Some(CommandRunOutcome {
        task_type: "command".to_string(),
        result,
        followup,
        success,
    }))
}

/// Run the command part of one cron task (`_run_command_cron`), without bridge
/// reserve/finish or rerun handling.
pub async fn run_command_cron(
    anima_dir: &Path,
    task: &CronTask,
    options: &CommandCronOptions,
    dispatcher: Option<Vec<String>>,
) -> Result<CommandRunOutcome> {
    run_command_cron_with_interrupt(anima_dir, task, options, dispatcher, None)
        .await?
        .ok_or_else(|| anyhow::anyhow!("command cron interrupted"))
}

/// Run one command-cron occurrence (`_run_cron_task`). The caller supplies the
/// lane's cancellation receiver so cancellation maps to bridge `finish(..., uncertain)`.
pub async fn run_cron_task_interruptible(
    anima_dir: &Path,
    task: &CronTask,
    rerun: bool,
    options: &CommandCronOptions,
    interrupt: Option<oneshot::Receiver<()>>,
) -> Result<CronRunOutcome> {
    let bridge = options
        .bridge_binary
        .as_deref()
        .and_then(|binary| Bridge::for_owner(anima_dir, binary, options.bridge_timeout));
    let mut claim: Option<String> = None;

    if bridge.is_some() {
        if rerun {
            log_cron_event(
                anima_dir,
                task,
                "skipped",
                "interrupted dispatch requires reconciliation",
                &options.clock,
            );
            log_cron_event(
                anima_dir,
                task,
                "failed",
                "execution failed",
                &options.clock,
            );
            return Ok(CronRunOutcome {
                state: CronRunState::RerunSkipped,
                result: None,
                followup: None,
                success: false,
                pending: None,
            });
        }
        let reserve_result = match bridge.as_ref() {
            Some(bridge) => bridge.reserve(task).await,
            None => unreachable!(),
        };
        match reserve_result {
            Ok(receipt) if receipt == "duplicate" => {
                log_cron_event(
                    anima_dir,
                    task,
                    "skipped",
                    "duplicate scheduled minute",
                    &options.clock,
                );
                return Ok(CronRunOutcome {
                    state: CronRunState::Duplicate,
                    result: None,
                    followup: None,
                    success: true,
                    pending: None,
                });
            }
            Ok(receipt) => claim = Some(receipt),
            Err(_) => {
                log_cron_event(
                    anima_dir,
                    task,
                    "failed",
                    "execution failed",
                    &options.clock,
                );
                return Ok(CronRunOutcome {
                    state: CronRunState::ClaimFailed,
                    result: None,
                    followup: None,
                    success: false,
                    pending: None,
                });
            }
        }
    }

    if rerun {
        log_cron_rerun(anima_dir, task, &options.clock);
    }

    let dispatcher = match (bridge.as_ref(), claim.as_ref()) {
        (Some(bridge), Some(claim)) => Some(bridge.exec_argv(claim)),
        _ => None,
    };
    let command_result =
        run_command_cron_with_interrupt(anima_dir, task, options, dispatcher, interrupt).await;
    match command_result {
        Ok(None) => {
            if let Some((bridge, claim)) = bridge.zip(claim) {
                let _ = bridge.finish(&claim, false, true).await;
            }
            log_cron_event(
                anima_dir,
                task,
                "failed",
                "execution failed",
                &options.clock,
            );
            Ok(CronRunOutcome {
                state: CronRunState::Interrupted,
                result: None,
                followup: None,
                success: false,
                pending: None,
            })
        }
        Err(_) => {
            if let Some((bridge, claim)) = bridge.zip(claim) {
                let _ = bridge.finish(&claim, false, false).await;
            }
            log_cron_event(
                anima_dir,
                task,
                "failed",
                "execution failed",
                &options.clock,
            );
            Ok(CronRunOutcome {
                state: CronRunState::Failed,
                result: None,
                followup: None,
                success: false,
                pending: None,
            })
        }
        Ok(Some(outcome)) => {
            let success = outcome.success;
            let finish_bridge = bridge.zip(claim);
            if outcome.followup.is_some() {
                let pending = PendingCronFinish {
                    anima_dir: anima_dir.to_path_buf(),
                    task: task.clone(),
                    bridge: finish_bridge,
                    command_success: success,
                    clock: options.clock.clone(),
                };
                Ok(CronRunOutcome {
                    state: CronRunState::Ran,
                    result: Some(outcome.result),
                    followup: outcome.followup,
                    success,
                    pending: Some(pending),
                })
            } else {
                if let Some((bridge, claim)) = &finish_bridge {
                    let _ = bridge.finish(claim, success, false).await;
                }
                if !success {
                    log_cron_event(
                        anima_dir,
                        task,
                        "failed",
                        "execution failed",
                        &options.clock,
                    );
                }
                Ok(CronRunOutcome {
                    state: CronRunState::Ran,
                    result: Some(outcome.result),
                    followup: None,
                    success,
                    pending: None,
                })
            }
        }
    }
}

/// Run one command-cron occurrence without an interrupt channel.
pub async fn run_cron_task(
    anima_dir: &Path,
    task: &CronTask,
    rerun: bool,
    options: &CommandCronOptions,
) -> Result<CronRunOutcome> {
    run_cron_task_interruptible(anima_dir, task, rerun, options, None).await
}

#[cfg(test)]
mod tests;
