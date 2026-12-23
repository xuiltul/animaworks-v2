//! Tests for the tool/executor-facing queue and dispatch facade.
use super::tests_support::*;
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::queue::{TaskListRevision, TaskQueueManager, normalize_task_queue_fields};
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_iso_offset;
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct FacadeFixture {
    root: PathBuf,
    _tmp: TempDir,
    manager: TaskQueueManager,
    clock: Arc<Mutex<DateTime<FixedOffset>>>,
}

fn facade_fixture() -> Result<FacadeFixture> {
    let Fixture {
        root,
        _tmp,
        board,
        clock,
    } = fixture()?;
    let manager = TaskQueueManager::with_board(root.join("animas").join("alpha"), board);
    Ok(FacadeFixture {
        root,
        _tmp,
        manager,
        clock,
    })
}

fn set_clock(clock: &Arc<Mutex<DateTime<FixedOffset>>>, iso: &str) -> Result<()> {
    let value = parse_iso_offset(iso).ok_or_else(|| anyhow::anyhow!("bad clock {iso}"))?;
    *clock.lock().expect("clock") = value;
    Ok(())
}

fn task_entry(id: &str, status: &str, source: &str, summary: &str) -> TaskEntry {
    TaskEntry {
        task_id: id.to_string(),
        ts: NOW.to_string(),
        source: source.to_string(),
        original_instruction: format!("do {id}"),
        assignee: "alpha".to_string(),
        status: status.to_string(),
        summary: summary.to_string(),
        relay_chain: Vec::new(),
        updated_at: NOW.to_string(),
        meta: Map::new(),
        extra: Map::new(),
    }
}

#[test]
fn normalize_queue_fields_and_manager_constructors_paths() -> Result<()> {
    assert_eq!(
        normalize_task_queue_fields(&json!("do it"), &json!("alpha"), None)?,
        ("do it".into(), "alpha".into(), "do it".into())
    );
    let long = "あ".repeat(150);
    let normalized =
        normalize_task_queue_fields(&json!(long), &json!("alpha"), Some(&json!("short")))?;
    assert_eq!(normalized.2, "short");
    let long_default =
        normalize_task_queue_fields(&json!(long), &json!("alpha"), Some(&json!(null)))?;
    assert_eq!(long_default.2.chars().count(), 100);
    assert_err_contains(
        normalize_task_queue_fields(&json!(""), &json!("alpha"), None),
        "original_instruction is required",
    );
    assert_err_contains(
        normalize_task_queue_fields(&json!(1), &json!("alpha"), None),
        "original_instruction is required",
    );
    assert_err_contains(
        normalize_task_queue_fields(&json!("x"), &json!(""), None),
        "assignee is required",
    );
    assert_err_contains(
        normalize_task_queue_fields(&json!("x"), &json!("alpha"), Some(&json!(5))),
        "summary must be a string",
    );

    let tmp = tempfile::tempdir()?;
    let anima = tmp.path().join("animas").join("alpha");
    let manager = TaskQueueManager::new(&anima, false)?;
    assert_eq!(manager.anima_dir, anima);
    assert_eq!(
        manager.queue_path(),
        anima.join("state").join("task_queue.jsonl")
    );
    assert_eq!(
        manager.archive_path(),
        anima.join("state").join("task_queue_archive.jsonl")
    );
    let db_path = tmp.path().join("shared").join("taskboard.sqlite3");
    assert_eq!(manager.store.database_path(), db_path);
    assert!(manager.store.has_database());
    let read_only = TaskQueueManager::new(&anima, true)?;
    assert!(read_only.store.has_database());
    let opened = Board::open_anima_with(&anima, true)?;
    assert_eq!(opened.database_path(), db_path);
    Ok(())
}

