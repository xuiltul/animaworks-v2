//! Focused unit and error-path tests for `rt::board` (facade, legacy, and
//! golden differential tests live in `tests_facade.rs`, `tests_legacy.rs`,
//! `tests_golden.rs`).
use super::tests_support::*;
use crate::rt::board::activity::{ActivityEvent, event_line, log, py_dumps_spaced};
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::schema::{connect, ensure_task_store_schema, leave_wal_mode};
use crate::rt::board::store::{AttemptIdentity, Board, task_database_path};
use crate::rt::board::util::{
    format_iso_local, format_iso_utc, json_compact, parse_iso_offset, parse_iso_utc, parse_json,
    py_str, py_truthy, row_to_value, sql_value_to_json,
};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn util_helpers_match_v1_shapes() -> Result<()> {
    let value = json!({"b": 1, "a": [2, "日本"]});
    assert_eq!(json_compact(&value)?, r#"{"b":1,"a":[2,"日本"]}"#);
    assert!(py_truthy(&json!("x")));
    assert!(!py_truthy(&json!("")));
    assert!(!py_truthy(&json!(0)));
    assert!(!py_truthy(&json!([])));
    assert!(!py_truthy(&json!({})));
    assert_eq!(py_str(&json!(null)), "None");
    assert_eq!(py_str(&json!(true)), "True");
    assert_eq!(py_str(&json!(42)), "42");
    assert_eq!(py_str(&json!("x")), "x");

    let z = parse_iso_offset("2026-01-02T03:04:05Z").expect("Z timestamp");
    assert_eq!(z.offset().local_minus_utc(), 0);
    assert_eq!(z.to_rfc3339(), "2026-01-02T03:04:05+00:00");
    let compact = parse_iso_offset("2026-01-02T03:04:05+0900").expect("compact offset");
    assert_eq!(compact.offset().local_minus_utc(), 9 * 3600);
    let naive = parse_iso_offset("2026-01-02 03:04:05").expect("naive timestamp");
    assert_eq!(naive.to_rfc3339(), "2026-01-02T03:04:05+00:00");
    let date = parse_iso_offset("2026-01-02").expect("date");
    assert_eq!(date.to_rfc3339(), "2026-01-02T00:00:00+00:00");
    assert!(parse_iso_offset("not-a-date").is_none());
    assert_eq!(
        parse_iso_utc("2026-01-02T03:04:05+09:00")
            .expect("utc")
            .to_rfc3339(),
        "2026-01-01T18:04:05+00:00"
    );
    assert_eq!(format_iso_local(&compact), "2026-01-02T03:04:05+09:00");
    let with_micros = parse_iso_offset("2026-01-02T03:04:05.123+09:00")
        .expect("micros")
        .with_timezone(&chrono::Utc);
    assert_eq!(
        format_iso_utc(&with_micros),
        "2026-01-01T18:04:05.123000+00:00"
    );

    let conn = Connection::open_in_memory()?;
    let row = conn.query_row(
        "SELECT 1 AS a, 'x' AS b, NULL AS c, X'0102' AS d",
        [],
        row_to_value,
    )?;
    assert_eq!(row, json!({"a": 1, "b": "x", "c": null, "d": "blob:2"}));
    assert_eq!(
        sql_value_to_json(rusqlite::types::Value::Integer(2)),
        json!(2)
    );
    assert_eq!(
        sql_value_to_json(rusqlite::types::Value::Real(1.5)),
        json!(1.5)
    );
    assert_eq!(
        sql_value_to_json(rusqlite::types::Value::Text("t".into())),
        json!("t")
    );
    assert_eq!(
        sql_value_to_json(rusqlite::types::Value::Blob(vec![1, 2, 3])),
        json!("blob:3")
    );
    assert_eq!(sql_value_to_json(rusqlite::types::Value::Null), Value::Null);
    assert_eq!(parse_json(r#"{"ok":true}"#)?, json!({"ok": true}));
    assert!(parse_json("{bad").is_err());
    let identity =
        AttemptIdentity::from_json_value(&json!({"anima":"a","task_id":"t","token":"x"}))?;
    assert_eq!(
        identity,
        AttemptIdentity {
            anima: "a".into(),
            task_id: "t".into(),
            token: "x".into()
        }
    );
    assert!(
        AttemptIdentity::from_json_value(&json!({"anima":"","task_id":"t","token":"x"})).is_err()
    );
    assert!(AttemptIdentity::from_json_value(&json!([])).is_err());
    Ok(())
}

#[test]
fn entry_roundtrip_preserves_unknown_fields_and_visibility() -> Result<()> {
    let raw = r#"{"task_id":"t1","ts":"2025-01-01T00:00:00+09:00","source":"human","original_instruction":"go","assignee":"alpha","status":"pending","summary":"s","relay_chain":["a"],"updated_at":"2025-01-01T00:00:00+09:00","meta":{"k":1},"unknown_top":{"nested":[1,2]},"legacy_flag":true}"#;
    let parsed = TaskEntry::from_json(raw)?;
    assert_eq!(parsed.extra.get("legacy_flag"), Some(&json!(true)));
    let serialized = parsed.to_json()?;
    let roundtrip: Value = parse_json(&serialized)?;
    assert_eq!(roundtrip["unknown_top"], json!({"nested": [1, 2]}));
    assert_eq!(roundtrip["legacy_flag"], json!(true));
    assert_eq!(roundtrip["meta"], json!({"k": 1}));

    let event = json!({"_event": "update", "task_id": "t1", "status": "pending", "unknown": 1});
    let from_event = TaskEntry::from_event(event.as_object().expect("object"))?;
    assert_eq!(from_event.task_id, "t1");
    assert_eq!(from_event.extra.get("unknown"), Some(&json!(1)));
    assert!(from_event.extra.get("_event").is_none());

    let own = parsed.clone().visible("alpha", "alpha", "t1");
    assert_eq!(own.task_id, "t1");
    assert!(own.meta.get("delegated_to").is_none());
    let foreign = parsed.visible("beta", "alpha", "alias1");
    assert_eq!(foreign.task_id, "alias1");
    assert_eq!(foreign.meta["delegated_to"], json!("alpha"));
    assert_eq!(foreign.meta["delegated_task_id"], json!("t1"));
    assert_eq!(foreign.meta["delegated_status"], json!("pending"));

    let defaults: TaskEntry = serde_json::from_str("{}")?;
    assert_eq!(defaults.task_id, "");
    assert!(defaults.meta.is_empty());
    Ok(())
}

#[test]
fn activity_serialization_and_log_match_v1_format() -> Result<()> {
    assert_eq!(
        py_dumps_spaced(&json!({"a": [1, true, null, "日本"], "b": {"x": 1.5}}))?,
        r#"{"a": [1, true, null, "日本"], "b": {"x": 1.5}}"#
    );
    let event = ActivityEvent {
        type_: "task_wait_resumed".into(),
        content: "line\n".into(),
        summary: "成".into(),
        from_person: "alice".into(),
        to_person: "bob".into(),
        channel: "c".into(),
        tool: "t".into(),
        via: "v".into(),
        meta: vec![
            ("task_id".into(), json!("t1")),
            ("waiting_for".into(), json!({"kind": "task", "ref": "x"})),
        ],
        origin: "o".into(),
        origin_chain: vec!["a".into(), "b".into()],
        ctx: "task:t1".into(),
    };
    let line = event_line("2026-01-02T03:04:05+09:00", &event)?;
    assert_eq!(
        line,
        r#"{"ts": "2026-01-02T03:04:05+09:00", "type": "task_wait_resumed", "content": "line\n", "summary": "成", "channel": "c", "tool": "t", "via": "v", "meta": {"task_id": "t1", "waiting_for": {"kind": "task", "ref": "x"}}, "origin": "o", "origin_chain": ["a", "b"], "ctx": "task:t1", "from": "alice", "to": "bob"}"#
    );
    assert_eq!(event_line("", &ActivityEvent::default())?, "{}");

    let tmp = tempfile::tempdir()?;
    let anima_dir = tmp.path().join("animas").join("alpha");
    let simple = ActivityEvent {
        type_: "task_wait_resumed".into(),
        summary: "resumed".into(),
        ..Default::default()
    };
    log(&anima_dir, "2026-01-02T03:04:05+09:00", &simple)?;
    log(&anima_dir, "2026-01-02T03:05:00+09:00", &simple)?;
    let log_path = anima_dir.join("activity_log").join("2026-01-02.jsonl");
    let text = fs::read_to_string(&log_path)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(
        lines[0].starts_with(r#"{"ts": "2026-01-02T03:04:05+09:00", "type": "task_wait_resumed""#)
    );
    assert!(text.ends_with('\n'));
    assert!(
        anima_dir
            .join("activity_log")
            .join("2026-01-02.jsonl.lock")
            .exists()
    );
    assert_eq!(fs::metadata(&log_path)?.permissions().mode() & 0o777, 0o644);
    Ok(())
}

#[test]
fn schema_missing_read_only_and_backup_semantics() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir_all(root.join("shared"))?;
    let db_path = root.join("shared").join("taskboard.sqlite3");
    assert!(connect(&db_path, true).is_err());
    assert!(!connect(&db_path, false).is_err());
    fs::remove_file(&db_path)?;

    let ro = Board::open_read_only(root)?;
    assert!(!ro.has_database());
    assert!(ro.read("alpha", false)?.is_empty());
    assert!(ro.get("alpha", "t1", false)?.is_none());
    assert!(ro.alias_target("alpha", "a")?.is_none());
    assert!(
        ro.active_delegation_key("alpha", "beta", "s", "v1")?
            .is_none()
    );
    assert!(ro.pending("alpha")?.is_empty());
    assert!(ro.get_input("alpha", "t1")?.is_none());
    assert!(ro.get_lease("alpha", "t1")?.is_none());
    assert!(ro.active_attempts("alpha")?.is_empty());
    assert!(ro.wakeups("alpha")?.is_empty());
    assert!(ro.waiting_rows("alpha")?.is_empty());
    assert!(
        ro.wait_candidates("task", &HashSet::new(), None)?
            .is_empty()
    );
    assert!(ro.board_rows(None, None, true)?.is_empty());
    assert!(ro.history_rows(None, 5)?.is_empty());
    assert!(ro.reference_records("alpha")?.is_empty());
    assert_eq!(ro.satisfy_due_time_waits("alpha", None, None)?, 0);
    let status = ro.maintenance_status("alpha")?;
    assert_eq!(status["quiesced"], json!(false));
    assert_eq!(status["owned_tasks"], json!(0));
    let failed_backup = root.join("backup.sqlite3");
    assert_err_contains(ro.backup(&failed_backup), "not found");
    fs::remove_file(&failed_backup)?;

    let rw = Board::open(root)?;
    assert!(rw.has_database());
    let backup = root.join("backup.sqlite3");
    rw.backup(&backup)?;
    assert!(backup.is_file());
    assert!(rw.backup(&backup).is_err());
    ensure_task_store_schema(&db_path)?;
    let conn = connect(&db_path, false)?;
    leave_wal_mode(&conn)?;
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    assert_eq!(mode.to_lowercase(), "delete");
    Ok(())
}

#[test]
fn paths_and_open_constructors_resolve_like_v1() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let anima = root.join("animas").join("alpha");
    fs::create_dir_all(&anima)?;
    let canonical_root = fs::canonicalize(root)?;
    assert_eq!(
        task_database_path(&anima),
        canonical_root.join("shared").join("taskboard.sqlite3")
    );
    let messy = root.join("animas").join("..").join("animas").join("alpha");
    assert_eq!(task_database_path(&messy), task_database_path(&anima));
    let custom = root.join("custom").join("beta");
    fs::create_dir_all(&custom)?;
    assert_eq!(
        task_database_path(&custom),
        fs::canonicalize(root.join("custom"))?
            .join("shared")
            .join("taskboard.sqlite3")
    );
    assert_eq!(
        task_database_path(&root.join("not-created")),
        canonical_root.join("shared").join("taskboard.sqlite3")
    );

    let opened = Board::open_anima(&anima)?;
    assert_eq!(opened.db_path, task_database_path(&anima));
    assert!(opened.has_database());
    let opened_root = Board::open(root)?;
    assert_eq!(
        opened_root.db_path,
        root.join("shared").join("taskboard.sqlite3")
    );
    assert!(Board::open_path(root.join("shared").join("taskboard.sqlite3"))?.has_database());
    assert!(Board::open_read_only(root)?.has_database());
    Ok(())
}

#[test]
fn submit_read_resume_compact_and_status_paths() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "t1")?;
    assert!(!b.submit(
        "alpha",
        entry("t1", "pending", Map::new()),
        &input_payload("t1"),
        false
    )?);
    assert_err_contains(
        b.submit(
            "alpha",
            entry("t1", "pending", Map::new()),
            &input_payload("other"),
            false,
        ),
        "Task input ID differs from task entry ID",
    );

    let got = b.get("alpha", "t1", false)?.expect("task");
    assert_eq!(got.status, "pending");
    assert_eq!(got.task_id, "t1");
    assert!(b.read("alpha", false)?.contains_key("t1"));
    let ids = vec!["t1".to_string()];
    let (selected, executable) = b.read_selection("alpha", Some(&ids), false)?;
    assert!(selected.contains_key("t1"));
    assert!(executable.contains("t1"));
    let refs = b.reference_records("alpha")?;
    assert_eq!(refs["t1"]["entry"]["task_id"], json!("t1"));
    assert_eq!(refs["t1"]["input"]["task_id"], json!("t1"));
    let status = b.maintenance_status("alpha")?;
    assert_eq!(status["owned_tasks"], json!(1));
    assert_eq!(status["ready_tasks"], json!(1));
    assert_eq!(status["active_attempts"], json!(0));
    assert_eq!(status["quiesced"], json!(false));
    assert_eq!(status["invalid_import_rows"], json!(0));

    // Backlog entry has no input; resume requires saved input.
    let mut backlog_event = input_payload("backlog");
    backlog_event.insert("status".into(), json!("pending"));
    backlog_event.insert("ts".into(), json!(NOW));
    backlog_event.insert("source".into(), json!("human"));
    backlog_event.insert("original_instruction".into(), json!("old"));
    backlog_event.insert("assignee".into(), json!("alpha"));
    backlog_event.insert("summary".into(), json!("old"));
    backlog_event.insert("relay_chain".into(), json!([]));
    backlog_event.insert("updated_at".into(), json!(NOW));
    backlog_event.insert("meta".into(), json!({}));
    backlog_event.remove("instruction");
    b.apply("alpha", &backlog_event)?;
    assert_err_contains(b.resume("alpha", "backlog"), "no saved execution input");
    assert_err_contains(b.resume("alpha", "missing"), "Task not found");

    let token = claim_token(b, "alpha", "t1")?;
    assert_eq!(token.len(), 32);
    assert_err_contains(b.resume("alpha", "t1"), "Cannot resume an active attempt");
    assert!(b.finish(&token, "done", "completed", Some("finished"), "", false)?);
    assert!(!b.finish(&token, "done", "completed", None, "", false)?);
    assert_err_contains(
        b.finish(&token, "bogus", "completed", None, "", false),
        "Invalid attempt outcome",
    );
    assert_err_contains(
        b.submit(
            "alpha",
            entry("t1", "pending", Map::new()),
            &input_payload("t1"),
            true,
        ),
        "terminal task cannot be resumed",
    );
    let reopened = b.resume("alpha", "t1")?;
    assert_eq!(reopened.status, "pending");
    assert_eq!(reopened.updated_at, NOW);
    let token = claim_token(b, "alpha", "t1")?;
    assert!(b.finish(&token, "done", "completed", Some("finished"), "", false)?);

    assert_eq!(b.compact("alpha")?, 1);
    let active = b.read("alpha", false)?;
    assert!(!active.contains_key("t1"));
    assert!(active.contains_key("backlog"));
    assert_eq!(
        b.get("alpha", "t1", true)?.expect("archived").status,
        "done"
    );
    let (arch_entries, _) = b.read_selection("alpha", None, true)?;
    assert!(arch_entries.contains_key("t1"));
    let history = b.history_rows(Some("alpha"), 10)?;
    assert_eq!(history.len(), 1);

    b.pause_claims("alpha", true)?;
    assert_eq!(b.maintenance_status("alpha")?["quiesced"], json!(true));
    b.pause_claims("alpha", false)?;
    assert_eq!(b.maintenance_status("alpha")?["quiesced"], json!(false));
    Ok(())
}

