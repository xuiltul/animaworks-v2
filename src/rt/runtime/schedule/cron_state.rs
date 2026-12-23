//! Pure ports of the scheduler's cron registration/occurrence ledger,
//! recovery decisions, parse health, schedule freshness/reload, and
//! activity-level schedule synchronization.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, FixedOffset};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::rt::assets::t;
use crate::rt::config::Config;
use crate::rt::state::{self, JsonWriteOptions};

use super::heartbeat::{self, HeartbeatSetup, HeartbeatSetupOutcome};
use super::parser::{
    CronTask, parse_cron_md_with_warnings, parse_schedule_with_warnings, strip_cron_documentation,
};
use super::trigger::CronTrigger;

pub const HIGH_FREQUENCY_LLM: &str = "high_frequency_llm";
pub const COMMAND_WITHOUT_SKIP: &str = "command_without_skip";
pub const HIGH_FREQUENCY_THRESHOLD_MINUTES: f64 = 30.0;
pub const INTERVAL_PROBES: usize = 10;

static INDENTED_SCHEDULE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s+schedule:").expect("indented schedule regex"));

// ---------------------------------------------------------------------------
// Job / state descriptors.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub task: CronTask,
    pub trigger: CronTrigger,
    pub next_run_time: Option<DateTime<FixedOffset>>,
    pub misfire_grace_time: i64,
    pub max_instances: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivityScheduleSetup {
    pub job_id: String,
    pub job_name: String,
    pub trigger_minute: String,
    pub trigger_jitter: i64,
    pub misfire_grace_time: i64,
    pub max_instances: i64,
    pub schedule_entries: usize,
    pub log_message: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScheduleMtimes {
    pub cron_mtime: f64,
    pub heartbeat_mtime: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleState {
    pub scheduler_present: bool,
    pub accepting_work: bool,
    pub cron_jobs: Vec<CronJob>,
    pub cron_running: BTreeSet<String>,
    pub heartbeat_job: Option<HeartbeatSetup>,
    pub activity_job: Option<ActivityScheduleSetup>,
    pub mtimes: ScheduleMtimes,
    pub last_schedule_level: Option<i64>,
}

impl Default for ScheduleState {
    fn default() -> Self {
        Self {
            scheduler_present: false,
            accepting_work: true,
            cron_jobs: Vec::new(),
            cron_running: BTreeSet::new(),
            heartbeat_job: None,
            activity_job: None,
            mtimes: ScheduleMtimes::default(),
            last_schedule_level: None,
        }
    }
}

/// Alias used by callers that only care about the cron portion of the state.
pub type CronSchedulerState = ScheduleState;

impl ScheduleState {
    pub fn running() -> Self {
        Self {
            scheduler_present: true,
            ..Self::default()
        }
    }

    pub fn all_job_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        if let Some(hb) = &self.heartbeat_job {
            ids.push(hb.job_id.clone());
        }
        for job in &self.cron_jobs {
            ids.push(job.id.clone());
        }
        if let Some(activity) = &self.activity_job {
            ids.push(activity.job_id.clone());
        }
        ids
    }
}

// ---------------------------------------------------------------------------
// Cron diagnostics.
// ---------------------------------------------------------------------------

pub fn minimum_fire_interval_minutes(
    trigger: &CronTrigger,
    base_time: DateTime<FixedOffset>,
    probes: usize,
) -> Option<f64> {
    let mut current = trigger.next_fire_time(None, base_time)?;
    let mut intervals: Vec<f64> = Vec::new();
    for _ in 0..probes.max(1) {
        let Some(following) =
            trigger.next_fire_time(Some(current), current + Duration::microseconds(1))
        else {
            break;
        };
        let intervals_value = match (following - current).num_microseconds() {
            Some(micros) => micros as f64 / 60_000_000.0,
            None => (following - current).num_seconds() as f64 / 60.0,
        };
        intervals.push(intervals_value);
        current = following;
    }
    if intervals.is_empty() {
        None
    } else {
        intervals.into_iter().reduce(f64::min)
    }
}

pub fn diagnose_cron_task(
    task: &CronTask,
    trigger: &CronTrigger,
    base_time: DateTime<FixedOffset>,
) -> Vec<String> {
    if task.r#type != "llm" && task.r#type != "command" {
        return Vec::new();
    }
    let Some(interval) = minimum_fire_interval_minutes(trigger, base_time, INTERVAL_PROBES) else {
        return Vec::new();
    };
    if interval > HIGH_FREQUENCY_THRESHOLD_MINUTES {
        return Vec::new();
    }
    if task.r#type == "llm" {
        return vec![HIGH_FREQUENCY_LLM.to_string()];
    }
    let has_skip = task.skip_pattern.as_deref().is_some_and(|s| !s.is_empty());
    if task.trigger_heartbeat && !has_skip {
        return vec![COMMAND_WITHOUT_SKIP.to_string()];
    }
    Vec::new()
}

