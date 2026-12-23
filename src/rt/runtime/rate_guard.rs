//! Cross-process LLM rate guard (v1 `core/llm/guard/rate_guard.py`).
//!
//! State is keyed by provider family in `shared/llm_rate_guard.json`, with the
//! same JSON fields and a sidecar `llm_rate_guard.lock` (v1 `Path.with_suffix`).
//! The guard is fail-open: read/write errors are treated as "not blocked".
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::rt::config::LlmRateGuardConfig;
use crate::rt::locks::locked_path;
use crate::rt::paths;
use crate::rt::state::{JsonWriteOptions, atomic_write_json_opts, serialize_json_compact};

pub const STATE_FILENAME: &str = "llm_rate_guard.json";
pub const HISTORY_FILENAME: &str = "llm_rate_guard_history.jsonl";
const QUOTA_RECURRENCE_GRACE_S: f64 = 600.0;
const RESET_MARGIN_S: f64 = 30.0;

/// Injectable clock (epoch seconds), matching v1's `time.time()`.
pub trait Clock: Send + Sync {
    fn now(&self) -> f64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
}

/// Deterministic clock for tests.
pub struct FixedClock(pub f64);

impl Clock for FixedClock {
    fn now(&self) -> f64 {
        self.0
    }
}

/// File-backed, fail-open rate guard keyed by provider family.
pub struct RateGuard {
    explicit_config: Option<LlmRateGuardConfig>,
    path: Option<PathBuf>,
    clock: Arc<dyn Clock>,
    /// The anima the guard writes for. v1 runs each anima's cycles in its own runner process
    /// with `ANIMAWORKS_ANIMA_NAME` set, so `updated_by` is that anima; the Rust server runs
    /// every anima in one process and names it here instead of in the process env.
    actor: Option<String>,
}

