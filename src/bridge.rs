// The scheduler and external clock adapter share the same dispatch ledger.
// The Rust dispatcher validates the live definition and binds one claim to one scheduled minute.
use crate::{commands, data};
use anyhow::{Context, Result, bail, ensure};
use chrono::{Local, Timelike};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{fs, io::BufRead, os::unix::process::CommandExt, path::Path, time::Duration};
fn db(dir: &Path) -> Result<Connection> {
    let c = Connection::open(dir.join("dispatch.sqlite3"))?;
    c.busy_timeout(Duration::from_secs(5))?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS runs(owner TEXT,job TEXT,minute INTEGER,digest TEXT,claim TEXT UNIQUE,status TEXT,started TEXT,ended TEXT, PRIMARY KEY(owner,job,minute));")?;
    Ok(c)
}
fn claim(c: &Connection, owner: &str, j: &data::Job, minute: i64) -> Result<Option<String>> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let state = if j.kind == "command" {
        "reserved"
    } else {
        "running"
    };
    let n = c.execute(
        "INSERT OR IGNORE INTO runs VALUES(?,?,?,?,?,?,?,NULL)",
        params![
            owner,
            j.name,
            minute,
            commands::digest(owner, j),
            id,
            state,
            Local::now().to_rfc3339()
        ],
    )?;
    Ok((n == 1).then_some(id))
}
fn history(p: &data::Profile, jobs: &[data::Job]) -> Result<Vec<Value>> {
    let mut rows = vec![Value::Null; jobs.len()];
    for offset in 0..35 {
        if rows.iter().all(|v| !v.is_null()) {
            break;
        }
        let day = (Local::now() - chrono::Duration::days(offset)).format("%Y-%m-%d");
        let path = p.dir.join(format!("activity_log/{day}.jsonl"));
        if !path.is_file() {
            continue;
        }
        let mut today = vec![Value::Null; jobs.len()];
        for line in std::io::BufReader::new(fs::File::open(path)?).lines() {
            let line = line?;
            if !line.contains("cron_executed") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["type"] != "cron_executed" {
                continue;
            }
            let meta = &v["meta"];
            let Some(i) = jobs.iter().position(|j| meta["task_name"] == j.name) else {
                continue;
            };
            let j = &jobs[i];
            if meta["runtime"] != "rust" && j.kind == "command" && meta["command"] != j.command {
                continue;
            }
            if j.kind == "llm" && !meta["status"].is_string() {
                continue;
            }
            today[i] = json!({"ts":v["ts"],"ok":if j.kind=="command" && meta["runtime"]!="rust"{meta["exit_code"]==0}else{meta["status"]=="completed"}});
        }
        for (v, t) in rows.iter_mut().zip(today) {
            if v.is_null() {
                *v = t
            }
        }
    }
    Ok(rows)
}
pub fn main() -> Result<()> {
    let mut args = std::env::args().skip(2);
    let action = args.next().context("action")?;
    let root = fs::canonicalize(args.next().context("data directory")?)?;
    if action == "preflight" {
        let state = args.next().context("state directory")?;
        println!("{}", crate::preflight::inspect(&root, Path::new(&state))?);
        return Ok(());
    }
    if action == "reconcile" {
        return crate::reconcile::run(&root);
    }
    if action == "observations" {
        return crate::inventory::observe(&root);
    }
    if action == "inventory" {
        println!("{}", crate::inventory::inspect(&root)?);
        return Ok(());
    }
    let dir = root.join("run/cron-v2");
    let profiles = data::profiles(&root)?;
    if action == "audit" || action == "plan" {
        let mut out = vec![];
        let plans = profiles
            .values()
            .map(|p| Ok((p, data::jobs(p)?)))
            .collect::<Result<Vec<_>>>()?;
        std::thread::scope(|scope| -> Result<()> {
            let mut checks = vec![];
            for (p, jobs) in &plans {
                let cmds = jobs
                    .iter()
                    .filter(|j| j.kind == "command")
                    .map(|j| j.command.as_str())
                    .collect::<Vec<_>>();
                if cmds.is_empty() {
                    continue;
                }
                checks.push(scope.spawn(move || -> Result<()> {
                    for cmd in cmds {
                        crate::policy::command(p, cmd)?;
                    }
                    Ok(())
                }));
            }
            for check in checks {
                check
                    .join()
                    .map_err(|_| anyhow::anyhow!("policy worker failed"))??;
            }
            Ok(())
        })?;
        for (p, jobs) in plans {
            let past = if action == "audit" {
                history(p, &jobs)?
            } else {
                vec![Value::Null; jobs.len()]
            };
            for (i, j) in jobs.iter().enumerate() {
                let timer = j.timer()?;
                let next = timer.upcoming(Local).next().context("no next run")?;
                ensure!(timer.includes(next), "schedule mismatch");
                let id = commands::digest(&p.name, j);
                let live = if dir.join("dispatch.sqlite3").exists() {
                    use rusqlite::OptionalExtension;
                    Connection::open_with_flags(dir.join("dispatch.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?.query_row("SELECT status,started,ended FROM runs WHERE digest=? ORDER BY minute DESC LIMIT 1",[&id],|r|Ok(json!({"status":r.get::<_,String>(0)?,"started":r.get::<_,String>(1)?,"ended":r.get::<_,Option<String>>(2)?}))).optional()?
                } else {
                    None
                };
                out.push(json!({"owner":p.name,"number":i+1,"name":j.name,"kind":j.kind,"schedule":j.schedule,"digest":id,"next":next.to_rfc3339(),"previous_v1":past[i],"v2":live}));
            }
        }
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }
    ensure!(dir.canonicalize()? == dir, "invalid state");
    let c = db(&dir)?;
    if action == "finish" {
        let id = args.next().context("claim")?;
        let state = args.next().context("result")?;
        ensure!(
            matches!(state.as_str(), "done" | "failed" | "uncertain"),
            "bad outcome"
        );
        ensure!(c.execute("UPDATE runs SET status=?,ended=? WHERE claim=? AND status IN ('reserved','running')",params![state,Local::now().to_rfc3339(),id])?==1,"claim inactive");
        return Ok(());
    }
    let name = args.next().context("owner")?;
    let p = profiles.get(&name).context("unknown owner")?;
    ensure!(p.enabled, "disabled");
    let jobs = data::jobs(p)?;
    let allow = fs::read_to_string(dir.join("approved"))?;
    let permitted = |j: &data::Job| allow.lines().any(|s| s == commands::digest(&name, j));
    let minute = Local::now().timestamp() / 60;
    if action == "exec" {
        let id = args.next().context("claim")?;
        let digest:String=c.query_row("SELECT digest FROM runs WHERE claim=? AND owner=? AND status='reserved' AND minute BETWEEN ? AND ?",params![id,name,minute-1,minute],|r|r.get(0))?;
        let j = jobs
            .iter()
            .find(|j| j.kind == "command" && commands::digest(&name, j) == digest && permitted(j))
            .context("definition changed")?;
        crate::policy::command(p, &j.command)?;
        let native = crate::native::command(&root, p, j)?;
        ensure!(
            c.execute(
                "UPDATE runs SET status='running' WHERE claim=? AND status='reserved'",
                [&id]
            )? == 1,
            "already executed"
        );
        if native.is_some() {
            c.execute_batch("CREATE TABLE IF NOT EXISTS native_dispatch(claim TEXT PRIMARY KEY,started TEXT NOT NULL)")?;
            c.execute(
                "INSERT INTO native_dispatch VALUES(?,?)",
                params![id, Local::now().to_rfc3339()],
            )?;
        }
        drop(c);
        if let Some(mut cmd) = native {
            return Err(cmd.exec().into());
        }
        return Err(std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&j.command)
            .exec()
            .into());
    }
    if action != "claim" && action != "check" {
        bail!("unknown operation")
    }
    let request: Value = serde_json::from_reader(std::io::stdin())?;
    let j = jobs
        .iter()
        .find(|j| {
            j.name == request["name"]
                && j.schedule == request["schedule"]
                && j.kind == request["type"]
                && request["command"].as_str().unwrap_or_default() == j.command
        })
        .context("invalid cron definition")?;
    ensure!(permitted(j), "not enrolled");
    if action == "check" {
        return Ok(());
    }
    let now = Local::now()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    ensure!(
        j.timer()?.includes(now) && now.timestamp() / 60 == minute,
        "outside scheduled minute"
    );
    if let Some(id) = claim(&c, &name, j, minute)? {
        println!("{id}")
    } else {
        println!("duplicate")
    }
    Ok(())
}
/// Both clock sources reserve the same (owner, name, minute) before effects.
/// A crash leaves a visible pending receipt. Never infer permission to retry.
pub struct Dispatch {
    dir: std::path::PathBuf,
    receipt: String,
}
impl Dispatch {
    pub fn begin(root: &Path, p: &data::Profile, e: &crate::queue::Event) -> Result<Option<Self>> {
        let Some(rest) = e.id.strip_prefix("auto:") else {
            return Ok(None);
        };
        if !matches!(e.kind.as_str(), "command" | "cron") {
            return Ok(None);
        }
        let mut fields = rest.rsplit(':');
        let minute = fields.next().context("slot")?.parse::<i64>()?;
        let digest = fields.next().context("missing job digest")?;
        let now = Local::now()
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap();
        ensure!(minute == now.timestamp() / 60, "expired scheduled minute");
        let job = data::jobs(p)?
            .into_iter()
            .find(|j| commands::digest(&p.name, j) == digest)
            .context("job changed after scheduling")?;
        crate::handover::check(p, &job.name, minute)?;
        ensure!(job.timer()?.includes(now), "outside scheduled minute");
        let dir = root.join("run/cron-v2");
        fs::create_dir_all(&dir)?;
        ensure!(dir.canonicalize()? == dir, "invalid ledger");
        if dir.join("enabled").join(&p.name).exists() {
            ensure!(
                fs::read_to_string(dir.join("approved"))?
                    .lines()
                    .any(|s| s == digest),
                "not approved for this owner"
            );
        }
        let c = db(&dir)?;
        let receipt = claim(&c, &p.name, &job, minute)?.context("slot already dispatched")?;
        if job.kind == "command" {
            ensure!(
                c.execute(
                    "UPDATE runs SET status='running' WHERE claim=? AND status='reserved'",
                    [&receipt]
                )? == 1,
                "receipt lost"
            );
        }
        Ok(Some(Self { dir, receipt }))
    }
    pub fn finish(self, status: &str) -> Result<()> {
        ensure!(
            matches!(status, "done" | "failed" | "uncertain"),
            "invalid result"
        );
        finalize(&self.dir, &self.receipt, status)?;
        Ok(())
    }
}
impl Dispatch {
    fn follow_table(c: &Connection) -> Result<()> {
        c.execute_batch("CREATE TABLE IF NOT EXISTS completion(event TEXT PRIMARY KEY,claim TEXT UNIQUE,command_ok INTEGER NOT NULL)")?;
        Ok(())
    }
    pub fn follow(self, a: &crate::App, event: &str, ok: bool) -> Result<()> {
        let c = db(&self.dir)?;
        Self::follow_table(&c)?;
        let id = format!("follow:{event}");
        c.execute(
            "INSERT INTO completion VALUES(?,?,?)",
            params![id, self.receipt, ok],
        )?;
        // The follow-up can finish before its parent returns.
        resolve_follow(a, &id)
    }
}
pub fn resolve_follow(a: &crate::App, id: &str) -> Result<()> {
    let result = crate::queue::get(&a.db.lock().unwrap(), id)?;
    let state = match result["status"].as_str() {
        Some("done") => "done",
        Some("failed") => "failed",
        Some("uncertain") => "uncertain",
        _ => return Ok(()),
    };
    let dir = a.root.join("run/cron-v2");
    let c = db(&dir)?;
    Dispatch::follow_table(&c)?;
    use rusqlite::OptionalExtension;
    if let Some((receipt, ok)) = c
        .query_row(
            "SELECT claim,command_ok FROM completion WHERE event=?",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()?
    {
        finalize(&dir, &receipt, if ok { state } else { "failed" })?;
    }
    Ok(())
}
fn finalize(dir: &Path, receipt: &str, status: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut conn = db(dir)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let (owner, job, previous): (String, String, String) = tx.query_row(
        "SELECT owner,job,status FROM runs WHERE claim=?",
        [receipt],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if previous == status {
        return Ok(());
    }
    ensure!(
        previous == "running" && data::valid(&owner),
        "invalid receipt"
    );
    let now = Local::now();
    let log = dir
        .parent()
        .and_then(Path::parent)
        .context("data root")?
        .join("animas")
        .join(&owner)
        .join("activity_log");
    fs::create_dir_all(&log)?;
    ensure!(log.canonicalize()? == log, "invalid activity directory");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log.join(format!("{}.jsonl", now.format("%Y-%m-%d"))))?;
    let record = json!({"ts":now.to_rfc3339(),"type":"cron_executed","meta":{"runtime":"rust","task_name":job,"status":if status=="done"{"completed"}else{status}}});
    file.write_all(format!("{record}\n").as_bytes())?;
    file.sync_data()?;
    tx.execute(
        "UPDATE runs SET status=?,ended=? WHERE claim=?",
        params![status, Local::now().to_rfc3339(), receipt],
    )?;
    tx.commit()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn once_per_slot() -> Result<()> {
        let d = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&d)?;
        let c = db(&d)?;
        let j = data::Job {
            name: "job".into(),
            schedule: "* * * * *".into(),
            kind: "llm".into(),
            body: "test".into(),
            command: String::new(),
            skip: String::new(),
            trigger: true,
        };
        assert!(claim(&c, "a", &j, 10)?.is_some());
        assert!(claim(&c, "a", &j, 10)?.is_none());
        assert!(claim(&c, "b", &j, 10)?.is_some());
        assert!(claim(&c, "a", &j, 11)?.is_some());
        drop(c);
        fs::remove_file(d.join("dispatch.sqlite3"))?;
        fs::remove_dir(d)?;
        Ok(())
    }
}
