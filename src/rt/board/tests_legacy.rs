//! Legacy export/import and view tests for `rt::board`.
use super::tests_support::*;
use crate::rt::board::schema::connect;
use crate::rt::board::util::{json_compact, parse_json};
use crate::rt::board::view::{
    BoardColumn, dependencies_from_value, py_repr, readiness, status_to_column,
};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[test]
fn export_validates_errors_and_writes_descriptors() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    let alpha = f.root.join("animas/alpha");
    submit(b, "alpha", "run1")?;
    let token = claim_token(b, "alpha", "run1")?;
    assert_err_contains(
        b.export(&alpha, None, true),
        "Cannot export runnable descriptors while attempts are active",
    );
    assert!(b.finish(&token, "done", "completed", None, "", false)?);
    submit(b, "alpha", "run2")?;

    let pending = alpha.join("state/pending");
    fs::create_dir_all(&pending)?;
    fs::write(pending.join("stale"), "x")?;
    assert_err_contains(
        b.export(&alpha, None, true),
        "Export requires an empty pending directory",
    );
    fs::remove_file(pending.join("stale"))?;
    fs::remove_dir(&pending)?;
    fs::write(&pending, "file")?;
    assert_err_contains(
        b.export(&alpha, None, true),
        "Export requires an empty pending directory",
    );
    fs::remove_file(&pending)?;

    let exported = b.export(&alpha, None, true)?;
    assert_eq!(exported, 2);
    let queue = fs::read_to_string(alpha.join("state/task_queue.jsonl"))?;
    assert_eq!(queue.lines().count(), 2);
    let descriptor = fs::read_to_string(pending.join("run2.json"))?;
    assert!(descriptor.ends_with('\n'));
    assert!(descriptor.contains("run run2"));
    let inputs = fs::read_to_string(alpha.join("state/task_inputs_export.json"))?;
    let exported_inputs = parse_json(&inputs)?;
    assert_eq!(exported_inputs.as_array().map(Vec::len), Some(2));

    // Invalid descriptor filename task id.
    let f2 = fixture()?;
    submit(&f2.board, "alpha", "bad/id")?;
    let bad_dir = f2.root.join("animas/alpha");
    assert_err_contains(
        f2.board.export(&bad_dir, None, true),
        "Task ID cannot be used as a legacy descriptor filename",
    );
    Ok(())
}

#[test]
fn transfer_validation_error_branches() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    let transform = |_: &str, value: &Value| Ok::<Value, anyhow::Error>(value.clone());
    assert_err_contains(
        b.transfer_anima_tasks("alpha", "alpha", &HashMap::new(), transform),
        "Invalid task ownership transfer",
    );
    assert_err_contains(
        b.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([
                ("a".to_string(), "x".to_string()),
                ("b".to_string(), "x".to_string()),
            ]),
            transform,
        ),
        "Invalid task ownership transfer",
    );

    let f2 = fixture()?;
    submit(&f2.board, "alpha", "old")?;
    assert_err_contains(
        f2.board
            .transfer_anima_tasks("alpha", "beta", &HashMap::new(), transform),
        "Missing task ID mapping: old",
    );

    let f3 = fixture()?;
    submit(&f3.board, "alpha", "old")?;
    submit(&f3.board, "beta", "moved")?;
    assert_err_contains(
        f3.board.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([("old".to_string(), "moved".to_string())]),
            transform,
        ),
        "Conflicting canonical target task: moved",
    );

    let f4 = fixture()?;
    submit(&f4.board, "alpha", "old")?;
    let token = claim_token(&f4.board, "alpha", "old")?;
    assert_err_contains(
        f4.board.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([("old".to_string(), "moved".to_string())]),
            transform,
        ),
        "Cannot merge an owner with an active attempt",
    );
    assert!(
        f4.board
            .finish(&token, "done", "completed", None, "", false)?
    );

    // Inconsistent current_attempt without an active attempt row exercises row-level check.
    let f5 = fixture()?;
    submit(&f5.board, "alpha", "old")?;
    let conn = connect(&f5.board.db_path, false)?;
    conn.execute(
        "UPDATE tasks SET current_attempt='fake' WHERE anima='alpha' AND task_id='old'",
        [],
    )?;
    assert_err_contains(
        f5.board.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([("old".to_string(), "moved".to_string())]),
            transform,
        ),
        "Cannot merge a task with an active attempt: alpha/old",
    );

    let f6 = fixture()?;
    submit(&f6.board, "alpha", "old")?;
    f6.board.alias("beta", "clash", "beta", "other")?;
    f6.board.alias("alpha", "clash", "alpha", "old")?;
    assert_err_contains(
        f6.board.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([("old".to_string(), "moved".to_string())]),
            transform,
        ),
        "Conflicting target task alias: clash",
    );

    let f7 = fixture()?;
    submit(&f7.board, "beta", "mapped")?;
    f7.board.alias("alpha", "x", "alpha", "ghost")?;
    assert_err_contains(
        f7.board.transfer_anima_tasks(
            "alpha",
            "beta",
            &HashMap::from([("x".to_string(), "mapped".to_string())]),
            transform,
        ),
        "Task alias conflicts with target execution: mapped",
    );
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, json_compact(value)? + "\n")?;
    Ok(())
}