fn numberish(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn intish(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

impl RateGuard {
    pub fn new(config: Option<LlmRateGuardConfig>, path: Option<PathBuf>) -> Self {
        Self::with_clock(config, path, Arc::new(SystemClock))
    }

    pub fn with_clock(
        config: Option<LlmRateGuardConfig>,
        path: Option<PathBuf>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            explicit_config: config,
            path,
            clock,
            actor: None,
        }
    }

    /// Record `updated_by` as this anima (v1: the runner child's `ANIMAWORKS_ANIMA_NAME`).
    pub fn with_actor(mut self, anima_name: impl Into<String>) -> Self {
        let name = anima_name.into();
        self.actor = (!name.is_empty()).then_some(name);
        self
    }

    /// Effective guard config (`llm_rate_guard` section of the active config).
    pub fn config(&self) -> LlmRateGuardConfig {
        if let Some(config) = &self.explicit_config {
            return config.clone();
        }
        crate::rt::config::load_config(())
            .map(|c| c.llm_rate_guard)
            .unwrap_or_default()
    }

    fn resolve_path(&self) -> PathBuf {
        self.path
            .clone()
            .unwrap_or_else(|| paths::shared_dir().join(STATE_FILENAME))
    }

    fn resolve_lock_path(&self) -> PathBuf {
        self.resolve_path().with_extension("lock")
    }

    /// Return the recorded expiry epoch, or `0.0` if unavailable.
    pub fn blocked_until(&self, provider_family: &str) -> f64 {
        if !self.config().enabled {
            return 0.0;
        }
        let Ok(state) = self.read_state() else {
            return 0.0;
        };
        let Some(Value::Object(entry)) = state.get(provider_family) else {
            return 0.0;
        };
        numberish(entry.get("blocked_until")).unwrap_or(0.0)
    }

    /// Seconds this family stays blocked, or `0.0` if free.
    pub fn blocked_remaining(&self, provider_family: &str) -> f64 {
        let remaining = self.blocked_until(provider_family) - self.clock.now();
        if remaining > 0.0 { remaining } else { 0.0 }
    }

    /// Latest recorded reason for this family, if available.
    pub fn block_reason(&self, provider_family: &str) -> Option<String> {
        if !self.config().enabled {
            return None;
        }
        let state = self.read_state().ok()?;
        let Value::Object(entry) = state.get(provider_family)? else {
            return None;
        };
        match entry.get("reason") {
            Some(Value::String(reason)) => Some(reason.clone()),
            _ => None,
        }
    }

    /// Record a block for `provider_family` lasting `seconds`.
    pub fn report_block(
        &self,
        provider_family: &str,
        seconds: f64,
        reason: &str,
        reset_in_s: Option<f64>,
    ) {
        let cfg = self.config();
        if !cfg.enabled {
            return;
        }

        let mut block_s = if seconds > 0.0 {
            seconds
        } else {
            cfg.default_block_seconds as f64
        };
        let is_quota = reason == "quota_exhausted";
        let uses_quota_window = is_quota || reason == "auth" || reason == "model_unavailable";
        let clamp_s = if uses_quota_window {
            cfg.quota_block_seconds.min(cfg.max_quota_block_seconds)
        } else {
            cfg.max_block_seconds
        };
        block_s = block_s.min(clamp_s as f64);
        let mut provider_window = false;
        if is_quota
            && let Some(reset_in_s) = reset_in_s
            && reset_in_s > 0.0
        {
            block_s = (reset_in_s + RESET_MARGIN_S).min(cfg.max_quota_block_seconds as f64);
            provider_window = true;
        }
        let now = self.clock.now();
        let updated_by = self.actor.clone().unwrap_or_else(current_anima_name);
        let mut consecutive = 1i64;

        let lock_path = self.resolve_lock_path();
        let _lock = locked_path(&lock_path, true, true, false, true).ok();
        let mut state = self.read_state().unwrap_or_default();
        if is_quota
            && let Some(Value::Object(previous)) = state.get(provider_family).cloned()
            && previous.get("reason").and_then(Value::as_str) == Some(reason)
        {
            let previous_until = numberish(previous.get("blocked_until")).unwrap_or(0.0);
            let previous_consecutive = intish(previous.get("consecutive"))
                .filter(|c| *c >= 1)
                .unwrap_or(1);
            if now <= previous_until {
                if !(provider_window && now + block_s > previous_until) {
                    return;
                }
                consecutive = previous_consecutive;
            } else if now <= previous_until + QUOTA_RECURRENCE_GRACE_S {
                let previous_seconds = numberish(previous.get("seconds")).unwrap_or(block_s);
                consecutive = previous_consecutive + 1;
                if !provider_window {
                    block_s = (previous_seconds * 2.0).min(cfg.max_quota_block_seconds as f64);
                }
            }
        }

        let mut entry = Map::new();
        entry.insert("blocked_until".into(), json!(now + block_s));
        entry.insert("reason".into(), json!(reason));
        entry.insert("seconds".into(), json!(block_s));
        entry.insert("updated_by".into(), json!(updated_by));
        entry.insert("consecutive".into(), json!(consecutive));
        state.insert(provider_family.to_string(), Value::Object(entry));
        if self.write_state(&state).is_err() {
            return;
        }
        let _ = self.append_history(&json!({
            "ts": now,
            "provider": provider_family,
            "reason": reason,
            "seconds": block_s,
            "updated_by": updated_by,
            "consecutive": consecutive,
        }));
    }

    fn read_state(&self) -> Result<Map<String, Value>> {
        let path = self.resolve_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(err) => return Err(err.into()),
        };
        let data: Value = serde_json::from_str(&raw)?;
        Ok(match data {
            Value::Object(map) => map,
            _ => Map::new(),
        })
    }

    fn write_state(&self, state: &Map<String, Value>) -> Result<()> {
        let opts = JsonWriteOptions::compact();
        atomic_write_json_opts(&self.resolve_path(), &Value::Object(state.clone()), &opts)
    }

    fn append_history(&self, entry: &Value) -> Result<()> {
        let path = self.resolve_path().with_file_name(HISTORY_FILENAME);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut file: File = OpenOptions::new().create(true).append(true).open(&path)?;
        file.write_all(serialize_json_compact(entry).as_bytes())?;
        file.write_all(b"\n")?;
        Ok(())
    }
}

