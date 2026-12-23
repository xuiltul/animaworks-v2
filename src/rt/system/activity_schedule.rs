//! Port of v1 `server/supervisor/activity_schedule.py` (1-110 lines).
//!
//! Resolves an `activity_schedule` slot against the current wall-clock `HH:MM`
//! and optionally applies explicit activity level/schedule overrides while
//! updating `config.json` under its sibling lock.

use crate::rt::config::{
    ActivityScheduleEntry, Config, config_path, load_config, update_config_at,
};
use crate::rt::state::now_local;
use anyhow::{Result, anyhow};
use std::path::Path;

/// v1 `time_in_range`: `[start, end)` with wrap past midnight when `start > end`.
pub fn time_in_range(start: &str, end: &str, now_hhmm: &str) -> bool {
    if start <= end {
        start <= now_hhmm && now_hhmm < end
    } else {
        now_hhmm >= start || now_hhmm < end
    }
}

/// v1 `resolve_scheduled_level`: first matching schedule entry wins.
pub fn resolve_scheduled_level(schedule: &[ActivityScheduleEntry], now_hhmm: &str) -> Option<i64> {
    schedule
        .iter()
        .find(|entry| time_in_range(&entry.start, &entry.end, now_hhmm))
        .map(|entry| entry.level)
}

#[derive(Debug, Clone)]
pub struct ActivityScheduleUpdate {
    pub config: Config,
    pub activity_level_changed: bool,
    pub activity_schedule_changed: bool,
}

/// Apply overrides to the config under the explicit `data_dir` (`config.json`).
/// This is the path-based helper used by the scheduler frame.
pub fn apply_activity_schedule_in(
    data_dir: &Path,
    activity_level: Option<i64>,
    activity_schedule: Option<Vec<ActivityScheduleEntry>>,
    now_hhmm: Option<&str>,
) -> Result<ActivityScheduleUpdate> {
    apply_activity_schedule_at(
        &config_path(Some(data_dir)),
        activity_level,
        activity_schedule,
        now_hhmm,
    )
}

/// v1 `apply_activity_schedule`: read `DATA/config.json` via the environment
/// data-dir resolution and apply schedule/level overrides.
pub fn apply_activity_schedule(
    activity_level: Option<i64>,
    activity_schedule: Option<Vec<ActivityScheduleEntry>>,
    now_hhmm: Option<&str>,
) -> Result<ActivityScheduleUpdate> {
    apply_activity_schedule_at(
        &config_path(None),
        activity_level,
        activity_schedule,
        now_hhmm,
    )
}

fn apply_activity_schedule_at(
    config_path: &Path,
    activity_level: Option<i64>,
    activity_schedule: Option<Vec<ActivityScheduleEntry>>,
    now_hhmm: Option<&str>,
) -> Result<ActivityScheduleUpdate> {
    let current_time = match now_hhmm {
        Some(value) => value.to_string(),
        None => now_local().format("%H:%M").to_string(),
    };

    // Fast path: no overrides, load cached config and avoid a config write when
    // the effective slot is empty or already equals the current level.
    if activity_level.is_none() && activity_schedule.is_none() {
        let current = load_config(config_path)?;
        let effective = resolve_scheduled_level(&current.activity_schedule, &current_time);
        if effective.is_none() || effective == Some(current.activity_level) {
            return Ok(ActivityScheduleUpdate {
                config: current,
                activity_level_changed: false,
                activity_schedule_changed: false,
            });
        }
    }

    let mut level_changed = false;
    let mut schedule_changed = false;
    let updated = update_config_at(config_path, |config| {
        let old_level = config.activity_level;
        let old_schedule = config.activity_schedule.clone();

        if let Some(level) = activity_level {
            config.activity_level = level;
            if let Some(entry) = config
                .activity_schedule
                .iter_mut()
                .find(|entry| time_in_range(&entry.start, &entry.end, &current_time))
            {
                entry.level = level;
            }
        }
        if let Some(schedule) = &activity_schedule {
            config.activity_schedule = schedule.clone();
        }
        if let Some(scheduled_level) =
            resolve_scheduled_level(&config.activity_schedule, &current_time)
        {
            config.activity_level = scheduled_level;
        }

        level_changed = config.activity_level != old_level;
        schedule_changed = config.activity_schedule != old_schedule;
        Ok(())
    })?;

    Ok(ActivityScheduleUpdate {
        config: updated,
        activity_level_changed: level_changed,
        activity_schedule_changed: schedule_changed,
    })
}