pub fn cron_diagnostics_digest(diagnostics: &BTreeMap<String, Vec<String>>) -> String {
    let mut canonical: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, codes) in diagnostics {
        if !codes.is_empty() {
            let mut sorted = codes.clone();
            sorted.sort();
            canonical.insert(name.clone(), sorted);
        }
    }
    let payload = serde_json::to_string(&canonical).unwrap_or_else(|_| "{}".to_string());
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Audit logging.
// ---------------------------------------------------------------------------

fn rotate_cron_logs(log_dir: &Path, now: DateTime<FixedOffset>) {
    let cutoff_date = now.date_naive() - Duration::days(14);
    let cutoff = cutoff_date.format("%Y-%m-%d").to_string();
    let Ok(read_dir) = fs::read_dir(log_dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        if stem < cutoff.as_str() {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn log_cron_event(
    anima_dir: &Path,
    task_name: &str,
    event: &str,
    reason: &str,
    schedule: &str,
    now: DateTime<FixedOffset>,
) {
    let log_dir = anima_dir.join("state").join("cron_logs");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    rotate_cron_logs(&log_dir, now);
    let date = now.date_naive().format("%Y-%m-%d").to_string();
    let path = log_dir.join(format!("{date}.jsonl"));
    let mut entry = Map::new();
    entry.insert(
        "timestamp".to_string(),
        Value::String(state::format_iso(&now)),
    );
    entry.insert("task".to_string(), Value::String(task_name.to_string()));
    entry.insert("event".to_string(), Value::String(event.to_string()));
    if !reason.is_empty() {
        entry.insert("reason".to_string(), Value::String(reason.to_string()));
    }
    if !schedule.is_empty() {
        entry.insert("schedule".to_string(), Value::String(schedule.to_string()));
    }
    let _ = state::append_jsonl_locked(&path, Some(&Value::Object(entry)), None, true, false);
}

// ---------------------------------------------------------------------------
// Registration.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CronRegisteredRow {
    pub name: String,
    pub schedule: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CronRejectedRow {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CronHealthOutcome {
    pub messages: Vec<String>,
    pub notification_file: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CronSetupResult {
    pub registered: Vec<CronRegisteredRow>,
    pub rejected: Vec<CronRejectedRow>,
    pub diagnostics: Vec<(String, Vec<String>)>,
    pub jobs: Vec<CronJob>,
    pub warnings: Vec<String>,
    pub log_messages: Vec<String>,
    pub health_messages: Vec<String>,
    pub notification_file: Option<String>,
}

impl CronSetupResult {
    fn empty() -> Self {
        Self {
            registered: Vec::new(),
            rejected: Vec::new(),
            diagnostics: Vec::new(),
            jobs: Vec::new(),
            warnings: Vec::new(),
            log_messages: Vec::new(),
            health_messages: Vec::new(),
            notification_file: None,
        }
    }
}

pub fn read_cron_config(anima_dir: &Path) -> String {
    fs::read_to_string(anima_dir.join("cron.md")).unwrap_or_default()
}

pub fn write_cron_registration(
    anima_dir: &Path,
    anima_name: &str,
    registered: &[CronRegisteredRow],
    rejected: &[CronRejectedRow],
    now: DateTime<FixedOffset>,
) -> Option<String> {
    let value = json!({
        "parsed_at": state::format_iso(&now),
        "registered": registered,
        "rejected": rejected,
    });
    let opts = JsonWriteOptions {
        sort_keys: true,
        ..JsonWriteOptions::default()
    };
    match state::atomic_write_json_opts(
        &anima_dir.join("state").join("cron_registration.json"),
        &value,
        &opts,
    ) {
        Ok(()) => None,
        Err(_) => Some(format!(
            "Failed to persist cron registration for {anima_name}"
        )),
    }
}

pub fn new_cron_diagnostic_messages(
    anima_dir: &Path,
    diagnostics: &BTreeMap<String, Vec<String>>,
) -> (Vec<String>, Vec<String>) {
    let marker_path = anima_dir.join("state").join("cron_health_digest.sha256");
    let mut warnings = Vec::new();
    if diagnostics.is_empty() {
        if marker_path.is_file() {
            let _ = fs::remove_file(&marker_path);
        }
        return (Vec::new(), warnings);
    }

    let digest = cron_diagnostics_digest(diagnostics);
    if marker_path.is_file()
        && let Ok(existing) = fs::read_to_string(&marker_path)
        && existing.trim() == digest.as_str()
    {
        return (Vec::new(), warnings);
    }
    if state::atomic_write_text(&marker_path, &format!("{digest}\n"), None, false).is_err() {
        warnings.push(format!(
            "Failed to persist cron health digest marker {}",
            marker_path.display()
        ));
    }

    let mut messages = Vec::new();
    for (task_name, codes) in diagnostics {
        for code in codes {
            let key = format!("scheduler.cron_health_{code}");
            messages.push(t(&key, &[("task_name", task_name.as_str())]));
        }
    }
    (messages, warnings)
}

pub fn check_cron_parse_health(
    anima_dir: &Path,
    anima_name: &str,
    raw_config: &str,
    task_count: usize,
    registered: usize,
    diagnostics: &BTreeMap<String, Vec<String>>,
    now: DateTime<FixedOffset>,
) -> CronHealthOutcome {
    let mut messages: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let effective_config = strip_cron_documentation(raw_config);

    if task_count > 0 && registered == 0 {
        let count = task_count.to_string();
        messages.push(t(
            "scheduler.cron_health_no_valid_schedule",
            &[("task_count", count.as_str())],
        ));
    }
    if INDENTED_SCHEDULE_RE.is_match(&effective_config) {
        messages.push(t("scheduler.cron_health_indented_schedule", &[]));
    }
    if task_count == 0 && effective_config.contains("schedule:") {
        messages.push(t("scheduler.cron_health_unrecognized_schedule", &[]));
    }

    let (diag_messages, diag_warnings) = new_cron_diagnostic_messages(anima_dir, diagnostics);
    warnings.extend(diag_warnings);
    messages.extend(diag_messages);

    let mut notification_file = None;
    if !messages.is_empty() {
        let notif_dir = anima_dir.join("state").join("background_notifications");
        if fs::create_dir_all(&notif_dir).is_ok() {
            let ts = now.format("%Y%m%d_%H%M%S");
            let filename = format!("cron_health_{ts}.md");
            let notif_path = notif_dir.join(&filename);
            let title = t("scheduler.cron_health_title", &[]);
            let content = format!("# {title}\n\n{}\n", messages.join("\n\n"));
            if fs::write(&notif_path, content).is_ok() {
                warnings.push(format!(
                    "[{anima_name}] Cron health warning written: {filename}"
                ));
                notification_file = Some(filename);
            }
        }
    }

    CronHealthOutcome {
        messages,
        notification_file,
        warnings,
    }
}

pub fn setup_cron_tasks(
    anima_dir: &Path,
    anima_name: &str,
    raw_config: &str,
    now: DateTime<FixedOffset>,
    state: &mut ScheduleState,
) -> CronSetupResult {
    let mut result = CronSetupResult::empty();
    if !state.scheduler_present {
        return result;
    }

    if raw_config.is_empty() {
        if let Some(warn) = write_cron_registration(anima_dir, anima_name, &[], &[], now) {
            result.warnings.push(warn);
        }
        return result;
    }

    let (tasks, mut warnings) = parse_cron_md_with_warnings(raw_config, true);
    let mut diagnostics: Vec<(String, Vec<String>)> = Vec::new();
    let mut registered_count = 0usize;

    for (i, task) in tasks.iter().enumerate() {
        let (trigger_opt, schedule_warnings) = parse_schedule_with_warnings(&task.schedule, true);
        warnings.extend(schedule_warnings);
        let Some(trigger) = trigger_opt else {
            let is_job = !task.schedule.trim().is_empty()
                || task.command.as_deref().is_some_and(|s| !s.is_empty())
                || task.tool.as_deref().is_some_and(|s| !s.is_empty());
            if is_job {
                let reason = if task.schedule.trim().is_empty() {
                    "Empty schedule expression"
                } else {
                    "Invalid cron expression"
                };
                result.rejected.push(CronRejectedRow {
                    name: task.name.clone(),
                    reason: reason.to_string(),
                });
            }
            warnings.push(format!(
                "Could not parse schedule for cron task '{}': '{}'",
                task.name, task.schedule
            ));
            continue;
        };

        let codes = diagnose_cron_task(task, &trigger, now);
        if !codes.is_empty() {
            diagnostics.push((task.name.clone(), codes));
        }

        let job_id = format!("{anima_name}_cron_{i}");
        let job = CronJob {
            id: job_id.clone(),
            name: format!("{anima_name}: {}", task.name),
            task: task.clone(),
            trigger: trigger.clone(),
            next_run_time: trigger.next_fire_time(None, now),
            misfire_grace_time: 1800,
            max_instances: 1,
        };
        if let Some(index) = state.cron_jobs.iter().position(|j| j.id == job_id) {
            state.cron_jobs[index] = job.clone();
        } else {
            state.cron_jobs.push(job.clone());
        }
        registered_count += 1;
        result.registered.push(CronRegisteredRow {
            name: task.name.clone(),
            schedule: task.schedule.clone(),
        });
        log_cron_event(anima_dir, &task.name, "scheduled", "", &task.schedule, now);
        result.log_messages.push(format!(
            "Cron registered: {anima_name} -> {} ({}) [{}]",
            task.name, task.schedule, task.r#type
        ));
        result.jobs.push(job);
    }

    if let Some(warn) = write_cron_registration(
        anima_dir,
        anima_name,
        &result.registered,
        &result.rejected,
        now,
    ) {
        warnings.push(warn);
    }

    let diagnostics_map: BTreeMap<String, Vec<String>> = diagnostics.iter().cloned().collect();
    let health = check_cron_parse_health(
        anima_dir,
        anima_name,
        raw_config,
        tasks.len(),
        registered_count,
        &diagnostics_map,
        now,
    );
    warnings.extend(health.warnings);
    result.health_messages = health.messages;
    result.notification_file = health.notification_file;
    result.diagnostics = diagnostics;
    result.warnings = warnings;
    result
}

// ---------------------------------------------------------------------------
// Occurrence ledger.
// ---------------------------------------------------------------------------

pub fn occurrences_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("cron_occurrences.json")
}

pub fn read_cron_occurrences_with_warnings(
    anima_dir: &Path,
    anima_name: &str,
) -> (Map<String, Value>, Vec<String>) {
    let path = occurrences_path(anima_dir);
    let mut warnings = Vec::new();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return (Map::new(), warnings);
        }
        Err(_) => {
            warnings.push(format!(
                "Failed to read cron occurrence ledger for {anima_name}"
            ));
            return (Map::new(), warnings);
        }
    };
    let payload: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            warnings.push(format!(
                "Failed to read cron occurrence ledger for {anima_name}"
            ));
            return (Map::new(), warnings);
        }
    };
    let Value::Object(obj) = payload else {
        warnings.push(format!("Invalid cron occurrence ledger for {anima_name}"));
        return (Map::new(), warnings);
    };
    let Some(Value::Object(occurrences)) = obj.get("occurrences") else {
        warnings.push(format!("Invalid cron occurrence ledger for {anima_name}"));
        return (Map::new(), warnings);
    };
    let mut result = Map::new();
    for (name, row) in occurrences {
        if row.is_object() {
            result.insert(name.clone(), row.clone());
        }
    }
    (result, warnings)
}

