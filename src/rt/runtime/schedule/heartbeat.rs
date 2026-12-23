//! Pure ports of v1 heartbeat pacing, scheduler heartbeat setup/polling
//! decisions, and bootstrap setup detection.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use chrono::{DateTime, FixedOffset, Timelike};
use serde::Serialize;
use serde_json::{Value, json};

use crate::rt::activity::ActivityLogger;
use crate::rt::config::{Config, load_config};
use crate::rt::state;

use super::parser::parse_heartbeat_config;

pub const MIN_NEXT_WAKE_DEFAULT: i64 = 20;

/// Port of `active_hour_spec` (scheduler_manager.py).
pub fn active_hour_spec(active_start: Option<i64>, active_end: Option<i64>) -> String {
    match (active_start, active_end) {
        (None, _) | (_, None) => "*".to_string(),
        (Some(start), Some(end)) if start == end => "*".to_string(),
        (Some(start), Some(end)) if start < end => format!("{start}-{}", end - 1),
        (Some(start), Some(0)) => format!("{start}-23"),
        (Some(start), Some(end)) => format!("{start}-23,0-{}", end - 1),
    }
}

/// Port of `read_base_interval` given a config fallback.
pub fn read_base_interval(anima_dir: &Path, config_interval: i64) -> i64 {
    let status = state::read_status(anima_dir);
    state::read_base_interval_from_status(&status, config_interval)
}

/// Port of `read_per_anima_heartbeat_interval` (scheduler_manager.py 65-84).
pub fn read_per_anima_heartbeat_interval(anima_dir: &Path, config: &Config) -> i64 {
    read_base_interval(anima_dir, config.heartbeat.interval_minutes)
}

