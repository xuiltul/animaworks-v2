//! Per-anima lanes: the inbox, task, heartbeat and cron work that v1 runs inside each anima's
//! runner process (`core/runtime/runner.py`, `core/anima/lifecycle.py`, `core/anima/inbox.py`,
//! `core/tasks/pending_executor.py`). Each lane decides what one unit of work is, builds its
//! prompt with `crate::rt::triggers`, runs one cycle through [`LaneCtx::run_cycle`] and records
//! the result the way v1 does. Timers, locks and concurrency belong to the runtime supervisor.
//!
//! Lanes never call `cycle::run_cycle` directly: they go through [`RunCycleFn`] so tests can
//! substitute a fake that records the [`CycleSpec`] and returns a canned [`CycleResult`].

pub mod background;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use futures_util::future::BoxFuture;

use crate::rt::activity::ActivityLogger;
use crate::rt::config::ModelConfig;
use crate::rt::runtime::cycle::{CycleResult, CycleSpec};
use crate::rt::runtime::fallback::FallbackContext;

/// v1 `DEFAULT_EVENT_IDLE_TIMEOUT_SECONDS` (`core/execution/watchdog.py:14`).
mod inbox;
mod inbox_rate;
pub use inbox::InboxLane;
pub use inbox_rate::{InboxRateLimiter, InboxRunOutcome};

pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(1200);

/// Runs one cycle. Production: [`production_run_cycle`]; tests: a recording fake.
pub type RunCycleFn =
    Arc<dyn Fn(CycleSpec) -> BoxFuture<'static, Result<CycleResult>> + Send + Sync>;

/// Wall clock shared by a lane's timestamps (activity, archive names, attempt times).
pub type LaneClock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

/// `cycle::run_cycle` with the production system prompt builder and engines.
pub fn production_run_cycle() -> RunCycleFn {
    Arc::new(|spec| Box::pin(crate::rt::runtime::cycle::run_cycle(spec)))
}

mod task_command;
pub mod tasks;

/// v1 `ANIMAWORKS_PROCESS_ROLE` of an anima runner (`core/runtime/runner.py:1178`).
/// v1 `set_process_role("root")` in the server process (`cli/commands/server.py`).
pub const PROCESS_ROLE_ROOT: &str = "root";
pub const PROCESS_ROLE_ANIMA: &str = "anima";
/// v1 `ANIMAWORKS_PROCESS_ROLE` of a task runner (`core/runtime/task_runner.py:1056`).
pub const PROCESS_ROLE_TASK_RUNNER: &str = "task_runner";

/// What every lane needs for one anima.
#[derive(Clone)]
pub struct LaneCtx {
    pub anima: String,
    pub anima_dir: PathBuf,
    pub data_dir: PathBuf,
    pub clock: LaneClock,
    pub run_cycle: RunCycleFn,
    /// The server's internal API secret; when set, every cycle carries this anima's own
    /// `ANIMAWORKS_INTERNAL_AUTH` (v1's server sets it on each runner process).
    pub internal_auth: Option<Arc<crate::rt::internal_auth::InternalAuth>>,
}

impl LaneCtx {
    /// Production context for `DATA/animas/<anima>`.
    pub fn production(data_dir: impl Into<PathBuf>, anima: &str) -> Self {
        let data_dir = data_dir.into();
        Self {
            anima: anima.to_string(),
            anima_dir: data_dir.join("animas").join(anima),
            data_dir,
            clock: Arc::new(crate::rt::state::now_local),
            run_cycle: production_run_cycle(),
            internal_auth: None,
        }
    }

    /// The same context with the server's internal API secret.
    pub fn with_internal_auth(mut self, auth: Arc<crate::rt::internal_auth::InternalAuth>) -> Self {
        self.internal_auth = Some(auth);
        self
    }

    pub fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    /// A cycle for this anima with v1's defaults; lanes set the rest (intent, prior messages,
    /// model override, deadline, interrupt) on the returned value.
    pub fn spec(
        &self,
        prompt: impl Into<String>,
        trigger: impl Into<String>,
        thread_id: &str,
    ) -> CycleSpec {
        let clock = self.clock.clone();
        CycleSpec {
            anima_dir: self.anima_dir.clone(),
            data_dir: self.data_dir.clone(),
            prompt: prompt.into(),
            trigger: trigger.into(),
            thread_id: if thread_id.is_empty() {
                "default".to_string()
            } else {
                thread_id.to_string()
            },
            prior_messages: Vec::new(),
            images: Vec::new(),
            message_intent: String::new(),
            model_config_override: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            deadline: None,
            interrupt: None,
            clock: Some(clock),
            fixed_now: None,
            extra_env: self.child_env(),
        }
    }