#[test]
fn apply_update_preserves_unknown_fields_and_delegation_alias_paths() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "t1")?;
    // Inject an unknown top-level field and unknown input field directly.
    let conn = connect(&b.db_path, false)?;
    let raw: String = conn.query_row(
        "SELECT entry_json FROM tasks WHERE anima='alpha' AND task_id='t1'",
        [],
        |row| row.get(0),
    )?;
    let mut entry_value = parse_json(&raw)?;
    entry_value["custom_top"] = json!({"keep": true});
    conn.execute(
        "UPDATE tasks SET entry_json=? WHERE anima='alpha' AND task_id='t1'",
        [json_compact(&entry_value)?],
    )?;
    let mut update = Map::new();
    update.insert("_event".into(), json!("update"));
    update.insert("task_id".into(), json!("t1"));
    update.insert("summary".into(), json!("updated"));
    update.insert("meta".into(), json!({"patch": 2}));
    let updated = b.apply("alpha", &update)?.expect("updated entry");
    assert_eq!(updated.summary, "updated");
    assert_eq!(updated.meta["patch"], json!(2));
    assert_eq!(updated.extra["custom_top"], json!({"keep": true}));
    assert!(b.apply("alpha", &update)?.is_some()); // update existing
    let mut missing_update = update.clone();
    missing_update.insert("task_id".into(), json!("missing"));
    assert!(b.apply("alpha", &missing_update)?.is_none());

    let mut cancel = Map::new();
    cancel.insert("_event".into(), json!("update"));
    cancel.insert("task_id".into(), json!("t1"));
    cancel.insert("status".into(), json!("cancelled"));
    assert_eq!(
        b.apply("alpha", &cancel)?.expect("cancelled").status,
        "cancelled"
    );
    let mut reopen = cancel.clone();
    reopen.insert("status".into(), json!("pending"));
    assert!(b.apply("alpha", &reopen)?.is_some());
    let mut done_again = Map::new();
    done_again.insert("_event".into(), json!("update"));
    done_again.insert("task_id".into(), json!("t1"));
    done_again.insert("status".into(), json!("done"));
    // Setting done after manually reopening a previously cancelled row removes it from active views.
    let done_entry = b.apply("alpha", &done_again)?;
    assert!(done_entry.is_some());

    // Delegation creation via apply with delegated_to/delegated_task_id inserts alias row.
    let mut delegated = entry("parent", "delegated", {
        let mut meta = Map::new();
        meta.insert("delegated_to".into(), json!("beta"));
        meta.insert("delegated_task_id".into(), json!("child"));
        meta
    });
    delegated.assignee = "alpha".into();
    let mut delegation_event = Map::new();
    delegation_event.insert("task_id".into(), json!("parent"));
    delegation_event.insert("status".into(), json!("delegated"));
    delegation_event.insert("ts".into(), json!(NOW));
    delegation_event.insert("source".into(), json!("human"));
    delegation_event.insert("original_instruction".into(), json!("go"));
    delegation_event.insert("assignee".into(), json!("alpha"));
    delegation_event.insert("summary".into(), json!("parent"));
    delegation_event.insert("relay_chain".into(), json!([]));
    delegation_event.insert("updated_at".into(), json!(NOW));
    delegation_event.insert(
        "meta".into(),
        json!({"delegated_to": "beta", "delegated_task_id": "child"}),
    );
    assert!(b.apply("alpha", &delegation_event)?.is_none());
    assert_eq!(
        b.alias_target("alpha", "parent")?,
        Some(("beta".to_string(), "child".to_string()))
    );
    assert!(b.get("alpha", "parent", false)?.is_none());
    let mut child_entry = entry("child", "pending", Map::new());
    child_entry.assignee = "beta".into();
    assert!(b.submit("beta", child_entry, &input_payload("child"), false)?);
    let aliased = b
        .get("alpha", "parent", false)?
        .expect("delegated child view");
    assert_eq!(aliased.task_id, "parent");
    assert_eq!(aliased.status, "delegated");

    b.alias("gamma", "alias-x", "alpha", "t1")?;
    b.alias("gamma", "alias-x", "alpha", "t1")?;
    assert_err_contains(
        b.alias("gamma", "alias-x", "alpha", "other"),
        "Task alias already names another task",
    );

    submit(b, "alpha", "deleg-key")?;
    b.remember_delegation_key("alpha", "beta", "subject", "v1", "alpha", "deleg-key")?;
    assert_eq!(
        b.active_delegation_key("alpha", "beta", "subject", "v1")?,
        Some(("deleg-key".to_string(), "pending".to_string()))
    );
    b.remember_delegation_key("alpha", "beta", "subject", "v1", "alpha", "missing")?;
    assert_eq!(
        b.active_delegation_key("alpha", "beta", "subject", "v1")?,
        None
    );
    b.remember_delegation_key("alpha", "beta", "subject", "v1", "alpha", "t1")?;
    assert_eq!(
        b.active_delegation_key("alpha", "beta", "subject", "v1")?,
        None
    );
    Ok(())
}

