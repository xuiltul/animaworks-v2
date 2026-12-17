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

#[test]
fn stdio_task_access_is_bound_to_the_launching_profile() -> anyhow::Result<()> {
    use serde_json::json;
    use std::{io::Write, process::Stdio};
    let t = tempfile::tempdir()?;
    let root = t.path().canonicalize()?;
    let dir = root.join("animas/runner");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("status.json"), r#"{"model":"test"}"#)?;
    fs::create_dir(root.join("shared"))?;
    let db = Connection::open(root.join("shared/taskboard.sqlite3"))?;
    db.execute_batch(include_str!("fixtures/taskboard.sql"))?;
    db.execute_batch(
        r#"INSERT INTO tasks(anima,task_id,entry_json) VALUES
 ('runner','one','{"task_id":"one","status":"pending","summary":"ready"}'),
 ('another','two','{"task_id":"two","status":"pending","summary":"other"}')"#,
    )?;
    let mut cmd = Command::new(BIN)
        .arg("mcp")
        .arg(&dir)
        .arg("read")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = cmd.stdin.take().unwrap();
    for v in [
        json!({"id":1,"method":"initialize"}),
        json!({"method":"notifications/initialized"}),
        json!({"id":2,"method":"tools/list"}),
        json!({"id":3,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}),
        json!({"id":4,"method":"tools/call","params":{"name":"update_task","arguments":{"task_id":"one","summary":"bad","status":"pending"}}}),
    ] {
        writeln!(input, "{v}")?
    }
    drop(input);
    let out = cmd.wait_with_output()?;
    assert!(out.status.success());
    let msgs = out
        .stdout
        .split(|b| *b == b'\n')
        .filter(|row| !row.is_empty())
        .map(serde_json::from_slice::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[1]["result"]["tools"].as_array().unwrap().len(), 2);
    let page: Value =
        serde_json::from_str(msgs[2]["result"]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(page["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(page["tasks"][0]["summary"], "ready");
    assert_eq!(msgs[3]["result"]["isError"], true);
    Ok(())
}

#[test]
fn observe_ignores_followup_and_detects_duplicate_and_changed_command() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path().join("animas/runner");
    fs::create_dir_all(p.join("activity_log")).unwrap();
    fs::write(p.join("status.json"), r#"{"model":"test"}"#).unwrap();
    fs::write(
        p.join("cron.md"),
        "## task\nschedule: * * * * *\ntype: command\ncommand: private-script\n",
    )
    .unwrap();
    let run = || {
        let r = Command::new(BIN)
            .args(["bridge", "observations"])
            .arg(root.path())
            .output()
            .unwrap();
        assert!(r.status.success());
        assert!(!String::from_utf8_lossy(&r.stdout).contains("private"));
        serde_json::from_slice::<Value>(&r.stdout).unwrap()[0].clone()
    };
    let first = run();
    assert_eq!(first["runs"], 0);
    let mut files = std::collections::BTreeMap::new();
    for offset in [0, 1] {
        let t = chrono::DateTime::parse_from_rfc3339(first["start"].as_str().unwrap()).unwrap()
            + chrono::Duration::minutes(offset);
        let f = p
            .join("activity_log")
            .join(format!("{}.jsonl", t.format("%F")));
        let data = files.entry(f).or_insert(String::new());
        for meta in [
            serde_json::json!({"task_name":"task","status":"completed"}),
            serde_json::json!({"task_name":"task","command":"private-script","exit_code":0}),
            serde_json::json!({"task_name":"task","command":"private-script","exit_code":2}),
            serde_json::json!({"task_name":"task","command":"old"}),
        ] {
            data.push_str(&format!(
                "{}\n",
                serde_json::json!({"ts":t.to_rfc3339(),"type":"cron_executed","meta":meta})
            ));
        }
    }
    for (file, data) in files {
        fs::write(file, data).unwrap()
    }
    let v = run();
    assert_eq!(v["runs"], 2);
    assert_eq!(v["exit_zero"], 1);
    assert_eq!(v["changed"], 1);
    assert_eq!(v["review"], "pending");
    assert!(!root.path().join("run").exists())
}