#[test]
fn queue_add_load_update_aliases_and_compact() -> Result<()> {
    let f = facade_fixture()?;
    let m = &f.manager;
    assert_err_contains(
        m.add_task("robot", "do", "alpha", "sum", None, None, None, "pending"),
        "Invalid source: 'robot' (must be 'human' or 'anima')",
    );
    assert_err_contains(
        m.add_task("human", "do", "alpha", "sum", None, None, None, "done"),
        "Invalid status: 'done' (must be 'pending' or 'in_progress')",
    );

    let mut meta = Map::new();
    meta.insert("k".into(), json!(1));
    let relay = vec!["beta".to_string()];
    let auto = m.add_task(
        "anima",
        "auto task",
        "alpha",
        "auto summary",
        Some(&relay),
        None,
        Some(&meta),
        "pending",
    )?;
    assert_eq!(auto.task_id.len(), 12);
    assert_eq!(auto.ts, NOW);
    assert_eq!(auto.updated_at, NOW);
    assert_eq!(auto.relay_chain, relay);
    assert_eq!(auto.meta["k"], json!(1));
    let explicit = m.add_task(
        "human",
        "explicit",
        "alpha",
        "explicit summary",
        None,
        Some("t1"),
        None,
        "in_progress",
    )?;
    assert_eq!(explicit.task_id, "t1");
    assert_eq!(explicit.status, "in_progress");
    assert_eq!(m.get_task_by_id("missing")?, None);
    assert!(m.get_task_by_id("t1")?.is_some());
    assert_eq!(m.load_all(false)?.len(), 2);
    assert_eq!(m.load_active_tasks()?.len(), 2);
    assert_eq!(m.get_pending()?.len(), 2);
    assert_eq!(m.list_tasks(None)?.len(), 2);
    assert_eq!(m.list_tasks(Some(""))?.len(), 2);
    assert_eq!(m.list_tasks(Some("pending"))?.len(), 1);
    assert_eq!(m.list_tasks(Some("in_progress"))?.len(), 1);
    assert_eq!(m.get_delegated_tasks()?.len(), 0);

    assert!(m.update_status("t1", "not-a-status", None)?.is_none());
    assert_err_contains(
        m.update_status("t1", "blocked", None),
        "Status 'blocked' was retired: use 'cancelled' and message the requester with the reason.",
    );
    let mut patch = Map::new();
    patch.insert("a".into(), json!(2));
    patch.insert(
        "waiting_for".into(),
        json!({"kind": "message", "ref": "thread:abc"}),
    );
    let updated = m
        .update_meta("t1", &patch, Some("revised summary"))?
        .ok_or_else(|| anyhow::anyhow!("expected update"))?;
    assert_eq!(updated.summary, "revised summary");
    assert_eq!(updated.meta["a"], json!(2));
    assert!(updated.meta.get("waiting_for").is_none());
    let delegated = m
        .update_status("t1", "delegated", None)?
        .ok_or_else(|| anyhow::anyhow!("expected delegated"))?;
    assert_eq!(delegated.status, "delegated");
    assert!(delegated.meta.get("waiting_for").is_none());
    assert_eq!(m.list_tasks(Some("delegated"))?.len(), 1);
    assert_eq!(m.get_delegated_tasks()?.len(), 1);
    assert_eq!(m.get_pending()?.len(), 1);

    // Alias ownership checks use the manager's anima directory view.
    m.store.alias("beta", "alias-t1", "alpha", "t1")?;
    let beta = TaskQueueManager::new(f.root.join("animas").join("beta"), false)?;
    assert_err_contains(
        beta.assert_task_update_owner("alias-t1", "pending"),
        "Task is owned by alpha",
    );
    assert_eq!(
        beta.assert_task_update_owner("alias-t1", "cancelled")?,
        Some(("alpha".to_string(), "t1".to_string()))
    );
    assert_err_contains(
        beta.update_meta("alias-t1", &Map::new(), None),
        "Task is owned by alpha",
    );
    assert!(beta.update_status("alias-t1", "cancelled", None)?.is_some());

    let compacted = m.compact()?;
    assert_eq!(compacted, 1);
    assert_eq!(m.load_all(false)?.len(), 1);
    assert_eq!(m.load_all(true)?.len(), 2);
    assert!(m.get_task_by_id("t1")?.is_some());
    Ok(())
}