    /// Env every child process this anima starts must carry, as v1's runner env does
    /// (`server/supervisor/process_handle.py:166-167`): the anima's own internal API token, so
    /// the tools it runs can call the server, and the process role of v1's anima runner
    /// (`core/runtime/runner.py:1178`), so tools never act as the server's `root`.
    pub fn child_env(&self) -> Vec<(String, String)> {
        self.child_env_for_role(PROCESS_ROLE_ANIMA)
    }

    /// [`Self::child_env`] with another process role: the task lane uses
    /// [`PROCESS_ROLE_TASK_RUNNER`], as v1's task runner does (`core/runtime/task_runner.py:1056`).
    pub fn child_env_for_role(&self, role: &str) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = self
            .internal_auth
            .iter()
            .map(|auth| {
                (
                    crate::rt::internal_auth::ENV.to_string(),
                    auth.token_for_anima(&self.anima),
                )
            })
            .collect();
        env.push((
            crate::rt::settings_store::PROCESS_ROLE_ENV.to_string(),
            role.to_string(),
        ));
        env
    }

    /// Run one cycle through the injected runner.
    pub async fn run_cycle(&self, spec: CycleSpec) -> Result<CycleResult> {
        (self.run_cycle)(spec).await
    }

    /// The context for a lane's outer `fallback::run_with_model_fallback`: the same config,
    /// rate guard and clock the cycle itself uses (`cycle::cycle_fallback_context`).
    pub fn fallback_context(&self) -> Result<FallbackContext> {
        crate::rt::runtime::cycle::cycle_fallback_context(&self.spec("", "", ""))
    }

    /// The anima's own model config (v1 `memory.read_model_config()`).
    pub fn model_config(&self) -> Result<ModelConfig> {
        crate::rt::config::load_model_config_in(&self.data_dir, &self.anima_dir)
    }

    pub fn activity(&self) -> ActivityLogger {
        ActivityLogger::with_clock_arc(&self.anima_dir, self.clock.clone())
    }

    /// v1 `_resolve_background_config(channel)` (`core/anima/heartbeat.py:146-166`) for the
    /// inbox, heartbeat and cron lanes: the background-lane route for the anima's config, with a
    /// `model_fallback` activity entry (phase `preflight`) when the route differs. Returns the
    /// config the lane passes as both `primary_config` and `active_config` to
    /// `run_with_model_fallback` (v1 `bg_config or agent.model_config`).
    pub fn background_config(
        &self,
        fallback: &FallbackContext,
        activity: &ActivityLogger,
        channel: &str,
    ) -> Result<ModelConfig> {
        let main = self.model_config()?;
        let selection = crate::rt::runtime::fallback::resolve_model_selection(
            fallback,
            &main,
            "background",
            None,
            true,
        )?;
        crate::rt::runtime::fallback::log_model_fallback(
            fallback,
            activity,
            &selection.primary,
            &selection.effective,
            channel,
            "preflight",
        );
        Ok(selection.effective)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A recording fake for lane tests.
    use super::*;
    use std::sync::Mutex;

    /// Records every spec and answers with `respond(&spec)`.
    pub(crate) fn recording_run_cycle(
        respond: impl Fn(&CycleSpec) -> Result<CycleResult> + Send + Sync + 'static,
    ) -> (RunCycleFn, Arc<Mutex<Vec<CycleSpec>>>) {
        let seen: Arc<Mutex<Vec<CycleSpec>>> = Arc::default();
        let record = seen.clone();
        let respond = Arc::new(respond);
        let run: RunCycleFn = Arc::new(move |spec: CycleSpec| {
            let result = respond(&spec);
            record.lock().unwrap().push(spec);
            Box::pin(async move { result })
        });
        (run, seen)
    }

    /// A minimal DATA with one anima `hina` on `anima_model`, the heartbeat default model given
    /// (or none) and a LiteLLM credential at `base_url`.
    pub(crate) fn lane_data(
        anima_model: &str,
        heartbeat_default_model: Option<&str>,
        base_url: &str,
    ) -> (tempfile::TempDir, LaneCtx, Arc<Mutex<Vec<CycleSpec>>>) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data = tmp
            .path()
            .canonicalize()
            .expect("canonicalize")
            .join("data");
        let anima_dir = data.join("animas").join("hina");
        std::fs::create_dir_all(&anima_dir).expect("anima dir");
        std::fs::write(anima_dir.join("IDENTITY.md"), "# hina\n").expect("identity");
        std::fs::write(anima_dir.join("status.json"), r#"{"enabled": true}"#).expect("status");
        let mut heartbeat = serde_json::Map::new();
        if let Some(model) = heartbeat_default_model {
            heartbeat.insert("default_model".into(), serde_json::json!(model));
        }
        let config = serde_json::json!({
            "locale": "ja",
            "credentials": {
                "proxy": {"type": "api_key", "api_key": "test-key", "base_url": base_url},
                "openai": {"type": "api_key", "api_key": "test-key", "base_url": base_url}
            },
            "animas": {"hina": {}},
            "anima_defaults": {"model": anima_model, "credential": "proxy", "max_tokens": 1024},
            "heartbeat": heartbeat,
            "human_notification": {"enabled": false, "channels": [], "web_ui": false}
        });
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).expect("json"),
        )
        .expect("config");
        let (run, seen) = recording_run_cycle(|spec| {
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                ..Default::default()
            })
        });
        let ctx = LaneCtx {
            anima: "hina".into(),
            anima_dir,
            data_dir: data,
            clock: fixed_clock("2026-12-20T10:00:00+09:00"),
            run_cycle: run,
            internal_auth: None,
        };
        (tmp, ctx, seen)
    }

    #[test]
    fn cycles_carry_the_anima_internal_token_only_with_the_server_secret() {
        let role = |role: &str| {
            (
                crate::rt::settings_store::PROCESS_ROLE_ENV.to_string(),
                role.to_string(),
            )
        };
        let (_tmp, ctx, _seen) = lane_data("openai/m", None, "http://127.0.0.1:9");
        assert_eq!(
            ctx.spec("p", "heartbeat", "").extra_env,
            vec![role("anima")]
        );
        let auth = Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([7; 32]));
        let ctx = ctx.with_internal_auth(auth.clone());
        assert_eq!(
            ctx.spec("p", "heartbeat", "").extra_env,
            vec![
                (
                    crate::rt::internal_auth::ENV.to_string(),
                    auth.token_for_anima("hina")
                ),
                role("anima"),
            ]
        );
        assert_eq!(
            ctx.child_env_for_role(PROCESS_ROLE_TASK_RUNNER),
            vec![
                (
                    crate::rt::internal_auth::ENV.to_string(),
                    auth.token_for_anima("hina")
                ),
                role("task_runner"),
            ]
        );
        assert_ne!(auth.token_for_anima("hina"), auth.token_for_anima("other"));
    }

    #[test]
    fn background_config_follows_the_heartbeat_default_model_like_v1() {
        let (_tmp, ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
        let fallback = ctx.fallback_context().unwrap();
        let activity = ctx.activity();
        assert_eq!(
            ctx.background_config(&fallback, &activity, "inbox")
                .unwrap()
                .model,
            "openai/primary-model"
        );

        let (_tmp, ctx, _) = lane_data(
            "openai/primary-model",
            Some("openai/background-model"),
            "http://127.0.0.1:9",
        );
        let fallback = ctx.fallback_context().unwrap();
        assert_eq!(
            ctx.background_config(&fallback, &ctx.activity(), "heartbeat")
                .unwrap()
                .model,
            "openai/background-model"
        );
    }

    pub(crate) fn fixed_clock(rfc3339: &str) -> LaneClock {
        let now = DateTime::parse_from_rfc3339(rfc3339).expect("rfc3339");
        Arc::new(move || now)
    }

    #[tokio::test]
    async fn spec_defaults_follow_v1_and_the_fake_records_it() {
        let (run, seen) = recording_run_cycle(|spec| {
            Ok(CycleResult {
                trigger: spec.trigger.clone(),
                action: "responded".into(),
                summary: "ok".into(),
                ..Default::default()
            })
        });
        let ctx = LaneCtx {
            anima: "hina".into(),
            anima_dir: PathBuf::from("/d/animas/hina"),
            data_dir: PathBuf::from("/d"),
            clock: fixed_clock("2026-12-20T10:00:00+09:00"),
            run_cycle: run,
            internal_auth: None,
        };
        let spec = ctx.spec("hello", "inbox", "");
        assert_eq!(spec.thread_id, "default");
        assert_eq!(spec.idle_timeout, DEFAULT_IDLE_TIMEOUT);
        let result = ctx.run_cycle(spec).await.unwrap();
        assert_eq!(result.action, "responded");
        assert_eq!(seen.lock().unwrap()[0].trigger, "inbox");
        assert_eq!(ctx.now().to_rfc3339(), "2026-12-20T10:00:00+09:00");
    }
}
