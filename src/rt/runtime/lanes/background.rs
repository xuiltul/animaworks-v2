//! The background lane: heartbeat and LLM cron runs.
//!
//! v1 takes the anima's `_background_lock` in both (`core/anima/lifecycle.py`), but runs each
//! heartbeat and each cron in its own task-runner process with its own lock, so a heartbeat and
//! an LLM cron do overlap (production 12/21: 5 heartbeats started inside a cron task). The
//! supervisor gives the heartbeat `AnimaLocks::background` and every cron run a lock of its own.
//! This module ports, in order:
//!
//! | v1 | Rust |
//! |---|---|
//! | `lifecycle.py:110-153` `run_heartbeat` | [`BackgroundLane::run_heartbeat`] |
//! | `heartbeat.py:469-511` `_build_heartbeat_prompt` | [`BackgroundLane::heartbeat_prompt`] |
//! | `heartbeat.py:292-302` `_build_prior_messages` | [`BackgroundLane::prior_messages`] |
//! | `lifecycle.py:155-199` `_run_heartbeat_agent_session` | [`BackgroundLane::run_heartbeat_session`] |
//! | `heartbeat.py:610-855` `_execute_heartbeat_cycle` | [`BackgroundLane::execute_heartbeat_cycle`] |
//! | `heartbeat.py:856-896` `_finish_heartbeat_outcome` | [`BackgroundLane::finish_heartbeat_outcome`] |
//! | `heartbeat.py:897-949` `_handle_heartbeat_failure` | [`BackgroundLane::handle_heartbeat_failure`] |
//! | `lifecycle.py:211-237` `_handle_hard_timeout` | [`BackgroundLane::hard_timeout_result`] |
//! | `lifecycle.py:239-439` `run_cron_task` | [`BackgroundLane::run_cron_task`] |
//!
//! Not here (the runtime supervisor, a later session): deciding when a heartbeat or cron is
//! due, running HEARTBEAT.md's `digest_command` (v1 `scheduler_manager.py:770-836`, it uses the
//! command-cron runner) and command crons. The supervisor passes the digest result in
//! [`HeartbeatContext::digest_command`].

pub use crate::rt::runtime::command_cron::exec::cron_thread_id;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};

use crate::rt::config::ModelConfig;
use crate::rt::runtime::cycle::CycleResult;
use crate::rt::runtime::lanes::LaneCtx;

/// Callbacks into the other lanes (wired by the supervisor; no-ops by default).
#[derive(Clone)]
pub struct LaneHooks {
    /// v1 `_notify_lock_released`: lets the inbox rate limiter run deferred messages.
    pub lock_released: Arc<dyn Fn() + Send + Sync>,
    /// v1 `_trigger_pending_task_execution` (`heartbeat.py:950-958`): wakes the task lane.
    pub wake_tasks: Arc<dyn Fn() + Send + Sync>,
}

impl Default for LaneHooks {
    fn default() -> Self {
        Self {
            lock_released: Arc::new(|| {}),
            wake_tasks: Arc::new(|| {}),
        }
    }
}

/// v1 `heartbeat_context` (built by the scheduler).
#[derive(Clone, Debug, Default)]
pub struct HeartbeatContext {
    /// The wake record that made this heartbeat due (`heartbeat_next.json` / interval).
    pub wake: Option<Value>,
    /// v1 `scheduler_manager._run_digest_command` result: `{command, exit_code, changed,
    /// since, checked_at, output, ...}` exactly as v1 builds it.
    pub digest_command: Option<Value>,
}

pub struct BackgroundLane {
    pub ctx: LaneCtx,
    /// v1 `_background_lock`.
    pub lock: Arc<tokio::sync::Mutex<()>>,
    /// v1 `_get_interrupt_event("_background")`: cleared at the start of each run, passed to
    /// the cycle as `CycleSpec::interrupt`.
    pub interrupt: Arc<AtomicBool>,
    pub hooks: LaneHooks,
}