#[test]
fn legacy_import_queue_descriptor_report_and_idempotency() -> Result<()> {
    let f = fixture()?;
    let gamma = f.root.join("animas/gamma");
    let state = gamma.join("state");
    fs::create_dir_all(state.join("pending/backup"))?;
    let task_line = |id: &str, status: &str, summary: &str| {
        json!({
            "task_id": id,
            "ts": "2025-01-01T00:00:00+09:00",
            "source": "human",
            "original_instruction": "old",
            "assignee": "gamma",
            "status": status,
            "summary": summary,
            "relay_chain": [],
            "updated_at": "2025-01-01T00:00:00+09:00",
            "meta": {}
        })
    };
    let archive = format!(
        "{}\n{}\n",
        json_compact(&task_line("arch1", "done", "arch old"))?,
        json_compact(&json!({"_event":"update","task_id":"arch1","summary":"arch updated"}))?
    );
    let queue = format!(
        "{}\n{}\n{}\n{{\"type\":\"heartbeat\",\"status\":\"done\",\"id\":\"hb\",\"created_at\":\"2025-01-01T00:00:00+09:00\"}}\n{{bad\n",
        json_compact(&task_line("q1", "pending", "q old"))?,
        json_compact(
            &json!({"_event":"update","task_id":"q1","summary":"q updated","meta":{"phase":"x"}})
        )?,
        ""
    );
    fs::write(state.join("task_queue_archive.jsonl"), archive)?;
    fs::write(state.join("task_queue.jsonl"), queue)?;
    write_json(
        &state.join("pending/imp.json"),
        &json!({"task_type": "llm", "task_id": "new-desc", "description": "desc", "title": "title"}),
    )?;
    write_json(
        &state.join("pending/done.json"),
        &json!({"task_type": "llm", "task_id": "arch1", "description": "ignored"}),
    )?;
    write_json(
        &state.join("pending/backup/ignored.json"),
        &json!({"not": "a descriptor"}),
    )?;

    let report = f.board.import_legacy(&gamma)?;
    assert_eq!(report["tasks"], json!(3));
    assert_eq!(report["invalid_rows"], json!(1));
    assert_eq!(report["descriptors"], json!(1));
    assert_eq!(report["review_required"], json!(0));
    assert_eq!(report["instruction_reconciliations"], json!(0));
    assert_eq!(report["non_task_rows"], json!(1));
    assert_eq!(report["ignored_artifacts"], json!(1));
    assert_eq!(report["terminal_descriptors"], json!(1));

    let arch = f.board.get("gamma", "arch1", true)?.expect("archived task");
    assert_eq!(arch.summary, "arch updated");
    assert_eq!(arch.status, "done");
    assert!(
        f.board
            .history_rows(Some("gamma"), 10)?
            .iter()
            .any(|r| r["task_id"] == json!("arch1"))
    );
    let q1 = f.board.get("gamma", "q1", false)?.expect("queued task");
    assert_eq!(q1.summary, "q updated");
    assert_eq!(q1.meta["phase"], json!("x"));
    let desc = f
        .board
        .get("gamma", "new-desc", false)?
        .expect("descriptor task");
    assert_eq!(desc.original_instruction, "desc");
    assert_eq!(desc.summary, "title");
    assert_eq!(desc.meta["executor"], json!("taskexec"));
    assert!(desc.meta.get("migration_review").is_none());
    let input = f.board.get_input("gamma", "new-desc")?.expect("input");
    assert_eq!(input["task_id"], json!("new-desc"));
    assert!(input.get("_legacy_ready").is_none());
    assert_eq!(
        f.board
            .pending("gamma")?
            .iter()
            .filter(|p| p["task_id"] == json!("new-desc"))
            .count(),
        1
    );

    let prior_report = report.clone();
    write_json(
        &state.join("pending/processing/new.json"),
        &json!({"task_type": "llm", "task_id": "later", "description": "later"}),
    )?;
    assert_eq!(f.board.import_legacy(&gamma)?, prior_report);
    Ok(())
}