/// Port of `current_effective_interval` (never raises; falls back to 30).
pub fn current_effective_interval(anima_dir: &Path, config: Option<&Config>) -> i64 {
    let loaded;
    let app_config = match config {
        Some(c) => c,
        None => match load_config(()) {
            Ok(c) => {
                loaded = c;
                &loaded
            }
            Err(_) => return 30,
        },
    };
    let base = read_per_anima_heartbeat_interval(anima_dir, app_config);
    state::effective_interval_minutes(base as f64, app_config.activity_level)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeartbeatSetup {
    pub job_id: String,
    pub job_name: String,
    pub trigger_minute: String,
    pub trigger_hour: String,
    pub effective_interval: i64,
    pub base_interval: i64,
    pub activity_pct: i64,
    pub first_check_offset: i64,
    pub active_start: Option<i64>,
    pub active_end: Option<i64>,
    pub hour_spec: String,
    pub log_active: String,
    pub misfire_grace_time: i64,
    pub max_instances: i64,
    pub log_message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum HeartbeatSetupOutcome {
    Registered(HeartbeatSetup),
    Disabled { job_id: String, log_message: String },
    NoHeartbeatContent { job_id: String },
}

/// Port of `_setup_heartbeat` (scheduler_manager.py 178-238).
pub fn setup_heartbeat(
    anima_dir: &Path,
    anima_name: &str,
    config: &Config,
    heartbeat_enabled: bool,
) -> HeartbeatSetupOutcome {
    let job_id = format!("{anima_name}_heartbeat");
    if !heartbeat_enabled {
        return HeartbeatSetupOutcome::Disabled {
            job_id,
            log_message: format!("Heartbeat disabled for '{anima_name}'"),
        };
    }

    let hb_content = fs::read_to_string(anima_dir.join("HEARTBEAT.md")).unwrap_or_default();
    if hb_content.is_empty() {
        return HeartbeatSetupOutcome::NoHeartbeatContent { job_id };
    }

    let (active_start, active_end) = parse_heartbeat_config(&hb_content);
    let base_interval = read_per_anima_heartbeat_interval(anima_dir, config);
    let activity_pct = config.activity_level.clamp(10, 400);
    let effective_interval = (base_interval as f64 / (activity_pct as f64 / 100.0)).max(5.0);
    let interval = effective_interval.round_ties_even() as i64;
    let offset = (crc32fast::hash(anima_name.as_bytes()) % 10) as i64;
    let log_active = if active_start.is_some() && active_end.is_some() {
        format!(
            "active {}:00-{}:00",
            active_start.unwrap_or_default(),
            active_end.unwrap_or_default()
        )
    } else {
        "24h".to_string()
    };
    let hour_spec = active_hour_spec(active_start, active_end);
    let log_message = format!(
        "Heartbeat registered (polling): {anima_name} every {interval}min (offset={offset}, activity={activity_pct}%), {log_active}"
    );

    HeartbeatSetupOutcome::Registered(HeartbeatSetup {
        job_id,
        job_name: format!("{anima_name} heartbeat"),
        trigger_minute: "*".to_string(),
        trigger_hour: hour_spec.clone(),
        effective_interval: interval,
        base_interval,
        activity_pct,
        first_check_offset: offset,
        active_start,
        active_end,
        hour_spec,
        log_active,
        misfire_grace_time: 120,
        max_instances: 1,
        log_message,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatRuntimeConfig {
    pub heartbeat_enabled: bool,
    pub accepting_work: bool,
    pub effective_interval: i64,
    pub active_start: Option<i64>,
    pub active_end: Option<i64>,
    pub first_check_offset: i64,
    pub first_check_done: bool,
    pub min_next_wake_minutes: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeartbeatDecision {
    pub should_run: bool,
    pub active_hours: bool,
    pub wake: Option<Value>,
    pub reason: String,
    pub log_message: Option<String>,
    pub elapsed_minutes: Option<f64>,
    pub required_minutes: Option<i64>,
    pub awaiting_initial_setup: bool,
    pub heartbeat_enabled: bool,
    pub accepting_work: bool,
    pub first_check_done_after: bool,
}

/// Port of `_in_active_hours` (scheduler_manager.py 637-647).
pub fn in_active_hours(
    active_start: Option<i64>,
    active_end: Option<i64>,
    now: DateTime<FixedOffset>,
) -> bool {
    let (Some(start), Some(end)) = (active_start, active_end) else {
        return true;
    };
    let hour = now.hour() as i64;
    if start < end {
        start <= hour && hour < end
    } else {
        hour >= start || hour < end
    }
}

fn parse_activity_ts(ts: &str) -> Option<DateTime<FixedOffset>> {
    state::parse_iso_aware(ts)
}

/// Port of `_get_last_heartbeat_ts` (scheduler_manager.py 648-665).
pub fn get_last_heartbeat_ts(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
) -> Option<DateTime<FixedOffset>> {
    let logger = ActivityLogger::with_clock(anima_dir, move || now);
    let types = vec!["heartbeat_start".to_string()];
    let entries = logger.recent(2, 1, Some(&types), None);
    let last = entries.last()?;
    parse_activity_ts(&last.ts)
}

fn anima_name_from_dir(anima_dir: &Path) -> String {
    anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

/// Port of `_self_scheduled_due` (scheduler_manager.py 666-678).
pub fn self_scheduled_due_for(
    anima_dir: &Path,
    last_hb: Option<&DateTime<FixedOffset>>,
    interval: i64,
    min_minutes: i64,
) -> Option<(DateTime<FixedOffset>, String)> {
    state::self_scheduled_due(anima_dir, last_hb, interval, min_minutes)
}

fn elapsed_minutes(now: DateTime<FixedOffset>, last_hb: DateTime<FixedOffset>) -> f64 {
    let diff = now.signed_duration_since(last_hb);
    match diff.num_microseconds() {
        Some(micros) => micros as f64 / 60_000_000.0,
        None => diff.num_seconds() as f64 / 60.0,
    }
}

/// Port of the due decision in `_heartbeat_check` / `heartbeat_tick` gates.
/// Mutates `config.first_check_done` exactly where v1 does.
pub fn heartbeat_due(
    anima_dir: &Path,
    config: &mut HeartbeatRuntimeConfig,
    now: DateTime<FixedOffset>,
) -> HeartbeatDecision {
    let mut decision = HeartbeatDecision {
        should_run: false,
        active_hours: true,
        wake: None,
        reason: String::new(),
        log_message: None,
        elapsed_minutes: None,
        required_minutes: None,
        awaiting_initial_setup: false,
        heartbeat_enabled: config.heartbeat_enabled,
        accepting_work: config.accepting_work,
        first_check_done_after: config.first_check_done,
    };

    if !in_active_hours(config.active_start, config.active_end, now) {
        decision.active_hours = false;
        decision.reason = "outside_active_hours".to_string();
        return decision;
    }

    let wake: Value;
    let last_hb = get_last_heartbeat_ts(anima_dir, now);
    if let Some(last_hb) = last_hb {
        let elapsed = elapsed_minutes(now, last_hb);
        decision.elapsed_minutes = Some(elapsed);
        let mut required = config.effective_interval;
        if !config.first_check_done {
            required += config.first_check_offset;
        }
        decision.required_minutes = Some(required);
        let self_due = self_scheduled_due_for(
            anima_dir,
            Some(&last_hb),
            config.effective_interval,
            config.min_next_wake_minutes,
        );
        if let Some((due_at, reason)) = self_due.as_ref()
            && now >= *due_at
        {
            wake = json!({
                "kind": "self",
                "reason": reason,
                "due_at": state::format_iso(due_at)
            });
        } else if elapsed < required as f64 {
            decision.reason = "interval_not_elapsed".to_string();
            decision.first_check_done_after = config.first_check_done;
            return decision;
        } else {
            wake = json!({
                "kind": "interval",
                "minutes": config.effective_interval
            });
        }
    } else {
        wake = json!({ "kind": "first" });
    }

    config.first_check_done = true;
    decision.first_check_done_after = config.first_check_done;
    decision.wake = Some(wake);

    let awaiting = needs_bootstrap(anima_dir);
    decision.awaiting_initial_setup = awaiting;
    let anima_name = anima_name_from_dir(anima_dir);

    if !config.accepting_work {
        decision.reason = "not_accepting_work".to_string();
        return decision;
    }
    if !config.heartbeat_enabled {
        decision.reason = "heartbeat_disabled".to_string();
        return decision;
    }
    if awaiting {
        decision.reason = "awaiting_initial_setup".to_string();
        decision.log_message = Some(format!(
            "Scheduled heartbeat deferred until setup completes: {anima_name}"
        ));
        return decision;
    }
    decision.should_run = true;
    decision.reason = decision
        .wake
        .as_ref()
        .and_then(|w| w.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("interval")
        .to_string();
    decision.log_message = Some(format!("Scheduled heartbeat: {anima_name}"));
    decision
}

pub fn read_heartbeat_done(
    anima_dir: &Path,
    since: Option<&DateTime<FixedOffset>>,
) -> Option<serde_json::Map<String, Value>> {
    state::read_heartbeat_done(anima_dir, since)
}

pub fn build_next_wake(
    done: &serde_json::Map<String, Value>,
    cycle_started_at: &DateTime<FixedOffset>,
    interval: i64,
    min_minutes: i64,
) -> Option<serde_json::Map<String, Value>> {
    state::build_next_wake(done, cycle_started_at, interval, min_minutes)
}

pub fn read_next_wake(anima_dir: &Path) -> Option<state::NextWakeRecord> {
    state::read_next_wake(anima_dir)
}

pub fn self_scheduled_due(
    anima_dir: &Path,
    last_heartbeat_start: Option<&DateTime<FixedOffset>>,
    interval: i64,
    min_minutes: i64,
) -> Option<(DateTime<FixedOffset>, String)> {
    state::self_scheduled_due(anima_dir, last_heartbeat_start, interval, min_minutes)
}

pub fn clamp_next_wake_minutes(requested: i64, interval: i64, min_minutes: i64) -> i64 {
    state::clamp_next_wake_minutes(requested, interval, min_minutes)
}

pub fn effective_interval_minutes(base_interval: f64, activity_level: i64) -> i64 {
    state::effective_interval_minutes(base_interval, activity_level)
}

// ---------------------------------------------------------------------------
// Bootstrap setup detection (v1 core/anima/bootstrap_state.py).
// ---------------------------------------------------------------------------

const BOOTSTRAP_FILE: &str = "BOOTSTRAP.md";
const IDENTITY_FILE: &str = "IDENTITY.md";
const AGENTS_FILE: &str = "AGENTS.md";
const UNDEFINED_MARKERS: [&str; 2] = ["未定義", "undefined"];

fn bounce_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("bootstrap_state.json")
}

fn read_bootstrap_state(anima_dir: &Path) -> serde_json::Map<String, Value> {
    let path = bounce_path(anima_dir);
    let Ok(text) = fs::read_to_string(path) else {
        return serde_json::Map::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

fn file_is_defined(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let content = fs::read_to_string(path).unwrap_or_default();
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    !UNDEFINED_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Port of `get_bootstrap_status(...).get("needs_bootstrap")`.
pub fn needs_bootstrap(anima_dir: &Path) -> bool {
    let persisted = read_bootstrap_state(anima_dir);
    let persisted_state = persisted.get("state").and_then(Value::as_str).unwrap_or("");

    if !anima_dir.exists() {
        return false;
    }

    let artifact_auto = anima_dir.join(format!("{BOOTSTRAP_FILE}.auto_resolved"));
    let artifact_failed = anima_dir.join(format!("{BOOTSTRAP_FILE}.failed"));
    if artifact_auto.exists() || artifact_failed.exists() {
        return true;
    }

    if matches!(persisted_state, "running" | "failed" | "needs_repair") {
        return true;
    }

    let has_bootstrap = anima_dir.join(BOOTSTRAP_FILE).exists();
    if has_bootstrap {
        return true;
    }

    if persisted_state == "completed" {
        return false;
    }

    if persisted_state == "pending_user_input" {
        let identity_defined = file_is_defined(&anima_dir.join(IDENTITY_FILE));
        let agents_defined = file_is_defined(&anima_dir.join(AGENTS_FILE));
        return !(identity_defined && agents_defined);
    }

    false
}

/// Port of `_awaiting_initial_setup` (scheduler_manager.py 725-730).
pub fn awaiting_initial_setup(anima_dir: &Path) -> bool {
    needs_bootstrap(anima_dir)
}

/// Port of `_get_last_heartbeat_ts` only, for callers that need a simple check.
pub fn last_heartbeat_within(anima_dir: &Path, now: DateTime<FixedOffset>) -> Option<StdDuration> {
    get_last_heartbeat_ts(anima_dir, now).map(|last| {
        let diff = now.signed_duration_since(last);
        StdDuration::from_secs(diff.num_seconds().max(0) as u64)
    })
}