fn current_anima_name() -> String {
    if let Ok(name) = std::env::var("ANIMAWORKS_ANIMA_NAME")
        && !name.is_empty()
    {
        return name;
    }
    if let Ok(dir) = std::env::var("ANIMAWORKS_ANIMA_DIR")
        && !dir.is_empty()
        && let Some(name) = Path::new(&dir).file_name().and_then(|n| n.to_str())
    {
        return name.to_string();
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(t: f64) -> Arc<dyn Clock> {
        Arc::new(FixedClock(t))
    }

    #[test]
    fn reports_clamps_and_expires_with_injected_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(STATE_FILENAME);
        let cfg = LlmRateGuardConfig::default();
        let guard = RateGuard::with_clock(Some(cfg), Some(path.clone()), fixed(1000.0));
        assert_eq!(guard.blocked_until("openai"), 0.0);
        assert_eq!(guard.blocked_remaining("openai"), 0.0);

        guard.report_block("openai", 0.0, "rate_limit", None);
        assert_eq!(guard.blocked_until("openai"), 1060.0);
        assert_eq!(guard.block_reason("openai").as_deref(), Some("rate_limit"));
        assert_eq!(guard.blocked_remaining("openai"), 60.0);

        let state: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["openai"]["blocked_until"], json!(1060.0));
        assert_eq!(state["openai"]["seconds"], json!(60.0));
        assert_eq!(state["openai"]["consecutive"], json!(1));

        let later = RateGuard::with_clock(
            Some(LlmRateGuardConfig::default()),
            Some(path.clone()),
            fixed(1060.0),
        );
        assert_eq!(later.blocked_remaining("openai"), 0.0);
    }

    #[test]
    fn quota_recurrence_escalates_and_provider_reset_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(STATE_FILENAME);
        let cfg = LlmRateGuardConfig::default();
        let first = RateGuard::with_clock(Some(cfg.clone()), Some(path.clone()), fixed(1000.0));
        first.report_block("cli", 1800.0, "quota_exhausted", None);
        assert_eq!(first.blocked_until("cli"), 2800.0);

        // Live window: concurrent report is ignored.
        let concurrent =
            RateGuard::with_clock(Some(cfg.clone()), Some(path.clone()), fixed(1500.0));
        concurrent.report_block("cli", 1800.0, "quota_exhausted", None);
        assert_eq!(concurrent.blocked_until("cli"), 2800.0);

        // After expiry within grace: doubles.
        let recur = RateGuard::with_clock(Some(cfg.clone()), Some(path.clone()), fixed(2801.0));
        recur.report_block("cli", 1800.0, "quota_exhausted", None);
        let state: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["cli"]["seconds"], json!(3600.0));
        assert_eq!(state["cli"]["consecutive"], json!(2));

        // Provider-stated reset replaces the window.
        let reset = RateGuard::with_clock(Some(cfg), Some(path.clone()), fixed(9000.0));
        reset.report_block("cli", 1800.0, "quota_exhausted", Some(120.0));
        let state: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(state["cli"]["seconds"], json!(150.0));
        assert_eq!(state["cli"]["blocked_until"], json!(9150.0));
        assert_eq!(state["cli"]["consecutive"], json!(1));

        let history = std::fs::read_to_string(tmp.path().join(HISTORY_FILENAME)).unwrap();
        assert_eq!(history.lines().count(), 3);
    }

    #[test]
    fn disabled_guard_fails_open_and_lock_is_with_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(STATE_FILENAME);
        let cfg = LlmRateGuardConfig {
            enabled: false,
            ..Default::default()
        };
        let guard = RateGuard::with_clock(Some(cfg), Some(path.clone()), fixed(100.0));
        guard.report_block("p", 10.0, "rate_limit", None);
        assert!(!path.exists());
        assert_eq!(guard.blocked_until("p"), 0.0);
        assert_eq!(
            guard.resolve_lock_path(),
            tmp.path().join("llm_rate_guard.lock")
        );
    }
}