#[test]
fn legacy_import_conflicting_descriptors_and_nonready_review() -> Result<()> {
    let f = fixture()?;
    let gamma = f.root.join("animas/gamma");
    write_json(
        &gamma.join("state/pending/a.json"),
        &json!({"task_type": "llm", "task_id": "dup", "description": "one"}),
    )?;
    write_json(
        &gamma.join("state/pending/suppressed/a.json"),
        &json!({"task_type": "llm", "task_id": "dup", "description": "two"}),
    )?;
    assert_err_contains(
        f.board.import_legacy(&gamma),
        "Resolve conflicting legacy task descriptors before migration: dup",
    );

    let f2 = fixture()?;
    let gamma2 = f2.root.join("animas/gamma");
    write_json(
        &gamma2.join("state/pending/a.json"),
        &json!({"task_type": "command", "task_id": "dup", "description": "same", "title": "t"}),
    )?;
    write_json(
        &gamma2.join("state/pending/suppressed/a.json"),
        &json!({"task_type": "command", "task_id": "dup", "description": "same", "title": "t"}),
    )?;
    let report = f2.board.import_legacy(&gamma2)?;
    assert_eq!(report["review_required"], json!(1));
    let task = f2.board.get("gamma", "dup", false)?.expect("task");
    assert_eq!(task.meta["executor"], json!("command"));
    assert_eq!(task.meta["migration_review"], json!(true));
    assert_eq!(
        task.meta["migration_review_reason"],
        json!("legacy_nonready_descriptor")
    );
    let wake = f2.board.wakeups("gamma")?;
    assert!(
        wake.iter()
            .any(|w| w["attempt_token"] == json!("migration-dup"))
    );
    assert_eq!(f2.board.pending("gamma")?.len(), 0);
    Ok(())
}

#[test]
fn legacy_import_processing_lease_branches() -> Result<()> {
    let f = fixture()?;
    let gamma = f.root.join("animas/gamma");
    let descriptor = gamma.join("state/pending/processing/run.json");
    write_json(
        &descriptor,
        &json!({"task_type": "llm", "task_id": "run-1", "description": "run"}),
    )?;
    assert_err_contains(
        f.board.import_legacy(&gamma),
        "Resolve missing or malformed legacy lease before migration: run.json",
    );
    fs::write(
        gamma.join("state/pending/processing/run.json.lease"),
        "not-json",
    )?;
    assert_err_contains(
        f.board.import_legacy(&gamma),
        "Resolve missing or malformed legacy lease before migration: run.json",
    );

    // Dead pid: import succeeds and flags the non-ready processing descriptor.
    let mut child = std::process::Command::new("true").spawn()?;
    let dead_pid = child.id();
    child.wait()?;
    let dead_lease = json!({
        "schema_version": 1,
        "pid": dead_pid,
        "anima": "gamma",
        "leased_at": 1.0,
        "task_id": "run-1"
    });
    write_json(
        &gamma.join("state/pending/processing/run.json.lease"),
        &dead_lease,
    )?;
    let report = f.board.import_legacy(&gamma)?;
    assert_eq!(report["descriptors"], json!(1));
    let task = f.board.get("gamma", "run-1", false)?.expect("task");
    assert_eq!(task.meta["migration_review"], json!(true));
    assert_eq!(
        task.meta["migration_review_reason"],
        json!("legacy_nonready_descriptor")
    );
    assert_eq!(f.board.pending("gamma")?.len(), 0);

    // Malformed lease object (missing required fields) is also classified dead.
    let f2 = fixture()?;
    let gamma2 = f2.root.join("animas/gamma");
    write_json(
        &gamma2.join("state/pending/processing/run.json"),
        &json!({"task_type": "llm", "task_id": "run-2", "description": "run"}),
    )?;
    write_json(
        &gamma2.join("state/pending/processing/run.json.lease"),
        &json!({"pid": 1, "anima": "gamma"}),
    )?;
    assert_eq!(f2.board.import_legacy(&gamma2)?["descriptors"], json!(1));

    // Live pid whose command line is a v1 runner for this anima. (Using the test's own pid
    // only worked where `ps` is unavailable, e.g. inside a sandbox: with `ps` the command line
    // is the test binary, which v1 classifies as not a runner, i.e. dead.)
    let mut runner = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 30; :", "core.runtime.runner", "gamma"])
        .spawn()?;
    let f3 = fixture()?;
    let gamma3 = f3.root.join("animas/gamma");
    write_json(
        &gamma3.join("state/pending/processing/run.json"),
        &json!({"task_type": "llm", "task_id": "run-3", "description": "run"}),
    )?;
    write_json(
        &gamma3.join("state/pending/processing/run.json.lease"),
        &json!({
            "schema_version": 1,
            "pid": runner.id(),
            "anima": "gamma",
            "leased_at": 1.0,
            "task_id": "run-3"
        }),
    )?;
    let result = f3.board.import_legacy(&gamma3);
    let _ = runner.kill();
    let _ = runner.wait();
    assert_err_contains(
        result,
        "Drain active legacy task before migration: run.json",
    );
    Ok(())
}

