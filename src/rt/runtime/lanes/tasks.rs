//! The task lane: claim pending board tasks and run LLM tasks
//! (v1 `core/tasks/pending_executor.py`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use super::LaneCtx;
use super::task_command::{DEFAULT_COMMAND_TIMEOUT, build_argv, run_command_task};
use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::assets::{prompt, t};
use crate::rt::board::claim::{identity_liveness, process_identity};
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::store::Board;
use crate::rt::board::util::{py_str, py_truthy, task_database_path};
use crate::rt::board::waits::waiting_label;
use crate::rt::config::ModelConfig;
use crate::rt::messenger::{Messenger, SendOptions};
use crate::rt::runtime::cycle::CycleResult;
use crate::rt::runtime::fallback::resolve_model_selection;
use crate::rt::state::{atomic_write_text, format_iso};
use crate::rt::triggers::inbox::Env;
use crate::rt::triggers::task::task_prompt_with_completed_results;
use crate::rt::triggers::trust::ORIGIN_ANIMA;

const TASK_RESULT_MAX_CHARS: usize = 2000;
const TASK_COMPLETE_NOTIFY_MAX_CHARS: usize = 10_000;
const CANCEL_POLL_SECONDS: u64 = 5;
const SENTINEL_CANCELLED: &str = "(cancelled)";
const SENTINEL_BUDGET_SKIPPED: &str = "(budget_skipped)";
const SENTINEL_UNDECLARED: &str = "(undeclared)";
const STICKY_STATUSES: [&str; 3] = ["done", "cancelled", "delegated"];

/// Runs the canonical task lane (v1 `PendingTaskExecutor`).
pub struct TaskLane {
    ctx: LaneCtx,
    active: Mutex<HashSet<String>>,
    workers: Arc<Semaphore>,
    command_program: String,
    command_timeout: Duration,
}

