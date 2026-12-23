//! Tests for notices, wake callbacks, direct wait helpers, and attempt identity.
use super::tests_support::*;
use crate::rt::board::claim::{identity_liveness, process_identity};
use crate::rt::board::delegation::alias_in_conn;
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::notices::{format_digest, queue_task_notice};
use crate::rt::board::store::AttemptIdentity;
use crate::rt::board::waits::{satisfy_task_waits, wake_if_ref_ended_conn, wake_waiter_conn};
use crate::rt::board::wake::{WakeFn, register_wake, request_wake, unregister_wake};
use anyhow::Result;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn notices_queue_exact_jsonl_locking_and_digest() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let shared = tmp.path().join("shared");
    fs::create_dir_all(&shared)?;
    assert_eq!(
        queue_task_notice(
            &shared,
            "alpha",
            "beta",
            "tid",
            "cancel",
            "detail\n with  spaces",
            Some("owner"),
            NOW,
        ),
        None
    );
    let path = shared.join("task_notices").join("alpha__beta.jsonl");
    let expected = concat!(
        r#"{"ts": "2026-01-02T03:04:05+09:00", "actor": "alpha", "to": "beta", "target": "owner/tid", "action": "cancel", "detail": "detail\n with  spaces"}"#,
        "\n"
    );
    assert_eq!(fs::read_to_string(&path)?, expected);
    assert!(shared.join("task_notices").join(".lock").exists());
    assert!(
        shared
            .join("task_notices")
            .join("alpha__beta.jsonl.lock")
            .exists()
    );

    assert_eq!(
        queue_task_notice(&shared, "alpha", "beta", "tid", "note", "second", None, NOW),
        None
    );
    let lines = fs::read_to_string(&path)?;
    let lines: Vec<&str> = lines.lines().collect();
    assert_eq!(lines.len(), 2);
    let second: Value = serde_json::from_str(lines[1])?;
    assert_eq!(second["target"], json!("tid"));
    assert_eq!(second["action"], json!("note"));

    // A file occupying the notices directory path makes queueing fail gracefully.
    let bad_tmp = tempfile::tempdir()?;
    let bad_shared = bad_tmp.path().join("shared");
    fs::create_dir_all(&bad_shared)?;
    fs::write(bad_shared.join("task_notices"), "not a dir")?;
    let warning = queue_task_notice(
        &bad_shared,
        "alpha",
        "beta",
        "tid",
        "note",
        "detail",
        None,
        NOW,
    )
    .expect("warning expected");
    assert!(warning.starts_with("task changed, but notification to beta could not be queued: "));

    let header = format_digest("alpha", &[]);
    assert_eq!(header, "alpha changed 0 task(s) on the board:");

    let long_detail = "word ".repeat(50);
    let mut records: Vec<Value> = (0..32)
        .map(|i| {
            json!({
                "ts": NOW,
                "actor": "alpha",
                "to": "beta",
                "target": format!("alpha/t{i}"),
                "action": "done",
                "detail": if i == 0 { long_detail.clone() } else { "multi\n  space\t detail".to_string() },
            })
        })
        .collect();
    records.push(json!({"action": "note", "target": "alpha/extra"}));
    let digest = format_digest("alpha", &records);
    let lines: Vec<&str> = digest.lines().collect();
    assert_eq!(lines.len(), 1 + 30 + 1);
    assert_eq!(lines[0], "alpha changed 33 task(s) on the board:");
    let truncated: String = long_detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(140)
        .collect();
    assert_eq!(lines[1], format!("- done alpha/t0: {truncated}"));
    assert_eq!(lines[1].chars().count(), "- done alpha/t0: ".len() + 140);
    assert_eq!(lines[2], "- done alpha/t1: multi space detail");
    assert_eq!(lines[30], "- done alpha/t29: multi space detail");
    assert_eq!(lines[31], "- ... 3 more (animaworks-tool task show ID)");

    let small = format_digest("beta", &[records[0].clone(), records[32].clone()]);
    assert_eq!(small.lines().count(), 3);
    assert_eq!(
        small.lines().next(),
        Some("beta changed 2 task(s) on the board:")
    );
    assert_eq!(small.lines().nth(2), Some("- note alpha/extra: "));
    Ok(())
}

#[test]
fn wake_registry_register_replace_unregister_and_panics() -> Result<()> {
    static COUNTER_A: AtomicUsize = AtomicUsize::new(0);
    static COUNTER_B: AtomicUsize = AtomicUsize::new(0);
    let key = "wake_test_replace";

    let cb_a: WakeFn = Arc::new(|| {
        COUNTER_A.fetch_add(1, Ordering::SeqCst);
    });
    let cb_b: WakeFn = Arc::new(|| {
        COUNTER_B.fetch_add(1, Ordering::SeqCst);
    });
    assert!(!request_wake(key));
    register_wake(key, cb_a.clone());
    assert!(request_wake(key));
    assert_eq!(COUNTER_A.load(Ordering::SeqCst), 1);
    register_wake(key, cb_b.clone());
    assert!(request_wake(key));
    assert_eq!(COUNTER_A.load(Ordering::SeqCst), 1);
    assert_eq!(COUNTER_B.load(Ordering::SeqCst), 1);
    // Stale callback does not unregister the replacement.
    unregister_wake(key, Some(&cb_a));
    assert!(request_wake(key));
    assert_eq!(COUNTER_B.load(Ordering::SeqCst), 2);
    unregister_wake(key, Some(&cb_b));
    assert!(!request_wake(key));

    register_wake(key, cb_b.clone());
    unregister_wake(key, None);
    assert!(!request_wake(key));

    let panic_key = "wake_test_panic";
    let panic_cb: WakeFn = Arc::new(|| panic!("wake exploded"));
    register_wake(panic_key, panic_cb.clone());
    assert!(request_wake(panic_key));
    unregister_wake(panic_key, Some(&panic_cb));
    assert!(!request_wake(panic_key));
    Ok(())
}

