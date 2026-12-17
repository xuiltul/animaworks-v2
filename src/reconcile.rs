// Compare independent activity records to dispatch times without exposing job content.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local, NaiveDate};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

fn instant(t: &str) -> Result<i64> {
    Ok(DateTime::parse_from_rfc3339(t)?.timestamp_micros())
}
pub fn run(root: &Path) -> Result<()> {
    let dir = root.join("run/cron-v2");
    let db = Connection::open_with_flags(
        dir.join("dispatch.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut starts = BTreeMap::new();
    if dir.join("enabled").try_exists()? {
        for marker in fs::read_dir(dir.join("enabled"))? {
            let marker = marker?;
            let owner = marker.file_name().to_string_lossy().into_owned();
            if !marker.file_type()?.is_file() || !crate::data::valid(&owner) {
                continue;
            }
            starts.insert(owner, marker.metadata()?.modified()?);
        }
    }
    let mut owners = db.prepare("SELECT owner,MIN(started) FROM runs GROUP BY owner")?;
    for item in owners.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (owner, time) = item?;
        ensure!(crate::data::valid(&owner), "invalid ledger owner");
        starts
            .entry(owner)
            .or_insert(DateTime::parse_from_rfc3339(&time)?.into());
    }
    for (owner, since) in starts {
        let start = DateTime::<Local>::from(since).timestamp_micros();
        let mut logs = HashMap::<String, Vec<(i64, bool, bool)>>::new();
        let logdir = root.join("animas").join(&owner).join("activity_log");
        ensure!(
            logdir.canonicalize()? == logdir,
            "invalid activity directory"
        );
        for f in fs::read_dir(logdir)? {
            let f = f?;
            if !f.file_type()?.is_file()
                || f.metadata()?.modified()? < since
                || NaiveDate::parse_from_str(&f.file_name().to_string_lossy(), "%Y-%m-%d.jsonl")
                    .is_err()
            {
                continue;
            }
            for line in BufReader::new(fs::File::open(f.path())?).lines() {
                let line = line?;
                if !line.contains("cron_executed") {
                    continue;
                }
                let Ok(row) = serde_json::from_str::<Value>(&line) else {
                    *counts.entry("unreadable").or_default() += 1;
                    continue;
                };
                let m = &row["meta"];
                if row["type"] != "cron_executed"
                    || (m.get("exit_code").is_none() && m.get("status").is_none())
                {
                    continue;
                }
                let time = instant(row["ts"].as_str().context("activity timestamp")?)?;
                if time < start {
                    continue;
                }
                let is_cmd = m.get("exit_code").is_some();
                let ok = if is_cmd {
                    m["exit_code"] == 0
                } else {
                    m["status"] == "completed"
                };
                logs.entry(m["task_name"].as_str().unwrap_or("").to_string())
                    .or_default()
                    .push((time, ok, is_cmd));
            }
        }
        let mut q =
            db.prepare("SELECT job,status,started,ended FROM runs WHERE owner=? ORDER BY minute")?;
        let mut rows = q.query([&owner])?;
        while let Some(row) = rows.next()? {
            let begin = instant(&row.get::<_, String>(2)?)?;
            if begin < start {
                continue;
            }
            let end = row.get::<_, Option<String>>(3)?;
            let stop = end.as_deref().map(instant).transpose()?.unwrap_or(i64::MAX);
            let mut hits = vec![];
            logs.entry(row.get(0)?).or_default().retain(|v| {
                if (begin..=stop).contains(&v.0) {
                    hits.push(*v);
                    false
                } else {
                    true
                }
            });
            hits.sort();
            let key = if end.is_none() {
                "in_progress"
            } else if row.get::<_, String>(1)? != "done" {
                "failed_or_uncertain"
            } else {
                match hits.as_slice() {
                    [] => "missing",
                    [(_, true, _)] => "matched",
                    [(_, true, true), (_, true, false)] => "matched_with_followup",
                    _ if hits.iter().any(|r| !r.1) => "disagree",
                    _ => "multiple",
                }
            };
            *counts.entry(key).or_default() += 1;
        }
        *counts.entry("unmatched_logs").or_default() += logs.values().map(Vec::len).sum::<usize>();
    }
    println!("{}", serde_json::to_string(&counts)?);
    ensure!(
        counts
            .iter()
            .all(|(k, n)| *n == 0
                || matches!(*k, "matched" | "matched_with_followup" | "in_progress")),
        "activity mismatch"
    );
    Ok(())
}