impl BackgroundLane {
    pub fn new(ctx: LaneCtx, lock: Arc<tokio::sync::Mutex<()>>, hooks: LaneHooks) -> Self {
        Self {
            ctx,
            lock,
            interrupt: Arc::new(AtomicBool::new(false)),
            hooks,
        }
    }

    /// v1 `run_heartbeat` (`lifecycle.py:110-153`): take the background lock, log
    /// `heartbeat_start`, build the prompt, run the session; on error log the failure and
    /// return the error; always call `hooks.lock_released` and `hooks.wake_tasks` at the end.
    pub async fn run_heartbeat(&self, context: HeartbeatContext) -> Result<CycleResult> {
        self.interrupt
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let result = {
            let _guard = self.lock.lock().await;
            let fields = crate::rt::activity::ActivityFields {
                summary: crate::rt::assets::t("anima.heartbeat_start", &[]),
                ..Default::default()
            };
            let _ = self.ctx.activity().log("heartbeat_start", fields);

            let outcome = async {
                let prompt = self.heartbeat_prompt(&context, self.ctx.now())?;
                self.run_heartbeat_session(prompt).await
            }
            .await;
            match outcome {
                Ok(result) => Ok(result),
                Err(err) => {
                    let unread = crate::rt::messenger::Messenger::new(
                        self.ctx.data_dir.join("shared"),
                        &self.ctx.anima,
                    )
                    .map(|messenger| messenger.unread_count())
                    .unwrap_or(0);
                    self.handle_heartbeat_failure(&err, unread);
                    Err(err)
                }
            }
        };
        (self.hooks.lock_released)();
        (self.hooks.wake_tasks)();
        result
    }

    /// v1 `_build_heartbeat_prompt` (`heartbeat.py:469-511`) through
    /// `crate::rt::triggers::heartbeat`. Change `triggers::heartbeat::heartbeat_prompt` so it
    /// takes the full digest payload (`Option<&Value>`, rendered by `render_digest_command`)
    /// instead of building `{exit_code: 0, changed: true}` from plain output text; keep the
    /// trigger golden tests passing.
    pub fn heartbeat_prompt(
        &self,
        context: &HeartbeatContext,
        now: DateTime<FixedOffset>,
    ) -> Result<String> {
        let env = crate::rt::triggers::inbox::Env {
            data_dir: &self.ctx.data_dir,
            anima_dir: &self.ctx.anima_dir,
            now,
        };
        let prep = crate::rt::triggers::heartbeat::heartbeat_prompt(
            &env,
            context.wake.as_ref(),
            context.digest_command.as_ref(),
        )?;
        Ok(prep.prompt)
    }

    /// v1 `_build_prior_messages` (`heartbeat.py:292-302`, with 257-291 for recent dialogue).
    pub fn prior_messages(&self, heartbeat_text: &str) -> Vec<Value> {
        let Ok(config) = self.ctx.model_config() else {
            return Vec::new();
        };
        let mode = config
            .resolved_mode
            .as_deref()
            .or(config.execution_mode.as_deref())
            .unwrap_or("A");
        if !mode.eq_ignore_ascii_case("a") {
            return Vec::new();
        }
        let path = self.ctx.anima_dir.join("state").join("conversation.json");
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        build_structured_messages(&state, heartbeat_text)
    }

    /// v1 `_run_heartbeat_agent_session` (`lifecycle.py:155-199`): the config's
    /// `heartbeat.hard_timeout_seconds` (0 = no limit) bounds the whole cycle; on timeout return
    /// [`Self::hard_timeout_result`].
    pub async fn run_heartbeat_session(&self, heartbeat_text: String) -> Result<CycleResult> {
        let prior_messages = self.prior_messages(&heartbeat_text);
        let app_config = crate::rt::config::load_config(crate::rt::config::config_path(Some(
            &self.ctx.data_dir,
        )))
        .unwrap_or_default();
        let hard_timeout = app_config.heartbeat.hard_timeout_seconds;
        let cycle = self.execute_heartbeat_cycle(heartbeat_text, prior_messages);
        if hard_timeout != 0 {
            match tokio::time::timeout(
                std::time::Duration::from_secs(hard_timeout.max(0) as u64),
                cycle,
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Ok(self.hard_timeout_result(hard_timeout)),
            }
        } else {
            cycle.await
        }
    }