#[test]
fn raw_unknown_json_is_preserved_on_row_rewrites() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    let conn = connect(&b.db_path, false)?;
    let raw_entry = json!({
        "task_id": "raw1",
        "ts": NOW,
        "source": "human",
        "original_instruction": "raw",
        "assignee": "alpha",
        "status": "pending",
        "summary": "raw",
        "relay_chain": [],
        "updated_at": NOW,
        "meta": {"old": 1},
        "unknown_top": {"a": [1, 2]},
        "legacy_flag": true
    });
    let raw_input = json!({
        "task_id": "raw1",
        "instruction": "raw input",
        "unknown_input": {"keep": "yes"}
    });
    conn.execute(
        "INSERT INTO tasks(anima,task_id,entry_json,input_json,ready,archived) VALUES('alpha','raw1',?,?,1,0)",
        [json_compact(&raw_entry)?, json_compact(&raw_input)?],
    )?;
    let identity = json!({"anima": "alpha", "task_id": "raw1"});
    let claimed = b.claim("alpha", "raw1", &identity, 1)?.expect("claim");
    let token = claimed["_attempt_token"]
        .as_str()
        .expect("token")
        .to_string();
    assert_eq!(claimed["unknown_input"], json!({"keep": "yes"}));
    assert!(b.finish(&token, "pending", "partial", None, "", true)?);
    let entry_after: String = conn.query_row(
        "SELECT entry_json FROM tasks WHERE anima='alpha' AND task_id='raw1'",
        [],
        |row| row.get(0),
    )?;
    let input_after: String = conn.query_row(
        "SELECT input_json FROM tasks WHERE anima='alpha' AND task_id='raw1'",
        [],
        |row| row.get(0),
    )?;
    let entry_value: Value = parse_json(&entry_after)?;
    let input_value: Value = parse_json(&input_after)?;
    assert_eq!(entry_value["unknown_top"], json!({"a": [1, 2]}));
    assert_eq!(entry_value["legacy_flag"], json!(true));
    assert_eq!(entry_value["meta"]["old"], json!(1));
    assert_eq!(input_value["unknown_input"], json!({"keep": "yes"}));
    assert!(input_value.get("_attempt_token").is_none());
    assert_eq!(claimed["_attempt_token"], json!(token));
    Ok(())
}

