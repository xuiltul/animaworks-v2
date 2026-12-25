//! Inbox rate limiter and quiet-window state machine (v1
//! `core/runtime/inbox_rate_limiter.py` + `core/messaging/inbox_quiet_window.py`).
//! Pure state machine with injected `now`; no timers or tasks are spawned.
//!
//! The supervisor drives it from its loop:
//! - `on_message` when a new inbox JSON arrives (or a wake notification arrives),
//! - `on_lock_released` when the anima processing lock is released,
//! - `set_anima_lock_busy(true)` while another lane (heartbeat) owns the anima lock,
//! - `next_due(now)` to obtain the next time `begin(now)` should be called,
//! - `begin(now)` to atomically claim the single-flight inbox run,
//! - `finish(&outcome, now)` after the run / failure,
//! - `quiesce()` during shutdown.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, FixedOffset};
use regex::Regex;

use crate::rt::config::load_config;
use crate::rt::model::Message;
use crate::rt::runtime::fallback;
use crate::rt::state::read_status;

const RECHECK_INTERVAL_SEC: f64 = 45.0;
const DISABLED_SKIP_LOG_COOLDOWN_SEC: f64 = 30.0;
const PROVIDER_FAILURE_RETRY_MIN_SEC: f64 = 30.0;
const DEFERRED_MIN_DELAY_SEC: f64 = 2.0;

#[derive(Debug, Clone, Default)]
pub struct InboxRunOutcome {
    pub success: bool,
    pub action: String,
    pub reason: String,
}

pub struct InboxRateLimiter {
    anima_dir: PathBuf,
    data_dir: PathBuf,
    pending_trigger: bool,
    accepting_work: bool,
    silent: bool,
    running: bool,
    wake_requested: bool,
    deferred_trigger_due: bool,
    deferred_due_at: Option<DateTime<FixedOffset>>,
    failure_retry_until: Option<DateTime<FixedOffset>>,
    quiet_wait_started_at: Option<DateTime<FixedOffset>>,
    quiet_wait_last_arrival_at: Option<DateTime<FixedOffset>>,
    quiet_wait_message_count: usize,
    anima_busy: bool,
    last_disabled_skip_log: Option<DateTime<FixedOffset>>,
}

impl InboxRateLimiter {
    /// Create a limiter for `DATA/animas/<name>` and its `DATA`.
    /// Startup wake is armed, matching v1 `_inbox_wake_event.set()` at watcher startup.
    pub fn new(anima_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        let anima_dir = anima_dir.into();
        let data_dir = data_dir.into();
        Self {
            anima_dir,
            data_dir,
            pending_trigger: false,
            accepting_work: true,
            silent: false,
            running: false,
            wake_requested: true,
            deferred_trigger_due: false,
            deferred_due_at: None,
            failure_retry_until: None,
            quiet_wait_started_at: None,
            quiet_wait_last_arrival_at: None,
            quiet_wait_message_count: 0,
            anima_busy: false,
            last_disabled_skip_log: None,
        }
    }

    pub fn from_ctx(ctx: &super::LaneCtx) -> Self {
        Self::new(ctx.anima_dir.clone(), ctx.data_dir.clone())
    }

    pub fn set_silent(&mut self, silent: bool) {
        self.silent = silent;
    }

    pub fn is_silent(&self) -> bool {
        self.silent
    }