    /// v1 `_execute_heartbeat_cycle` (`heartbeat.py:610-855`): streaming journal
    /// (`session_type="heartbeat"`), background model route (`ctx.background_config(...,
    /// "heartbeat")`), `run_with_model_fallback` whose attempts run `ctx.run_cycle` with
    /// trigger `heartbeat`, the per-attempt hard timeout (`full_profile_hard_timeout_seconds`
    /// for full-harness models) as `CycleSpec::deadline`, the recovery note on hard timeout,
    /// `heartbeat_end` activity with the outcome meta, and the rest of 610-855.
    pub async fn execute_heartbeat_cycle(
        &self,
        heartbeat_text: String,
        prior_messages: Vec<Value>,
    ) -> Result<CycleResult> {
        // ── Heartbeat checkpoint ──
        let mut checkpoint = Map::new();
        checkpoint.insert(
            "ts".into(),
            Value::String(crate::rt::state::format_iso(&self.ctx.now())),
        );
        checkpoint.insert("trigger".into(), Value::String("heartbeat".into()));
        checkpoint.insert("unread_count".into(), Value::from(0));
        let _ = crate::rt::state::write_heartbeat_checkpoint(
            &self.ctx.anima_dir,
            &Value::Object(checkpoint),
        );

        let cycle_started_at = self.ctx.now();

        let mut journal = crate::rt::runtime::journal::StreamingJournal::with_clock_arc(
            &self.ctx.anima_dir,
            "heartbeat",
            "default",
            self.ctx.clock.clone(),
        );
        journal.open("heartbeat", "", "")?;

        let activity = self.ctx.activity();
        let fallback = match self.ctx.fallback_context() {
            Ok(ctx) => ctx,
            Err(err) => {
                let _ = journal.close();
                return Err(err);
            }
        };
        let active_config = match self
            .ctx
            .background_config(&fallback, &activity, "heartbeat")
        {
            Ok(config) => config,
            Err(_) => match self.ctx.model_config() {
                Ok(config) => config,
                Err(err) => {
                    let _ = journal.close();
                    return Err(err);
                }
            },
        };

        let app_config = crate::rt::config::load_config(crate::rt::config::config_path(Some(
            &self.ctx.data_dir,
        )))
        .unwrap_or_default();
        let hard_timeout = app_config.heartbeat.hard_timeout_seconds;
        let full_hard_timeout = app_config.heartbeat.full_profile_hard_timeout_seconds;

        let started = std::time::Instant::now();
        let hard_state = Arc::new(std::sync::Mutex::new((
            false,
            hard_timeout,
            active_config.clone(),
        )));

        let lane = self;
        let interrupt = self.interrupt.clone();
        let prompt = heartbeat_text;
        let prior = prior_messages;
        let state_for_attempt = hard_state.clone();
        let run = move |config: ModelConfig| {
            let lane_ref = lane;
            let prompt = prompt.clone();
            let prior = prior.clone();
            let interrupt = interrupt.clone();
            let state = state_for_attempt.clone();
            async move {
                {
                    let mut guard = state.lock().unwrap();
                    guard.2 = config.clone();
                }
                let profile = crate::rt::prompt_inputs::config::resolve_harness_profile(
                    &lane_ref.ctx.data_dir,
                    &config.model,
                );
                let mut attempt_hard = hard_timeout;
                if profile == "full" && full_hard_timeout != 0 {
                    attempt_hard = if hard_timeout != 0 {
                        hard_timeout.min(full_hard_timeout)
                    } else {
                        full_hard_timeout
                    };
                }
                {
                    let mut guard = state.lock().unwrap();
                    guard.1 = attempt_hard;
                }
                let deadline = if attempt_hard > 0 {
                    let remaining =
                        (attempt_hard as f64 - started.elapsed().as_secs_f64()).max(1.0);
                    Some(std::time::Instant::now() + std::time::Duration::from_secs_f64(remaining))
                } else {
                    None
                };
                let mut spec = lane_ref.ctx.spec(prompt, "heartbeat", "");
                spec.model_config_override = Some(config);
                spec.interrupt = Some(interrupt);
                spec.prior_messages = prior;
                spec.deadline = deadline;

                let result = lane_ref.ctx.run_cycle(spec).await?;
                let expired_by_clock = deadline.is_some_and(|d| std::time::Instant::now() >= d);
                let timed_out = deadline.is_some()
                    && (expired_by_clock
                        || result.action == "timeout"
                        || result.stop_kind == "hard_timeout"
                        || result.reason == "timeout"
                        || result.error_category.as_deref() == Some("timeout"));
                if timed_out {
                    {
                        let mut guard = state.lock().unwrap();
                        guard.0 = true;
                    }
                    return Ok(CycleResult {
                        trigger: "heartbeat".into(),
                        action: "responded".into(),
                        stop_kind: "hard_timeout".into(),
                        summary: if result.summary.is_empty() {
                            "(no result)".into()
                        } else {
                            result.summary
                        },
                        ..Default::default()
                    });
                }
                Ok(result)
            }
        };

        let result = match crate::rt::runtime::fallback::run_with_model_fallback(
            &fallback,
            &active_config,
            &active_config,
            "heartbeat",
            &activity,
            run,
        )
        .await
        {
            Ok(result) => result,
            Err(err) => {
                let _ = journal.close();
                return Err(err);
            }
        };
        let (hard_exceeded, hard_used, last_config) = {
            let guard = hard_state.lock().unwrap();
            (guard.0, guard.1, guard.2.clone())
        };

        if hard_exceeded {
            let timeout_result = self.hard_timeout_result(hard_used);
            if !result.summary.is_empty() {
                let _ = journal.write_text(&result.summary);
            }
            let _ = journal.finalize(&timeout_result.summary);
            let _ = journal.close();
            return Ok(timeout_result);
        }

        // The Rust cycle is not streaming: write the final text once before finalizing.
        if !result.summary.is_empty() {
            let _ = journal.write_text(&result.summary);
        }
        let _ = journal.finalize(&result.summary);
        let _ = journal.close();

        let outcome = self.finish_heartbeat_outcome(cycle_started_at, &last_config);
        let outcome_is_none = outcome
            .as_ref()
            .and_then(|map| map.get("outcome"))
            .and_then(Value::as_str)
            == Some("none");
        let mut meta = Map::new();
        if let Some(outcome) = outcome {
            meta.insert("outcome".into(), Value::Object(outcome));
        }
        if result.action == "error" {
            meta.insert("status".into(), Value::String("failed".into()));
            meta.insert("reason".into(), Value::String(result.reason.clone()));
        }
        let fields = crate::rt::activity::ActivityFields {
            summary: result.summary.clone(),
            meta,
            ..Default::default()
        };
        let _ = self.ctx.activity().log("heartbeat_end", fields);

        let idle = result.summary.contains("HEARTBEAT_OK") || outcome_is_none;
        if result.action != "error" && !result.summary.is_empty() && !idle {
            let ts = self.ctx.now().format("%H:%M").to_string();
            let summary = truncate_chars(&result.summary, 500);
            let mut entry = crate::rt::assets::t(
                "anima.heartbeat_episode",
                &[("ts", ts.as_str()), ("summary", summary.as_str())],
            );
            let unread = 0usize;
            if unread > 0 {
                let count = unread.to_string();
                entry.push_str(&crate::rt::assets::t(
                    "anima.heartbeat_msgs_processed",
                    &[("count", count.as_str())],
                ));
            }
            let env = crate::rt::triggers::inbox::Env {
                data_dir: &self.ctx.data_dir,
                anima_dir: &self.ctx.anima_dir,
                now: self.ctx.now(),
            };
            let _ = crate::rt::triggers::heartbeat::append_episode(&env, &entry);
        }

        if result.action != "error" {
            let _ = crate::rt::state::clear_heartbeat_checkpoint(&self.ctx.anima_dir);
        }

        // v1 compacts the task queue here; the Rust TaskStore has no compaction port yet.
        let env = crate::rt::triggers::inbox::Env {
            data_dir: &self.ctx.data_dir,
            anima_dir: &self.ctx.anima_dir,
            now: self.ctx.now(),
        };
        let _ = crate::rt::triggers::heartbeat::enforce_state_size_limit(
            &env,
            app_config.heartbeat.current_state_max_chars,
        );

        Ok(result)
    }

