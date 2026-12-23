//! Tests for dispatch update_task/persist_task_update and permission classification.
use super::tests_support::*;
use crate::rt::board::dispatch::{is_task_permission_error, persist_task_update, update_task};
use crate::rt::board::queue::TaskQueueManager;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

struct DispatchFixture {
    root: PathBuf,
    _tmp: TempDir,
    manager: TaskQueueManager,
}

fn dispatch_fixture() -> Result<DispatchFixture> {
    let Fixture {
        root,
        _tmp,
        board,
        clock: _,
    } = fixture()?;
    let manager = TaskQueueManager::with_board(root.join("animas").join("alpha"), board);
    Ok(DispatchFixture {
        root,
        _tmp,
        manager,
    })
}

#[test]
fn dispatch_update_task_validation_meta_resume_and_notices() -> Result<()> {
    let f = dispatch_fixture()?;
    let m = &f.manager;
    let mut p1 = input_payload("work1");
    p1.insert("reply_to".into(), json!({"name": "beta"}));
    m.submit(&p1, "human", None, false)?;
    assert_err_contains(
        update_task(m, "work1", None, None, None, false, None, None),
        "status is required unless scope_note is provided",
    );
    assert_err_contains(
        update_task(
            m,
            "work1",
            Some("in_progress"),
            None,
            None,
            false,
            None,
            None,
        ),
        "status 'in_progress' is written only by the running TaskExec",
    );
    assert_err_contains(
        update_task(m, "work1", Some("failed"), None, None, false, None, None),
        "Status 'failed' was retired",
    );
    assert_err_contains(
        update_task(m, "work1", Some("nope"), None, None, false, None, None),
        "Invalid task update status: nope",
    );
    assert_err_contains(
        update_task(m, "work1", Some("done"), None, None, true, None, None),
        "resume requires status='pending'",
    );
    assert_err_contains(
        update_task(
            m,
            "work1",
            Some("done"),
            None,
            None,
            false,
            Some(&json!({"kind": "time"})),
            None,
        ),
        "waiting_for is only valid together with status='pending'",
    );

    let done = update_task(
        m,
        "work1",
        Some("done"),
        Some("ignored"),
        Some("fixed it"),
        false,
        None,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected done"))?;
    assert_eq!(done.status, "done");
    assert_eq!(done.summary, "fixed it");
    assert_eq!(done.meta["completed_by"], json!("agent_declaration"));
    assert_eq!(done.meta["declared_at"], json!(NOW));
    assert_eq!(done.meta["result_note"], json!("fixed it"));

    m.submit(&input_payload("work2"), "human", None, false)?;
    let noted = update_task(
        m,
        "work2",
        None,
        None,
        None,
        false,
        None,
        Some("  narrow scope  "),
    )?
    .ok_or_else(|| anyhow::anyhow!("expected noted"))?;
    assert_eq!(noted.meta["scope_notes"][0]["note"], json!("narrow scope"));
    assert_eq!(noted.meta["scope_notes"][0]["at"], json!(NOW));
    let noted_again = update_task(m, "work2", None, None, None, false, None, Some("second"))?
        .ok_or_else(|| anyhow::anyhow!("expected update"))?;
    assert_eq!(
        noted_again.meta["scope_notes"].as_array().map(Vec::len),
        Some(2)
    );
    assert_err_contains(
        update_task(m, "work2", None, None, None, false, None, Some("   ")),
        "scope_note must be a non-empty string",
    );
    let renamed = update_task(
        m,
        "work2",
        Some("pending"),
        Some("renamed"),
        None,
        false,
        None,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected rename"))?;
    assert_eq!(renamed.summary, "renamed");
    assert!(
        update_task(
            m,
            "ghost",
            Some("pending"),
            Some("x"),
            None,
            false,
            None,
            None
        )?
        .is_none()
    );

    // Alias conflict for owner updates; cancellation is allowed.
    m.store.alias("alpha", "alias-x", "beta", "b1")?;
    assert_err_contains(
        m.update_meta("alias-x", &Map::new(), None),
        "Task is owned by beta",
    );

    m.submit(&input_payload("work3"), "human", None, false)?;
    let waiting = update_task(
        m,
        "work3",
        Some("pending"),
        None,
        None,
        false,
        Some(&json!({"kind": "task", "ref": "work2"})),
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected wait"))?;
    assert_eq!(
        waiting.meta["waiting_for"],
        json!({"kind": "task", "ref": "work2"})
    );

    m.submit(&input_payload("work4"), "human", None, false)?;
    update_task(
        m,
        "work4",
        Some("done"),
        None,
        Some("closed"),
        false,
        None,
        None,
    )?;
    let resumed = update_task(
        m,
        "work4",
        Some("pending"),
        None,
        None,
        true,
        Some(&json!({"kind": "time", "until": "2026-01-03T00:00:00+09:00"})),
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected resume"))?;
    assert_eq!(resumed.status, "pending");
    assert_eq!(
        resumed.meta["waiting_for"],
        json!({"kind": "time", "until": "2026-01-03T00:00:00+09:00"})
    );
    assert!(m.store.get_input("alpha", "work4")?.is_some());

    // Cancellation queues the owner notice with owner/task target.
    let mut cancel_payload = input_payload("cancel1");
    cancel_payload.insert("relay_chain".into(), json!(["gamma"]));
    m.submit(&cancel_payload, "anima", None, false)?;
    let cancelled = update_task(
        m,
        "cancel1",
        Some("cancelled"),
        None,
        Some("stop now"),
        false,
        None,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected cancel"))?;
    assert_eq!(cancelled.status, "cancelled");
    let notice_path = f
        .root
        .join("shared")
        .join("task_notices")
        .join("alpha__gamma.jsonl");
    let notice_text = fs::read_to_string(&notice_path)?;
    let record: Value = serde_json::from_str(notice_text.trim())?;
    assert_eq!(record["action"], json!("cancel"));
    assert_eq!(record["target"], json!("alpha/cancel1"));
    let expected_detail = crate::rt::assets::t(
        "task_update.cancelled_by_owner",
        &[("owner", "alpha"), ("reason", "stop now")],
    );
    assert_eq!(record["detail"], json!(expected_detail));

    // A viewer cancelling an owned task resolves the alias and notifies the owner.
    let beta = TaskQueueManager::new(f.root.join("animas").join("beta"), false)?;
    beta.submit(&input_payload("bwork"), "human", None, false)?;
    beta.store.alias("alpha", "alias-cancel", "beta", "bwork")?;
    let alias_cancel = update_task(
        m,
        "alias-cancel",
        Some("cancelled"),
        None,
        Some("withdraw"),
        false,
        None,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected alias cancel"))?;
    assert_eq!(alias_cancel.status, "cancelled");
    let requester_notice = f
        .root
        .join("shared")
        .join("task_notices")
        .join("alpha__beta.jsonl");
    let record: Value = serde_json::from_str(fs::read_to_string(&requester_notice)?.trim())?;
    assert_eq!(record["action"], json!("cancel"));
    assert_eq!(record["target"], json!("bwork"));
    let requester_detail = crate::rt::assets::t(
        "task_update.cancelled_by_requester",
        &[("requester", "alpha"), ("reason", "withdraw")],
    );
    assert_eq!(record["detail"], json!(requester_detail));
    Ok(())
}

#[test]
fn dispatch_persist_direct_and_permission_classification() -> Result<()> {
    let f = dispatch_fixture()?;
    let m = &f.manager;
    m.submit(&input_payload("direct1"), "human", None, false)?;
    let mut meta = Map::new();
    meta.insert("k".into(), json!("v"));
    let entry = persist_task_update(
        m,
        "direct1",
        Some("pending"),
        Some("direct summary"),
        false,
        Some(&meta),
        None,
        None,
    )?
    .ok_or_else(|| anyhow::anyhow!("expected entry"))?;
    assert_eq!(entry.meta["k"], json!("v"));
    assert_eq!(entry.summary, "direct summary");
    assert!(
        persist_task_update(m, "direct1", None, None, false, None, None, Some("note"))?.is_some()
    );

    assert!(is_task_permission_error(&anyhow::Error::from(
        std::io::Error::from_raw_os_error(13)
    )));
    assert!(is_task_permission_error(&anyhow::Error::from(
        std::io::Error::from_raw_os_error(1)
    )));
    assert!(is_task_permission_error(&anyhow::Error::from(
        std::io::Error::from_raw_os_error(30)
    )));
    assert!(!is_task_permission_error(&anyhow::Error::from(
        std::io::Error::from_raw_os_error(2)
    )));
    assert!(!is_task_permission_error(&anyhow::anyhow!(
        "database is locked"
    )));

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("perm.sqlite3");
    let conn = rusqlite::Connection::open(&path)?;
    conn.execute("CREATE TABLE t (v INTEGER)", [])?;
    drop(conn);
    let ro =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let ro_err = ro
        .execute("INSERT INTO t(v) VALUES(1)", [])
        .map_err(anyhow::Error::from)
        .expect_err("read-only insert fails");
    assert!(is_task_permission_error(&ro_err));

    let locks = rusqlite::Connection::open(&path)?;
    locks.execute_batch("PRAGMA busy_timeout=0; BEGIN IMMEDIATE;")?;
    locks.execute("INSERT INTO t(v) VALUES(2)", [])?;
    let busy = rusqlite::Connection::open(&path)?;
    let busy_err = busy
        .execute("INSERT INTO t(v) VALUES(3)", [])
        .map_err(anyhow::Error::from)
        .expect_err("locked insert fails");
    assert!(!is_task_permission_error(&busy_err));
    locks.execute_batch("ROLLBACK;")?;
    Ok(())
}
