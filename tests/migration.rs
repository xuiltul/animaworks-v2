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
