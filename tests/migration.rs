use rusqlite::Connection;
use serde_json::Value;
use std::{fs, process::Command};
const BIN: &str = env!("CARGO_BIN_EXE_animaworks-v2");
#[test]
fn offline_inventory_is_redacted_and_does_not_start_jobs() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("animas/runner");
    fs::create_dir_all(&p).unwrap();
    fs::write(p.join("status.json"), r#"{"model":"test"}"#).unwrap();
    fs::write(p.join("cron.md"),"## private name\nschedule: * * * * *\ntype: command\ncommand: /bin/sh private-script.sh\n## model task\nschedule: 30 9 3 * *\ntype: llm\nprivate body").unwrap();
    let report = Command::new(BIN)
        .args(["bridge", "inventory"])
        .arg(t.path())
        .output()
        .unwrap();
    assert!(report.status.success());
    let output = String::from_utf8(report.stdout).unwrap();
    assert!(!output.contains("private"));
    let parsed: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["counts"]["shell-review"], 1);
    assert_eq!(parsed["counts"]["model-review"], 1);
    assert!(!t.path().join("run").exists());
}

#[test]
fn compare_dispatch_and_activity() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let ledger = root.join("run/cron-v2");
    let log = root.join("animas/runner/activity_log");
    fs::create_dir_all(&log).unwrap();
    fs::create_dir_all(ledger.join("enabled")).unwrap();
    fs::write(ledger.join("enabled/runner"), "").unwrap();
    let db = Connection::open(ledger.join("dispatch.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE runs(owner,job,status,minute,started,ended);
    INSERT INTO runs VALUES('runner','report','done',1,'2099-01-01T00:00:00Z','2099-01-01T00:00:05Z')").unwrap();
    let run = || {
        Command::new(BIN)
            .args(["bridge", "reconcile"])
            .arg(&root)
            .output()
            .unwrap()
    };
    assert!(!run().status.success());
    let command = r#"{"type":"cron_executed","ts":"2099-01-01T00:00:01Z","meta":{"task_name":"report","exit_code":0}}"#;
    let follow = r#"{"type":"cron_executed","ts":"2099-01-01T00:00:04Z","meta":{"task_name":"report","status":"completed"}}"#;
    let f = log.join("2099-01-01.jsonl");
    fs::write(&f, format!("{command}\n{follow}\n")).unwrap();
    let result = run();
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["matched_with_followup"],
        1
    );
    fs::write(&f, format!("{command}\n{command}\n")).unwrap();
    assert!(!run().status.success());
}

#[test]
fn native_dispatch_executes_once_without_original_shell() -> anyhow::Result<()> {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{io::Write, os::unix::fs::OpenOptionsExt, process::Stdio};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let profile = root.join("animas/runner");
    let ledger = root.join("run/cron-v2");
    fs::create_dir_all(&profile)?;
    fs::create_dir_all(ledger.join("native"))?;
    fs::write(profile.join("status.json"), r#"{"model":"test"}"#)?;
    fs::write(
        profile.join("cron.md"),
        "## probe\nschedule: * * * * *\ntype: command\ncommand: exit 77\n",
    )?;
    let bridge = |action: &str| {
        let mut cmd = Command::new(BIN);
        cmd.args(["bridge", action]).arg(&root);
        cmd
    };
    let plan: Value = serde_json::from_slice(&bridge("plan").output()?.stdout)?;
    let id = plan[0]["digest"].as_str().unwrap();
    fs::write(ledger.join("approved"), id)?;
    let write = |p: std::path::PathBuf, text: &str| {
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(p)?
            .write_all(text.as_bytes())
    };
    let data = json!({"digest":id,"tool":"freshness","args":[],"config":{"directory":profile}})
        .to_string();
    write(ledger.join("native").join(format!("{id}.json")), &data)?;
    write(
        ledger.join("native.allow"),
        &format!("{id} {:x}", Sha256::digest(&data)),
    )?;
    let mut child = bridge("claim")
        .arg("runner")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(
        br#"{"name":"probe","schedule":"* * * * *","type":"command","command":"exit 77"}"#,
    )?;
    let claim = String::from_utf8(child.wait_with_output()?.stdout)?;
    let exec = || bridge("exec").args(["runner", claim.trim()]).output();
    let out = exec()?;
    assert!(out.status.success(), "{:?}", out);
    assert!(out.stdout.starts_with(b"MONITOR_STALE"));
    assert!(!exec()?.status.success());
    Ok(())
}