#[test]
fn queue_submit_metadata_unknown_fields_and_resume() -> Result<()> {
    let f = facade_fixture()?;
    let m = &f.manager;
    let mut payload = input_payload("s1");
    payload.insert("description".into(), json!("full description"));
    payload.insert("title".into(), json!("Title"));
    payload.insert("relay_chain".into(), json!(["beta", "gamma"]));
    payload.insert("extra_input".into(), json!({"keep": true}));
    let mut meta = Map::new();
    meta.insert("custom".into(), json!(7));
    let entry = m.submit(&payload, "human", Some(&meta), false)?;
    assert_eq!(entry.task_id, "s1");
    assert_eq!(entry.source, "human");
    assert_eq!(entry.original_instruction, "full description");
    assert_eq!(entry.summary, "Title");
    assert_eq!(
        entry.relay_chain,
        vec!["beta".to_string(), "gamma".to_string()]
    );
    assert_eq!(entry.meta["executor"], json!("taskexec"));
    assert_eq!(entry.meta["custom"], json!(7));
    let stored_input = m.store.get_input("alpha", "s1")?.expect("input");
    assert_eq!(stored_input["extra_input"]["keep"], json!(true));

    // Idempotent duplicate submit returns the published entry untouched.
    payload.insert("title".into(), json!("Changed title"));
    let duplicate = m.submit(&payload, "human", Some(&meta), false)?;
    assert_eq!(duplicate.summary, "Title");
    let resumed = m.submit(&payload, "human", Some(&meta), true)?;
    assert_eq!(resumed.summary, "Changed title");

    let mut minimal = Map::new();
    minimal.insert("task_id".into(), json!("s2"));
    let no_title = m.submit(&minimal, "anima", None, false)?;
    assert_eq!(no_title.summary, "s2");
    assert_eq!(no_title.original_instruction, "");
    assert!(no_title.relay_chain.is_empty());
    assert!(m.submit(&Map::new(), "human", None, false).is_err());

    let mut nulls = Map::new();
    nulls.insert("task_id".into(), json!("s3"));
    nulls.insert("title".into(), Value::Null);
    nulls.insert("description".into(), Value::Null);
    let null_entry = m.submit(&nulls, "human", None, false)?;
    assert_eq!(null_entry.summary, "None");
    assert_eq!(null_entry.original_instruction, "None");
    Ok(())
}

#[test]
fn queue_list_for_tool_snapshot_and_executability() -> Result<()> {
    let Fixture {
        root,
        _tmp,
        board,
        clock: _,
    } = fixture()?;
    let m = TaskQueueManager::with_board(root.join("animas").join("alpha"), board);
    m.submit(&input_payload("exec1"), "human", None, false)?;
    m.add_task(
        "human",
        "backlog",
        "alpha",
        "backlog task",
        None,
        Some("backlog1"),
        None,
        "pending",
    )?;

    let snap = m.list_for_tool(None, "sess1", None)?;
    assert!(snap.complete);
    assert_eq!(snap.entries.len(), 2);
    assert!(snap.entries.contains_key("exec1"));
    assert!(snap.entries.contains_key("backlog1"));
    assert!(snap.executable.contains("exec1"));
    assert!(!snap.executable.contains("backlog1"));
    let revision = snap.revision.clone().expect("revision");
    assert_eq!(revision.anima_dir, root.join("animas").join("alpha"));
    assert_eq!(revision.session, "sess1");
    assert!(revision.ino > 0);
    assert!(revision.size > 0);
    let revision_copy: TaskListRevision = revision.clone();
    assert_eq!(revision, revision_copy);

    // A valid complete snapshot is reused verbatim.
    let reused = m.list_for_tool(None, "sess1", Some(&snap))?;
    assert_eq!(reused.entries.len(), 2);
    assert_eq!(reused.revision, snap.revision);
    // Targeted IDs already present also reuse the previous snapshot.
    let ids = vec!["exec1".to_string()];
    let cached = m.list_for_tool(Some(&ids), "sess1", Some(&snap))?;
    assert_eq!(cached.entries.len(), 2);
    assert!(cached.complete);

    let mut items: Vec<Value> = snap
        .entries
        .values()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    items.push(json!({"task_id": "exec1", "status": "in_progress"}));
    items.push(json!({"task_id": "backlog1", "status": "in_progress"}));
    items.push(json!({"task_id": "exec1", "status": "delegated"}));
    items.push(json!({"task_id": "exec1", "status": "done"}));
    items.push(json!("not-an-object"));
    snap.mark_executability(&mut items);
    let find = |id: &str, status: &str| {
        items
            .iter()
            .find(|item| {
                item.get("task_id").and_then(Value::as_str) == Some(id)
                    && item.get("status").and_then(Value::as_str) == Some(status)
            })
            .cloned()
            .expect("item")
    };
    assert_eq!(find("exec1", "pending")["executable"], json!(true));
    assert!(find("exec1", "pending").get("executable_note").is_none());
    assert_eq!(find("backlog1", "pending")["executable"], json!(false));
    assert_eq!(
        find("backlog1", "pending")["executable_note"],
        json!(
            "This is a backlog task without execution input. Submit it once when ready to execute."
        )
    );
    assert_eq!(find("exec1", "in_progress")["executable"], json!(true));
    assert_eq!(find("backlog1", "in_progress")["executable"], json!(false));
    assert!(find("exec1", "delegated").get("executable").is_none());
    assert!(find("exec1", "done").get("executable").is_none());

    // A targeted partial snapshot merges missing rows into the cached rows.
    let partial_ids = vec!["exec1".to_string()];
    let partial = m.list_for_tool(Some(&partial_ids), "sess2", None)?;
    assert!(!partial.complete);
    assert_eq!(partial.entries.len(), 1);
    let both_ids = vec!["exec1".to_string(), "backlog1".to_string()];
    let merged = m.list_for_tool(Some(&both_ids), "sess2", Some(&partial))?;
    assert!(!merged.complete);
    assert_eq!(merged.entries.len(), 2);

    // An empty session or a sidecar journal disables cache reuse.
    let no_session = m.list_for_tool(None, "", Some(&snap))?;
    assert!(no_session.revision.is_none());
    let journal = root.join("shared").join("taskboard.sqlite3-journal");
    fs::write(&journal, "x")?;
    let invalidated = m.list_for_tool(None, "sess1", Some(&snap))?;
    assert!(invalidated.revision.is_none());
    if journal.exists() {
        fs::remove_file(&journal)?;
    }

    // A write changes the revision and forces a fresh read.
    m.add_task(
        "human",
        "late",
        "alpha",
        "late task",
        None,
        Some("late1"),
        None,
        "pending",
    )?;
    let fresh = m.list_for_tool(None, "sess1", Some(&snap))?;
    assert!(fresh.entries.contains_key("late1"));
    assert!(fresh.revision.is_some());
    Ok(())
}