#[test]
fn view_helpers_and_board_views_filter_sort_summarize() -> Result<()> {
    assert_eq!(status_to_column("pending", false), BoardColumn::Todo);
    assert_eq!(status_to_column("pending", true), BoardColumn::Waiting);
    assert_eq!(status_to_column("in_progress", false), BoardColumn::Running);
    assert_eq!(status_to_column("done", false), BoardColumn::Done);
    assert_eq!(
        py_repr(&json!({"a": [1, "x"], "b": true})),
        "{'a': [1, 'x'], 'b': True}"
    );
    assert_eq!(dependencies_from_value(None)?, Vec::<String>::new());
    assert_eq!(
        dependencies_from_value(Some(&json!(null)))?,
        Vec::<String>::new()
    );
    assert_eq!(
        dependencies_from_value(Some(&json!("")))?,
        Vec::<String>::new()
    );
    assert_eq!(
        dependencies_from_value(Some(&json!(["a", 2])))?,
        vec!["a".to_string(), "2".to_string()]
    );
    assert_eq!(
        dependencies_from_value(Some(&json!(r#"["x"]"#)))?,
        vec!["x".to_string()]
    );
    assert_eq!(
        readiness(&json!({"waiting": true})),
        Some("delegated".into())
    );
    assert_eq!(
        readiness(&json!({"status": "delegated"})),
        Some("delegated".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "meta": {"waiting_for": {"kind": "message"}}})),
        Some("message".into())
    );
    assert_eq!(
        readiness(
            &json!({"status": "pending", "wake_kind": "time", "executable": true, "meta": {"waiting_for": {"kind": "time"}}})
        ),
        Some("automatic".into())
    );
    assert_eq!(
        readiness(
            &json!({"status": "pending", "wake_kind": "time", "executable": false, "meta": {"waiting_for": {"kind": "time"}}})
        ),
        Some("blocked".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "meta": {"waiting_for": {"kind": "external"}}})),
        Some("external".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "blocked_by": ["a"], "ready": false})),
        Some("blocked".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "blocked_by": ["a"], "ready": true})),
        Some("automatic".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "executable": false})),
        Some("backlog".into())
    );
    assert_eq!(
        readiness(&json!({"status": "pending", "executable": true, "ready": true})),
        Some("ready".into())
    );
    assert_eq!(readiness(&json!({"status": "in_progress"})), None);

    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "dep")?;
    let mut payload = input_payload("child");
    payload.insert("depends_on".into(), json!(["dep"]));
    b.submit(
        "alpha",
        entry("child", "pending", Map::new()),
        &payload,
        false,
    )?;
    assert_eq!(b.board_rows(Some("alpha"), None, false)?.len(), 2);
    let rows = b.list_board(Some("alpha"), None, false, 0, Some("child"))?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].task_id, "child");
    assert_eq!(rows[0].column, BoardColumn::Waiting);
    assert_eq!(rows[0].readiness.as_deref(), Some("automatic"));
    assert_eq!(rows[0].blocked_by, vec!["dep".to_string()]);
    let all = b.list_board(None, None, true, 0, None)?;
    assert!(all.iter().any(|r| r.task_id == "dep"));
    let summary = b.summarize_board(&["alpha".to_string()])?;
    assert_eq!(summary["pending"], json!(2));
    assert_eq!(summary["total_active"], json!(2));
    assert_eq!(summary["blocked"], json!(0));
    assert_eq!(summary["automatic"], json!(1));
    assert_eq!(summary["ready"], json!(1));
    assert!(dependencies_from_value(Some(&json!({"dep": 1}))).is_ok());
    Ok(())
}
