// The previous scheduler records the actual start, including seconds and UTC offset.
// Its registration file describes the last loaded schedule, which may lag cron.md.
use crate::data::{self, Job, Profile};
use anyhow::{Context, Result, ensure};
use chrono::Timelike;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn load(p: &Profile, path: &str) -> Result<Option<Value>> {
    if !p.dir.join(path).try_exists()? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&data::read(&p.dir, path)?)?))
}
fn occurrences(p: &Profile) -> Result<Value> {
    let Some(mut doc) = load(p, "state/cron_occurrences.json")? else {
        return Ok(json!({}));
    };
    ensure!(
        doc["occurrences"].is_object(),
        "invalid previous clock ledger"
    );
    Ok(doc["occurrences"].take())
}
fn occupied(entries: &Value, job: &str, minute: i64) -> Result<bool> {
    let Some(row) = entries.get(job) else {
        return Ok(false);
    };
    ensure!(row["task_name"] == job, "previous clock identity mismatch");
    let status = row["status"].as_str().context("missing clock status")?;
    ensure!(
        matches!(status, "running" | "finished" | "abandoned"),
        "unknown clock status"
    );
    let start = chrono::DateTime::parse_from_rfc3339(
        row["scheduled_at"]
            .as_str()
            .context("missing scheduled time")?,
    )?;
    if status == "running" || start.timestamp().div_euclid(60) >= minute {
        return Ok(true);
    }
    if row["rerun"] == true {
        let retry = chrono::DateTime::parse_from_rfc3339(
            row["rerun_started_at"]
                .as_str()
                .context("missing rerun time")?,
        )?;
        return Ok(retry.timestamp().div_euclid(60) >= minute);
    }
    Ok(false)
}
pub fn check(p: &Profile, job: &str, minute: i64) -> Result<()> {
    ensure!(
        !occupied(&occurrences(p)?, job, minute)?,
        "previous clock already started this job"
    );
    Ok(())
}
pub fn inspect(p: &Profile, jobs: &[Job]) -> Result<Value> {
    let reg = load(p, "state/cron_registration.json")?;
    let mut old = BTreeSet::new();
    let mut duplicates = 0;
    let mut rejected = 0;
    if let Some(v) = &reg {
        rejected = v["rejected"]
            .as_array()
            .context("invalid registration")?
            .len();
        for r in v["registered"].as_array().context("invalid registration")? {
            if !old.insert((
                r["name"].as_str().context("missing job name")?,
                r["schedule"].as_str().context("missing schedule")?,
            )) {
                duplicates += 1;
            }
        }
    }
    let entries = occurrences(p)?;
    let now = chrono::Local::now();
    let mut names = BTreeSet::new();
    let mut matched = 0;
    let mut running = 0;
    let mut current = 0;
    for j in jobs {
        if !names.insert(&j.name) {
            duplicates += 1;
        }
        if old.remove(&(j.name.as_str(), j.schedule.as_str())) {
            matched += 1;
        }
        if entries[&j.name]["status"] == "running" {
            running += 1;
        }
        if occupied(&entries, &j.name, now.timestamp() / 60)?
            && j.timer().is_ok_and(|timer| {
                timer.includes(now.with_second(0).unwrap().with_nanosecond(0).unwrap())
            })
        {
            current += 1;
        }
    }
    Ok(
        json!({"registered":reg.is_some(),"matched":matched,"unmatched":jobs.len()-matched,"old_only":old.len(),"rejected":rejected,"duplicates":duplicates,"running":running,"occupied_now":current}),
    )
}

#[test]
fn handover_observes_old_slots_and_reruns() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut p: Profile = serde_json::from_value(json!({"model":"mock"}))?;
    p.dir = d.path().to_owned();
    let minute = chrono::DateTime::parse_from_rfc3339("2026-12-18T04:00:00Z")?.timestamp() / 60;
    check(&p, "report", minute)?;
    std::fs::create_dir(d.path().join("state"))?;
    let f = d.path().join("state/cron_occurrences.json");
    let mut row = json!({"task_name":"report","scheduled_at":"2026-12-18T13:00:59.123+09:00","status":"finished","rerun":false});
    let save = |v: &Value| std::fs::write(&f, json!({"occurrences":{"report":v}}).to_string());
    save(&row)?;
    assert!(check(&p, "report", minute).is_err());
    check(&p, "other", minute)?;
    check(&p, "report", minute + 1)?;
    row["status"] = json!("running");
    save(&row)?;
    assert!(check(&p, "report", minute + 1).is_err());
    row["status"] = json!("finished");
    row["rerun"] = json!(true);
    row["rerun_started_at"] = json!("2026-12-18T04:05:30Z");
    save(&row)?;
    assert!(check(&p, "report", minute + 5).is_err());
    check(&p, "report", minute + 6)?;
    std::fs::write(f, "{}")?;
    assert!(check(&p, "report", minute + 6).is_err());
    Ok(())
}

#[test]
fn registration_drift_is_reported_without_job_text() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut p: Profile = serde_json::from_value(json!({"model":"mock"}))?;
    p.dir = d.path().to_owned();
    std::fs::create_dir(d.path().join("state"))?;
    std::fs::write(
        d.path().join("cron.md"),
        "## private-job\nschedule: 0 9 * * 1\ntype: llm\nbody\n",
    )?;
    let jobs = data::jobs(&p)?;
    let report = inspect(&p, &jobs)?;
    assert_eq!(report["registered"], false);
    assert_eq!(report["unmatched"], 1);
    let path = d.path().join("state/cron_registration.json");
    for schedule in ["0 9 * * 1", "1 9 * * 1"] {
        let row = json!({"name":"private-job","schedule":schedule});
        std::fs::write(
            &path,
            json!({"registered":[row,row],"rejected":[{}]}).to_string(),
        )?;
        let report = inspect(&p, &jobs)?;
        assert_eq!(report["duplicates"], 1);
        assert_eq!(report["rejected"], 1);
        assert_eq!(report["matched"], usize::from(schedule == "0 9 * * 1"));
        assert_eq!(report["old_only"], report["unmatched"]);
        assert!(!report.to_string().contains("private-job"));
    }
    Ok(())
}