/// Helper used by the run loop: apply the schedule for the supplied wall-clock
/// time, returning errors instead of panicking.
pub fn apply_activity_schedule_tick(
    data_dir: &Path,
    now_hhmm: Option<&str>,
) -> Result<ActivityScheduleUpdate> {
    apply_activity_schedule_in(data_dir, None, None, now_hhmm)
}

/// Read the `activity_schedule` override payload from JSON-ish input for tests
/// and callers that already hold parsed entries.
pub fn parse_activity_schedule_entries(
    value: serde_json::Value,
) -> Result<Vec<ActivityScheduleEntry>> {
    let entries = serde_json::from_value::<Vec<ActivityScheduleEntry>>(value)
        .map_err(|e| anyhow!("invalid activity schedule: {e}"))?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;
    use serde_json::Value;
    use std::fs;
    use std::path::PathBuf;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("system")
    }

    #[test]
    fn slot_selection_matches_v1_golden() {
        let text = fs::read_to_string(
            fixture_root()
                .join("expected")
                .join("activity_schedule.json"),
        )
        .unwrap();
        let golden: Value = serde_json::from_str(&text).unwrap();
        for case in golden["ranges"].as_array().unwrap() {
            let start = case["start"].as_str().unwrap();
            let end = case["end"].as_str().unwrap();
            let now = case["now"].as_str().unwrap();
            assert_eq!(
                time_in_range(start, end, now),
                case["in_range"].as_bool().unwrap(),
                "range {start}-{end} at {now}"
            );
        }
        for case in golden["resolves"].as_array().unwrap() {
            let schedule: Vec<ActivityScheduleEntry> =
                serde_json::from_value(case["schedule"].clone()).unwrap();
            let now = case["now"].as_str().unwrap();
            let expected = case["level"].as_i64();
            assert_eq!(
                resolve_scheduled_level(&schedule, now),
                expected,
                "resolve at {now}"
            );
        }
    }

    #[test]
    fn config_updates_byte_equal_to_v1() {
        let cases_dir = fixture_root().join("activity").join("cases");
        let mut count = 0;
        for entry in fs::read_dir(&cases_dir).unwrap() {
            let dir = entry.unwrap().path();
            if !dir.is_dir() {
                continue;
            }
            count += 1;
            let meta_text = fs::read_to_string(dir.join("meta.json")).unwrap();
            let meta: Value = serde_json::from_str(&meta_text).unwrap();
            let seed = fs::read_to_string(dir.join("seed_config.json")).unwrap();
            let expected = fs::read_to_string(dir.join("expected_config.json")).unwrap();

            let temp = tempfile::tempdir().unwrap();
            fs::write(temp.path().join("config.json"), seed).unwrap();

            let activity_level = meta["activity_level"].as_i64();
            let schedule: Option<Vec<ActivityScheduleEntry>> =
                if meta["activity_schedule"].is_null() {
                    None
                } else {
                    Some(serde_json::from_value(meta["activity_schedule"].clone()).unwrap())
                };
            let now_hhmm = meta["now_hhmm"].as_str().unwrap();
            let update =
                apply_activity_schedule_in(temp.path(), activity_level, schedule, Some(now_hhmm))
                    .unwrap();
            assert_eq!(
                update.activity_level_changed,
                meta["level_changed"].as_bool().unwrap(),
                "case {} level_changed",
                dir.file_name().unwrap().to_string_lossy()
            );
            assert_eq!(
                update.activity_schedule_changed,
                meta["schedule_changed"].as_bool().unwrap(),
                "case {} schedule_changed",
                dir.file_name().unwrap().to_string_lossy()
            );
            assert_eq!(
                update.config.activity_level,
                meta["activity_level_after"].as_i64().unwrap()
            );
            let actual = fs::read_to_string(temp.path().join("config.json")).unwrap();
            assert_eq!(
                actual,
                expected,
                "case {}",
                dir.file_name().unwrap().to_string_lossy()
            );
        }
        assert!(count > 0, "expected generated activity cases");
    }

    #[test]
    fn apply_via_env_data_dir_matches_v1_golden() {
        let _guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cases_dir = fixture_root().join("activity").join("cases");
        let dir = cases_dir.join("tick");
        let seed = fs::read_to_string(dir.join("seed_config.json")).unwrap();
        let expected = fs::read_to_string(dir.join("expected_config.json")).unwrap();
        let meta: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("meta.json")).unwrap()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("config.json"), seed).unwrap();
        let old_env = std::env::var_os("ANIMAWORKS_DATA_DIR");
        unsafe {
            std::env::set_var("ANIMAWORKS_DATA_DIR", temp.path());
        }
        crate::rt::config::invalidate_cache();
        let update =
            apply_activity_schedule(None, None, Some(meta["now_hhmm"].as_str().unwrap())).unwrap();
        if let Some(old) = old_env {
            unsafe {
                std::env::set_var("ANIMAWORKS_DATA_DIR", old);
            }
        } else {
            unsafe {
                std::env::remove_var("ANIMAWORKS_DATA_DIR");
            }
        }
        crate::rt::config::invalidate_cache();
        assert!(update.activity_level_changed);
        assert_eq!(
            fs::read_to_string(temp.path().join("config.json")).unwrap(),
            expected
        );
    }

    #[test]
    fn tick_and_parse_explicit_schedule() {
        let dir = tempfile::tempdir().unwrap();
        let seed = r#"{
  "activity_level": 100,
  "activity_schedule": [
    {"start": "22:00", "end": "06:00", "level": 30},
    {"start": "06:00", "end": "22:00", "level": 80}
  ]
}
"#;
        fs::write(dir.path().join("config.json"), seed).unwrap();
        let update = apply_activity_schedule_tick(dir.path(), Some("23:30")).unwrap();
        assert_eq!(update.config.activity_level, 30);
        assert!(update.activity_level_changed);
        assert!(!update.activity_schedule_changed);

        let entries = parse_activity_schedule_entries(serde_json::json!([
            {"start": "00:00", "end": "12:00", "level": 20},
            {"start": "12:00", "end": "00:00", "level": 90}
        ]))
        .unwrap();
        let update =
            apply_activity_schedule_in(dir.path(), None, Some(entries), Some("12:00")).unwrap();
        assert_eq!(update.config.activity_level, 90);
        assert!(update.activity_schedule_changed);
        assert_eq!(update.config.activity_schedule.len(), 2);
    }

    #[test]
    fn default_now_hhmm_uses_local_time() {
        let schedule = vec![
            ActivityScheduleEntry {
                start: "00:00".to_string(),
                end: "12:00".to_string(),
                level: 20,
            },
            ActivityScheduleEntry {
                start: "12:00".to_string(),
                end: "00:00".to_string(),
                level: 90,
            },
        ];
        let dir = tempfile::tempdir().unwrap();
        let seed = serde_json::json!({
            "activity_level": 20,
            "activity_schedule": schedule,
        });
        fs::write(
            dir.path().join("config.json"),
            serde_json::to_string_pretty(&seed).unwrap(),
        )
        .unwrap();
        let now = now_local();
        let hhmm = format!("{:02}:{:02}", now.hour(), now.minute());
        let expected = resolve_scheduled_level(&schedule, &hhmm).unwrap();
        let update = apply_activity_schedule_in(dir.path(), None, None, None).unwrap();
        assert_eq!(update.config.activity_level, expected);
    }

    #[test]
    fn path_helper_is_visible_and_errors_on_bad_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{bad").unwrap();
        assert!(apply_activity_schedule_tick(dir.path(), Some("12:00")).is_err());
        assert!(parse_activity_schedule_entries(serde_json::json!([{"start":"1"}])).is_err());
    }
}