impl TaskLane {
    /// Build a task lane with the anima's configured background worker pool size.
    pub fn new(ctx: LaneCtx) -> Result<Self> {
        let pool_size = worker_pool_size(&ctx.data_dir, &ctx.anima_dir);
        Ok(Self {
            ctx,
            active: Mutex::new(HashSet::new()),
            workers: Arc::new(Semaphore::new(pool_size)),
            command_program: "animaworks-tool".to_string(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
        })
    }

    /// Claim pending tasks up to the worker pool limit (v1 `_claim_canonical_pending_tasks`).
    pub fn claim_pending(&self) -> Result<Vec<Value>> {
        let manager = self.manager(false)?;
        self.recover_attempts()?;
        let now = self.ctx.now().with_timezone(&Utc);
        let jobs = self.ctx.anima_dir.join("state").join("jobs");
        let _ = manager
            .store
            .satisfy_due_time_waits(&self.ctx.anima, Some(now), Some(&jobs));
        self.deliver_wakeups()?;
        let pending = manager.store.pending(&self.ctx.anima)?;
        let pending = topological_sort(pending)?;
        let mut claims = Vec::new();
        for payload in pending {
            let task_id = payload.get("task_id").map(py_str).unwrap_or_default();
            if task_id.is_empty() {
                continue;
            }
            let identity = process_identity();
            if let Some(task_desc) = manager.store.claim(
                &self.ctx.anima,
                &task_id,
                &identity,
                self.worker_pool_size(),
            )? {
                claims.push(task_desc);
            }
        }
        Ok(claims)
    }

    /// End attempts whose owning process is proven dead (v1 `_recover_task_attempts`).
    pub fn recover_attempts(&self) -> Result<()> {
        let manager = self.manager(false)?;
        for attempt in manager.store.active_attempts(&self.ctx.anima)? {
            let task_id = attempt.get("task_id").map(py_str).unwrap_or_default();
            if self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&task_id)
            {
                continue;
            }
            let identity_text = attempt.get("identity_json").map(py_str).unwrap_or_default();
            let identity: Value = if identity_text.is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&identity_text)?
            };
            if identity_liveness(&identity) != "dead" {
                continue;
            }
            let entry = manager.store.get(&self.ctx.anima, &task_id, false)?;
            let status = match entry.as_ref().map(|entry| entry.status.as_str()) {
                Some("done") => "done",
                Some("cancelled") => "cancelled",
                _ => "pending",
            };
            let token = attempt.get("token").map(py_str).unwrap_or_default();
            manager
                .store
                .finish(&token, status, "owner_exited", None, "", true)?;
        }
        Ok(())
    }

    /// Retry the durable wakeup outbox (v1 `_deliver_task_wakeups`).
    pub fn deliver_wakeups(&self) -> Result<()> {
        let manager = self.manager(false)?;
        for event in manager.store.wakeups(&self.ctx.anima)? {
            if let Err(err) = self.deliver_wakeup(&manager, &event) {
                let task_id = event.get("task_id").map(py_str).unwrap_or_default();
                eprintln!("Task wakeup delivery retained for retry: {task_id}: {err}");
            }
        }
        Ok(())
    }

    fn deliver_wakeup(&self, manager: &TaskQueueManager, event: &Value) -> Result<()> {
        let anima = self.ctx.anima.as_str();
        let task_id = event.get("task_id").map(py_str).unwrap_or_default();
        let token = event.get("attempt_token").map(py_str).unwrap_or_default();
        let reason = event.get("reason").map(py_str).unwrap_or_default();
        let payload = manager
            .store
            .get_input(anima, &task_id)?
            .unwrap_or_else(|| json!({}));
        let reply_to = match payload.get("reply_to") {
            Some(Value::Object(obj)) => obj.get("name").and_then(|value| match value {
                Value::String(s) => Some(s.clone()),
                _ => None,
            }),
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        let completion = reason == "completion";
        let mut recipients = BTreeSet::new();
        if !completion {
            recipients.insert(anima.to_string());
        }
        if let Some(recipient) = reply_to.as_deref()
            && !recipient.is_empty()
            && reason != "wait_satisfied"
        {
            recipients.insert(recipient.to_string());
        }
        let entry = manager.store.get(anima, &task_id, false)?;
        let title_truthy = payload
            .get("title")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .unwrap_or_else(|| task_id.clone());
        let title_arg = payload
            .get("title")
            .map(py_str)
            .unwrap_or_else(|| task_id.clone());
        let entry_result = entry
            .as_ref()
            .map(|entry| {
                entry
                    .meta
                    .get("result_note")
                    .filter(|value| py_truthy(value))
                    .map(py_str)
                    .unwrap_or_else(|| entry.summary.clone())
            })
            .unwrap_or_default();

        if completion && reply_to.as_deref() == Some(anima) {
            self.activity().log(
                "task_completed",
                ActivityFields {
                    summary: t(
                        "pending_executor.task_exec_end",
                        &[
                            ("title", title_truthy.as_str()),
                            ("result", entry_result.as_str()),
                        ],
                    ),
                    ctx: Some(format!("task:{task_id}")),
                    meta: Map::from_iter([
                        ("task_id".into(), json!(task_id.clone())),
                        ("attempt_token".into(), json!(token.clone())),
                        ("result_note".into(), json!(entry_result.clone())),
                        ("event".into(), json!("task_completed")),
                    ]),
                    ..Default::default()
                },
            )?;
            manager.store.acknowledge_wakeup(anima, &token)?;
            return Ok(());
        }

        let already_reported = completion
            && reply_to.is_some()
            && entry.as_ref().is_some_and(|entry| {
                entry.meta.get("last_attempt_token").map(py_str).as_deref() == Some(token.as_str())
                    && entry
                        .meta
                        .get("reported_to")
                        .and_then(Value::as_array)
                        .is_some_and(|reported| {
                            reported
                                .iter()
                                .any(|item| item.as_str() == reply_to.as_deref())
                        })
            });
        if already_reported {
            self.activity().log(
                "task_completion_notify_skipped",
                ActivityFields {
                    summary: t(
                        "pending_executor.completion_notify_skipped",
                        &[("title", title_truthy.as_str())],
                    ),
                    ctx: Some(format!("task:{task_id}")),
                    meta: Map::from_iter([
                        ("task_id".into(), json!(task_id.clone())),
                        ("attempt_token".into(), json!(token.clone())),
                        (
                            "recipient".into(),
                            json!(reply_to.clone().unwrap_or_default()),
                        ),
                        ("reason".into(), json!("already_reported")),
                    ]),
                    ..Default::default()
                },
            )?;
            manager.store.acknowledge_wakeup(anima, &token)?;
            return Ok(());
        }

        let content = if completion {
            let result = truncate_chars(&entry_result, TASK_COMPLETE_NOTIFY_MAX_CHARS);
            prompt(
                "task_complete_notify",
                &[
                    ("task_id", task_id.as_str()),
                    ("title", title_arg.as_str()),
                    ("result_summary", result.as_str()),
                ],
            )
            .unwrap_or_default()
        } else if reason == "normal" {
            t(
                "pending_executor.task_undeclared_notify",
                &[("task_id", task_id.as_str()), ("title", title_arg.as_str())],
            )
        } else if reason == "wait_satisfied" {
            t(
                "pending_executor.task_wait_satisfied_notify",
                &[("task_id", task_id.as_str()), ("title", title_arg.as_str())],
            )
        } else {
            t(
                "pending_executor.task_fail_notify",
                &[
                    ("task_id", task_id.as_str()),
                    ("title", title_arg.as_str()),
                    ("error", reason.as_str()),
                ],
            )
        };
        let messenger = Messenger::with_clock_arc(
            self.ctx.data_dir.join("shared"),
            anima,
            self.ctx.clock.clone(),
        )?;
        let thread_id = payload
            .get("thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for recipient in recipients {
            messenger.send_with(
                &recipient,
                &content,
                SendOptions {
                    msg_type: "system_alert".into(),
                    intent: "report".into(),
                    thread_id: thread_id.clone(),
                    meta: Map::from_iter([
                        ("task_id".into(), json!(task_id.clone())),
                        ("attempt_token".into(), json!(token.clone())),
                        (
                            "event".into(),
                            json!(if completion {
                                "task_completed"
                            } else {
                                "task_needs_attention"
                            }),
                        ),
                    ]),
                    delivery_id: format!("task-wakeup-{token}"),
                    ..Default::default()
                },
            )?;
        }
        manager.store.acknowledge_wakeup(anima, &token)?;
        Ok(())
    }

    /// Execute one claimed task and finalize its attempt (v1 `_execute_canonical_task`).
    pub async fn execute(&self, task: Value) -> Result<()> {
        let task_id = task
            .get("task_id")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "unknown".to_string());
        let token = task
            .get("_attempt_token")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let permit = self
            .workers
            .acquire()
            .await
            .map_err(|_| anyhow!("task worker semaphore closed"))?;
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task_id.clone());

        let mut task_desc = task.clone();
        let mut stop_kind = "normal".to_string();
        let setup_and_run = async {
            let manager = self.manager(false)?;
            if !token.is_empty() {
                let mut meta = Map::new();
                meta.insert("reported_to".into(), json!([]));
                manager.store.update_attempt_meta(&token, &meta)?;
            }
            let completed = completed_results(&manager.store, &self.ctx.anima, &task_desc)?;
            if let Some(obj) = task_desc.as_object_mut() {
                let map: Map<String, Value> = completed
                    .into_iter()
                    .map(|(dep, value)| (dep, Value::String(value)))
                    .collect();
                obj.insert("_completed_results".into(), Value::Object(map));
            }
            let task_type = task_desc
                .get("task_type")
                .map(py_str)
                .unwrap_or_else(|| "command".to_string());
            match task_type.as_str() {
                "llm" => self.execute_llm_task(&task_desc, &token).await,
                "command" => {
                    self.execute_command_task(&mut task_desc, &token).await?;
                    Ok(false)
                }
                other => Err(anyhow!("Unsupported task type: {other:?}")),
            }
        };
        match setup_and_run.await {
            Ok(true) => stop_kind = "interrupted".to_string(),
            Ok(false) => {}
            Err(_) => stop_kind = "crash".to_string(),
        }

        let result = self.finalize(
            task_id.clone(),
            token.clone(),
            &mut stop_kind,
            &task_desc,
            &self.ctx.anima,
        );
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task_id);
        drop(permit);
        result
    }

    async fn execute_command_task(&self, task_desc: &mut Value, token: &str) -> Result<()> {
        let tool_name = task_desc.get("tool_name").map(py_str).unwrap_or_default();
        let subcommand = task_desc.get("subcommand").map(py_str).unwrap_or_default();
        let raw_args: Vec<String> = match task_desc.get("raw_args") {
            Some(Value::Array(items)) => items.iter().map(py_str).collect(),
            _ => Vec::new(),
        };
        let task_id = task_desc.get("task_id").map(py_str).unwrap_or_default();
        let anima_dir = task_desc
            .get("anima_dir")
            .map(py_str)
            .unwrap_or_else(|| self.ctx.anima_dir.to_string_lossy().into_owned());
        let composite_name = if subcommand.is_empty() {
            tool_name.clone()
        } else {
            format!("{tool_name}:{subcommand}")
        };
        let argv = build_argv(&tool_name, &subcommand, &raw_args);
        let data_dir = self.ctx.data_dir.to_string_lossy().into_owned();
        let outcome = run_command_task(
            &self.command_program,
            &composite_name,
            &argv,
            &anima_dir,
            &data_dir,
            &self.ctx.child_env_for_role(super::PROCESS_ROLE_TASK_RUNNER),
            self.command_timeout,
        )
        .await;

        let (succeeded, summary, saved_result, status_label) = match outcome {
            super::task_command::CommandTaskOutcome::Completed(result) => {
                let preview = truncate_chars(&result, 200);
                let summary = format!("[{composite_name}] completed: {preview}");
                let saved = if result.is_empty() {
                    summary.clone()
                } else {
                    result
                };
                (true, summary, saved, "completed")
            }
            super::task_command::CommandTaskOutcome::Failed(error) => {
                let summary = format!("[{composite_name}] failed: {error}");
                let saved = if error.is_empty() {
                    summary.clone()
                } else {
                    error
                };
                (false, summary, saved, "failed")
            }
        };

        self.save_task_result(&task_id, token, &saved_result)?;
        let mut metadata = Map::new();
        metadata.insert(
            "result_note".into(),
            Value::String(truncate_chars(&summary, TASK_RESULT_MAX_CHARS)),
        );
        metadata.insert(
            "command_status".into(),
            Value::String(status_label.to_string()),
        );
        metadata.insert(
            "last_run_ended_at".into(),
            Value::String(format_iso(&self.ctx.now())),
        );
        metadata.insert(
            "last_run_stop_kind".into(),
            Value::String(if succeeded {
                "command_completed".to_string()
            } else {
                "command_failed".to_string()
            }),
        );
        if !succeeded {
            metadata.insert(
                "last_run_note".into(),
                Value::String(truncate_chars(&saved_result, 300)),
            );
        }
        let manager = self.manager(false)?;
        let entry = manager.get_task_by_id(&task_id)?;
        let Some(entry) = entry else {
            bail!("Command task is missing from TaskStore: {task_id}");
        };
        let status = if STICKY_STATUSES.contains(&entry.status.as_str()) {
            None
        } else if succeeded {
            Some("done")
        } else {
            Some("pending")
        };
        manager.update(&task_id, status, None, Some(&metadata))?;
        if let Some(obj) = task_desc.as_object_mut() {
            obj.insert("_background_notification_handled".into(), Value::Bool(true));
        }
        Ok(())
    }

    async fn execute_llm_task(&self, task_desc: &Value, token: &str) -> Result<bool> {
        let task_id = task_desc
            .get("task_id")
            .map(py_str)
            .unwrap_or_else(|| "unknown".to_string());
        match self.run_llm_task(task_desc).await {
            Ok(LlmRunOutcome::Cancelled) => Ok(true),
            Ok(LlmRunOutcome::Result(result)) => {
                if result != SENTINEL_UNDECLARED {
                    self.save_task_result(&task_id, token, &result)?;
                }
                let (status, summary) = classify_task_result(&result);
                let _ = self.sync_task_queue(&task_id, &status, Some(&summary));
                Ok(false)
            }
            Err(err) => {
                let reason = format!("{}: {}", err.kind, truncate_chars(&err.message, 200));
                let _ = self
                    .return_task_to_pending(task_desc, &reason, "crash", token)
                    .await;
                Ok(false)
            }
        }
    }

    async fn return_task_to_pending(
        &self,
        task_desc: &Value,
        reason: &str,
        stop_kind: &str,
        token: &str,
    ) -> Result<()> {
        let (task_id, title, _description) = task_activity_identity(task_desc);
        if let Ok(Some(entry)) = self.manager(true).and_then(|m| m.get_task_by_id(&task_id))
            && entry.status == "cancelled"
        {
            return Ok(());
        }
        self.save_task_result(&task_id, token, reason)?;
        self.record_run_ended(&task_id, stop_kind, Some(reason));
        let _ = self.sync_task_queue(&task_id, "pending", None);
        if !token.is_empty() {
            return Ok(());
        }
        let reply_to = task_desc.get("reply_to");
        let recipient = match reply_to {
            Some(Value::Object(obj)) => obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| self.ctx.anima.clone()),
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => self.ctx.anima.clone(),
        };
        let notify_text = t(
            "pending_executor.task_fail_notify",
            &[
                ("task_id", task_id.as_str()),
                ("title", title.as_str()),
                ("error", reason),
            ],
        );
        let thread = task_desc
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        for _ in 0..2 {
            if self.send_to_recipient(&recipient, &notify_text, thread).is_ok() {
                break;
            }
        }
        Ok(())
    }

    async fn run_llm_task(
        &self,
        task_desc: &Value,
    ) -> std::result::Result<LlmRunOutcome, TaskRunError> {
        let (task_id, title, _description) = task_activity_identity(task_desc);
        let submitted_by = task_desc
            .get("submitted_by")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "unknown".to_string());
        let trigger = format!("task:{task_id}");
        let attempt_token = task_desc
            .get("_attempt_token")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let attempt = task_desc
            .get("_attempt_number")
            .cloned()
            .unwrap_or(Value::Null);
        let mut task_meta = Map::new();
        task_meta.insert("task_id".into(), Value::String(task_id.clone()));
        task_meta.insert("title".into(), Value::String(title.clone()));
        task_meta.insert("submitted_by".into(), Value::String(submitted_by));
        task_meta.insert("attempt_token".into(), Value::String(attempt_token));
        task_meta.insert("attempt".into(), attempt);
        let activity = self.activity();
        if let Err(err) = activity.log(
            "task_exec_start",
            ActivityFields {
                summary: t(
                    "pending_executor.task_exec_start",
                    &[("title", title.as_str())],
                ),
                ctx: Some(trigger.clone()),
                meta: task_meta.clone(),
                ..Default::default()
            },
        ) {
            return Err(TaskRunError::new("RuntimeError", err.to_string()));
        }
        let interrupt = Arc::new(AtomicBool::new(false));
        let info = RunInfo {
            task_id: task_id.clone(),
            title: title.clone(),
            trigger: trigger.clone(),
            task_meta: task_meta.clone(),
            activity: activity.clone(),
        };
        let outcome = self.run_llm_task_under(task_desc, interrupt, &info).await;
        match outcome {
            Ok(UnderOutcome::Cancelled) => {
                let mut meta = task_meta;
                meta.insert("status".into(), Value::String("cancelled".into()));
                let end = activity.log(
                    "task_exec_end",
                    ActivityFields {
                        summary: t(
                            "pending_executor.task_exec_end",
                            &[("title", title.as_str()), ("result", "cancelled")],
                        ),
                        ctx: Some(trigger),
                        meta,
                        safe: true,
                        ..Default::default()
                    },
                );
                if let Err(err) = end {
                    return Err(TaskRunError::new("RuntimeError", err.to_string()));
                }
                Ok(LlmRunOutcome::Cancelled)
            }
            Ok(UnderOutcome::Result(result)) => {
                let mut status = match result.as_str() {
                    SENTINEL_CANCELLED => "cancelled".to_string(),
                    SENTINEL_BUDGET_SKIPPED => "budget_skipped".to_string(),
                    SENTINEL_UNDECLARED => "undeclared".to_string(),
                    _ => "completed".to_string(),
                };
                let mut activity_result = result.clone();
                if status == "undeclared"
                    && let Ok(Some(entry)) =
                        self.manager(true).and_then(|m| m.get_task_by_id(&task_id))
                    && entry.status == "pending"
                    && entry.meta.get("waiting_for").is_some_and(py_truthy)
                {
                    status = "waiting".to_string();
                    activity_result = entry
                        .meta
                        .get("waiting_for")
                        .and_then(waiting_label)
                        .unwrap_or(result.clone());
                }
                let completed = status == "completed";
                let mut meta = task_meta;
                meta.insert("status".into(), Value::String(status));
                meta.insert(
                    "result".into(),
                    Value::String(truncate_chars(&activity_result, 200)),
                );
                let end = activity.log(
                    "task_exec_end",
                    ActivityFields {
                        content: truncate_chars(&activity_result, TASK_RESULT_MAX_CHARS),
                        summary: t(
                            "pending_executor.task_exec_end",
                            &[
                                ("title", title.as_str()),
                                ("result", truncate_chars(&activity_result, 200).as_str()),
                            ],
                        ),
                        ctx: Some(trigger),
                        meta,
                        ..Default::default()
                    },
                );
                if let Err(err) = end {
                    return Err(TaskRunError::new("RuntimeError", err.to_string()));
                }
                // v1 `_run_llm_task` (pending_executor.py:928-936): one company timeline record
                // per completed task.
                if completed {
                    let clock: crate::rt::activity::Clock = self.ctx.clock.clone();
                    let _ = crate::rt::memory::conversation::state_update::record_timeline_activity(
                        &self.ctx.anima_dir,
                        &self.ctx.data_dir,
                        "task",
                        &result,
                        Some(title.as_str()),
                        &clock,
                    );
                }
                Ok(LlmRunOutcome::Result(result))
            }
            Err(err) => {
                let raw = err.message.trim();
                let error = if raw.is_empty() {
                    err.kind.to_string()
                } else {
                    truncate_chars(raw, 200)
                };
                let mut meta = task_meta;
                meta.insert("status".into(), Value::String("error".into()));
                meta.insert("error".into(), Value::String(error.clone()));
                meta.insert("error_type".into(), Value::String(err.kind.to_string()));
                let _ = activity.log(
                    "task_exec_end",
                    ActivityFields {
                        summary: t(
                            "pending_executor.task_exec_end",
                            &[("title", title.as_str()), ("result", error.as_str())],
                        ),
                        ctx: Some(trigger),
                        meta,
                        safe: true,
                        ..Default::default()
                    },
                );
                Err(err)
            }
        }
    }

    async fn run_llm_task_under(
        &self,
        task_desc: &Value,
        interrupt: Arc<AtomicBool>,
        info: &RunInfo,
    ) -> std::result::Result<UnderOutcome, TaskRunError> {
        let task_id = info.task_id.clone();
        let title = info.title.clone();
        if let Ok(Some(entry)) = self.manager(true).and_then(|m| m.get_task_by_id(&task_id))
            && entry.status == "cancelled"
        {
            return Ok(UnderOutcome::Result(SENTINEL_CANCELLED.to_string()));
        }
        let _ = self.sync_task_queue(&task_id, "in_progress", None);
        let completed = completed_results_from_task(task_desc);
        let env = Env {
            data_dir: &self.ctx.data_dir,
            anima_dir: &self.ctx.anima_dir,
            now: self.ctx.now(),
        };
        let prompt_text = task_prompt_with_completed_results(&env, &task_id, Some(&completed))
            .map_err(|err| TaskRunError::new("RuntimeError", err.to_string()))?;
        let thread_id = task_thread_id(&task_id);
        let model_override = self.task_model_config_override(task_desc);
        let mut spec = self.ctx.spec(prompt_text, info.trigger.clone(), &thread_id);
        spec.extra_env = self.ctx.child_env_for_role(super::PROCESS_ROLE_TASK_RUNNER);
        spec.model_config_override = model_override;
        spec.interrupt = Some(interrupt.clone());
        let replied_path = self.replied_to_path(&thread_id);
        let replied_offset = fs::metadata(&replied_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        let execution = self.ctx.run_cycle(spec);
        tokio::pin!(execution);
        let mut poll = tokio::time::interval(Duration::from_secs(CANCEL_POLL_SECONDS));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cancelled_by_watch = false;
        let cycle_outcome: Result<CycleResult> = loop {
            tokio::select! {
                biased;
                res = &mut execution => break res,
                _ = poll.tick() => {
                    if let Ok(Some(entry)) = self
                        .manager(true)
                        .and_then(|m| m.get_task_by_id(&task_id))
                        && entry.status == "cancelled"
                    {
                        interrupt.store(true, Ordering::SeqCst);
                        cancelled_by_watch = true;
                        break Err(anyhow!("task cancelled"));
                    }
                }
            }
        };
        let attempt_token = task_desc
            .get("_attempt_token")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        self.record_attempt_reported_to(&attempt_token, &thread_id, replied_offset);
        self.cleanup_task_scratch(&task_id);
        if cancelled_by_watch {
            return Ok(UnderOutcome::Cancelled);
        }
        let cycle_result = match cycle_outcome {
            Ok(result) => {
                if interrupt.load(Ordering::SeqCst) {
                    return Ok(UnderOutcome::Cancelled);
                }
                if result.stop_kind == "interrupted" {
                    let cancelled = self
                        .manager(true)
                        .and_then(|m| m.get_task_by_id(&task_id))
                        .ok()
                        .flatten()
                        .is_some_and(|entry| entry.status == "cancelled");
                    if cancelled {
                        return Ok(UnderOutcome::Cancelled);
                    }
                }
                result
            }
            Err(err) => {
                if interrupt.load(Ordering::SeqCst) {
                    return Ok(UnderOutcome::Cancelled);
                }
                return Err(TaskRunError::new(
                    "TaskExecError",
                    format!("Task {task_id} encountered streaming error: {err}"),
                ));
            }
        };
        match self
            .process_cycle_result(task_desc, &task_id, &title, &info.activity, cycle_result)
            .await
        {
            Ok(result) => Ok(UnderOutcome::Result(result)),
            Err(err) => Err(err),
        }
    }

    async fn process_cycle_result(
        &self,
        task_desc: &Value,
        task_id: &str,
        title: &str,
        activity: &ActivityLogger,
        cycle_result: CycleResult,
    ) -> std::result::Result<String, TaskRunError> {
        let action = cycle_result.action;
        let stop_kind = if cycle_result.stop_kind.is_empty() {
            "normal".to_string()
        } else {
            cycle_result.stop_kind.clone()
        };
        let cycle_error_category = cycle_result.error_category.unwrap_or_default();
        let mut result_summary = cycle_result.summary;
        let mut task_failed_reason = String::new();
        if action == "error" || stop_kind == "stream_error" {
            task_failed_reason = if result_summary.is_empty() {
                "task execution failed".to_string()
            } else {
                result_summary.clone()
            };
        }
        let mut error_suppressed = false;
        if !task_failed_reason.is_empty()
            && let Ok(Some(entry)) = self.manager(true).and_then(|m| m.get_task_by_id(task_id))
            && entry.status == "done"
            && entry.meta.get("completed_by").and_then(Value::as_str) == Some("agent_declaration")
        {
            error_suppressed = true;
            let note = entry.meta.get("result_note").filter(|v| py_truthy(v));
            result_summary = note
                .map(py_str)
                .filter(|s| !s.is_empty())
                .or_else(|| (!entry.summary.is_empty()).then(|| entry.summary.clone()))
                .or_else(|| (!result_summary.is_empty()).then(|| result_summary.clone()))
                .unwrap_or_else(|| t("pending_executor.task_completed", &[]));
        }
        if !task_failed_reason.is_empty() && !error_suppressed {
            return Err(TaskRunError::new("RuntimeError", task_failed_reason));
        }
        if stop_kind == "budget_skipped" {
            self.record_run_ended(task_id, &stop_kind, None);
            return Ok(SENTINEL_BUDGET_SKIPPED.to_string());
        }
        if result_summary.is_empty() {
            result_summary = t("pending_executor.task_completed", &[]);
        }
        if cycle_error_category == "auth" {
            return Err(TaskRunError::new(
                "TaskExecError",
                "task execution failed due to a terminal authentication error (credential problem)",
            ));
        }
        if let Ok(Some(entry)) = self.manager(true).and_then(|m| m.get_task_by_id(task_id)) {
            self.record_run_ended(task_id, &stop_kind, None);
            if entry.status == "cancelled" {
                return Ok(SENTINEL_CANCELLED.to_string());
            }
            if entry.status == "pending" && stop_kind == "normal" {
                self.mark_declared_pending(task_id);
            }
            if entry.status != "done" && entry.status != "delegated" {
                let token = task_desc
                    .get("_attempt_token")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .unwrap_or_default();
                let content = format!("{SENTINEL_UNDECLARED}\n\n{result_summary}");
                self.save_task_result(task_id, &token, &content)
                    .map_err(|err| TaskRunError::new("RuntimeError", err.to_string()))?;
                return Ok(SENTINEL_UNDECLARED.to_string());
            }
            if entry.meta.get("completed_by").and_then(Value::as_str) == Some("agent_declaration")
                && let Some(note) = entry.meta.get("result_note").filter(|v| py_truthy(v))
            {
                result_summary = py_str(note);
            }
        }
        self.maybe_complete_notify(task_desc, task_id, title, &result_summary, activity)
            .await;
        Ok(result_summary)
    }

    async fn maybe_complete_notify(
        &self,
        task_desc: &Value,
        task_id: &str,
        title: &str,
        result_summary: &str,
        activity: &ActivityLogger,
    ) {
        let token = task_desc
            .get("_attempt_token")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if !token.is_empty() {
            return;
        }
        let reply_to = match task_desc.get("reply_to") {
            Some(Value::Object(obj)) => obj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        let Some(reply_to) = reply_to else {
            return;
        };
        let body = result_summary.trim();
        if body.is_empty()
            || body == t("pending_executor.task_completed", &[])
            || body.starts_with("[Session interrupted")
        {
            return;
        }
        let Some(notify_text) = prompt(
            "task_complete_notify",
            &[
                ("task_id", task_id),
                ("title", title),
                (
                    "result_summary",
                    &truncate_chars(result_summary, TASK_COMPLETE_NOTIFY_MAX_CHARS),
                ),
            ],
        ) else {
            return;
        };
        let mut delivered = false;
        let thread = task_desc
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        for _ in 0..2 {
            if self.send_to_recipient(&reply_to, &notify_text, thread).is_ok() {
                delivered = true;
                break;
            }
        }
        if !delivered {
            let _ = activity.log(
                "error",
                ActivityFields {
                    content: format!("Task completion notification failed: {task_id} → {reply_to}"),
                    ..Default::default()
                },
            );
        }
    }

    fn send_to_recipient(&self, recipient: &str, content: &str, thread_id: Option<&str>) -> Result<()> {
        let messenger = Messenger::with_clock_arc(
            self.ctx.data_dir.join("shared"),
            self.ctx.anima.clone(),
            self.ctx.clock.clone(),
        )?;
        messenger.send_with(
            recipient,
            content,
            SendOptions {
                thread_id: thread_id.unwrap_or("").to_string(),
                origin_chain: vec![ORIGIN_ANIMA.to_string()],
                ..Default::default()
            },
        )?;
        Ok(())
    }

    fn replied_to_path(&self, thread_id: &str) -> PathBuf {
        let thread = if thread_id.is_empty() {
            "default"
        } else {
            thread_id
        };
        self.ctx
            .anima_dir
            .join("run")
            .join("replied_to")
            .join("task")
            .join(format!("{thread}.jsonl"))
    }

    /// v1 `_record_attempt_reported_to` (1361-1376): persist successful send recipients.
    fn record_attempt_reported_to(&self, token: &str, thread_id: &str, offset: u64) {
        if token.is_empty() {
            return;
        }
        let path = self.replied_to_path(thread_id);
        let Ok(content) = fs::read_to_string(&path) else {
            return;
        };
        let start = if (content.len() as u64) < offset {
            0
        } else {
            offset as usize
        };
        let Some(appended) = content.get(start..) else {
            return;
        };
        let mut reported: HashSet<String> = HashSet::new();
        for line in appended.lines() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if entry.get("success").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            if entry.get("session_type").and_then(Value::as_str) != Some("task") {
                continue;
            }
            if let Some(to) = entry.get("to").and_then(Value::as_str)
                && !to.is_empty()
            {
                reported.insert(to.to_string());
            }
        }
        let mut names: Vec<String> = reported.into_iter().collect();
        names.sort();
        let mut patch = Map::new();
        patch.insert(
            "reported_to".into(),
            Value::Array(names.into_iter().map(Value::String).collect()),
        );
        if let Ok(manager) = self.manager(false) {
            let _ = manager.store.update_attempt_meta(token, &patch);
        }
    }

    fn task_model_config_override(&self, task_desc: &Value) -> Option<ModelConfig> {
        let requested = task_desc
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let base = self.ctx.model_config().ok()?;
        let fallback = self.ctx.fallback_context().ok()?;
        let selection =
            resolve_model_selection(&fallback, &base, "task", Some(requested), false).ok()?;
        let override_config = selection.effective;
        let task_id = task_desc
            .get("task_id")
            .map(py_str)
            .unwrap_or_else(|| "unknown".to_string());
        let activity = self.activity();
        let mut meta = Map::new();
        meta.insert("task_id".into(), Value::String(task_id.clone()));
        meta.insert(
            "requested_model".into(),
            Value::String(requested.to_string()),
        );
        meta.insert(
            "resolved_model".into(),
            Value::String(override_config.model.clone()),
        );
        meta.insert(
            "resolved_mode".into(),
            override_config
                .resolved_mode
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        let _ = activity.log(
            "model_override",
            ActivityFields {
                summary: t(
                    "pending_executor.model_override",
                    &[
                        ("requested", requested),
                        ("resolved", override_config.model.as_str()),
                    ],
                ),
                ctx: Some(format!("task:{task_id}")),
                meta,
                ..Default::default()
            },
        );
        Some(override_config)
    }

    fn finalize(
        &self,
        task_id: String,
        token: String,
        stop_kind: &mut String,
        task_desc: &Value,
        anima: &str,
    ) -> Result<()> {
        let manager = self.manager(false)?;
        let entry = manager.store.get(anima, &task_id, false)?;
        let status = entry
            .as_ref()
            .map(|e| e.status.as_str())
            .filter(|s| matches!(*s, "done" | "cancelled" | "delegated"))
            .unwrap_or("pending")
            .to_string();
        if let Some(entry) = &entry
            && *stop_kind == "normal"
            && let Some(meta_stop) = entry
                .meta
                .get("last_run_stop_kind")
                .filter(|v| py_truthy(v))
        {
            *stop_kind = py_str(meta_stop);
        }
        if status == "cancelled" && *stop_kind == "normal" {
            *stop_kind = "interrupted".to_string();
        }
        let mut child_still_live = false;
        if !token.is_empty() {
            let active = manager.store.active_attempts(anima)?;
            if let Some(active_attempt) = active
                .iter()
                .find(|item| item.get("token").map(py_str) == Some(token.clone()))
                && let Some(identity_json) = active_attempt.get("identity_json")
                && let Ok(owner) = serde_json::from_str::<Value>(&py_str(identity_json))
            {
                let child_pid = owner
                    .get("task_pid")
                    .filter(|v| py_truthy(v))
                    .or_else(|| owner.get("pid"));
                let not_self = child_pid
                    .map(py_str)
                    .is_none_or(|pid| pid != std::process::id().to_string());
                child_still_live = not_self && identity_liveness(&owner) != "dead";
            }
        }
        if !child_still_live && !token.is_empty() {
            let result_ref_path = format!("state/task_results/{task_id}/{token}.md");
            let result_ref = if self.ctx.anima_dir.join(&result_ref_path).is_file() {
                result_ref_path
            } else {
                String::new()
            };
            let declared_pending = status == "pending"
                && *stop_kind == "normal"
                && entry.as_ref().is_some_and(|e| {
                    e.meta
                        .get("last_run_declared_pending")
                        .is_some_and(py_truthy)
                });
            let background_notified = task_desc
                .get("_background_notification_handled")
                .is_some_and(py_truthy);
            manager.store.finish(
                &token,
                &status,
                stop_kind,
                None,
                &result_ref,
                !declared_pending && !background_notified,
            )?;
        }
        Ok(())
    }

    fn sync_task_queue(&self, task_id: &str, status: &str, summary: Option<&str>) -> Result<()> {
        let manager = self.manager(false)?;
        let entry = manager.get_task_by_id(task_id)?;
        let Some(entry) = entry else {
            return Ok(());
        };
        if entry.status == "cancelled" {
            return Ok(());
        }
        if entry.status != status && STICKY_STATUSES.contains(&entry.status.as_str()) {
            return Ok(());
        }
        let note = if status == "pending" {
            summary.filter(|s| !s.is_empty()).map(|s| {
                let mut map = Map::new();
                map.insert(
                    "last_run_note".into(),
                    Value::String(truncate_chars(s, 300)),
                );
                map
            })
        } else {
            None
        };
        manager.update(
            task_id,
            Some(status),
            if status == "pending" { None } else { summary },
            note.as_ref(),
        )?;
        Ok(())
    }

    fn record_run_ended(&self, task_id: &str, stop_kind: &str, note: Option<&str>) {
        if task_id.is_empty() {
            return;
        }
        let mut patch = Map::new();
        patch.insert(
            "last_run_ended_at".into(),
            Value::String(format_iso(&self.ctx.now())),
        );
        patch.insert(
            "last_run_stop_kind".into(),
            Value::String(stop_kind.to_string()),
        );
        if let Some(note) = note.filter(|s| !s.is_empty()) {
            patch.insert(
                "last_run_note".into(),
                Value::String(truncate_chars(note, 300)),
            );
        }
        if let Ok(manager) = self.manager(false) {
            let _ = manager.update_meta(task_id, &patch, None);
        }
    }

    fn mark_declared_pending(&self, task_id: &str) {
        let mut patch = Map::new();
        patch.insert("last_run_declared_pending".into(), Value::Bool(true));
        if let Ok(manager) = self.manager(false) {
            let _ = manager.update_meta(task_id, &patch, None);
        }
    }

    fn save_task_result(&self, task_id: &str, token: &str, content: &str) -> Result<PathBuf> {
        validate_component(task_id, "task_id")?;
        let path = if token.is_empty() {
            self.ctx
                .anima_dir
                .join("state")
                .join("task_results")
                .join(format!("{task_id}.md"))
        } else {
            validate_component(token, "attempt_token")?;
            self.ctx
                .anima_dir
                .join("state")
                .join("task_results")
                .join(task_id)
                .join(format!("{token}.md"))
        };
        atomic_write_text(
            &path,
            &truncate_chars(content, TASK_RESULT_MAX_CHARS),
            None,
            false,
        )?;
        Ok(path)
    }

    fn cleanup_task_scratch(&self, task_id: &str) {
        let status = self
            .manager(true)
            .and_then(|m| m.get_task_by_id(task_id))
            .ok()
            .flatten()
            .map(|entry| entry.status);
        let Some(status) = status else {
            return;
        };
        if status != "done" && status != "cancelled" {
            return;
        }
        let root = crate::policy::resolve(&self.ctx.anima_dir).join("scratch");
        if root.is_symlink() {
            return;
        }
        let dir = root.join(format!(
            "task-{}",
            crate::rt::engine::workspace::safe_scratch_component(task_id, "unknown")
        ));
        if dir.is_symlink() || !dir.is_dir() {
            let _ = fs::remove_file(&dir);
        } else {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    fn activity(&self) -> ActivityLogger {
        ActivityLogger::with_clock_arc(self.ctx.anima_dir.clone(), self.ctx.clock.clone())
    }

    fn manager(&self, read_only: bool) -> Result<TaskQueueManager> {
        let db_path = task_database_path(&self.ctx.anima_dir);
        let clock = self.ctx.clock.clone();
        let token: crate::rt::board::store::TokenFn =
            Arc::new(|| uuid::Uuid::new_v4().simple().to_string());
        let board = Board::open_with(&db_path, read_only, clock, token)?;
        Ok(TaskQueueManager::with_board(&self.ctx.anima_dir, board))
    }

    fn worker_pool_size(&self) -> usize {
        worker_pool_size(&self.ctx.data_dir, &self.ctx.anima_dir)
    }
}

struct RunInfo {
    task_id: String,
    title: String,
    trigger: String,
    task_meta: Map<String, Value>,
    activity: ActivityLogger,
}

enum LlmRunOutcome {
    Result(String),
    Cancelled,
}

enum UnderOutcome {
    Result(String),
    Cancelled,
}

#[derive(Debug)]
struct TaskRunError {
    kind: &'static str,
    message: String,
}

impl TaskRunError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn topological_sort(tasks: Vec<Value>) -> Result<Vec<Value>> {
    let mut task_map: HashMap<String, Value> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for task in tasks {
        let task_id = task.get("task_id").map(py_str).unwrap_or_default();
        task_map.insert(task_id.clone(), task);
        order.push(task_id);
    }
    let mut in_degree: HashMap<String, i64> = order.iter().map(|id| (id.clone(), 0)).collect();
    for task_id in &order {
        if let Some(task) = task_map.get(task_id)
            && let Some(Value::Array(deps)) = task.get("depends_on")
        {
            for dep in deps {
                let dep = py_str(dep);
                if in_degree.contains_key(&dep) {
                    *in_degree.entry(task_id.clone()).or_default() += 1;
                }
            }
        }
    }
    let mut queue: Vec<String> = order
        .iter()
        .filter(|id| in_degree.get(*id) == Some(&0))
        .cloned()
        .collect();
    let mut result = Vec::new();
    while !queue.is_empty() {
        let task_id = queue.remove(0);
        if let Some(task) = task_map.get(&task_id) {
            result.push(task.clone());
        }
        for other in &order {
            let has_dep = task_map
                .get(other)
                .and_then(|t| t.get("depends_on"))
                .and_then(Value::as_array)
                .is_some_and(|deps| deps.iter().any(|d| py_str(d) == task_id));
            if has_dep {
                let degree = in_degree.entry(other.clone()).or_default();
                *degree -= 1;
                if *degree == 0 {
                    queue.push(other.clone());
                }
            }
        }
    }
    if result.len() != order.len() {
        bail!("Cycle detected in task dependencies");
    }
    Ok(result)
}

fn classify_task_result(result: &str) -> (String, String) {
    match result {
        SENTINEL_CANCELLED => (
            "cancelled".to_string(),
            t("pending_executor.task_cancelled", &[]),
        ),
        SENTINEL_BUDGET_SKIPPED => (
            "pending".to_string(),
            "execution skipped because token budget is unavailable".to_string(),
        ),
        SENTINEL_UNDECLARED => (
            "pending".to_string(),
            "run ended without a completion declaration".to_string(),
        ),
        other => ("done".to_string(), truncate_chars(other, 200)),
    }
}

fn completed_results(
    store: &Board,
    anima: &str,
    task_desc: &Value,
) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();
    let Some(Value::Array(deps)) = task_desc.get("depends_on") else {
        return Ok(result);
    };
    for dependency in deps {
        let dep = py_str(dependency);
        if let Some(prerequisite) = store.get(anima, &dep, false)? {
            let value = prerequisite
                .meta
                .get("result_note")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| prerequisite.summary.clone());
            result.insert(dep, value);
        }
    }
    Ok(result)
}

fn completed_results_from_task(task_desc: &Value) -> HashMap<String, String> {
    let mut result = HashMap::new();
    if let Some(Value::Object(map)) = task_desc.get("_completed_results") {
        for (key, value) in map {
            result.insert(key.clone(), py_str(value));
        }
    }
    result
}

fn task_activity_identity(task_desc: &Value) -> (String, String, String) {
    let task_id = task_desc
        .get("task_id")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "unknown".to_string());
    let description = task_desc
        .get("description")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let mut title = task_desc
        .get("title")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if title.is_empty() {
        title = description
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| truncate_chars(line.trim(), 100))
            .unwrap_or_default();
    }
    if title.is_empty() {
        title = task_id.clone();
    }
    (task_id, title, description)
}