#[test]
fn claim_pause_identity_wakeups_and_lease_paths() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "t1")?;
    submit(b, "alpha", "t2")?;
    let identity = json!({"anima": "alpha", "task_id": "t1"});
    b.pause_claims("alpha", true)?;
    assert!(b.claim("alpha", "t1", &identity, 1)?.is_none());
    b.pause_claims("alpha", false)?;
    let claimed = b
        .claim("alpha", "t1", &identity, 1)?
        .expect("claim succeeds");
    let token = claimed["_attempt_token"]
        .as_str()
        .expect("token")
        .to_string();
    assert_eq!(claimed["_attempt_number"], json!(1));
    assert_eq!(claimed["instruction"], json!("run t1"));
    assert!(b.claim("alpha", "t1", &identity, 1)?.is_none());
    assert!(
        b.claim(
            "alpha",
            "t2",
            &json!({"anima": "alpha", "task_id": "t2"}),
            1
        )?
        .is_none()
    );

    let input = b.get_input("alpha", "t1")?.expect("input");
    assert!(input.get("_attempt_token").is_none());
    assert_eq!(input["instruction"], json!("run t1"));
    b.set_identity(
        &token,
        &Map::from_iter([("helper".to_string(), json!("h1"))]),
    )?;
    let attempt = &b.active_attempts("alpha")?[0];
    let stored: Value = parse_json(attempt["identity_json"].as_str().expect("identity"))?;
    assert_eq!(stored["helper"], json!("h1"));
    assert!(!b.set_identity("missing-token", &Map::new())?);
    b.update_attempt_meta(&token, &Map::from_iter([("phase".to_string(), json!("x"))]))?;
    assert_eq!(
        b.get("alpha", "t1", false)?.expect("task").meta["phase"],
        json!("x")
    );
    assert!(!b.update_attempt_meta("missing-token", &Map::new())?);

    assert!(b.finish(&token, "pending", "partial", Some("paused"), "", true)?);
    let wake = b.wakeups("alpha")?;
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0]["attempt_token"], json!(token));
    b.acknowledge_wakeup("alpha", &token)?;
    assert!(b.wakeups("alpha")?.is_empty());

    assert_err_contains(
        b.acquire_lease("alpha", "t1", "h", 0),
        "Lease TTL must be positive",
    );
    let lease = b
        .acquire_lease("alpha", "t1", "holder-a", 30)?
        .expect("lease");
    assert_eq!(lease["holder"], json!("holder-a"));
    assert!(b.acquire_lease("alpha", "t1", "holder-b", 30)?.is_none());
    assert_eq!(
        b.get_lease("alpha", "t1")?.expect("lease")["holder"],
        json!("holder-a")
    );
    assert!(!b.release_lease("alpha", "t1", "holder-b")?);
    assert!(b.release_lease("alpha", "t1", "holder-a")?);
    assert!(b.get_lease("alpha", "t1")?.is_none());
    let expired = b
        .acquire_lease("alpha", "t1", "holder-a", 30)?
        .expect("lease");
    *f.clock.lock().expect("clock") = parse_iso_offset("2026-01-02T03:05:00+09:00").expect("clock");
    assert!(b.get_lease("alpha", "t1")?.is_none());
    let replaced = b
        .acquire_lease("alpha", "t1", "holder-b", 30)?
        .expect("replaced");
    assert_eq!(replaced["holder"], json!("holder-b"));
    assert!(expired["expires_at"] != replaced["expires_at"]);
    Ok(())
}