    /// v1 `_finish_heartbeat_outcome` (`heartbeat.py:856-896`) with
    /// `crate::rt::state::{read_heartbeat_done, build_next_wake}`.
    pub fn finish_heartbeat_outcome(
        &self,
        cycle_started_at: DateTime<FixedOffset>,
        config: &ModelConfig,
    ) -> Option<Map<String, Value>> {
        let done =
            crate::rt::state::read_heartbeat_done(&self.ctx.anima_dir, Some(&cycle_started_at))?;
        let profile = crate::rt::prompt_inputs::config::resolve_harness_profile(
            &self.ctx.data_dir,
            &config.model,
        );
        let mut outcome = Map::new();
        outcome.insert(
            "outcome".into(),
            done.get("outcome").cloned().unwrap_or(Value::Null),
        );
        outcome.insert(
            "initiative_id".into(),
            done.get("initiative_id")
                .filter(|v| crate::rt::board::util::py_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
        outcome.insert(
            "output_kind".into(),
            done.get("output_kind")
                .filter(|v| crate::rt::board::util::py_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::String("draft".into())),
        );
        outcome.insert(
            "empty_steps".into(),
            done.get("empty_steps")
                .filter(|v| crate::rt::board::util::py_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        outcome.insert("profile".into(), Value::String(profile.clone()));
        outcome.insert("next_wake_minutes".into(), Value::Null);
        if profile == "lean" {
            let app_config = crate::rt::config::load_config(crate::rt::config::config_path(Some(
                &self.ctx.data_dir,
            )))
            .unwrap_or_default();
            let base = crate::rt::state::read_base_interval_from_status(
                &crate::rt::state::read_status(&self.ctx.anima_dir),
                app_config.heartbeat.interval_minutes,
            );
            let interval = crate::rt::state::effective_interval_minutes(
                base as f64,
                app_config.activity_level,
            );
            if let Some(record) = crate::rt::state::build_next_wake(
                &done,
                &cycle_started_at,
                interval,
                app_config.heartbeat.min_next_wake_minutes,
            ) {
                crate::rt::state::write_heartbeat_next(
                    &self.ctx.anima_dir,
                    &Value::Object(record.clone()),
                )
                .ok()?;
                outcome.insert(
                    "next_wake_minutes".into(),
                    record.get("minutes").cloned().unwrap_or(Value::Null),
                );
            }
        }
        Some(outcome)
    }

    /// v1 `_handle_heartbeat_failure` (`heartbeat.py:897-949`).
    pub fn handle_heartbeat_failure(&self, error: &anyhow::Error, unread: usize) {
        let message = error.to_string();
        let exc_type = "Error";
        let mut meta = Map::new();
        meta.insert("status".into(), Value::String("failed".into()));
        meta.insert("phase".into(), Value::String("run_heartbeat".into()));
        meta.insert("error".into(), Value::String(truncate_chars(&message, 200)));
        let fields = crate::rt::activity::ActivityFields {
            summary: format!("[ERROR] {exc_type}: {}", truncate_chars(&message, 100)),
            meta,
            safe: true,
            ..Default::default()
        };
        let _ = self.ctx.activity().log("heartbeat_end", fields);

        let ts = crate::rt::state::format_iso(&self.ctx.now());
        let exc_msg = truncate_chars(&message, 200);
        let count = unread.to_string();
        let recovery = crate::rt::assets::t(
            "anima.recovery_error_info",
            &[
                ("exc_type", exc_type),
                ("exc_msg", exc_msg.as_str()),
                ("ts", ts.as_str()),
                ("count", count.as_str()),
            ],
        );
        let _ = crate::rt::state::write_recovery_note(&self.ctx.anima_dir, &recovery);

        if crate::rt::runtime::journal::StreamingJournal::has_orphan(
            &self.ctx.anima_dir,
            "heartbeat",
        ) {
            let _ = crate::rt::runtime::journal::StreamingJournal::confirm_recovery(
                &self.ctx.anima_dir,
                "heartbeat",
                "default",
            );
        }
    }

    /// v1 `_handle_hard_timeout` (`lifecycle.py:211-237`).
    pub fn hard_timeout_result(&self, hard_timeout_seconds: i64) -> CycleResult {
        let timeout = hard_timeout_seconds.to_string();
        let recovery = crate::rt::assets::t(
            "reminder.hb_hard_timeout_recovery",
            &[("timeout", timeout.as_str())],
        );
        let _ = crate::rt::state::write_recovery_note(&self.ctx.anima_dir, &recovery);
        let summary = format!("[TIMEOUT] Hard timeout after {hard_timeout_seconds}s");
        let mut meta = Map::new();
        meta.insert("status".into(), Value::String("timeout".into()));
        meta.insert("hard_timeout_s".into(), Value::from(hard_timeout_seconds));
        let fields = crate::rt::activity::ActivityFields {
            summary,
            meta,
            safe: true,
            ..Default::default()
        };
        let _ = self.ctx.activity().log("heartbeat_end", fields);
        CycleResult {
            trigger: "heartbeat".into(),
            action: "timeout".into(),
            summary: format!("Hard timeout after {hard_timeout_seconds}s"),
            duration_ms: hard_timeout_seconds * 1000,
            ..Default::default()
        }
    }

    /// v1 `run_cron_task` (`lifecycle.py:239-439`): background lock, the cron prompt
    /// (`crate::rt::triggers::cron::cron_prompt`), background route with channel `cron`,
    /// `run_with_model_fallback` whose attempts run trigger `cron:<name>` on thread
    /// `_cron_thread_id(name)` (`lifecycle.py:60-72`), `cron_executed` activity and the rest.
    pub async fn run_cron_task(
        &self,
        task_name: &str,
        description: &str,
        command_output: Option<String>,
        skills: Vec<String>,
    ) -> Result<CycleResult> {
        self.interrupt
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let outcome: Result<CycleResult> = {
            let _guard = self.lock.lock().await;
            let run_result: Result<CycleResult> = async {
                let env = crate::rt::triggers::inbox::Env {
                    data_dir: &self.ctx.data_dir,
                    anima_dir: &self.ctx.anima_dir,
                    now: self.ctx.now(),
                };
                let prompt = crate::rt::triggers::cron::cron_prompt(
                    &env,
                    task_name,
                    description,
                    command_output.as_deref(),
                    &skills,
                )?;
                let activity = self.ctx.activity();
                let fallback = self.ctx.fallback_context()?;
                let active_config = match self.ctx.background_config(&fallback, &activity, "cron") {
                    Ok(config) => config,
                    Err(_) => self.ctx.model_config()?,
                };
                let lane = self;
                let interrupt = self.interrupt.clone();
                let prompt_for_run = prompt;
                let trigger = format!("cron:{task_name}");
                let thread = cron_thread_id(task_name);
                let run = move |config: ModelConfig| {
                    let lane_ref = lane;
                    let prompt = prompt_for_run.clone();
                    let interrupt = interrupt.clone();
                    let trigger = trigger.clone();
                    let thread = thread.clone();
                    async move {
                        let mut spec = lane_ref.ctx.spec(prompt, &trigger, &thread);
                        spec.model_config_override = Some(config);
                        spec.interrupt = Some(interrupt);
                        lane_ref.ctx.run_cycle(spec).await
                    }
                };
                let result = crate::rt::runtime::fallback::run_with_model_fallback(
                    &fallback,
                    &active_config,
                    &active_config,
                    "cron",
                    &activity,
                    run,
                )
                .await?;

                let rejections: Vec<Value> = Vec::new();
                let warnings: Vec<Value> = Vec::new();
                let cron_summary = if result.action == "error" {
                    let reason = if result.reason.is_empty() {
                        result.stop_kind.as_str()
                    } else {
                        result.reason.as_str()
                    };
                    format!("[ERROR:{reason}] {}", result.summary)
                } else {
                    result.summary.clone()
                };
                let _ = crate::rt::runtime::command_cron::CronLogger::with_clock_arc(
                    &self.ctx.anima_dir,
                    self.ctx.clock.clone(),
                )
                .append_cron_log(
                    task_name,
                    &cron_summary,
                    result.duration_ms,
                    &rejections,
                );

                let mut meta = Map::new();
                meta.insert("task_name".into(), Value::String(task_name.to_string()));
                meta.insert("duration_ms".into(), Value::from(result.duration_ms));
                meta.insert(
                    "status".into(),
                    Value::String(if result.action == "error" {
                        "failed".into()
                    } else {
                        "completed".into()
                    }),
                );
                meta.insert("reason".into(), Value::String(result.reason.clone()));
                meta.insert("stop_kind".into(), Value::String(result.stop_kind.clone()));
                meta.insert("skill_rejections".into(), Value::Array(rejections.clone()));
                meta.insert("skill_warnings".into(), Value::Array(warnings.clone()));
                let fields = crate::rt::activity::ActivityFields {
                    content: truncate_chars(&result.summary, 500),
                    summary: crate::rt::assets::t(
                        "anima.cron_task_summary",
                        &[("task", task_name)],
                    ),
                    meta,
                    ..Default::default()
                };
                let _ = self.ctx.activity().log("cron_executed", fields);

                if !warnings.is_empty() {
                    let mut warning_meta = Map::new();
                    warning_meta.insert("task_name".into(), Value::String(task_name.to_string()));
                    warning_meta.insert("skill_warnings".into(), Value::Array(warnings));
                    let fields = crate::rt::activity::ActivityFields {
                        summary: format!("Cron skill warnings: {task_name}"),
                        meta: warning_meta,
                        ..Default::default()
                    };
                    let _ = self.ctx.activity().log("cron_skill_warning", fields);
                }

                // v1 records a company timeline entry here; that port is not in the runtime yet.
                let app_config = crate::rt::config::load_config(crate::rt::config::config_path(
                    Some(&self.ctx.data_dir),
                ))
                .unwrap_or_default();
                let env = crate::rt::triggers::inbox::Env {
                    data_dir: &self.ctx.data_dir,
                    anima_dir: &self.ctx.anima_dir,
                    now: self.ctx.now(),
                };
                let _ = crate::rt::triggers::heartbeat::enforce_state_size_limit(
                    &env,
                    app_config.heartbeat.current_state_max_chars,
                );
                Ok(result)
            }
            .await;
            match run_result {
                Ok(result) => Ok(result),
                Err(err) => {
                    let message = err.to_string();
                    let _ = crate::rt::runtime::command_cron::CronLogger::with_clock_arc(
                        &self.ctx.anima_dir,
                        self.ctx.clock.clone(),
                    )
                    .append_cron_log(
                        task_name,
                        &format!("[ERROR:Error] {message}"),
                        0,
                        &[],
                    );
                    let mut meta = Map::new();
                    meta.insert("phase".into(), Value::String("run_cron_task".into()));
                    meta.insert("error".into(), Value::String(truncate_chars(&message, 200)));
                    let fields = crate::rt::activity::ActivityFields {
                        summary: crate::rt::assets::t("anima.cron_task_error", &[("exc", "Error")]),
                        meta,
                        safe: true,
                        ..Default::default()
                    };
                    let _ = self.ctx.activity().log("error", fields);
                    Err(err)
                }
            }
        };
        (self.hooks.lock_released)();
        outcome
    }
}

/// v1 `build_structured_messages` (`core/memory/conversation/prompt.py:64-228`) for Mode A.
/// The Rust ConversationMemory port does not exist yet, so the openai-format renderer is kept
/// here and reads `state/conversation.json` directly.
fn build_structured_messages(state: &Value, content: &str) -> Vec<Value> {
    const MAX_DISPLAY_TURNS: usize = 15;
    const MAX_HUMAN_CHARS: usize = 800;
    const MAX_RESPONSE_CHARS: usize = 2500;
    const MAX_TOOL_RECORDS: usize = 50;

    let mut messages: Vec<Value> = Vec::new();
    let compressed_summary = state
        .get("compressed_summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !compressed_summary.is_empty() {
        let count = state
            .get("compressed_turn_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .to_string();
        messages.push(serde_json::json!({
            "role": "user",
            "content": format!(
                "{}\n\n{}",
                crate::rt::assets::t("conversation.summary_label", &[("count", count.as_str())]),
                compressed_summary
            ),
        }));
        messages.push(serde_json::json!({
            "role": "assistant",
            "content": crate::rt::assets::t("conversation.summary_ack", &[]),
        }));
    }

    let turns = state
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let start = turns.len().saturating_sub(MAX_DISPLAY_TURNS);
    let mut rendered_tool_count = 0usize;
    for turn in &turns[start..] {
        let role = turn.get("role").and_then(Value::as_str).unwrap_or("");
        let raw_content = turn.get("content").and_then(Value::as_str).unwrap_or("");
        match role {
            "human" => {
                let display = truncate_with_ellipsis(raw_content, MAX_HUMAN_CHARS);
                messages.push(serde_json::json!({"role": "user", "content": display}));
            }
            "assistant" => {
                let display = truncate_with_ellipsis(raw_content, MAX_RESPONSE_CHARS);
                let tool_records: Vec<Value> = turn
                    .get("tool_records")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !tool_records.is_empty() && rendered_tool_count < MAX_TOOL_RECORDS {
                    let mut tool_calls: Vec<Value> = Vec::new();
                    for record in &tool_records {
                        if rendered_tool_count >= MAX_TOOL_RECORDS {
                            break;
                        }
                        let tool_id = record
                            .get("tool_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("hist_{rendered_tool_count}"));
                        let tool_name = record
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let input_summary = record
                            .get("input_summary")
                            .map(py_str_value)
                            .unwrap_or_default();
                        let arguments = crate::rt::state::serialize_json_compact(
                            &serde_json::json!({"_summary": input_summary}),
                        );
                        tool_calls.push(serde_json::json!({
                            "id": sanitize_tool_id(&tool_id),
                            "type": "function",
                            "function": {"name": tool_name, "arguments": arguments},
                        }));
                        rendered_tool_count += 1;
                    }
                    messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": Value::Null,
                        "tool_calls": tool_calls,
                    }));
                    for (index, call) in tool_calls.iter().enumerate() {
                        let result = tool_records
                            .get(index)
                            .and_then(|record| record.get("result_summary"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        messages.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": call["id"],
                            "content": if result.is_empty() { "(completed)" } else { result },
                        }));
                    }
                } else {
                    messages.push(serde_json::json!({"role": "assistant", "content": display}));
                }
            }
            _ => {}
        }
    }
    messages.push(serde_json::json!({"role": "user", "content": content}));
    messages
}

fn truncate_with_ellipsis(text: &str, limit: usize) -> String {
    if text.chars().count() > limit {
        format!("{}...", text.chars().take(limit).collect::<String>())
    } else {
        text.to_string()
    }
}

fn sanitize_tool_id(tool_id: &str) -> String {
    tool_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// Python `str[:n]` slice over Unicode scalar values.
fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
#[path = "background_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "background_golden_tests.rs"]
mod golden_tests;
