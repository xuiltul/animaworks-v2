//! Command-cron follow-up policy, ported from v1 `core/runtime/cron_followup.py`.

use std::fs;
use std::path::Path;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime};
use fancy_regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::CommandResult;
use super::CronTask;
use crate::rt::state::{
    JsonWriteOptions, atomic_write_json_opts, format_iso, now_local, serialize_json_compact,
};

pub const FINGERPRINT_STATE_FILE: &str = "cron_followup_fingerprints.json";
pub const DEFAULT_SUPPRESS_HOURS: f64 = 6.0;

/// `command_followup_output` (`core/runtime/cron_followup.py:34-53`).
pub fn command_followup_output(task: &CronTask, result: &CommandResult) -> Option<String> {
    if !task.trigger_heartbeat {
        return None;
    }
    let stdout = result.stdout.trim();
    let stderr = result.stderr.trim();
    if result.exit_code != 0 || !stderr.is_empty() {
        return Some(serialize_json_compact(&json!({
            "exit_code": result.exit_code,
            "stdout": stdout,
            "stderr": stderr,
        })));
    }
    if stdout.is_empty() {
        return None;
    }
    if let Some(pattern) = task.skip_pattern.as_deref()
        && !pattern.is_empty()
        && let Ok(re) = Regex::new(pattern)
        && let Ok(true) = re.is_match(stdout)
    {
        return None;
    }
    Some(stdout.to_string())
}

/// `fingerprint_cron_followup_output` (`cron_followup.py:56-58`).
pub fn fingerprint_cron_followup_output(command_output: &str) -> String {
    format!("{:x}", Sha256::digest(command_output.as_bytes()))
}

fn state_path(anima_dir: &Path) -> std::path::PathBuf {
    anima_dir.join("state").join(FINGERPRINT_STATE_FILE)
}

fn read_fingerprint_state(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Python `datetime.fromisoformat` with naive values interpreted in the
/// reference timestamp's timezone (`cron_followup.py:85-98`).
pub fn parse_followup_timestamp(
    value: &Value,
    reference: &DateTime<FixedOffset>,
) -> Option<DateTime<FixedOffset>> {
    let text = value.as_str()?;
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed);
    }
    let offset = *reference.offset();
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(text, format) {
            return Some(parsed);
        }
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format)
            && let Some(parsed) = naive.and_local_timezone(offset).single()
        {
            return Some(parsed);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(naive) = date.and_hms_opt(0, 0, 0)
        && let Some(parsed) = naive.and_local_timezone(offset).single()
    {
        return Some(parsed);
    }
    None
}

/// `cron_followup_repeat_suppress_hours` (`cron_followup.py:101-107`).
pub fn cron_followup_repeat_suppress_hours() -> f64 {
    match crate::rt::config::load_config(()) {
        Ok(config) => {
            let value = config.heartbeat.cron_followup_repeat_suppress_hours;
            if value.is_nan() {
                DEFAULT_SUPPRESS_HOURS
            } else {
                value.max(0.0)
            }
        }
        Err(_) => DEFAULT_SUPPRESS_HOURS,
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `should_suppress_cron_followup` (`cron_followup.py:110-169`).
pub fn should_suppress_cron_followup(
    anima_dir: &Path,
    task_name: &str,
    command_output: &str,
    suppress_hours: Option<f64>,
    now: Option<DateTime<FixedOffset>>,
) -> bool {
    let hours = match suppress_hours {
        Some(h) => h.max(0.0),
        None => cron_followup_repeat_suppress_hours(),
    };
    let current_time = now.unwrap_or_else(now_local);
    let current_iso = format_iso(&current_time);
    let fingerprint = fingerprint_cron_followup_output(command_output);
    let path = state_path(anima_dir);
    let mut state = read_fingerprint_state(&path);
    let previous = state.get(task_name).cloned();
    let mut suppress = false;

    let matching = match &previous {
        Some(Value::Object(map)) => {
            map.get("sha256").and_then(Value::as_str) == Some(fingerprint.as_str())
        }
        _ => false,
    };
    if matching {
        let map = match previous.as_ref() {
            Some(Value::Object(map)) => map,
            _ => unreachable!(),
        };
        let first_seen = map
            .get("first_seen")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| current_iso.clone());
        let last_followup_at = map
            .get("last_followup_at")
            .and_then(|v| parse_followup_timestamp(v, &current_time));
        let suppressed_count = map.get("suppressed").and_then(Value::as_i64).unwrap_or(0);
        let elapsed = last_followup_at.map(|last| current_time - last);
        if hours > 0.0
            && let Some(elapsed) = elapsed
            && elapsed.as_seconds_f64() < hours * 3600.0
        {
            let next_count = suppressed_count.saturating_add(1);
            let previous_last = map.get("last_followup_at").cloned();
            let last_value = match previous_last {
                Some(v) if py_truthy(&v) => v,
                _ => Value::String(current_iso.clone()),
            };
            state.insert(
                task_name.to_string(),
                Value::Object(Map::from_iter([
                    ("sha256".to_string(), json!(fingerprint)),
                    ("first_seen".to_string(), json!(first_seen)),
                    ("last_followup_at".to_string(), last_value),
                    ("suppressed".to_string(), json!(next_count)),
                ])),
            );
            suppress = true;
        } else {
            state.insert(
                task_name.to_string(),
                Value::Object(Map::from_iter([
                    ("sha256".to_string(), json!(fingerprint)),
                    ("first_seen".to_string(), json!(first_seen)),
                    ("last_followup_at".to_string(), json!(current_iso)),
                    ("suppressed".to_string(), json!(suppressed_count)),
                ])),
            );
            suppress = false;
        }
    } else {
        state.insert(
            task_name.to_string(),
            Value::Object(Map::from_iter([
                ("sha256".to_string(), json!(fingerprint)),
                ("first_seen".to_string(), json!(current_iso)),
                ("last_followup_at".to_string(), json!(current_iso)),
                ("suppressed".to_string(), json!(0)),
            ])),
        );
    }

    let options = JsonWriteOptions {
        sort_keys: true,
        ..JsonWriteOptions::default()
    };
    let _ = atomic_write_json_opts(&path, &Value::Object(state), &options);
    suppress
}

/// Read the fingerprint state file as pretty JSON text (test helper / golden).
pub fn read_fingerprint_state_text(anima_dir: &Path) -> Option<String> {
    fs::read_to_string(state_path(anima_dir)).ok()
}