#[test]
fn direct_wait_helpers_identity_alias_conn_and_from_event() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "ref")?;
    submit(b, "alpha", "wait-row")?;
    submit(b, "alpha", "wait-sat")?;
    submit(b, "alpha", "ref-sat")?;
    submit(b, "alpha", "wait-ended")?;
    submit(b, "alpha", "ref-ended")?;

    b.set_waiting_for("alpha", "wait-row", &json!({"kind": "task", "ref": "ref"}))?;
    let rows = b.waiting_rows("alpha")?;
    assert_eq!(rows.len(), 1);
    let row = rows[0].clone();
    let woke = b.with_write(|db, logs| wake_waiter_conn(db, b, &row, logs))?;
    assert!(woke);
    assert!(
        b.get("alpha", "wait-row", false)?
            .expect("wait-row")
            .meta
            .get("waiting_for")
            .is_none()
    );

    b.set_waiting_for(
        "alpha",
        "wait-sat",
        &json!({"kind": "task", "ref": "ref-sat"}),
    )?;
    let woken = b.with_write(|db, logs| satisfy_task_waits(db, b, "alpha", "ref-sat", logs))?;
    assert_eq!(woken, 1);
    assert!(b.waiting_rows("alpha")?.is_empty());

    b.set_waiting_for(
        "alpha",
        "wait-ended",
        &json!({"kind": "task", "ref": "ref-ended"}),
    )?;
    assert!(
        !b.with_write(|db, logs| { wake_if_ref_ended_conn(db, b, "alpha", "wait-ended", logs) })?
    );
    let mut ref_entry = b.get("alpha", "ref-ended", false)?.expect("ref-ended");
    ref_entry.status = "done".into();
    let ref_json = ref_entry.to_json()?;
    assert!(b.with_write(|db, logs| {
        db.execute(
            "UPDATE tasks SET entry_json=? WHERE anima=? AND task_id=?",
            rusqlite::params![ref_json, "alpha", "ref-ended"],
        )?;
        wake_if_ref_ended_conn(db, b, "alpha", "wait-ended", logs)
    })?);
    assert!(
        b.get("alpha", "wait-ended", false)?
            .expect("wait-ended")
            .meta
            .get("waiting_for")
            .is_none()
    );

    b.with_write(|db, _logs| alias_in_conn(db, "beta", "a1", "alpha", "ref"))?;
    b.with_write(|db, _logs| alias_in_conn(db, "beta", "a1", "alpha", "ref"))?;
    assert_err_contains(
        b.with_write(|db, _logs| alias_in_conn(db, "beta", "a1", "alpha", "wait-row")),
        "Task alias already names another task",
    );

    let identity = AttemptIdentity {
        anima: "alpha".into(),
        task_id: "ref".into(),
        token: "tok".into(),
    };
    assert_eq!(
        AttemptIdentity::from_json_value(&json!({
            "anima": "alpha",
            "task_id": "ref",
            "token": "tok",
        }))?,
        identity
    );
    assert_err_contains(
        AttemptIdentity::from_json_value(&json!({"anima": "alpha"})),
        "Invalid task execution identity",
    );
    assert_err_contains(
        AttemptIdentity::from_json_value(&json!(42)),
        "Invalid task execution identity",
    );
    b.set_attempt_identity(Some(identity.clone()));
    assert_eq!(b.current_attempt_identity()?, Some(identity));
    b.set_attempt_identity(None);
    assert_eq!(b.current_attempt_identity()?, None);

    let event = json!({
        "task_id": "evt",
        "status": "pending",
        "custom_field": {"keep": true},
        "_event": "update",
    });
    let entry = TaskEntry::from_event(event.as_object().expect("object"))?;
    assert_eq!(entry.task_id, "evt");
    assert_eq!(entry.status, "pending");
    assert_eq!(entry.assignee, "");
    assert_eq!(entry.extra["custom_field"]["keep"], json!(true));
    assert!(!entry.extra.contains_key("_event"));
    Ok(())
}

#[test]
fn process_identity_and_liveness_helpers() -> Result<()> {
    let current = process_identity();
    let current_pid = std::process::id();
    assert_eq!(current["pid"], json!(current_pid));
    let start = current["process_start_time"]
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("missing process_start_time"))?;
    assert!(start > 1_000_000_000.0);
    assert_eq!(identity_liveness(&current), "live");

    let mut stale = current.clone();
    stale["process_start_time"] = json!(start - 5.0);
    assert_eq!(identity_liveness(&stale), "dead");

    let mut fallback = current.clone();
    fallback["pid"] = json!(999_999_999);
    fallback["task_pid"] = current["pid"].clone();
    assert_eq!(identity_liveness(&fallback), "live");

    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()?;
    let child_pid = child.id();
    child.wait()?;
    assert_eq!(
        identity_liveness(&json!({"pid": child_pid, "process_start_time": 1.0})),
        "dead"
    );
    assert_eq!(identity_liveness(&json!({"pid": current_pid})), "unknown");
    assert_eq!(
        identity_liveness(&json!({"pid": "abc", "process_start_time": 1.0})),
        "dead"
    );
    assert_eq!(
        identity_liveness(&json!({"process_start_time": 1.0})),
        "unknown"
    );
    Ok(())
}