pub fn read_cron_occurrences(anima_dir: &Path, anima_name: &str) -> Map<String, Value> {
    read_cron_occurrences_with_warnings(anima_dir, anima_name).0
}

pub fn write_cron_occurrences_with_warning(
    anima_dir: &Path,
    anima_name: &str,
    occurrences: &Map<String, Value>,
) -> (bool, Option<String>) {
    let value = json!({ "occurrences": Value::Object(occurrences.clone()) });
    let opts = JsonWriteOptions {
        sort_keys: true,
        ..JsonWriteOptions::default()
    };
    match state::atomic_write_json_opts(&occurrences_path(anima_dir), &value, &opts) {
        Ok(()) => (true, None),
        Err(_) => (
            false,
            Some(format!(
                "Failed to persist cron occurrence ledger for {anima_name}"
            )),
        ),
    }
}

pub fn write_cron_occurrences(
    anima_dir: &Path,
    anima_name: &str,
    occurrences: &Map<String, Value>,
) -> bool {
    write_cron_occurrences_with_warning(anima_dir, anima_name, occurrences).0
}

pub fn record_cron_occurrence(
    anima_dir: &Path,
    anima_name: &str,
    task_name: &str,
    now: DateTime<FixedOffset>,
    rerun: bool,
) -> bool {
    let (mut occurrences, _) = read_cron_occurrences_with_warnings(anima_dir, anima_name);
    if rerun {
        let Some(existing) = occurrences.get_mut(task_name) else {
            return false;
        };
        let Some(row) = existing.as_object_mut() else {
            return false;
        };
        row.insert("rerun".to_string(), Value::Bool(true));
        row.insert(
            "rerun_started_at".to_string(),
            Value::String(state::format_iso(&now)),
        );
        row.remove("abandoned_reason");
    } else {
        let started_at = state::format_iso(&now);
        let mut row = Map::new();
        row.insert(
            "task_name".to_string(),
            Value::String(task_name.to_string()),
        );
        row.insert(
            "scheduled_at".to_string(),
            Value::String(started_at.clone()),
        );
        row.insert("started_at".to_string(), Value::String(started_at));
        row.insert("status".to_string(), Value::String("running".to_string()));
        row.insert("rerun".to_string(), Value::Bool(false));
        occurrences.insert(task_name.to_string(), Value::Object(row));
    }
    write_cron_occurrences_with_warning(anima_dir, anima_name, &occurrences).0
}