    /// Mark whether another lane (e.g. heartbeat) currently owns the anima lock.
    pub fn set_anima_lock_busy(&mut self, busy: bool) {
        self.anima_busy = busy;
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn is_accepting(&self) -> bool {
        self.accepting_work
    }

    fn inbox_dir(&self) -> PathBuf {
        let anima_name = self
            .anima_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        self.data_dir.join("shared/inbox").join(anima_name)
    }

    fn quiet_settings(&self) -> (f64, f64) {
        let path = self.data_dir.join("config.json");
        match load_config(&path) {
            Ok(config) => (
                config.inbox.inbox_quiet_seconds,
                config.inbox.inbox_quiet_max_wait_seconds,
            ),
            Err(_) => (0.0, 0.0),
        }
    }

    fn unread_count(&self) -> usize {
        let dir = self.inbox_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count()
    }

    fn has_unread(&self) -> bool {
        self.unread_count() > 0
    }

    fn retry_is_delayed(&self, now: DateTime<FixedOffset>) -> bool {
        self.failure_retry_until.is_some_and(|until| until > now)
    }

    fn anima_enabled(&self) -> bool {
        let status = read_status(&self.anima_dir);
        match status.get("enabled") {
            Some(value) => py_truthy(value),
            None => true,
        }
    }

    fn schedule_deferred(&mut self, now: DateTime<FixedOffset>) {
        if self.deferred_due_at.is_some() {
            return;
        }
        let remaining = self
            .failure_retry_until
            .map(|until| (until - now).num_milliseconds() as f64 / 1000.0)
            .unwrap_or(0.0)
            .max(0.0);
        let delay = remaining.max(DEFERRED_MIN_DELAY_SEC);
        self.deferred_due_at = Some(now + seconds_duration(delay));
    }

    fn classify_unread(&self) -> (usize, bool) {
        let dir = self.inbox_dir();
        let Ok(entries) = fs::read_dir(&dir) else {
            return (0, false);
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        files.sort();
        if files.is_empty() {
            return (0, false);
        }
        for path in &files {
            let Ok(raw) = fs::read_to_string(path) else {
                return (files.len(), false);
            };
            let Ok(msg) = serde_json::from_str::<Message>(&raw) else {
                return (files.len(), false);
            };
            if !is_deferrable_inbox_message(&msg) {
                return (files.len(), false);
            }
        }
        (files.len(), true)
    }

    fn record_processing_failure(&mut self, now: DateTime<FixedOffset>) {
        let mut delay = PROVIDER_FAILURE_RETRY_MIN_SEC;
        let anima_name = self
            .anima_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let clock: super::LaneClock = Arc::new(move || now);
        let ctx = super::LaneCtx {
            anima: anima_name,
            anima_dir: self.anima_dir.clone(),
            data_dir: self.data_dir.clone(),
            clock,
            run_cycle: super::production_run_cycle(),
            internal_auth: None,
        };
        if let Ok(fb) = ctx.fallback_context()
            && let Ok(model_config) = ctx.model_config()
        {
            let effective =
                fallback::resolve_effective_model_config(&model_config, &fb, &HashSet::new());
            let key = fallback::guard_key_for_model_config(&effective, &fb.config);
            let remaining = fb.guard.blocked_remaining(&key);
            if remaining > delay {
                delay = remaining;
            }
        }
        self.failure_retry_until = Some(now + seconds_duration(delay));
    }

    /// Filesystem/message wake. Arrivals during a run are coalesced and handled on `finish`.
    pub fn on_message(&mut self, _now: DateTime<FixedOffset>) {
        self.wake_requested = true;
    }

    /// The wait for [`next_due`](Self::next_due) ran out. v1 `inbox_watcher_loop` runs the
    /// unread checks after its 45 s safety timeout as after a wake ("Filesystem notifications
    /// can be missed"), so a message whose wake was lost is still picked up.
    pub fn on_recheck(&mut self, _now: DateTime<FixedOffset>) {
        self.wake_requested = true;
    }

    /// v1 `on_anima_lock_released`: wake only when unread and no trigger is pending.
    pub fn on_lock_released(&mut self, _now: DateTime<FixedOffset>) {
        self.anima_busy = false;
        if self.has_unread() && !self.pending_trigger {
            self.wake_requested = true;
        }
    }

    /// Next time the supervisor should invoke [`begin`](Self::begin). `None` means the
    /// limiter is quiesced or a run is in flight (wait for `finish`).
    pub fn next_due(&self, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        if !self.accepting_work || self.running {
            return None;
        }
        if self.wake_requested {
            return Some(now);
        }
        let (quiet_seconds, max_wait_seconds) = self.quiet_settings();
        let mut due = now + seconds_duration(RECHECK_INTERVAL_SEC);
        if let Some(deferred) = self.deferred_due_at {
            due = due.min(deferred);
        }
        if let Some(started) = self.quiet_wait_started_at {
            if quiet_seconds <= 0.0 {
                due = due.min(now);
            } else {
                let last = self.quiet_wait_last_arrival_at.unwrap_or(started);
                let quiet_deadline = last + seconds_duration(quiet_seconds);
                let max_deadline = started + seconds_duration(max_wait_seconds);
                let deadline = quiet_deadline.min(max_deadline);
                due = due.min(deadline);
            }
        }
        Some(due)
    }

    /// Consume wake/timer state and claim the single-flight run if an inbox cycle should start
    /// now. Returns `true` exactly once per run; the caller must call `finish` afterwards.
    pub fn begin(&mut self, now: DateTime<FixedOffset>) -> bool {
        // v1 watcher clears the wake event before checking pending/quiesce.
        self.wake_requested = false;
        if !self.accepting_work || self.running {
            return false;
        }
        if self.deferred_due_at.is_some_and(|due| due <= now) {
            self.deferred_due_at = None;
            self.deferred_trigger_due = true;
        }
        if !self.has_unread() {
            self.reset_quiet();
            self.deferred_trigger_due = false;
            self.pending_trigger = false;
            return false;
        }
        if self.retry_is_delayed(now) {
            self.pending_trigger = false;
            self.schedule_deferred(now);
            return false;
        }

        if !self.anima_enabled() {
            let log_due = self.last_disabled_skip_log.is_none_or(|last| {
                (now - last).num_milliseconds() as f64 / 1000.0 >= DISABLED_SKIP_LOG_COOLDOWN_SEC
            });
            if log_due {
                if !self.silent {
                    eprintln!("inbox skipped: anima disabled; messages left unread");
                }
                self.last_disabled_skip_log = Some(now);
            }
            self.pending_trigger = false;
            return false;
        }

        let (quiet_seconds, max_wait_seconds) = self.quiet_settings();
        let (unread_count, all_deferrable) = self.classify_unread();
        let deferred_due = self.deferred_trigger_due;
        self.deferred_trigger_due = false;

        if quiet_seconds > 0.0 && unread_count > 0 && all_deferrable && !deferred_due {
            if self.quiet_wait_started_at.is_none() {
                self.quiet_wait_started_at = Some(now);
                self.quiet_wait_last_arrival_at = Some(now);
                self.quiet_wait_message_count = unread_count;
            } else if unread_count > self.quiet_wait_message_count {
                self.quiet_wait_last_arrival_at = Some(now);
            }
            self.quiet_wait_message_count = unread_count;

            let started = self.quiet_wait_started_at.unwrap_or(now);
            let last = self.quiet_wait_last_arrival_at.unwrap_or(started);
            let quiet_deadline = last + seconds_duration(quiet_seconds);
            let max_deadline = started + seconds_duration(max_wait_seconds);
            let quiet_deadline = quiet_deadline.min(max_deadline);
            if now < quiet_deadline {
                return false;
            }
        }
        self.reset_quiet();

        // v1 watcher opens/elapses the quiet window before spawning
        // message_triggered_inbox, which then defers when the heartbeat holds
        // the anima lock.
        if self.anima_busy {
            self.pending_trigger = false;
            self.schedule_deferred(now);
            return false;
        }

        self.pending_trigger = true;
        self.running = true;
        true
    }

    /// Complete a claimed run. Records provider-failure backoff or clears it and re-arms the
    /// wake when messages remain unread (coalescing arrivals during the run).
    pub fn finish(&mut self, result: &InboxRunOutcome, now: DateTime<FixedOffset>) {
        self.running = false;
        self.pending_trigger = false;
        let succeeded = result.success && result.action != "error" && result.reason.is_empty();
        if succeeded {
            self.failure_retry_until = None;
        } else {
            self.record_processing_failure(now);
        }
        if self.has_unread() {
            if self.retry_is_delayed(now) {
                self.schedule_deferred(now);
            } else {
                self.wake_requested = true;
            }
        } else {
            self.wake_requested = false;
        }
    }

    /// Stop accepting new work, cancel the deferred timer, and arm the wake.
    pub fn quiesce(&mut self) {
        self.accepting_work = false;
        self.deferred_due_at = None;
        self.wake_requested = true;
    }

    fn reset_quiet(&mut self) {
        self.quiet_wait_started_at = None;
        self.quiet_wait_last_arrival_at = None;
        self.quiet_wait_message_count = 0;
    }
}

fn seconds_duration(seconds: f64) -> Duration {
    Duration::milliseconds((seconds * 1000.0).round() as i64)
}

fn py_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

fn urgent_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)緊急|至急|障害|失敗|期限|要対応|ブロック|\b(urgent|blocked|failed|deadline|incident)\b",
        )
        .expect("urgent regex")
    })
}

fn is_deferrable_inbox_message(msg: &Message) -> bool {
    if !(msg.source == "system" || msg.source == "anima") || msg.intent == "question" {
        return false;
    }
    for key in ["event", "urgent", "deadline"] {
        if msg.meta.get(key).is_some_and(py_truthy) {
            return false;
        }
    }
    if urgent_re().is_match(&msg.content) {
        return false;
    }
    msg.source == "system" || msg.intent == "report"
}

/// Kept here for the golden replay test; mirrors v1 `classify_unread_messages`.
pub fn classify_unread_dir(inbox_dir: &Path) -> (usize, bool) {
    let Ok(entries) = fs::read_dir(inbox_dir) else {
        return (0, false);
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    if files.is_empty() {
        return (0, false);
    }
    for path in &files {
        let Ok(raw) = fs::read_to_string(path) else {
            return (files.len(), false);
        };
        let Ok(msg) = serde_json::from_str::<Message>(&raw) else {
            return (files.len(), false);
        };
        if !is_deferrable_inbox_message(&msg) {
            return (files.len(), false);
        }
    }
    (files.len(), true)
}

#[cfg(test)]
#[path = "inbox_rate_golden_tests.rs"]
mod golden_tests;
