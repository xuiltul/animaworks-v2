//! Read-only inspection. Report counts only. A clear local check does not attest remote delivery.
use crate::{commands, data, harness, policy};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::Path};
fn count(db: &Connection, sql: &str, owner: &str) -> Result<i64> {
    Ok(db.query_row(sql, [owner], |r| r.get(0))?)
}
fn board_counts(db: &Connection, owner: &str) -> Result<Value> {
    let active = count(
        db,
        "SELECT count(*) FROM tasks WHERE anima=? AND current_attempt IS NOT NULL",
        owner,
    )?;
    let waiting = count(
        db,
        "SELECT count(*) FROM task_waits WHERE anima=? AND kind='time'",
        owner,
    )?;
    let broken=count(db,"SELECT count(*) FROM task_waits w LEFT JOIN tasks t USING(anima,task_id)
      WHERE w.anima=? AND w.kind='time' AND (t.input_json IS NULL OR t.ready<>0 OR t.archived<>0 OR
      json_extract(t.entry_json,'$.status') IS NOT 'pending' OR json_extract(t.input_json,'$.task_type') IS NOT 'llm'
      OR length(CAST(t.input_json AS BLOB))>60000 OR length(t.task_id) NOT BETWEEN 1 AND 80 OR t.task_id GLOB '*[^a-zA-Z0-9_-]*'
      OR julianday(w.until) IS NULL OR json_extract(t.entry_json,'$.meta.waiting_for.until') IS NOT w.until)",owner)?;
    let missing = count(
        db,
        "SELECT count(*) FROM tasks t LEFT JOIN task_waits w USING(anima,task_id)
      WHERE t.anima=? AND t.archived=0 AND json_extract(t.entry_json,'$.status')='pending'
      AND json_extract(t.entry_json,'$.meta.waiting_for.kind')='time' AND w.kind IS NOT 'time'",
        owner,
    )?;
    let overdue = count(
        db,
        "SELECT count(*) FROM task_waits WHERE anima=? AND kind='time' AND julianday(until)<julianday('now','-1 minute')",
        owner,
    )?;
    let paused = count(
        db,
        "SELECT count(*) FROM task_claim_control WHERE anima=? AND paused=1",
        owner,
    )?;
    Ok(
        json!({"active":active,"timers":waiting,"broken":broken,"missing":missing,"overdue":overdue,"paused":paused}),
    )
}
pub fn inspect(root: &Path, state: &Path) -> Result<Value> {
    ensure!(
        state.is_absolute() && state.canonicalize()? == state && !state.starts_with(root),
        "invalid state directory"
    );
    let path = root.join("shared/taskboard.sqlite3");
    ensure!(path.canonicalize()? == path, "invalid task board");
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("BEGIN")?;
    let profiles = data::profiles(root)?;
    let mut owners = BTreeMap::new();
    let cron = root.join("run/cron-v2");
    let approved = fs::read_to_string(cron.join("approved")).unwrap_or_default();
    let mut jobs = 0;
    let mut denied = 0;
    let mut unapproved = 0;
    let mut invalid = 0;
    let mut missing_rules = 0;
    for p in profiles.values().filter(|p| p.enabled) {
        let rules = p.dir.join("AGENTS.md").is_file()
            && harness::standing_instructions(p).is_ok_and(|s| !s.trim().is_empty());
        if !rules {
            missing_rules += 1;
        }
        let board = board_counts(&db, &p.name)?;
        owners.insert(&p.name, json!({"rules":rules,"board":board}));
    }
    db.execute_batch("COMMIT")?;
    for p in profiles.values().filter(|p| p.enabled) {
        let definitions = data::jobs(p)?;
        owners.get_mut(&p.name).unwrap()["clock"] = crate::handover::inspect(p, &definitions)?;
        for j in definitions {
            jobs += 1;
            if j.next().is_none()
                || fancy_regex::Regex::new(&j.skip).is_err()
                || !matches!(j.kind.as_str(), "llm" | "command")
            {
                invalid += 1;
            }
            if (cron.join("enabled").join(&p.name).exists()
                && !approved.lines().any(|x| x == commands::digest(&p.name, &j)))
                || (j.kind == "command" && !commands::approved(state, &p.name, &j))
            {
                unapproved += 1;
            }
            if j.kind == "command"
                && (policy::command(p, &j.command).is_err()
                    || crate::native::command(root, p, &j).is_err())
            {
                denied += 1;
            }
        }
    }
    Ok(
        json!({"legacy_live":crate::legacy_live(root),"owners":owners,"missing_rules":missing_rules,"jobs":jobs,"blocked_commands":denied,"missing_approvals":unapproved,"invalid_jobs":invalid,
      "not_verified":["external actions and receipts","web access","provider execution","inbox routing and permissions","restore rehearsal"]}),
    )
}
#[test]
fn orphaned_timers_and_live_attempts_are_visible() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(include_str!("../tests/fixtures/taskboard.sql"))?;
    db.execute_batch(r#"INSERT INTO tasks(anima,task_id,entry_json,current_attempt) VALUES('a','running','{}','token'),('a','missing','{"status":"pending","meta":{"waiting_for":{"kind":"time"}}}',NULL);
        INSERT INTO task_waits(anima,task_id,kind,until,created_at) VALUES('a','orphan','time','2000-01-01T00:00:00Z','2000-01-01T00:00:00Z');"#)?;
    let result = board_counts(&db, "a")?;
    for key in ["active", "timers", "broken", "missing", "overdue"] {
        assert_eq!(result[key], 1);
    }
    assert_eq!(board_counts(&db, "b")?["active"], 0);
    Ok(())
}