pub fn finish_cron_occurrence(
    anima_dir: &Path,
    anima_name: &str,
    task_name: &str,
    now: DateTime<FixedOffset>,
) -> bool {
    let (mut occurrences, _) = read_cron_occurrences_with_warnings(anima_dir, anima_name);
    let Some(existing) = occurrences.get_mut(task_name) else {
        return false;
    };
    let Some(row) = existing.as_object_mut() else {
        return false;
    };
    row.insert("status".to_string(), Value::String("finished".to_string()));
    row.insert(
        "finished_at".to_string(),
        Value::String(state::format_iso(&now)),
    );
    write_cron_occurrences_with_warning(anima_dir, anima_name, &occurrences).0
}

pub fn abandon_cron_occurrence(
    anima_dir: &Path,
    anima_name: &str,
    task_name: &str,
    reason: &str,
) -> bool {
    let (mut occurrences, _) = read_cron_occurrences_with_warnings(anima_dir, anima_name);
    let Some(existing) = occurrences.get_mut(task_name) else {
        return false;
    };
    let Some(row) = existing.as_object_mut() else {
        return false;
    };
    row.insert("status".to_string(), Value::String("abandoned".to_string()));
    row.insert(
        "abandoned_reason".to_string(),
        Value::String(reason.to_string()),
    );
    write_cron_occurrences_with_warning(anima_dir, anima_name, &occurrences).0
}