#[test]
fn queue_format_priming_elapsed_stale_budget_and_delegated() -> Result<()> {
    let f = facade_fixture()?;
    let m = &f.manager;
    m.add_task(
        "human",
        "do first",
        "alpha",
        "first",
        None,
        Some("human1"),
        None,
        "pending",
    )?;
    m.add_task(
        "anima",
        "do anima",
        "alpha",
        "anima task",
        None,
        Some("anima1"),
        None,
        "pending",
    )?;
    set_clock(&f.clock, "2026-01-02T03:05:05+09:00")?;
    let relay = vec!["beta".to_string(), "gamma".to_string()];
    m.add_task(
        "human",
        "do second",
        "alpha",
        "second",
        Some(&relay),
        Some("human2"),
        None,
        "pending",
    )?;
    let mut exec_meta = Map::new();
    exec_meta.insert("executor".into(), json!("taskexec"));
    m.add_task(
        "human",
        "run task",
        "alpha",
        "running",
        None,
        Some("running1"),
        Some(&exec_meta),
        "in_progress",
    )?;
    let mut wait_meta = Map::new();
    wait_meta.insert(
        "waiting_for".into(),
        json!({"kind": "message", "ref": "thread:1"}),
    );
    m.add_task(
        "human",
        "waiting",
        "alpha",
        "parked",
        None,
        Some("waiting1"),
        Some(&wait_meta),
        "pending",
    )?;

    set_clock(&f.clock, "2026-01-02T03:10:05+09:00")?;
    let text = m.format_for_priming(400, None)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[0],
        "- 📋 🔴 HIGH [human1] first (assignee: alpha) ⏱️ 6分経過"
    );
    assert_eq!(
        lines[1],
        "- 📋 🔴 HIGH [human2] second (assignee: alpha) chain: beta → gamma ⏱️ 5分経過"
    );
    assert_eq!(
        lines[2],
        "- 🔄 🔴 HIGH [running1] running (assignee: alpha) (auto: TaskExec) ⏱️ 5分経過"
    );
    assert_eq!(
        lines[3],
        "- 📋 ⚪ [anima1] anima task (assignee: alpha) ⏱️ 6分経過"
    );
    assert!(!text.contains("parked"));

    set_clock(&f.clock, "2026-01-02T03:39:05+09:00")?;
    let stale = m.format_for_priming(400, None)?;
    assert!(stale.contains("⏱️ 35分経過 ⚠️ STALE"));
    set_clock(&f.clock, "2026-01-02T04:34:05+09:00")?;
    assert!(
        m.format_for_priming(400, None)?
            .contains("⏱️ 1時間30分経過")
    );
    set_clock(&f.clock, "2026-01-02T05:04:05+09:00")?;
    assert!(m.format_for_priming(400, None)?.contains("⏱️ 2時間経過"));

    // Parsing failures and future timestamps produce no elapsed label.
    let mut invalid = task_entry("invalid1", "pending", "human", "invalid time");
    invalid.updated_at = "not-a-date".into();
    let mut future = task_entry("future1", "pending", "human", "future time");
    future.updated_at = "2026-01-02T06:00:00+09:00".into();
    let custom = vec![invalid, future];
    let custom_text = m.format_for_priming(400, Some(&custom))?;
    assert!(custom_text.contains("- 📋 🔴 HIGH [invalid1] invalid time (assignee: alpha)"));
    assert!(custom_text.contains("- 📋 🔴 HIGH [future1] future time (assignee: alpha)"));
    assert!(!custom_text.contains('⏱'));

    // Budget truncation stops before adding an over-long line.
    let first = task_entry("budget01", "pending", "human", "a");
    let second = task_entry("budget02", "pending", "human", &"long ".repeat(20));
    let budgeted = m.format_for_priming(20, Some(&[first.clone(), second]))?;
    assert_eq!(budgeted.lines().count(), 1);
    assert!(budgeted.contains("budget01"));
    assert_eq!(m.format_for_priming(1, Some(&[first]))?, "");

    // Delegated section formatting from explicit entries.
    let mut done = task_entry("delegated1", "delegated", "human", "ship it");
    done.meta.insert("delegated_to".into(), json!("beta"));
    done.meta.insert("delegated_status".into(), json!("done"));
    let mut cancelled = task_entry("delegated2", "delegated", "human", "drop it");
    cancelled.meta.insert("delegated_to".into(), json!("gamma"));
    cancelled
        .meta
        .insert("delegated_status".into(), json!("cancelled"));
    let mut unknown = task_entry("delegated3", "delegated", "human", "unknown target");
    unknown
        .meta
        .insert("delegated_status".into(), json!("working"));
    let mut future_del = task_entry("delegated4", "delegated", "human", "future route");
    future_del.updated_at = "2026-01-02T06:00:00+09:00".into();
    future_del.meta.insert("delegated_to".into(), json!("beta"));
    let mut fifth = task_entry("delegated5", "delegated", "human", "fifth");
    fifth.meta.insert("delegated_to".into(), json!("beta"));
    let mut sixth = task_entry("delegated6", "delegated", "human", "sixth");
    sixth.meta.insert("delegated_to".into(), json!("beta"));
    let delegated = vec![done, cancelled, unknown, future_del, fifth, sixth];
    let animas_dir = f.root.join("animas");
    let delegated_text = m.format_delegated_for_priming(&animas_dir, 400, Some(&delegated))?;
    let delegated_lines: Vec<&str> = delegated_text.lines().collect();
    assert_eq!(delegated_lines.len(), 5);
    assert_eq!(
        delegated_lines[0],
        "- 📌 [delegate] ship it → beta (beta: done ✅) ⏱️ 2時間経過"
    );
    assert_eq!(
        delegated_lines[1],
        "- 📌 [delegate] drop it → gamma (gamma: cancelled 🚫) ⏱️ 2時間経過"
    );
    assert_eq!(
        delegated_lines[2],
        "- 📌 [delegate] unknown target → 不明 (不明: working ⏳) ⏱️ 2時間経過"
    );
    assert!(delegated_lines[3].starts_with("- 📌 [delegate] future route → beta (beta: ? ⏳) "));
    assert!(delegated_lines[3].ends_with(' '));
    assert!(!delegated_text.contains("sixth"));
    assert_eq!(
        m.format_delegated_for_priming(&animas_dir, 20, Some(&delegated))?,
        ""
    );
    assert_eq!(
        m.format_delegated_for_priming(&animas_dir, 400, Some(&[]))?,
        ""
    );

    // format_for_priming appends a delegated section within remaining budget.
    let mut delegated_entry = task_entry("deleg-p1", "delegated", "human", "delegated work");
    delegated_entry
        .meta
        .insert("delegated_to".into(), json!("beta"));
    let mixed = vec![
        task_entry("active1", "pending", "human", "active work"),
        delegated_entry,
    ];
    let mixed_text = m.format_for_priming(400, Some(&mixed))?;
    assert!(mixed_text.contains("active work"));
    assert!(mixed_text.contains("- 📌 [deleg-p1] delegated work → beta (beta: ? ⏳)"));
    assert_eq!(m.format_for_priming(1, Some(&mixed))?, "");

    // The None path reads delegated rows from the store.
    set_clock(&f.clock, "2026-01-02T03:04:05+09:00")?;
    m.add_task(
        "human",
        "deleg db",
        "alpha",
        "db delegated",
        None,
        Some("delegdb1"),
        None,
        "pending",
    )?;
    m.update_status("delegdb1", "delegated", None)?;
    let mut dm = Map::new();
    dm.insert("delegated_to".into(), json!("gamma"));
    m.update_meta("delegdb1", &dm, None)?;
    assert!(m.format_for_priming(400, None)?.contains("db delegated"));
    Ok(())
}
