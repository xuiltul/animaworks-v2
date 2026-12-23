//! v1 system cron schedule and catch-up rules
//! (`server/supervisor/_mgr_scheduler.py:77-191,326-419`).
//!
//! APScheduler semantics reproduced here:
//! - `next_fire_after(now)` is the first wall-clock time strictly after `now`
//!   matching the rule.
//! - A due job is skipped when the loop wakes more than its grace time late
//!   (APScheduler misfire); otherwise it runs once and missed fires coalesce.
//! - Housekeeping catch-up runs 90 s after startup when `run/last_housekeeping`
//!   is missing or older than 36 h.

use crate::rt::config::Config;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Timelike, Weekday};
use std::collections::HashMap;

/// Delay before checking missed housekeeping at startup (`_CATCHUP_DELAY_SEC`).
pub const CATCHUP_DELAY_SEC: u64 = 90;
/// Housekeeping catch-up threshold (`timedelta(hours=36)`).
pub const HOUSEKEEPING_CATCHUP_HOURS: i64 = 36;
/// Misfire grace for daily/hourly jobs (`misfire_grace_time=600`).
pub const DEFAULT_GRACE_SECONDS: i64 = 600;
/// Misfire grace for the weekly initiative evaluation.
pub const INITIATIVE_GRACE_SECONDS: i64 = 3600;
/// Misfire grace for the per-minute activity schedule tick.
pub const ACTIVITY_SCHEDULE_GRACE_SECONDS: i64 = 120;
/// APScheduler default `misfire_grace_time` for app.py interval jobs (1 s).
pub const INTERVAL_GRACE_SECONDS: i64 = 1;
/// Orphan detection interval in minutes (`server/app.py:809-822`).
pub const ORPHAN_DETECTION_INTERVAL_MINUTES: u32 = 10;
/// Global permissions integrity interval in minutes (`server/app.py:823-828`).
pub const PERMISSIONS_INTEGRITY_INTERVAL_MINUTES: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobId {
    ActivityLogRotation,
    Housekeeping,
    WorkspaceSweep,
    InitiativeEvaluation,
    ActivitySchedule,
    OrphanAnimaDetection,
    GlobalPermissionsIntegrity,
}

impl JobId {
    pub const ALL: [JobId; 7] = [
        JobId::ActivityLogRotation,
        JobId::Housekeeping,
        JobId::WorkspaceSweep,
        JobId::InitiativeEvaluation,
        JobId::ActivitySchedule,
        JobId::OrphanAnimaDetection,
        JobId::GlobalPermissionsIntegrity,
    ];