// ---------------------------------------------------------------------------
// Interrupted cron recovery.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecoveryDecision {
    pub task_name: String,
    pub decision: String,
    pub reason: String,
    pub scheduled_at: Option<String>,
    pub started_at: Option<String>,
    pub log_message: String,
}

fn python_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn python_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn elapsed_seconds(now: DateTime<FixedOffset>, then: DateTime<FixedOffset>) -> f64 {
    let diff = now.signed_duration_since(then);
    match diff.num_microseconds() {
        Some(micros) => micros as f64 / 1_000_000.0,
        None => diff.num_seconds() as f64,
    }
}

fn occurrence_str(occurrence: &Map<String, Value>, key: &str) -> Option<String> {
    occurrence
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn recover_interrupted_crons(
    anima_dir: &Path,
    anima_name: &str,
    now: DateTime<FixedOffset>,
    state: &mut ScheduleState,
) -> Vec<RecoveryDecision> {
    let mut decisions = Vec::new();
    if !state.accepting_work || !state.scheduler_present {
        return decisions;
    }
    let (occurrences, _) = read_cron_occurrences_with_warnings(anima_dir, anima_name);
    if occurrences.is_empty() {
        return decisions;
    }

    let mut registered: HashMap<String, usize> = HashMap::new();
    for (index, job) in state.cron_jobs.iter().enumerate() {
        registered.entry(job.task.name.clone()).or_insert(index);
    }

    for (task_name, occurrence_value) in occurrences.iter() {
        let Some(occurrence) = occurrence_value.as_object() else {
            continue;
        };
        if occurrence.get("status").and_then(Value::as_str) != Some("running") {
            continue;
        }
        let scheduled_at = occurrence_str(occurrence, "scheduled_at");
        let started_at = occurrence_str(occurrence, "started_at");

        let Some(&job_index) = registered.get(task_name) else {
            let reason = "task is no longer registered";
            abandon_cron_occurrence(anima_dir, anima_name, task_name, reason);
            let log_message = format!(
                "Abandoned interrupted cron: anima={anima_name} task={task_name} reason={reason}"
            );
            decisions.push(RecoveryDecision {
                task_name: task_name.clone(),
                decision: "abandoned".to_string(),
                reason: reason.to_string(),
                scheduled_at,
                started_at,
                log_message,
            });
            continue;
        };

        let job = &state.cron_jobs[job_index];
        let task = job.task.clone();
        let parsed_started = started_at.as_deref().and_then(state::parse_iso_aware);
        let (age_seconds, next_run) = match parsed_started {
            Some(started) => {
                let age = elapsed_seconds(now, started);
                let next = match job.next_run_time {
                    Some(next) => Some(next),
                    None => job.trigger.next_fire_time(None, now),
                };
                (age, next)
            }
            None => (f64::INFINITY, None),
        };

        let rerun_flag = python_truthy(occurrence.get("rerun"));
        let ineligible_reason = if rerun_flag {
            Some("already rerun")
        } else if !(0.0..=21600.0).contains(&age_seconds) {
            Some("occurrence is older than six hours")
        } else if next_run.is_none_or(|next| next <= now + Duration::minutes(30)) {
            Some("next scheduled run is within 30 minutes")
        } else {
            None
        };

        if let Some(reason) = ineligible_reason {
            abandon_cron_occurrence(anima_dir, anima_name, task_name, reason);
            let log_message = format!(
                "Abandoned interrupted cron: anima={anima_name} task={task_name} reason={reason}"
            );
            decisions.push(RecoveryDecision {
                task_name: task_name.clone(),
                decision: "abandoned".to_string(),
                reason: reason.to_string(),
                scheduled_at,
                started_at,
                log_message,
            });
            continue;
        }

        if !record_cron_occurrence(anima_dir, anima_name, task_name, now, true) {
            let log_message = format!(
                "Could not mark interrupted cron rerun before launch: {anima_name} -> {task_name}"
            );
            decisions.push(RecoveryDecision {
                task_name: task_name.clone(),
                decision: "rerun_failed".to_string(),
                reason: "Could not mark interrupted cron rerun before launch".to_string(),
                scheduled_at,
                started_at,
                log_message,
            });
            continue;
        }

        log_cron_event(
            anima_dir,
            &task.name,
            "rerun",
            "interrupted occurrence",
            &task.schedule,
            now,
        );
        state.cron_running.insert(task.name.clone());
        let scheduled_display = python_str(occurrence.get("scheduled_at"));
        let log_message = format!(
            "Rerunning interrupted cron: anima={anima_name} task={} scheduled_at={scheduled_display}",
            task.name
        );
        decisions.push(RecoveryDecision {
            task_name: task_name.clone(),
            decision: "rerun".to_string(),
            reason: "interrupted occurrence".to_string(),
            scheduled_at,
            started_at,
            log_message,
        });
    }
    decisions
}

// ---------------------------------------------------------------------------
// Registered task lookup.
// ---------------------------------------------------------------------------

pub fn find_registered_cron<'a>(
    task: &CronTask,
    jobs: Option<&'a [CronJob]>,
) -> Option<&'a CronTask> {
    let jobs = jobs?;
    for job in jobs {
        if job.task.name == task.name && job.task.schedule == task.schedule {
            return Some(&job.task);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Activity schedule setup / sync.
// ---------------------------------------------------------------------------

pub fn setup_activity_schedule(
    anima_name: &str,
    config: &Config,
    scheduler_present: bool,
) -> Option<ActivityScheduleSetup> {
    if !scheduler_present {
        return None;
    }
    let schedule_entries = config.activity_schedule.len();
    Some(ActivityScheduleSetup {
        job_id: format!("{anima_name}_activity_schedule"),
        job_name: format!("{anima_name} activity-level sync"),
        trigger_minute: "*/15".to_string(),
        trigger_jitter: 30,
        misfire_grace_time: 120,
        max_instances: 1,
        schedule_entries,
        log_message: format!(
            "Activity-level safety poll registered for {anima_name} (schedule entries={schedule_entries})"
        ),
    })
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ActivitySyncState {
    pub last_schedule_level: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivitySyncOutcome {
    pub changed: bool,
    pub previous_level: Option<i64>,
    pub current_level: i64,
    pub reschedule_heartbeat: bool,
    pub log_message: Option<String>,
}

pub fn sync_activity_level(
    anima_name: &str,
    current_level: i64,
    state: &mut ActivitySyncState,
) -> ActivitySyncOutcome {
    let Some(last) = state.last_schedule_level else {
        state.last_schedule_level = Some(current_level);
        return ActivitySyncOutcome {
            changed: false,
            previous_level: None,
            current_level,
            reschedule_heartbeat: false,
            log_message: None,
        };
    };
    if current_level == last {
        return ActivitySyncOutcome {
            changed: false,
            previous_level: Some(last),
            current_level,
            reschedule_heartbeat: false,
            log_message: None,
        };
    }
    state.last_schedule_level = Some(current_level);
    let log_message = format!("Activity level sync: {anima_name} {last}% → {current_level}%");
    ActivitySyncOutcome {
        changed: true,
        previous_level: Some(last),
        current_level,
        reschedule_heartbeat: true,
        log_message: Some(log_message),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityReloadOutcome {
    pub setup: ActivityScheduleSetup,
    pub sync: ActivitySyncOutcome,
}

pub fn reload_activity_schedule(
    anima_name: &str,
    config: &Config,
    scheduler_present: bool,
    sync_state: &mut ActivitySyncState,
) -> Option<ActivityReloadOutcome> {
    let setup = setup_activity_schedule(anima_name, config, scheduler_present)?;
    let sync = sync_activity_level(anima_name, config.activity_level, sync_state);
    Some(ActivityReloadOutcome { setup, sync })
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatRescheduleResult {
    pub applied: bool,
    pub setup: Option<HeartbeatSetupOutcome>,
    pub log_message: Option<String>,
}

pub fn reschedule_heartbeat(
    anima_dir: &Path,
    anima_name: &str,
    config: &Config,
    heartbeat_enabled: bool,
    state: &mut ScheduleState,
) -> HeartbeatRescheduleResult {
    if !state.scheduler_present {
        return HeartbeatRescheduleResult {
            applied: false,
            setup: None,
            log_message: None,
        };
    }
    state.last_schedule_level = Some(config.activity_level);
    let outcome = heartbeat::setup_heartbeat(anima_dir, anima_name, config, heartbeat_enabled);
    match &outcome {
        HeartbeatSetupOutcome::Registered(setup) => {
            state.heartbeat_job = Some(setup.clone());
        }
        HeartbeatSetupOutcome::Disabled { .. } => {
            state.heartbeat_job = None;
        }
        HeartbeatSetupOutcome::NoHeartbeatContent { .. } => {}
    }
    HeartbeatRescheduleResult {
        applied: true,
        setup: Some(outcome),
        log_message: Some(format!("Heartbeat rescheduled for {anima_name}")),
    }
}

// ---------------------------------------------------------------------------
// Schedule mtimes / freshness / reload.
// ---------------------------------------------------------------------------

fn mtime_seconds(path: &Path) -> f64 {
    if !path.is_file() {
        return 0.0;
    }
    match fs::metadata(path).and_then(|m| m.modified()) {
        Ok(modified) => modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        Err(_) => 0.0,
    }
}

pub fn record_schedule_mtimes(anima_dir: &Path) -> ScheduleMtimes {
    ScheduleMtimes {
        cron_mtime: mtime_seconds(&anima_dir.join("cron.md")),
        heartbeat_mtime: mtime_seconds(&anima_dir.join("HEARTBEAT.md")),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReloadResult {
    pub error: Option<String>,
    pub reloaded: Option<String>,
    pub removed: usize,
    pub new_jobs: Vec<String>,
    pub log_message: Option<String>,
    pub cron_setup: Option<CronSetupResult>,
    pub heartbeat_setup: Option<HeartbeatSetupOutcome>,
    pub activity_setup: Option<ActivityScheduleSetup>,
}

impl ReloadResult {
    pub fn to_json(&self) -> Value {
        if let Some(error) = &self.error {
            return json!({ "error": error });
        }
        json!({
            "reloaded": self.reloaded,
            "removed": self.removed,
            "new_jobs": self.new_jobs,
        })
    }
}

fn python_list_repr(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|item| format!("'{}'", item.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", parts.join(", "))
}

pub fn reload_schedule(
    anima_dir: &Path,
    anima_name: &str,
    config: &Config,
    heartbeat_enabled: bool,
    now: DateTime<FixedOffset>,
    state: &mut ScheduleState,
) -> ReloadResult {
    if !state.scheduler_present {
        return ReloadResult {
            error: Some("Scheduler not running".to_string()),
            reloaded: None,
            removed: 0,
            new_jobs: Vec::new(),
            log_message: None,
            cron_setup: None,
            heartbeat_setup: None,
            activity_setup: None,
        };
    }

    let removed = state.all_job_ids().len();
    state.cron_jobs.clear();
    state.heartbeat_job = None;
    state.activity_job = None;

    let heartbeat_setup =
        heartbeat::setup_heartbeat(anima_dir, anima_name, config, heartbeat_enabled);
    match &heartbeat_setup {
        HeartbeatSetupOutcome::Registered(setup) => {
            state.heartbeat_job = Some(setup.clone());
        }
        HeartbeatSetupOutcome::Disabled { .. } => {
            state.heartbeat_job = None;
        }
        HeartbeatSetupOutcome::NoHeartbeatContent { .. } => {}
    }

    let raw_cron = read_cron_config(anima_dir);
    let cron_setup = setup_cron_tasks(anima_dir, anima_name, &raw_cron, now, state);
    let activity_setup = setup_activity_schedule(anima_name, config, state.scheduler_present);
    if let Some(activity) = &activity_setup {
        state.activity_job = Some(activity.clone());
    }
    state.mtimes = record_schedule_mtimes(anima_dir);

    let new_jobs = state.all_job_ids();
    let log_message = format!(
        "Schedule reloaded for {anima_name}: removed={removed}, new_jobs={}",
        python_list_repr(&new_jobs)
    );
    ReloadResult {
        error: None,
        reloaded: Some(anima_name.to_string()),
        removed,
        new_jobs,
        log_message: Some(log_message),
        cron_setup: Some(cron_setup),
        heartbeat_setup: Some(heartbeat_setup),
        activity_setup,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FreshnessResult {
    pub changed: bool,
    pub log_message: Option<String>,
    pub reload: Option<ReloadResult>,
}

pub fn check_schedule_freshness(
    anima_dir: &Path,
    anima_name: &str,
    config: &Config,
    heartbeat_enabled: bool,
    now: DateTime<FixedOffset>,
    state: &mut ScheduleState,
) -> FreshnessResult {
    let current = record_schedule_mtimes(anima_dir);
    if current.cron_mtime != state.mtimes.cron_mtime
        || current.heartbeat_mtime != state.mtimes.heartbeat_mtime
    {
        let log_message = format!(
            "Schedule file changed for {anima_name} (cron mtime {:.0}->{:.0}, hb mtime {:.0}->{:.0}), reloading",
            state.mtimes.cron_mtime,
            current.cron_mtime,
            state.mtimes.heartbeat_mtime,
            current.heartbeat_mtime
        );
        let reload = reload_schedule(anima_dir, anima_name, config, heartbeat_enabled, now, state);
        return FreshnessResult {
            changed: true,
            log_message: Some(log_message),
            reload: Some(reload),
        };
    }
    FreshnessResult {
        changed: false,
        log_message: None,
        reload: None,
    }
}