fn task_thread_id(task_id: &str) -> String {
    let valid = !task_id.is_empty()
        && task_id.len() <= 36
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if valid {
        task_id.to_string()
    } else {
        format!(
            "task-{}",
            crate::rt::runtime::command_cron::exec::sha1_hex(task_id.as_bytes())
        )
        .chars()
        .take(36)
        .collect()
    }
}

fn validate_component(value: &str, label: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if !valid {
        bail!("invalid {label}: {value:?}");
    }
    Ok(())
}

/// v1 `resolve_background_worker_pool_size` (`core/config/schemas.py:545-588`).
fn worker_pool_size(data_dir: &Path, anima_dir: &Path) -> usize {
    let path = crate::rt::config::config_path(Some(data_dir));
    let configured = if path.is_file() {
        crate::rt::config::load_config(&path)
            .map(|cfg| cfg.background_task.worker_pool_size)
            .unwrap_or(1)
    } else {
        1
    };
    let default = if (1..=10).contains(&configured) {
        configured
    } else {
        1
    };
    let override_size = crate::rt::state::read_status(anima_dir)
        .get("background_worker_pool_size")
        .and_then(Value::as_i64);
    match override_size {
        Some(value) if (1..=10).contains(&value) => value as usize,
        _ => default as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_known_vector() {
        assert_eq!(
            crate::rt::runtime::command_cron::exec::sha1_hex(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn thread_id_safe_passthrough_and_hash() {
        assert_eq!(task_thread_id("task-abc_123"), "task-abc_123");
        let hashed = task_thread_id("task/with spaces and a very long id that needs hashing");
        assert!(hashed.starts_with("task-"));
        assert_eq!(hashed.chars().count(), 36);
    }

    #[test]
    fn topological_sort_orders_dependencies_fifo() {
        let tasks = vec![
            json!({"task_id": "b", "depends_on": ["a"]}),
            json!({"task_id": "a"}),
            json!({"task_id": "c", "depends_on": ["a", "b"]}),
        ];
        let ordered = topological_sort(tasks).unwrap();
        let ids: Vec<String> = ordered.iter().map(|t| py_str(&t["task_id"])).collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[test]
    fn classify_sentinels() {
        assert_eq!(classify_task_result(SENTINEL_CANCELLED).0, "cancelled");
        assert_eq!(classify_task_result(SENTINEL_BUDGET_SKIPPED).0, "pending");
        assert_eq!(classify_task_result(SENTINEL_UNDECLARED).0, "pending");
        assert_eq!(classify_task_result("done!").0, "done");
    }

    use crate::rt::runtime::cycle::CycleSpec;
    use crate::rt::runtime::lanes::testing::{fixed_clock, lane_data, recording_run_cycle};
    use std::path::Component;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("task_lane")
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).expect("create copy dir");
        for entry in fs::read_dir(src).expect("read dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                copy_dir(&path, &dst.join(entry.file_name()));
            } else {
                fs::copy(&path, dst.join(entry.file_name())).expect("copy file");
            }
        }
    }

    fn json_from_sqlite_ref(value: rusqlite::types::ValueRef<'_>) -> Value {
        use rusqlite::types::ValueRef;
        match value {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(i) => json!(i),
            ValueRef::Real(f) => json!(f),
            ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        }
    }

    fn normalize_identity(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    if key == "pid" || key == "task_pid" {
                        out.insert(key.clone(), Value::String("<PID>".into()));
                    } else if key == "process_start_time" {
                        out.insert(key.clone(), Value::String("<START>".into()));
                    } else {
                        out.insert(key.clone(), normalize_identity(item));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    fn canonical_sort_json(value: &Value) -> String {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let parts: Vec<String> = keys
                    .iter()
                    .map(|key| {
                        format!(
                            "{}: {}",
                            serde_json::to_string(key).expect("key json"),
                            canonical_sort_json(&map[*key])
                        )
                    })
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Array(items) => {
                let parts: Vec<String> = items.iter().map(canonical_sort_json).collect();
                format!("[{}]", parts.join(", "))
            }
            other => serde_json::to_string(other).expect("scalar json"),
        }
    }

    fn dump_tables(db_path: &Path) -> Value {
        const TABLES: [&str; 9] = [
            "tasks",
            "task_attempts",
            "task_aliases",
            "task_imports",
            "task_wakeups",
            "task_waits",
            "task_claim_control",
            "task_leases",
            "task_delegation_keys",
        ];
        let conn = rusqlite::Connection::open(db_path).expect("open board");
        let mut out = Map::new();
        for table in TABLES {
            let exists = conn
                .query_row(
                    "SELECT name FROM sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get::<_, String>(0),
                )
                .is_ok();
            let mut rows = Vec::new();
            if exists {
                let mut stmt = conn
                    .prepare(&format!("SELECT * FROM {table}"))
                    .expect("prepare table");
                let columns: Vec<String> = stmt
                    .column_names()
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect();
                let mut query = stmt.query([]).expect("query table");
                while let Some(row) = query.next().expect("next row") {
                    let mut obj = Map::new();
                    for (i, column) in columns.iter().enumerate() {
                        let value = json_from_sqlite_ref(row.get_ref(i).expect("column ref"));
                        let value = match column.as_str() {
                            "entry_json" | "input_json" | "report_json" | "identity_json"
                                if value.as_str().is_some_and(|s| !s.is_empty()) =>
                            {
                                serde_json::from_str(value.as_str().unwrap()).unwrap_or(value)
                            }
                            _ => value,
                        };
                        let value = if column == "identity_json" {
                            normalize_identity(&value)
                        } else {
                            value
                        };
                        obj.insert(column.clone(), value);
                    }
                    rows.push(Value::Object(obj));
                }
            }
            rows.sort_by_key(canonical_sort_json);
            out.insert(table.to_string(), Value::Array(rows));
        }
        Value::Object(out)
    }

    fn collect_tokens_from_value(value: &Value, tokens: &mut HashSet<String>) {
        match value {
            Value::String(s) => {
                let bytes = s.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i].is_ascii_hexdigit() {
                        let start = i;
                        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                            i += 1;
                        }
                        if i - start == 32 {
                            tokens.insert(s[start..i].to_string());
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_tokens_from_value(item, tokens);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    collect_tokens_from_value(item, tokens);
                }
            }
            _ => {}
        }
    }

    fn normalize_text_with(value: &str, data_path: &str, tokens: &[String]) -> String {
        let mut replacements: Vec<(String, &str)> = vec![(data_path.to_string(), "<DATA>")];
        if let Ok(cwd) = std::env::current_dir() {
            let cwd = cwd.to_string_lossy().into_owned();
            if !cwd.is_empty() {
                replacements.push((cwd, "<CWD>"));
            }
        }
        replacements.extend(tokens.iter().map(|token| (token.clone(), "<TOKEN>")));
        replacements.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
        let mut out = value.to_string();
        for (replacement, marker) in replacements {
            if !replacement.is_empty() {
                out = out.replace(&replacement, marker);
            }
        }
        out
    }

    fn normalize_tree_with(value: &Value, data_path: &str, tokens: &[String]) -> Value {
        match value {
            Value::String(s) => Value::String(normalize_text_with(s, data_path, tokens)),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| normalize_tree_with(item, data_path, tokens))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    let new_key = normalize_text_with(key, data_path, tokens);
                    let item = if key == "identity_json" && item.is_object() {
                        normalize_identity(item)
                    } else {
                        normalize_tree_with(item, data_path, tokens)
                    };
                    out.insert(new_key, item);
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    fn snapshot_files_at(base: &Path, dir: &Path) -> Map<String, Value> {
        fn walk(base: &Path, dir: &Path, out: &mut Map<String, Value>) {
            if !dir.is_dir() {
                return;
            }
            let mut entries: Vec<_> = fs::read_dir(dir)
                .expect("read snapshot dir")
                .map(|entry| entry.expect("entry").path())
                .collect();
            entries.sort();
            for path in entries {
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path.is_file() {
                    let rel = path
                        .strip_prefix(base)
                        .expect("relative")
                        .components()
                        .map(|c| match c {
                            Component::Normal(name) => name.to_string_lossy().into_owned(),
                            _ => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join("/");
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    out.insert(rel, Value::String(text));
                }
            }
        }
        let mut out = Map::new();
        walk(base, dir, &mut out);
        out
    }

    fn snapshot_json_map(base: &Path, dir: &Path) -> Map<String, Value> {
        let mut out = Map::new();
        let files = snapshot_files_at(base, dir);
        for (key, value) in files {
            let parsed = value
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or(value);
            out.insert(key, parsed);
        }
        out
    }

    fn snapshot_activity(base: &Path, dir: &Path) -> Value {
        let mut out = Map::new();
        let files = snapshot_files_at(base, dir);
        for (key, value) in files {
            if !key.ends_with(".jsonl") {
                continue;
            }
            let mut lines = Vec::new();
            if let Some(text) = value.as_str() {
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    lines.push(
                        serde_json::from_str::<Value>(line)
                            .unwrap_or_else(|_| Value::String(line.to_string())),
                    );
                }
            }
            out.insert(key, Value::Array(lines));
        }
        Value::Object(out)
    }

    fn normalize_map(map: Map<String, Value>, data_path: &str, tokens: &[String]) -> Value {
        normalize_tree_with(&Value::Object(map), data_path, tokens)
    }

    fn scenario_result(case: &str, spec: &CycleSpec) -> CycleResult {
        match case {
            "llm_done" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Lane task completed.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            },
            "error" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "error".into(),
                summary: "model exploded".into(),
                stop_kind: "stream_error".into(),
                ..Default::default()
            },
            "empty" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: String::new(),
                stop_kind: "normal".into(),
                ..Default::default()
            },
            "dependency" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Dependent task completed.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            },
            "model_override" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Override task done.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            },
            "cancel" => CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "ignored by cancellation".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            },
            other => panic!("unknown case {other}"),
        }
    }

    fn scenario_declare(case: &str) -> Option<(&'static str, &'static str, &'static str)> {
        match case {
            "llm_done" => Some(("llm-done", "done", "Lane task completed.")),
            "dependency" => Some(("dep-task", "done", "Dependent task completed.")),
            "model_override" => Some(("override-task", "done", "Override task done.")),
            "cancel" => Some(("cancel-task", "cancelled", "ignored by cancellation")),
            _ => None,
        }
    }

    fn override_subset(value: &Value) -> Option<Value> {
        let obj = value.as_object()?;
        let mut out = Map::new();
        for key in [
            "model",
            "fallback_models",
            "max_tokens",
            "credential",
            "credential_type",
            "api_key",
            "api_base_url",
            "execution_mode",
            "resolved_mode",
        ] {
            out.insert(
                key.to_string(),
                obj.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        Some(Value::Object(out))
    }

    fn manager_at(anima_dir: &Path) -> TaskQueueManager {
        let db_path = task_database_path(anima_dir);
        let board = Board::open_with(
            &db_path,
            false,
            fixed_clock("2026-12-20T10:00:00+09:00"),
            Arc::new(|| "test-token".to_string()),
        )
        .expect("board");
        TaskQueueManager::with_board(anima_dir, board)
    }

    fn llm_payload(task_id: &str, title: &str) -> Value {
        json!({
            "task_id": task_id,
            "title": title,
            "description": format!("Run {task_id}."),
            "task_type": "llm",
            "submitted_by": "human",
            "context": "Context body.",
            "reply_to": {"name": "hina"}
        })
    }

    fn submit_task(lane: &TaskLane, payload: Value) -> Value {
        let map = payload.as_object().expect("payload object").clone();
        manager_at(&lane.ctx.anima_dir)
            .submit(&map, "human", None, false)
            .expect("submit");
        payload
    }

    fn task_entry(lane: &TaskLane, task_id: &str) -> Option<crate::rt::board::entry::TaskEntry> {
        lane.manager(false)
            .expect("manager")
            .get_task_by_id(task_id)
            .expect("entry")
    }

    fn attempt_rows(lane: &TaskLane) -> Vec<Value> {
        let tables = dump_tables(&task_database_path(&lane.ctx.anima_dir));
        tables["task_attempts"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn activity_events(lane: &TaskLane, event: &str) -> Vec<Value> {
        let snapshot =
            snapshot_activity(&lane.ctx.data_dir, &lane.ctx.anima_dir.join("activity_log"));
        let mut out = Vec::new();
        if let Value::Object(map) = snapshot {
            for lines in map.values() {
                if let Some(lines) = lines.as_array() {
                    for line in lines {
                        let kind = line
                            .get("type")
                            .or_else(|| line.get("event"))
                            .and_then(Value::as_str);
                        if kind == Some(event) {
                            out.push(line.clone());
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    fn worker_pool_size_uses_config_and_status_override() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 1);
        let lane = TaskLane::new(ctx.clone()).expect("task lane");
        assert_eq!(lane.workers.available_permits(), 1);

        let cfg_path = crate::rt::config::config_path(Some(&ctx.data_dir));
        let mut cfg: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).expect("config"))
            .expect("config json");
        cfg["background_task"] = json!({"worker_pool_size": 3});
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&cfg).expect("config"),
        )
        .expect("write");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 3);

        let status_path = ctx.anima_dir.join("status.json");
        fs::write(
            &status_path,
            r#"{"enabled": true, "background_worker_pool_size": 4}"#,
        )
        .expect("status");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 4);
        let lane = TaskLane::new(ctx.clone()).expect("task lane");
        assert_eq!(lane.workers.available_permits(), 4);

        fs::write(
            &status_path,
            r#"{"enabled": true, "background_worker_pool_size": true}"#,
        )
        .expect("status");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 3);
        fs::write(
            &status_path,
            r#"{"enabled": true, "background_worker_pool_size": 0}"#,
        )
        .expect("status");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 3);
        fs::write(
            &status_path,
            r#"{"enabled": true, "background_worker_pool_size": 10}"#,
        )
        .expect("status");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 10);

        cfg["background_task"] = json!({"worker_pool_size": 11});
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&cfg).expect("config"),
        )
        .expect("write");
        fs::write(&status_path, r#"{"enabled": true}"#).expect("status");
        assert_eq!(worker_pool_size(&ctx.data_dir, &ctx.anima_dir), 1);
    }

    #[test]
    fn topological_sort_rejects_cycles() {
        let tasks = vec![
            json!({"task_id": "a", "depends_on": ["b"]}),
            json!({"task_id": "b", "depends_on": ["a"]}),
        ];
        assert!(topological_sort(tasks).is_err());
    }

    #[test]
    fn claim_pending_orders_dependencies_and_honors_pool_size() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        fs::write(
            ctx.anima_dir.join("status.json"),
            r#"{"enabled": true, "background_worker_pool_size": 2}"#,
        )
        .expect("status");
        let lane = TaskLane::new(ctx).expect("task lane");
        let mut c = llm_payload("dep-c", "C");
        c["depends_on"] = json!(["dep-b"]);
        submit_task(&lane, c);
        let mut b = llm_payload("dep-b", "B");
        b["depends_on"] = json!(["dep-a"]);
        submit_task(&lane, b);
        submit_task(&lane, llm_payload("dep-a", "A"));
        submit_task(&lane, llm_payload("indep", "Independent"));

        let claims = lane.claim_pending().expect("claims");
        let ids: Vec<String> = claims.iter().map(|task| py_str(&task["task_id"])).collect();
        assert_eq!(ids, vec!["dep-a", "indep"]);

        let (_tmp2, ctx2, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        fs::write(
            ctx2.anima_dir.join("status.json"),
            r#"{"enabled": true, "background_worker_pool_size": 2}"#,
        )
        .expect("status");
        let lane2 = TaskLane::new(ctx2).expect("task lane");
        submit_task(&lane2, llm_payload("pool-a", "Pool A"));
        submit_task(&lane2, llm_payload("pool-b", "Pool B"));
        submit_task(&lane2, llm_payload("pool-c", "Pool C"));
        let pool_claims = lane2.claim_pending().expect("pool claims");
        let pool_ids: Vec<String> = pool_claims
            .iter()
            .map(|task| py_str(&task["task_id"]))
            .collect();
        assert_eq!(pool_ids, vec!["pool-a", "pool-b"]);
    }

    #[tokio::test]
    async fn cancel_interrupt_marks_attempt_interrupted_without_result_file() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("cancel-watch", "Cancel watch")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let respond_dir = dir.clone();
        let (run, seen) = recording_run_cycle(move |spec| {
            manager_at(&respond_dir).update_status(
                "cancel-watch",
                "cancelled",
                Some("cancelled by test"),
            )?;
            if let Some(flag) = &spec.interrupt {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "ignored by cancellation".into(),
                stop_kind: "interrupted".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let scratch = lane.ctx.anima_dir.join("scratch").join("task-cancel-watch");
        fs::create_dir_all(&scratch).expect("scratch");
        fs::write(scratch.join("work.txt"), "temp").expect("scratch file");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        lane.execute(claims[0].clone()).await.expect("execute");

        assert_eq!(seen.lock().unwrap().len(), 1);
        // The LLM task cycle runs as v1's task runner (task_runner.py:1056), not as `anima`.
        assert_eq!(
            seen.lock().unwrap()[0].extra_env,
            vec![(
                crate::rt::settings_store::PROCESS_ROLE_ENV.to_string(),
                "task_runner".to_string()
            )]
        );
        assert!(!scratch.exists(), "terminal scratch is cleaned up");
        let result_path = lane
            .ctx
            .anima_dir
            .join("state")
            .join("task_results")
            .join("cancel-watch")
            .join(format!("{token}.md"));
        assert!(
            !result_path.exists(),
            "interrupt cancellation saves no result"
        );
        let entry = task_entry(&lane, "cancel-watch").expect("entry");
        assert_eq!(entry.status, "cancelled");
        assert_eq!(entry.meta["last_run_stop_kind"], "interrupted");
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["stop_kind"], "interrupted");
        assert_eq!(attempts[0]["result_ref"], "");
        let ends = activity_events(&lane, "task_exec_end");
        let end = ends.last().expect("end activity");
        assert_eq!(end["meta"]["status"], "cancelled");
        assert!(end["meta"].get("result").is_none());
        assert!(
            end.get("content")
                .is_none_or(|value| value.is_null() || value.as_str() == Some(""))
        );
    }

    #[tokio::test]
    async fn cancel_watcher_aborts_uncooperative_cycle_after_entry_cancelled() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("watch-cancel", "Watch cancel")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let watch_dir = dir.clone();
        ctx.run_cycle = Arc::new(move |spec| {
            let dir = watch_dir.clone();
            Box::pin(async move {
                manager_at(&dir).update_status(
                    "watch-cancel",
                    "cancelled",
                    Some("cancelled by watcher"),
                )?;
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(CycleResult {
                    trigger: spec.trigger.clone(),
                    action: "responded".into(),
                    summary: "ignored".into(),
                    stop_kind: "normal".into(),
                    ..Default::default()
                })
            })
        });
        let lane = TaskLane::new(ctx).expect("task lane");
        let scratch = lane.ctx.anima_dir.join("scratch").join("task-watch-cancel");
        fs::create_dir_all(&scratch).expect("scratch");
        fs::write(scratch.join("work.txt"), "temp").expect("scratch file");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        tokio::time::timeout(Duration::from_millis(500), lane.execute(claims[0].clone()))
            .await
            .expect("watcher aborts promptly")
            .expect("execute");
        assert!(!scratch.exists());
        let result_path = lane
            .ctx
            .anima_dir
            .join("state")
            .join("task_results")
            .join("watch-cancel")
            .join(format!("{token}.md"));
        assert!(!result_path.exists());
        let entry = task_entry(&lane, "watch-cancel").expect("entry");
        assert_eq!(entry.status, "cancelled");
        assert_eq!(entry.meta["last_run_stop_kind"], "interrupted");
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["stop_kind"], "interrupted");
        assert_eq!(attempts[0]["result_ref"], "");
        let ends = activity_events(&lane, "task_exec_end");
        let end = ends.last().expect("end activity");
        assert_eq!(end["meta"]["status"], "cancelled");
        assert!(end["meta"].get("result").is_none());
    }

    #[tokio::test]
    async fn pre_cancelled_entry_returns_sentinel_without_running_cycle() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("pre-cancelled", "Pre cancelled")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let (run, seen) =
            recording_run_cycle(|_| panic!("cycle must not run for pre-cancelled task"));
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let scratch = lane
            .ctx
            .anima_dir
            .join("scratch")
            .join("task-pre-cancelled");
        fs::create_dir_all(&scratch).expect("scratch");
        fs::write(scratch.join("work.txt"), "temp").expect("scratch file");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        manager_at(&lane.ctx.anima_dir)
            .update_status("pre-cancelled", "cancelled", Some("already cancelled"))
            .expect("cancel");
        lane.execute(claims[0].clone()).await.expect("execute");

        assert!(seen.lock().unwrap().is_empty());
        let result_path = lane
            .ctx
            .anima_dir
            .join("state")
            .join("task_results")
            .join("pre-cancelled")
            .join(format!("{token}.md"));
        assert_eq!(
            fs::read_to_string(&result_path).expect("result"),
            "(cancelled)"
        );
        assert!(scratch.exists(), "early gate skips scratch cleanup like v1");
        let entry = task_entry(&lane, "pre-cancelled").expect("entry");
        assert_eq!(entry.status, "cancelled");
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["stop_kind"], "interrupted");
        assert_eq!(
            attempts[0]["result_ref"],
            format!("state/task_results/pre-cancelled/{token}.md")
        );
        let ends = activity_events(&lane, "task_exec_end");
        let end = ends.last().expect("end activity");
        assert_eq!(end["meta"]["status"], "cancelled");
        assert_eq!(end["meta"]["result"], "(cancelled)");
        assert_eq!(end["content"], "(cancelled)");
    }

    #[tokio::test]
    async fn record_attempt_reported_to_reads_only_successful_task_lines() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("reported-task", "Reported task")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let thread_id = task_thread_id("reported-task");
        let replied_dir = dir.join("run").join("replied_to").join("task");
        fs::create_dir_all(&replied_dir).expect("replied dir");
        let replied_path = replied_dir.join(format!("{thread_id}.jsonl"));
        fs::write(
            &replied_path,
            json!({
                "to": "old",
                "success": true,
                "session_type": "task",
                "thread_id": thread_id
            })
            .to_string()
                + "\n",
        )
        .expect("old replied line");
        let respond_dir = dir.clone();
        let respond_thread = thread_id.clone();
        let (run, _seen) = recording_run_cycle(move |spec| {
            manager_at(&respond_dir).update_status(
                "reported-task",
                "done",
                Some("Reported done."),
            )?;
            let path = respond_dir
                .join("run")
                .join("replied_to")
                .join("task")
                .join(format!("{respond_thread}.jsonl"));
            let mut appended = String::new();
            for (to, success, session_type) in [
                ("bob", true, "task"),
                ("alice", true, "task"),
                ("carol", false, "task"),
                ("dave", true, "other"),
                ("bob", true, "task"),
            ] {
                appended.push_str(
                    &json!({
                        "to": to,
                        "success": success,
                        "session_type": session_type,
                        "thread_id": respond_thread
                    })
                    .to_string(),
                );
                appended.push('\n');
            }
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open replied log");
            file.write_all(appended.as_bytes())
                .expect("append replied log");
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Reported done.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        lane.execute(claims[0].clone()).await.expect("execute");

        let entry = task_entry(&lane, "reported-task").expect("entry");
        assert_eq!(entry.meta["reported_to"], json!(["alice", "bob"]));
    }

    #[tokio::test]
    async fn declared_pending_suppresses_wakeup_and_keeps_undeclared_result() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("declare-pending", "Declare pending")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let respond_dir = dir.clone();
        let (run, _seen) = recording_run_cycle(move |spec| {
            manager_at(&respond_dir).update_status(
                "declare-pending",
                "pending",
                Some("Still going."),
            )?;
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Later.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let scratch = lane
            .ctx
            .anima_dir
            .join("scratch")
            .join("task-declare-pending");
        fs::create_dir_all(&scratch).expect("scratch");
        fs::write(scratch.join("work.txt"), "temp").expect("scratch file");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        lane.execute(claims[0].clone()).await.expect("execute");

        let entry = task_entry(&lane, "declare-pending").expect("entry");
        assert_eq!(entry.status, "pending");
        assert_eq!(entry.meta["last_run_declared_pending"], json!(true));
        assert_eq!(entry.meta["last_run_stop_kind"], "normal");
        assert_eq!(
            entry.meta["last_run_note"],
            "run ended without a completion declaration"
        );
        let result_path = lane
            .ctx
            .anima_dir
            .join("state")
            .join("task_results")
            .join("declare-pending")
            .join(format!("{token}.md"));
        assert_eq!(
            fs::read_to_string(&result_path).expect("result"),
            "(undeclared)\n\nLater."
        );
        assert!(scratch.exists(), "pending tasks keep scratch");
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts[0]["stop_kind"], "normal");
        assert_eq!(
            attempts[0]["result_ref"],
            format!("state/task_results/declare-pending/{token}.md")
        );
        let tables = dump_tables(&task_database_path(&lane.ctx.anima_dir));
        assert!(tables["task_wakeups"].as_array().is_some_and(Vec::is_empty));
        let ends = activity_events(&lane, "task_exec_end");
        let end = ends.last().expect("end activity");
        assert_eq!(end["meta"]["status"], "undeclared");
        assert_eq!(end["content"], "(undeclared)");
    }

    #[tokio::test]
    async fn dependency_prompt_uses_summary_and_includes_active_siblings() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        let manager = manager_at(&dir);
        manager
            .submit(
                llm_payload("dep-a", "Dependency A")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit dep");
        manager
            .update_status("dep-a", "done", Some("Prereq summary only."))
            .expect("mark done");
        manager
            .submit(
                llm_payload("sibling-running", "Sibling")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit sibling");
        manager
            .update_status(
                "sibling-running",
                "in_progress",
                Some("Sibling summary line."),
            )
            .expect("mark sibling");
        let mut target = llm_payload("dep-target", "Target");
        target["depends_on"] = json!(["dep-a"]);
        manager
            .submit(target.as_object().expect("payload"), "human", None, false)
            .expect("submit target");
        let respond_dir = dir.clone();
        let (run, seen) = recording_run_cycle(move |spec| {
            manager_at(&respond_dir).update_status(
                "dep-target",
                "done",
                Some("Done with dependency."),
            )?;
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Done with dependency.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0]["task_id"], "dep-target");
        lane.execute(claims[0].clone()).await.expect("execute");

        let specs = seen.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert!(specs[0].prompt.contains("Prereq summary only."));
        assert!(specs[0].prompt.contains("Sibling summary line."));
    }

    #[test]
    fn model_override_ignores_invalid_requests_and_trims_valid_model() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let lane = TaskLane::new(ctx).expect("task lane");
        assert!(
            lane.task_model_config_override(&json!({"task_id": "m1"}))
                .is_none()
        );
        assert!(
            lane.task_model_config_override(&json!({"task_id": "m1", "model": 7}))
                .is_none()
        );
        assert!(
            lane.task_model_config_override(&json!({"task_id": "m1", "model": "   "}))
                .is_none()
        );
        let overridden = lane
            .task_model_config_override(&json!({"task_id": "m1", "model": "  openai/other  "}))
            .expect("override");
        assert_eq!(overridden.model, "openai/other");
        let events = activity_events(&lane, "model_override");
        let last = events.last().expect("model_override activity");
        assert_eq!(last["meta"]["requested_model"], "openai/other");
        assert_eq!(last["meta"]["resolved_model"], "openai/other");
    }

    #[tokio::test]
    async fn tokenless_done_sends_completion_notification_and_result() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("notify-ok", "Notify ok")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit ok");
        let respond_dir = dir.clone();
        let (run, _seen) = recording_run_cycle(move |spec| {
            manager_at(&respond_dir).update_status("notify-ok", "done", Some("Notify result."))?;
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Notify result.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        lane.execute(llm_payload("notify-ok", "Notify ok"))
            .await
            .expect("execute ok");

        let results_dir = lane.ctx.anima_dir.join("state").join("task_results");
        assert_eq!(
            fs::read_to_string(results_dir.join("notify-ok.md")).expect("ok result"),
            "Notify result."
        );
        let ok_entry = task_entry(&lane, "notify-ok").expect("ok entry");
        assert_eq!(ok_entry.status, "done");
        let inbox = snapshot_json_map(&lane.ctx.data_dir, &lane.ctx.data_dir.join("shared/inbox"));
        assert_eq!(inbox.len(), 1);
        let msg = inbox.values().next().expect("notification message");
        assert_eq!(msg["to_person"], "hina");
        let content = msg["content"].as_str().expect("message content");
        assert!(content.contains("notify-ok"));
        assert!(content.contains("Notify result."));
        assert!(!activity_events(&lane, "message_sent").is_empty());
        assert!(activity_events(&lane, "error").is_empty());
    }

    #[tokio::test]
    async fn completed_task_records_one_company_timeline_item() {
        // v1 pending_executor.py:928-936: record_activity(via="task", text=result, label=title)
        // when the hub timeline is enabled and the anima belongs to the hub company.
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        let cfg_path = crate::rt::config::config_path(Some(&ctx.data_dir));
        let mut cfg: Value =
            serde_json::from_str(&fs::read_to_string(&cfg_path).expect("config")).expect("json");
        cfg["hub"] = json!({"timeline_enabled": true, "company": "acme"});
        fs::write(&cfg_path, serde_json::to_string(&cfg).expect("config text")).expect("write");
        let status_path = dir.join("status.json");
        let mut status: Value = fs::read_to_string(&status_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        status["company"] = json!("acme");
        fs::write(
            &status_path,
            serde_json::to_string(&status).expect("status"),
        )
        .expect("write");
        for (id, title) in [("tl-ok", "Timeline ok"), ("tl-err", "Timeline err")] {
            manager_at(&dir)
                .submit(
                    llm_payload(id, title).as_object().expect("payload"),
                    "human",
                    None,
                    false,
                )
                .expect("submit");
        }
        let respond_dir = dir.clone();
        let (run, _seen) = recording_run_cycle(move |spec| {
            if spec.prompt.contains("tl-err") {
                return Ok(CycleResult {
                    trigger: spec.trigger.clone(),
                    action: "error".into(),
                    summary: "model exploded".into(),
                    stop_kind: "normal".into(),
                    ..Default::default()
                });
            }
            manager_at(&respond_dir).update_status("tl-ok", "done", Some("Timeline result."))?;
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "Timeline result.".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        lane.execute(llm_payload("tl-ok", "Timeline ok"))
            .await
            .expect("execute ok");
        let _ = lane.execute(llm_payload("tl-err", "Timeline err")).await;

        let timeline_dir = lane.ctx.data_dir.join("shared").join("timeline");
        let files = snapshot_files_at(&lane.ctx.data_dir, &timeline_dir);
        let lines: Vec<Value> = files
            .values()
            .filter_map(Value::as_str)
            .flat_map(|text| text.lines().map(str::to_string).collect::<Vec<_>>())
            .map(|line| serde_json::from_str(&line).expect("timeline line"))
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "only the completed task is recorded: {lines:?}"
        );
        assert_eq!(lines[0]["kind"], "activity");
        assert_eq!(lines[0]["via"], "task");
        assert_eq!(lines[0]["label"], "Timeline ok");
        assert_eq!(lines[0]["text"], "Timeline result.");
        assert_eq!(lines[0]["from"], "hina");
        assert_eq!(lines[0]["company"], "acme");
    }

    #[tokio::test]
    async fn tokenless_error_sends_failure_notification_and_result() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("notify-fail", "Notify fail")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit fail");
        let respond_dir = dir.clone();
        let (run, _seen) = recording_run_cycle(move |spec| {
            let _ = &respond_dir;
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "error".into(),
                summary: "boom".into(),
                stop_kind: "stream_error".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        lane.execute(llm_payload("notify-fail", "Notify fail"))
            .await
            .expect("execute fail");

        let results_dir = lane.ctx.anima_dir.join("state").join("task_results");
        assert_eq!(
            fs::read_to_string(results_dir.join("notify-fail.md")).expect("fail result"),
            "RuntimeError: boom"
        );
        let fail_entry = task_entry(&lane, "notify-fail").expect("fail entry");
        assert_eq!(fail_entry.status, "pending");
        assert_eq!(fail_entry.meta["last_run_stop_kind"], "crash");
        assert_eq!(fail_entry.meta["last_run_note"], "RuntimeError: boom");
        let inbox = snapshot_json_map(&lane.ctx.data_dir, &lane.ctx.data_dir.join("shared/inbox"));
        assert_eq!(inbox.len(), 1);
        let msg = inbox.values().next().expect("notification message");
        assert_eq!(msg["to_person"], "hina");
        let content = msg["content"].as_str().expect("message content");
        assert!(content.contains("notify-fail"));
        assert!(content.contains("RuntimeError: boom"));
        assert!(!activity_events(&lane, "message_sent").is_empty());
    }

    #[tokio::test]
    async fn completion_notification_skips_empty_completed_or_interrupted_body() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let lane = TaskLane::new(ctx).expect("task lane");
        let activity = lane.activity();
        let task = json!({"task_id": "skip-notify", "reply_to": {"name": "hina"}});
        let completed = t("pending_executor.task_completed", &[]);
        lane.maybe_complete_notify(&task, "skip-notify", "Skip", "", &activity)
            .await;
        lane.maybe_complete_notify(&task, "skip-notify", "Skip", &completed, &activity)
            .await;
        lane.maybe_complete_notify(
            &task,
            "skip-notify",
            "Skip",
            "[Session interrupted by user]",
            &activity,
        )
        .await;
        let no_reply = json!({"task_id": "skip-notify"});
        lane.maybe_complete_notify(&no_reply, "skip-notify", "Skip", "Result body", &activity)
            .await;
        let inbox_dir = lane.ctx.data_dir.join("shared").join("inbox");
        assert!(
            !inbox_dir.join("hina").exists() || {
                fs::read_dir(inbox_dir.join("hina"))
                    .expect("inbox dir")
                    .next()
                    .is_none()
            }
        );
        assert!(activity_events(&lane, "error").is_empty());
    }

    #[tokio::test]
    async fn waiting_pending_task_records_waiting_status_and_label() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        let lane = TaskLane::new(ctx).expect("task lane");
        let payload = llm_payload("waiting-task", "Waiting task");
        manager_at(&dir)
            .submit(payload.as_object().expect("payload"), "human", None, false)
            .expect("submit");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        // Claim moves the entry to in_progress; declare pending with a wait reason during the run.
        let run_dir = dir.clone();
        let (run, _) = recording_run_cycle(move |spec| {
            let mut meta = Map::new();
            meta.insert(
                "waiting_for".into(),
                json!({"kind": "task", "ref": "dependency-task"}),
            );
            manager_at(&run_dir)
                .update(
                    "waiting-task",
                    Some("pending"),
                    Some("waiting on dep"),
                    Some(&meta),
                )
                .expect("pending");
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "partial evidence".into(),
                stop_kind: "normal".into(),
                ..Default::default()
            })
        });
        let mut ctx = lane.ctx.clone();
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        lane.execute(claims[0].clone()).await.expect("execute");

        let entry = task_entry(&lane, "waiting-task").expect("entry");
        assert_eq!(entry.status, "pending");
        assert_eq!(entry.meta["last_run_declared_pending"], true);
        let end = activity_events(&lane, "task_exec_end").pop().expect("end");
        assert_eq!(end["meta"]["status"], "waiting");
        assert!(!end["meta"]["result"].as_str().unwrap_or("").is_empty());
        assert_ne!(end["meta"]["result"], "(undeclared)");
        let result_path = dir
            .join("state")
            .join("task_results")
            .join("waiting-task")
            .join(format!("{token}.md"));
        assert_eq!(
            fs::read_to_string(&result_path).expect("result"),
            "(undeclared)\n\npartial evidence"
        );
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0]["result_ref"],
            format!("state/task_results/waiting-task/{token}.md")
        );
    }

    #[tokio::test]
    async fn interrupted_cycle_with_declared_done_keeps_result_and_stop_kind() {
        let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        manager_at(&dir)
            .submit(
                llm_payload("interrupt-result", "Interrupt result")
                    .as_object()
                    .expect("payload"),
                "human",
                None,
                false,
            )
            .expect("submit");
        let run_dir = dir.clone();
        let (run, _) = recording_run_cycle(move |spec| {
            manager_at(&run_dir)
                .update_status(
                    "interrupt-result",
                    "done",
                    Some("[Session interrupted by user]"),
                )
                .expect("declare done");
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "[Session interrupted by user]".into(),
                stop_kind: "interrupted".into(),
                ..Default::default()
            })
        });
        ctx.run_cycle = run;
        let lane = TaskLane::new(ctx).expect("task lane");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        lane.execute(claims[0].clone()).await.expect("execute");

        let entry = task_entry(&lane, "interrupt-result").expect("entry");
        assert_eq!(entry.status, "done");
        let attempts = attempt_rows(&lane);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["stop_kind"], "interrupted");
        assert_eq!(
            attempts[0]["result_ref"],
            format!("state/task_results/interrupt-result/{token}.md")
        );
        let result_path = dir
            .join("state")
            .join("task_results")
            .join("interrupt-result")
            .join(format!("{token}.md"));
        assert_eq!(
            fs::read_to_string(&result_path).expect("result"),
            "[Session interrupted by user]"
        );
        let end = activity_events(&lane, "task_exec_end").pop().expect("end");
        assert_eq!(end["meta"]["status"], "completed");
        assert_eq!(end["meta"]["result"], "[Session interrupted by user]");
    }

    #[tokio::test]
    async fn golden_task_lane_part1_cases_replay_v1() {
        let root = fixture_root();
        for case in [
            "llm_done",
            "error",
            "empty",
            "dependency",
            "model_override",
            "cancel",
            "command_ok",
            "command_failing",
            "command_timed_out",
        ] {
            let expected: Value = serde_json::from_str(
                &fs::read_to_string(root.join("expected").join(format!("{case}.json")))
                    .expect("read expected"),
            )
            .expect("parse expected");
            let tmp = tempfile::tempdir().expect("tempdir");
            let data = tmp
                .path()
                .canonicalize()
                .expect("canonicalize")
                .join("data");
            copy_dir(&root.join("seed").join("data"), &data);
            // Git keeps no empty dirs; v1's seed has these three empty ones.
            for empty in ["shared", "jobs", "animas/hina/work"] {
                fs::create_dir_all(data.join(empty)).expect("seed empty dir");
            }
            let db_path = data.join("shared").join("taskboard.sqlite3");
            let _ = fs::remove_file(&db_path);
            let data_text = data.to_string_lossy().into_owned();
            let dump = fs::read_to_string(root.join("seed").join(case).join("taskboard.sql"))
                .expect("read seed sql")
                .replace("<DATA>", &data_text);
            rusqlite::Connection::open(&db_path)
                .and_then(|conn| conn.execute_batch(&dump))
                .expect("seed board");
            if let Some(Value::Object(seed_scratch)) = expected.get("seed_scratch") {
                let anima_dir = data.join("animas").join("hina");
                for (rel, content) in seed_scratch {
                    let path = anima_dir.join(rel);
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).expect("scratch parent");
                    }
                    fs::write(&path, content.as_str().unwrap_or_default()).expect("scratch file");
                }
            }
            let ctx_anima_dir = data.join("animas").join("hina");
            let ctx_data = data.clone();
            let declare = scenario_declare(case);
            let case_name = case.to_string();
            let closure_anima_dir = ctx_anima_dir.clone();
            let (run, seen) = recording_run_cycle(move |spec| {
                if let Some((task_id, status, summary)) = declare {
                    let db = task_database_path(&closure_anima_dir);
                    let clock = fixed_clock("2026-12-20T10:00:00+09:00");
                    let board = Board::open_with(
                        &db,
                        false,
                        clock,
                        Arc::new(|| "golden-token".to_string()),
                    )?;
                    let manager = TaskQueueManager::with_board(&closure_anima_dir, board);
                    manager.update_status(task_id, status, Some(summary))?;
                }
                Ok(scenario_result(&case_name, spec))
            });
            let ctx = LaneCtx {
                anima: "hina".into(),
                anima_dir: ctx_anima_dir.clone(),
                data_dir: ctx_data,
                clock: fixed_clock("2026-12-20T10:00:00+09:00"),
                run_cycle: run,
                internal_auth: None,
            };
            let mut lane = TaskLane::new(ctx).expect("task lane");
            lane.command_program = data
                .join("bin")
                .join("animaworks-tool")
                .to_string_lossy()
                .into_owned();
            if case == "command_timed_out" {
                lane.command_timeout = Duration::from_millis(200);
            }
            let claims = lane.claim_pending().expect("claim");
            let claim_ids: Vec<String> =
                claims.iter().map(|task| py_str(&task["task_id"])).collect();
            assert_eq!(
                json!(claim_ids),
                expected["claimed_task_ids"],
                "claim ids for {case}"
            );
            assert_eq!(claims.len(), 1, "claims for {case}");
            lane.execute(claims[0].clone()).await.expect("execute");

            let specs = seen.lock().unwrap();
            let expected_cycles = expected["cycles"].as_array().expect("cycles");
            assert_eq!(specs.len(), expected_cycles.len(), "cycle count for {case}");
            for (spec, expected_cycle) in specs.iter().zip(expected_cycles) {
                assert_eq!(
                    normalize_text_with(&spec.prompt, &data_text, &[]),
                    expected_cycle["prompt"],
                    "prompt for {case}"
                );
                assert_eq!(
                    spec.trigger, expected_cycle["trigger"],
                    "trigger for {case}"
                );
                assert_eq!(
                    spec.thread_id, expected_cycle["thread_id"],
                    "thread id for {case}"
                );
                let actual_override = spec.model_config_override.as_ref().map(|config| {
                    override_subset(&serde_json::to_value(config).expect("model config"))
                        .expect("override object")
                });
                match (&actual_override, &expected_cycle["model_override"]) {
                    (Some(actual), expected_value) if !expected_value.is_null() => {
                        assert_eq!(actual, expected_value, "model override for {case}");
                    }
                    (None, Value::Null) => {}
                    other => panic!("model override mismatch for {case}: {other:?}"),
                }
            }
            drop(specs);

            let tables = dump_tables(&db_path);
            let mut tokens = HashSet::new();
            collect_tokens_from_value(&tables, &mut tokens);
            let tokens: Vec<String> = tokens.into_iter().collect();
            let actual_tables = normalize_tree_with(&tables, &data_text, &tokens);
            assert_eq!(actual_tables, expected["tables"], "tables for {case}");

            let result_files = normalize_map(
                snapshot_files_at(
                    &data,
                    &data
                        .join("animas")
                        .join("hina")
                        .join("state")
                        .join("task_results"),
                ),
                &data_text,
                &tokens,
            );
            assert_eq!(
                result_files, expected["result_files"],
                "result files for {case}"
            );

            // Raw text, like the generator: formatting differences must fail.
            let mut inbox_files = snapshot_files_at(&data, &data.join("shared").join("inbox"));
            inbox_files.retain(|key, _| key.ends_with(".json"));
            let notifications = normalize_map(inbox_files, &data_text, &tokens);
            assert_eq!(
                notifications, expected["notifications"],
                "notifications for {case}"
            );

            let mut activity_files = snapshot_files_at(
                &data,
                &data.join("animas").join("hina").join("activity_log"),
            );
            activity_files.retain(|key, _| key.ends_with(".jsonl"));
            let activity = normalize_map(activity_files, &data_text, &tokens);
            assert_eq!(activity, expected["activity"], "activity for {case}");

            let scratch = normalize_map(
                snapshot_files_at(
                    &data.join("animas").join("hina"),
                    &data.join("animas").join("hina").join("scratch"),
                ),
                &data_text,
                &tokens,
            );
            assert_eq!(scratch, expected["scratch_files"], "scratch for {case}");
        }
    }

    #[tokio::test]
    async fn golden_task_lane_part2_cases_replay_v1() {
        let root = fixture_root();
        for case in ["recover_interrupted", "wakeup_due", "wakeup_duplicate"] {
            let expected: Value = serde_json::from_str(
                &fs::read_to_string(root.join("expected").join(format!("{case}.json")))
                    .expect("read expected"),
            )
            .expect("parse expected");
            let tmp = tempfile::tempdir().expect("tempdir");
            let data = tmp
                .path()
                .canonicalize()
                .expect("canonicalize")
                .join("data");
            copy_dir(&root.join("seed").join("data"), &data);
            for empty in ["shared", "jobs", "animas/hina/work"] {
                fs::create_dir_all(data.join(empty)).expect("seed empty dir");
            }
            let db_path = data.join("shared").join("taskboard.sqlite3");
            let _ = fs::remove_file(&db_path);
            let data_text = data.to_string_lossy().into_owned();
            let dump = fs::read_to_string(root.join("seed").join(case).join("taskboard.sql"))
                .expect("read seed sql")
                .replace("<DATA>", &data_text);
            rusqlite::Connection::open(&db_path)
                .and_then(|conn| conn.execute_batch(&dump))
                .expect("seed board");
            if let Some(Value::Object(seed_scratch)) = expected.get("seed_scratch") {
                let anima_dir = data.join("animas").join("hina");
                for (rel, content) in seed_scratch {
                    let path = anima_dir.join(rel);
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent).expect("scratch parent");
                    }
                    fs::write(&path, content.as_str().unwrap_or_default()).expect("scratch file");
                }
            }
            let (run, _seen) = recording_run_cycle(|_| Ok(CycleResult::default()));
            let ctx = LaneCtx {
                anima: "hina".into(),
                anima_dir: data.join("animas").join("hina"),
                data_dir: data.clone(),
                clock: fixed_clock("2026-12-20T10:00:00+09:00"),
                run_cycle: run,
                internal_auth: None,
            };
            let lane = TaskLane::new(ctx).expect("task lane");
            match case {
                "recover_interrupted" => lane.recover_attempts().expect("recover"),
                "wakeup_due" => lane.deliver_wakeups().expect("deliver"),
                "wakeup_duplicate" => {
                    lane.deliver_wakeups().expect("deliver first pass");
                    let tables_after_first = dump_tables(&db_path);
                    lane.deliver_wakeups().expect("deliver second pass");
                    assert_eq!(
                        dump_tables(&db_path),
                        tables_after_first,
                        "second pass must not change tables for {case}"
                    );
                }
                other => panic!("unknown part2 case {other}"),
            }

            let tables = dump_tables(&db_path);
            let mut tokens = HashSet::new();
            collect_tokens_from_value(&tables, &mut tokens);
            let tokens: Vec<String> = tokens.into_iter().collect();
            let actual_tables = normalize_tree_with(&tables, &data_text, &tokens);
            assert_eq!(actual_tables, expected["tables"], "tables for {case}");

            let result_files = normalize_map(
                snapshot_files_at(
                    &data,
                    &data
                        .join("animas")
                        .join("hina")
                        .join("state")
                        .join("task_results"),
                ),
                &data_text,
                &tokens,
            );
            assert_eq!(
                result_files, expected["result_files"],
                "result files for {case}"
            );
            let mut inbox_files = snapshot_files_at(&data, &data.join("shared").join("inbox"));
            inbox_files.retain(|key, _| key.ends_with(".json"));
            let notifications = normalize_map(inbox_files, &data_text, &tokens);
            assert_eq!(
                notifications, expected["notifications"],
                "notifications for {case}"
            );
            let mut activity_files = snapshot_files_at(
                &data,
                &data.join("animas").join("hina").join("activity_log"),
            );
            activity_files.retain(|key, _| key.ends_with(".jsonl"));
            let activity = normalize_map(activity_files, &data_text, &tokens);
            assert_eq!(activity, expected["activity"], "activity for {case}");
            let scratch = normalize_map(
                snapshot_files_at(
                    &data.join("animas").join("hina"),
                    &data.join("animas").join("hina").join("scratch"),
                ),
                &data_text,
                &tokens,
            );
            assert_eq!(scratch, expected["scratch_files"], "scratch for {case}");
        }
    }

    #[test]
    fn recover_attempts_skips_active_tasks_then_recovers_dead_owner() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let lane = TaskLane::new(ctx).expect("task lane");
        submit_task(&lane, llm_payload("recover-unit", "Recover unit"));
        let manager = lane.manager(false).expect("manager");
        let claim = manager
            .store
            .claim(
                "hina",
                "recover-unit",
                &json!({"pid": 999999999, "process_start_time": 0}),
                1,
            )
            .expect("claim")
            .expect("claimed");
        let token = py_str(&claim["_attempt_token"]);
        lane.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert("recover-unit".into());
        lane.recover_attempts().expect("skip active");
        let db_path = task_database_path(&lane.ctx.anima_dir);
        let attempts = dump_tables(&db_path);
        assert!(attempts["task_attempts"][0]["ended_at"].is_null());

        lane.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove("recover-unit");
        lane.recover_attempts().expect("recover");
        let tables = dump_tables(&db_path);
        assert_eq!(
            tables["task_attempts"][0]["token"],
            Value::String(token.clone())
        );
        assert_eq!(
            tables["task_attempts"][0]["stop_kind"],
            Value::String("owner_exited".into())
        );
        assert!(!tables["task_attempts"][0]["ended_at"].is_null());
        assert_eq!(tables["task_wakeups"][0]["attempt_token"], json!(token));
        assert_eq!(
            tables["task_wakeups"][0]["reason"],
            Value::String("owner_exited".into())
        );
        let entry = task_entry(&lane, "recover-unit").expect("entry");
        assert_eq!(entry.status, "pending");
    }

    #[tokio::test]
    async fn deliver_wakeups_wait_satisfied_notifies_only_owner() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let lane = TaskLane::new(ctx).expect("task lane");
        let mut payload = llm_payload("wait-unit", "Wait unit");
        payload["reply_to"] = json!({"name": "manager"});
        submit_task(&lane, payload);
        let manager = lane.manager(false).expect("manager");
        let claim = manager
            .store
            .claim(
                "hina",
                "wait-unit",
                &json!({"pid": 999999999, "process_start_time": 0}),
                1,
            )
            .expect("claim")
            .expect("claimed");
        let token = py_str(&claim["_attempt_token"]);
        manager
            .store
            .finish(
                &token,
                "pending",
                "wait_satisfied",
                Some("Wait summary."),
                "",
                true,
            )
            .expect("finish");
        lane.deliver_wakeups().expect("deliver");
        let inbox = snapshot_json_map(&lane.ctx.data_dir, &lane.ctx.data_dir.join("shared/inbox"));
        assert_eq!(inbox.len(), 1);
        let (path, msg) = inbox.iter().next().expect("message");
        assert!(
            path.contains("shared/inbox/hina/"),
            "recipient path: {path}"
        );
        assert_eq!(msg["to_person"], "hina");
        assert_eq!(msg["type"], "system_alert");
        assert_eq!(msg["intent"], "report");
        assert_eq!(msg["meta"]["task_id"], "wait-unit");
        assert_eq!(msg["meta"]["attempt_token"], json!(token));
        assert_eq!(msg["meta"]["event"], "task_needs_attention");
        let content = msg["content"].as_str().expect("content");
        assert!(content.contains("wait-unit"));
        assert!(content.contains("Wait unit"));
        assert!(content.contains("待っていた条件が満たされました"));
        let tables = dump_tables(&task_database_path(&lane.ctx.anima_dir));
        assert!(!tables["task_wakeups"][0]["acknowledged_at"].is_null());
    }

    #[tokio::test]
    async fn deliver_wakeups_retains_failed_event_and_retries_later() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let lane = TaskLane::new(ctx).expect("task lane");
        submit_task(&lane, llm_payload("retry-unit", "Retry unit"));
        let manager = lane.manager(false).expect("manager");
        let claim = manager
            .store
            .claim(
                "hina",
                "retry-unit",
                &json!({"pid": 999999999, "process_start_time": 0}),
                1,
            )
            .expect("claim")
            .expect("claimed");
        let token = py_str(&claim["_attempt_token"]);
        manager
            .store
            .finish(&token, "pending", "normal", None, "", true)
            .expect("finish");
        let shared = lane.ctx.data_dir.join("shared");
        fs::create_dir_all(&shared).expect("shared dir");
        let inbox_path = shared.join("inbox");
        fs::write(&inbox_path, "blocked").expect("block inbox");
        lane.deliver_wakeups().expect("failed send is retained");
        let db_path = task_database_path(&lane.ctx.anima_dir);
        let tables = dump_tables(&db_path);
        assert!(tables["task_wakeups"][0]["acknowledged_at"].is_null());

        fs::remove_file(&inbox_path).expect("unblock inbox");
        lane.deliver_wakeups().expect("retry deliver");
        let tables = dump_tables(&db_path);
        assert!(!tables["task_wakeups"][0]["acknowledged_at"].is_null());
        let inbox = snapshot_json_map(&lane.ctx.data_dir, &lane.ctx.data_dir.join("shared/inbox"));
        assert_eq!(inbox.len(), 1);
        let msg = inbox.values().next().expect("message");
        assert_eq!(msg["to_person"], "hina");
        assert_eq!(msg["meta"]["event"], "task_needs_attention");
        assert!(
            msg["content"]
                .as_str()
                .expect("content")
                .contains("retry-unit")
        );
    }

    #[tokio::test]
    async fn command_task_child_gets_the_anima_internal_api_token() {
        // v1 runs command tasks inside the anima's runner, whose env carries the anima's
        // ANIMAWORKS_INTERNAL_AUTH (server/supervisor/process_handle.py:166-167).
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let auth = Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([5; 32]));
        let ctx = ctx.with_internal_auth(auth.clone());
        let anima = ctx.anima.clone();
        let dir = ctx.anima_dir.clone();
        let mut lane = TaskLane::new(ctx).expect("task lane");
        lane.command_program = "/bin/sh".to_string();
        let payload = json!({
            "task_id": "cmd-env-token",
            "title": "Print the token",
            "description": "Print the internal API token the child sees.",
            "task_type": "command",
            "tool_name": "-c",
            "subcommand": "",
            "raw_args": ["printf '%s %s' \"$ANIMAWORKS_INTERNAL_AUTH\" \"$ANIMAWORKS_PROCESS_ROLE\""],
            "anima_dir": dir.to_string_lossy(),
            "reply_to": {"name": "hina"},
        });
        manager_at(&dir)
            .submit(payload.as_object().expect("payload"), "human", None, false)
            .expect("submit");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        lane.execute(claims[0].clone()).await.expect("execute");
        let result = fs::read_to_string(
            dir.join("state")
                .join("task_results")
                .join("cmd-env-token")
                .join(format!("{token}.md")),
        )
        .expect("result file");
        // v1 task runners run as ANIMAWORKS_PROCESS_ROLE=task_runner (task_runner.py:1056).
        assert_eq!(
            result,
            format!("{} task_runner", auth.token_for_anima(&anima))
        );
    }

    #[tokio::test]
    async fn command_task_timeout_returns_promptly_with_a_background_child() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let dir = ctx.anima_dir.clone();
        let mut lane = TaskLane::new(ctx).expect("task lane");
        lane.command_program = "/bin/sh".to_string();
        lane.command_timeout = Duration::from_millis(200);
        let payload = json!({
            "task_id": "cmd-timeout-bg",
            "title": "Timeout background child",
            "description": "Start a background sleep and time out.",
            "task_type": "command",
            "tool_name": "-c",
            "subcommand": "",
            "raw_args": ["sleep 30 & echo started; wait"],
            "anima_dir": dir.to_string_lossy(),
            "reply_to": {"name": "hina"},
        });
        manager_at(&dir)
            .submit(payload.as_object().expect("payload"), "human", None, false)
            .expect("submit");
        let claims = lane.claim_pending().expect("claims");
        assert_eq!(claims.len(), 1);
        let token = py_str(&claims[0]["_attempt_token"]);
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), lane.execute(claims[0].clone()))
            .await
            .expect("command timeout must return within 10 seconds")
            .expect("execute");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "elapsed {:?}",
            started.elapsed()
        );

        let entry = task_entry(&lane, "cmd-timeout-bg").expect("entry");
        assert_eq!(entry.status, "pending");
        assert_eq!(entry.meta["command_status"], "failed");
        assert_eq!(entry.meta["last_run_stop_kind"], "command_failed");
        let result = fs::read_to_string(
            dir.join("state")
                .join("task_results")
                .join("cmd-timeout-bg")
                .join(format!("{token}.md")),
        )
        .expect("result file");
        assert_eq!(
            result,
            "TimeoutExpired: Command '['animaworks-tool', '-c', 'sleep 30 & echo started; wait', '-j']' timed out after 0.2 seconds"
        );
    }
}