    /// v1 APScheduler job id / name label.
    pub fn label(self) -> &'static str {
        match self {
            JobId::ActivityLogRotation => "system_activity_log_rotation",
            JobId::Housekeeping => "system_housekeeping",
            JobId::WorkspaceSweep => "system_workspace_sweep",
            JobId::InitiativeEvaluation => "system_initiative_evaluation",
            JobId::ActivitySchedule => "system_activity_schedule",
            JobId::OrphanAnimaDetection => "orphan_anima_detection",
            JobId::GlobalPermissionsIntegrity => "global_permissions_integrity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTrigger {
    Daily {
        hour: u32,
        minute: u32,
    },
    HourlyOnTheHour,
    Weekly {
        weekday: Weekday,
        hour: u32,
        minute: u32,
    },
    EveryMinute,
    /// APScheduler `IntervalTrigger(minutes=...)` with default start date:
    /// first fire at `now + interval`, then one interval apart.
    IntervalMinutes {
        minutes: u32,
    },
}

impl ScheduleTrigger {
    /// First wall-clock time strictly after `now` matching this trigger.
    pub fn next_fire_after(&self, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        match *self {
            ScheduleTrigger::Daily { hour, minute } => {
                let today = now.date_naive();
                let candidate = local_datetime(today, hour, minute, *now.offset())?;
                if candidate > now {
                    Some(candidate)
                } else {
                    let tomorrow = today.checked_add_signed(Duration::days(1))?;
                    local_datetime(tomorrow, hour, minute, *now.offset())
                }
            }
            ScheduleTrigger::HourlyOnTheHour => {
                let candidate = local_datetime(now.date_naive(), now.hour(), 0, *now.offset())?;
                if candidate > now {
                    Some(candidate)
                } else {
                    candidate.checked_add_signed(Duration::hours(1))
                }
            }
            ScheduleTrigger::Weekly {
                weekday,
                hour,
                minute,
            } => {
                let today = now.date_naive();
                let target = i64::from(weekday.num_days_from_monday());
                let today_index = i64::from(now.weekday().num_days_from_monday());
                let days_ahead = (target - today_index).rem_euclid(7);
                let target_day = today.checked_add_signed(Duration::days(days_ahead))?;
                let candidate = local_datetime(target_day, hour, minute, *now.offset())?;
                if candidate > now {
                    Some(candidate)
                } else {
                    let next_week = target_day.checked_add_signed(Duration::days(7))?;
                    local_datetime(next_week, hour, minute, *now.offset())
                }
            }
            ScheduleTrigger::EveryMinute => {
                let minute_start =
                    local_datetime(now.date_naive(), now.hour(), now.minute(), *now.offset())?;
                minute_start.checked_add_signed(Duration::minutes(1))
            }
            ScheduleTrigger::IntervalMinutes { minutes } => {
                now.checked_add_signed(Duration::minutes(i64::from(minutes)))
            }
        }
    }
}

fn local_datetime(
    date: NaiveDate,
    hour: u32,
    minute: u32,
    offset: FixedOffset,
) -> Option<DateTime<FixedOffset>> {
    let naive = date.and_hms_opt(hour, minute, 0)?;
    offset.from_local_datetime(&naive).single()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobSchedule {
    pub job: JobId,
    pub trigger: ScheduleTrigger,
    pub grace_seconds: i64,
}

impl JobSchedule {
    pub fn next_fire_after(&self, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
        self.trigger.next_fire_after(now)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SystemSchedule {
    jobs: Vec<JobSchedule>,
}

impl SystemSchedule {
    /// Port of `_setup_system_crons` registration and parsing.
    pub fn from_config(config: &Config) -> Self {
        let mut jobs = Vec::new();

        let activity_log = &config.activity_log;
        if activity_log.rotation_enabled
            && let Some((hour, minute)) = parse_hhmm(&activity_log.rotation_time)
        {
            jobs.push(JobSchedule {
                job: JobId::ActivityLogRotation,
                trigger: ScheduleTrigger::Daily { hour, minute },
                grace_seconds: DEFAULT_GRACE_SECONDS,
            });
        }

        let housekeeping = &config.housekeeping;
        if housekeeping.enabled
            && let Some((hour, minute)) = parse_hhmm(&housekeeping.run_time)
        {
            jobs.push(JobSchedule {
                job: JobId::Housekeeping,
                trigger: ScheduleTrigger::Daily { hour, minute },
                grace_seconds: DEFAULT_GRACE_SECONDS,
            });
        }

        if housekeeping.workspace_sweep_enabled {
            jobs.push(JobSchedule {
                job: JobId::WorkspaceSweep,
                trigger: ScheduleTrigger::HourlyOnTheHour,
                grace_seconds: DEFAULT_GRACE_SECONDS,
            });
        }

        let heartbeat = &config.heartbeat;
        if heartbeat.initiative_evaluation_enabled
            && let Some((weekday, hour, minute)) =
                parse_initiative_time(&heartbeat.initiative_evaluation_time)
        {
            jobs.push(JobSchedule {
                job: JobId::InitiativeEvaluation,
                trigger: ScheduleTrigger::Weekly {
                    weekday,
                    hour,
                    minute,
                },
                grace_seconds: INITIATIVE_GRACE_SECONDS,
            });
        }

        jobs.push(JobSchedule {
            job: JobId::ActivitySchedule,
            trigger: ScheduleTrigger::EveryMinute,
            grace_seconds: ACTIVITY_SCHEDULE_GRACE_SECONDS,
        });

        // v1 server/app.py msg_log_scheduler interval jobs. They use APScheduler's
        // default misfire_grace_time (1 s) because v1 passes no override.
        jobs.push(JobSchedule {
            job: JobId::OrphanAnimaDetection,
            trigger: ScheduleTrigger::IntervalMinutes {
                minutes: ORPHAN_DETECTION_INTERVAL_MINUTES,
            },
            grace_seconds: INTERVAL_GRACE_SECONDS,
        });
        jobs.push(JobSchedule {
            job: JobId::GlobalPermissionsIntegrity,
            trigger: ScheduleTrigger::IntervalMinutes {
                minutes: PERMISSIONS_INTEGRITY_INTERVAL_MINUTES,
            },
            grace_seconds: INTERVAL_GRACE_SECONDS,
        });

        Self { jobs }
    }

    pub fn jobs(&self) -> &[JobSchedule] {
        &self.jobs
    }

    pub fn find(&self, job: JobId) -> Option<&JobSchedule> {
        self.jobs.iter().find(|entry| entry.job == job)
    }

    pub fn next_fire_after(
        &self,
        job: JobId,
        now: DateTime<FixedOffset>,
    ) -> Option<DateTime<FixedOffset>> {
        self.find(job)?.next_fire_after(now)
    }

    /// Earliest next fire among all registered jobs.
    pub fn next_due(&self, now: DateTime<FixedOffset>) -> Option<(JobId, DateTime<FixedOffset>)> {
        self.jobs
            .iter()
            .filter_map(|entry| entry.next_fire_after(now).map(|fire| (entry.job, fire)))
            .min_by_key(|(_, fire)| *fire)
    }

    /// Next fire map used by the run loop.
    pub fn initial_fires(
        &self,
        now: DateTime<FixedOffset>,
    ) -> HashMap<JobId, DateTime<FixedOffset>> {
        self.jobs
            .iter()
            .filter_map(|entry| entry.next_fire_after(now).map(|fire| (entry.job, fire)))
            .collect()
    }
}

/// Parse `HH:MM` (v1 casts both `split(":")` parts with `int`).
fn parse_hhmm(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.split(':');
    let hour = parse_int(parts.next()?)?;
    let minute = parse_int(parts.next()?)?;
    if parts.next().is_some() || hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Parse `heartbeat.initiative_evaluation_time`: 3 parts are `dow:HH:MM`,
/// otherwise `HH:MM` with default `thu` (`_mgr_scheduler.py:145-183`).
fn parse_initiative_time(raw: &str) -> Option<(Weekday, u32, u32)> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    let dow = if parts.len() == 3 { parts[0] } else { "thu" };
    let weekday = parse_weekday(dow)?;
    let hour = parse_int(parts[parts.len() - 2])?;
    let minute = parse_int(parts[parts.len() - 1])?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((weekday, hour, minute))
}

fn parse_int(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

fn parse_weekday(raw: &str) -> Option<Weekday> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mon" => Some(Weekday::Mon),
        "tue" => Some(Weekday::Tue),
        "wed" => Some(Weekday::Wed),
        "thu" => Some(Weekday::Thu),
        "fri" => Some(Weekday::Fri),
        "sat" => Some(Weekday::Sat),
        "sun" => Some(Weekday::Sun),
        _ => None,
    }
}

/// APScheduler due/misfire decision: run when `scheduled <= now` and the
/// loop is not more than `grace_seconds` late.
pub fn should_execute_job(
    scheduled: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
    grace_seconds: i64,
) -> bool {
    if now < scheduled {
        return false;
    }
    now.signed_duration_since(scheduled) <= Duration::seconds(grace_seconds)
}

/// Port of the housekeeping catch-up check (`_mgr_scheduler.py:413-414`):
/// missing marker or strictly older than 36 h.
pub fn housekeeping_catchup_due(
    now: DateTime<FixedOffset>,
    last: Option<DateTime<FixedOffset>>,
) -> bool {
    match last {
        None => true,
        Some(last) => now.signed_duration_since(last) > Duration::hours(HOUSEKEEPING_CATCHUP_HOURS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::PathBuf;

    fn fixture_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("system")
    }

    fn dt(value: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(value).unwrap()
    }

    #[test]
    fn next_fire_is_strictly_after_now() {
        let daily = ScheduleTrigger::Daily { hour: 5, minute: 0 };
        assert_eq!(
            daily.next_fire_after(dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-02T05:00:00+09:00"))
        );
        assert_eq!(
            daily.next_fire_after(dt("2026-01-01T05:00:00+09:00")),
            Some(dt("2026-01-02T05:00:00+09:00"))
        );
        assert_eq!(
            daily.next_fire_after(dt("2026-01-01T04:59:59+09:00")),
            Some(dt("2026-01-01T05:00:00+09:00"))
        );
        assert_eq!(
            daily.next_fire_after(dt("2026-12-31T05:00:00+09:00")),
            Some(dt("2027-01-01T05:00:00+09:00"))
        );

        let hourly = ScheduleTrigger::HourlyOnTheHour;
        assert_eq!(
            hourly.next_fire_after(dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-01T13:00:00+09:00"))
        );
        assert_eq!(
            hourly.next_fire_after(dt("2026-01-01T12:00:00.000001+09:00")),
            Some(dt("2026-01-01T13:00:00+09:00"))
        );
        assert_eq!(
            hourly.next_fire_after(dt("2026-01-01T12:30:00+09:00")),
            Some(dt("2026-01-01T13:00:00+09:00"))
        );
        assert_eq!(
            hourly.next_fire_after(dt("2026-01-01T23:00:00+09:00")),
            Some(dt("2026-01-02T00:00:00+09:00"))
        );

        let weekly = ScheduleTrigger::Weekly {
            weekday: Weekday::Thu,
            hour: 6,
            minute: 0,
        };
        assert_eq!(
            weekly.next_fire_after(dt("2026-01-01T05:00:00+09:00")),
            Some(dt("2026-01-01T06:00:00+09:00"))
        );
        assert_eq!(
            weekly.next_fire_after(dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-08T06:00:00+09:00"))
        );
        assert_eq!(
            weekly.next_fire_after(dt("2026-01-08T06:00:00+09:00")),
            Some(dt("2026-01-15T06:00:00+09:00"))
        );

        let every_minute = ScheduleTrigger::EveryMinute;
        assert_eq!(
            every_minute.next_fire_after(dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-01T12:01:00+09:00"))
        );
        assert_eq!(
            every_minute.next_fire_after(dt("2026-01-01T12:00:59.999+09:00")),
            Some(dt("2026-01-01T12:01:00+09:00"))
        );
        assert_eq!(
            every_minute.next_fire_after(dt("2026-01-01T23:59:30+09:00")),
            Some(dt("2026-01-02T00:00:00+09:00"))
        );
    }

    #[test]
    fn schedule_from_config_registers_v1_jobs_and_graces() {
        let config = Config::default();
        let schedule = SystemSchedule::from_config(&config);
        let labels: Vec<(&str, i64)> = schedule
            .jobs()
            .iter()
            .map(|entry| (entry.job.label(), entry.grace_seconds))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("system_activity_log_rotation", 600),
                ("system_housekeeping", 600),
                ("system_workspace_sweep", 600),
                ("system_initiative_evaluation", 3600),
                ("system_activity_schedule", 120),
                ("orphan_anima_detection", 1),
                ("global_permissions_integrity", 1),
            ]
        );
        let hk = schedule.find(JobId::Housekeeping).unwrap();
        assert_eq!(
            hk.trigger,
            ScheduleTrigger::Daily {
                hour: 5,
                minute: 30
            }
        );
        assert_eq!(
            schedule.find(JobId::WorkspaceSweep).unwrap().trigger,
            ScheduleTrigger::HourlyOnTheHour
        );
        assert_eq!(
            schedule.find(JobId::InitiativeEvaluation).unwrap().trigger,
            ScheduleTrigger::Weekly {
                weekday: Weekday::Thu,
                hour: 6,
                minute: 0
            }
        );
        assert_eq!(
            schedule.next_fire_after(JobId::ActivitySchedule, dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-01T12:01:00+09:00"))
        );
        assert_eq!(
            schedule.next_fire_after(JobId::OrphanAnimaDetection, dt("2026-01-01T12:00:00+09:00")),
            Some(dt("2026-01-01T12:10:00+09:00"))
        );
        assert_eq!(
            schedule.next_fire_after(
                JobId::GlobalPermissionsIntegrity,
                dt("2026-01-01T12:00:00+09:00")
            ),
            Some(dt("2026-01-01T12:05:00+09:00"))
        );
    }

    #[test]
    fn schedule_parses_initiative_variants_and_skips_invalid() {
        let value = json!({
            "activity_log": {"rotation_enabled": false, "rotation_time": "05:00"},
            "housekeeping": {
                "enabled": true, "run_time": "00:05",
                "workspace_sweep_enabled": false
            },
            "heartbeat": {
                "initiative_evaluation_enabled": true,
                "initiative_evaluation_time": "06:00"
            }
        });
        let config = Config::from_value(value).unwrap();
        let schedule = SystemSchedule::from_config(&config);
        assert!(schedule.find(JobId::ActivityLogRotation).is_none());
        assert!(schedule.find(JobId::WorkspaceSweep).is_none());
        assert_eq!(
            schedule.find(JobId::Housekeeping).unwrap().trigger,
            ScheduleTrigger::Daily { hour: 0, minute: 5 }
        );
        assert_eq!(
            schedule.find(JobId::InitiativeEvaluation).unwrap().trigger,
            ScheduleTrigger::Weekly {
                weekday: Weekday::Thu,
                hour: 6,
                minute: 0
            }
        );

        let invalid = Config::from_value(json!({
            "activity_log": {"rotation_time": "24:00"},
            "housekeeping": {"run_time": "bad", "workspace_sweep_enabled": false},
            "heartbeat": {
                "initiative_evaluation_enabled": true,
                "initiative_evaluation_time": "xyz:06:00"
            }
        }))
        .unwrap();
        let schedule = SystemSchedule::from_config(&invalid);
        assert_eq!(schedule.jobs().len(), 3);
        assert_eq!(schedule.jobs()[0].job, JobId::ActivitySchedule);
        assert_eq!(schedule.jobs()[1].job, JobId::OrphanAnimaDetection);
        assert_eq!(schedule.jobs()[2].job, JobId::GlobalPermissionsIntegrity);
        assert_eq!(
            schedule
                .next_due(dt("2026-01-01T12:00:00+09:00"))
                .unwrap()
                .0,
            JobId::ActivitySchedule
        );
        assert_eq!(
            schedule
                .initial_fires(dt("2026-01-01T12:00:00+09:00"))
                .len(),
            3
        );
        assert_eq!(JobId::ALL.len(), 7);
    }

    #[test]
    fn golden_next_fire_and_catchup_match_v1() {
        let root = fixture_root();
        let next_text = fs::read_to_string(root.join("expected").join("next_fire.json")).unwrap();
        let next: Value = serde_json::from_str(&next_text).unwrap();
        for case in next["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let config = Config::from_value(case["config"].clone()).unwrap();
            let schedule = SystemSchedule::from_config(&config);
            let present: Vec<&str> = case["present_jobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let actual_labels: Vec<&str> = schedule
                .jobs()
                .iter()
                .map(|j| j.job.label())
                .filter(|label| {
                    *label != "orphan_anima_detection" && *label != "global_permissions_integrity"
                })
                .collect();
            assert_eq!(actual_labels, present, "case {name} job set");
            for interval_job in [
                (JobId::OrphanAnimaDetection, 10),
                (JobId::GlobalPermissionsIntegrity, 5),
            ] {
                let entry = schedule
                    .find(interval_job.0)
                    .expect("interval job registered");
                assert_eq!(
                    entry.trigger,
                    ScheduleTrigger::IntervalMinutes {
                        minutes: interval_job.1
                    },
                    "case {name} interval job {}",
                    interval_job.0.label()
                );
            }
            for expected in case["fires"].as_array().unwrap() {
                let job_name = expected["job"].as_str().unwrap();
                let job = JobId::ALL
                    .into_iter()
                    .find(|j| j.label() == job_name)
                    .unwrap();
                let now = dt(expected["now"].as_str().unwrap());
                let actual = schedule
                    .next_fire_after(job, now)
                    .map(|fire| crate::rt::state::format_iso(&fire));
                let expected_next = expected["next"].as_str().map(str::to_owned);
                assert_eq!(actual, expected_next, "case {name} job {job_name}");
            }
        }

        let catchup_text = fs::read_to_string(root.join("expected").join("catchup.json")).unwrap();
        let catchup: Value = serde_json::from_str(&catchup_text).unwrap();
        for case in catchup.as_array().unwrap() {
            let now = dt(case["now"].as_str().unwrap());
            let last = case["last"].as_str().map(dt);
            assert_eq!(
                housekeeping_catchup_due(now, last),
                case["due"].as_bool().unwrap(),
                "catchup case {}",
                case["name"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn misfire_grace_and_before_schedule() {
        let scheduled = dt("2026-01-01T12:00:00+09:00");
        assert!(should_execute_job(
            scheduled,
            dt("2026-01-01T12:00:00+09:00"),
            600
        ));
        assert!(should_execute_job(
            scheduled,
            dt("2026-01-01T12:10:00+09:00"),
            600
        ));
        assert!(!should_execute_job(
            scheduled,
            dt("2026-01-01T12:10:00.000001+09:00"),
            600
        ));
        assert!(!should_execute_job(
            scheduled,
            dt("2026-01-01T11:59:59+09:00"),
            600
        ));
    }

    #[test]
    fn catchup_due_boundaries() {
        let now = dt("2026-01-03T00:00:00+09:00");
        assert!(housekeeping_catchup_due(now, None));
        assert!(!housekeeping_catchup_due(
            now,
            Some(dt("2026-01-01T12:00:00+09:00"))
        ));
        assert!(housekeeping_catchup_due(
            now,
            Some(dt("2026-01-01T11:59:59+09:00"))
        ));
        assert!(!housekeeping_catchup_due(
            now,
            Some(dt("2026-01-03T01:00:00+09:00"))
        ));
    }
}
