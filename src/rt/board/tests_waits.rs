//! Wait normalization, wait satisfaction, result refs, and readiness tests.
use super::tests_support::*;
use crate::rt::board::schema::connect;
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_iso_utc;
use crate::rt::board::view::require_task_store_ready;
use crate::rt::board::waits::{
    github_wait_key, is_wakeable, log_wait_resume, normalize_waiting_for, waiting_label,
    waiting_target,
};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;

#[test]
fn wait_helpers_normalize_labels_and_predicates() -> Result<()> {
    assert_eq!(
        normalize_waiting_for(&json!({"kind": "task", "ref": " task-b "}), Some("pending"))?,
        json!({"kind": "task", "ref": "task-b"})
    );
    assert_eq!(
        normalize_waiting_for(
            &json!({"kind": "time", "until": "2026-01-02T03:05:00+09:00"}),
            Some("pending")
        )?,
        json!({"kind": "time", "until": "2026-01-02T03:05:00+09:00"})
    );
    assert_eq!(
        normalize_waiting_for(
            &json!({"kind": "external", "ref": "job:0123456789abcdef0123456789abcdef", "until": "2026-01-02T04:00:00+09:00"}),
            Some("pending")
        )?,
        json!({"kind": "external", "ref": "job:0123456789abcdef0123456789abcdef", "until": "2026-01-02T04:00:00+09:00"})
    );
    assert_eq!(
        normalize_waiting_for(
            &json!({"kind": "external", "ref": "https://github.com/Owner/Repo/pull/12"}),
            Some("pending")
        )?,
        json!({"kind": "external", "ref": "https://github.com/Owner/Repo/pull/12", "pr": "owner/repo#12"})
    );
    assert_eq!(github_wait_key("owner/repo#5"), Some("owner/repo#5".into()));
    assert_eq!(github_wait_key("no pr here"), None);
    assert_eq!(
        normalize_waiting_for(
            &json!({"kind": "message", "ref": "thread:abc"}),
            Some("pending")
        )?,
        json!({"kind": "message", "ref": "thread:abc"})
    );

    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "task", "ref": "x"}), Some("done")),
        "only valid together with status='pending'",
    );
    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "bad", "ref": "x"}), Some("pending")),
        "waiting_for.kind must be one of",
    );
    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "task"}), Some("pending")),
        "waiting_for.ref is required",
    );
    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "time"}), Some("pending")),
        "waiting_for.until must be an ISO8601 timestamp",
    );
    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "time", "until": null}), Some("pending")),
        "waiting_for.until must be an ISO8601 timestamp",
    );
    assert_err_contains(
        normalize_waiting_for(&json!({"kind": "time", "until": ""}), Some("pending")),
        "waiting_for.until is required for kind='time'",
    );
    assert_eq!(
        normalize_waiting_for(
            &json!({"kind": "external", "ref": "https://github.com/Owner/Repo/pull/12", "pr": "owner/repo#12"}),
            Some("pending")
        )?,
        json!({"kind": "external", "ref": "https://github.com/Owner/Repo/pull/12", "pr": "owner/repo#12"})
    );
    assert_err_contains(
        normalize_waiting_for(
            &json!({"kind": "external", "ref": "https://github.com/Owner/Repo/pull/12", "pr": "owner/repo#13"}),
            Some("pending"),
        ),
        crate::rt::assets::t("task_wait.invalid_pr", &[]).as_str(),
    );
    assert_err_contains(
        normalize_waiting_for(
            &json!({"kind": "external", "ref": "job:short"}),
            Some("pending"),
        ),
        "Invalid job ref",
    );
    assert_err_contains(
        normalize_waiting_for(
            &json!({"kind": "message", "ref": "thread:bad space"}),
            Some("pending"),
        ),
        crate::rt::assets::t("task_wait.invalid_thread", &[]).as_str(),
    );
    assert_err_contains(
        normalize_waiting_for(
            &json!({"kind": "task", "ref": "x", "pr": "owner/repo#1"}),
            Some("pending"),
        ),
        crate::rt::assets::t("task_wait.invalid_pr", &[]).as_str(),
    );

    assert!(is_wakeable(&json!({"kind": "task", "ref": "x"})));
    assert!(is_wakeable(&json!({"kind": "time", "until": "2026-01-02"})));
    assert!(is_wakeable(
        &json!({"kind": "external", "ref": "job:0123456789abcdef0123456789abcdef"})
    ));
    assert!(!is_wakeable(&json!({"kind": "message", "ref": "thread-1"})));
    assert!(!is_wakeable(
        &json!({"kind": "external", "ref": "https://example.com"})
    ));

    assert!(waiting_target(&json!({"kind": "task", "ref": "t2"})).contains("t2"));
    assert!(
        waiting_target(&json!({"kind": "time", "until": "2026-01-02T03:05:00+09:00"}))
            .contains("01/02 03:05")
    );
    assert!(waiting_target(&json!({"kind": "message", "ref": "thread-1"})).contains("thread-1"));
    let external = waiting_target(
        &json!({"kind": "external", "ref": "https://example.com", "pr": "owner/repo#1"}),
    );
    assert!(external.contains("owner/repo#1") && external.contains("https://example.com"));
    assert!(waiting_label(&json!({"kind": "task", "ref": "t2"})).is_some());
    assert!(waiting_label(&json!({"kind": "unknown", "ref": "t2"})).is_none());
    Ok(())
}

#[test]
fn waits_task_message_time_and_external_satisfy_paths() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    let declare = |task_id: &str, wait: Value| -> Result<()> {
        let mut event = Map::new();
        event.insert("_event".into(), json!("update"));
        event.insert("task_id".into(), json!(task_id));
        event.insert("meta".into(), json!({"waiting_for": wait}));
        b.apply("alpha", &event)?;
        b.set_waiting_for("alpha", task_id, &wait)
    };
    submit(b, "alpha", "ref")?;
    submit(b, "alpha", "wait-task")?;
    declare("wait-task", json!({"kind": "task", "ref": "ref"}))?;
    assert_eq!(b.waiting_rows("alpha")?.len(), 1);
    let cands = b.wait_candidates("task", &HashSet::from(["ref".to_string()]), Some("alpha"))?;
    assert_eq!(cands.len(), 1);
    assert_eq!(
        b.matching_waits("task", &HashSet::from(["ref".to_string()]), None)?["alpha"],
        vec!["wait-task".to_string()]
    );

    let token = claim_token(b, "alpha", "ref")?;
    assert!(b.finish(&token, "done", "completed", None, "", false)?);
    assert!(b.waiting_rows("alpha")?.is_empty());
    let entry_after = b.get("alpha", "wait-task", false)?.expect("task");
    assert!(entry_after.meta.get("waiting_for").is_none());

    // Message waits are not wakeable; stored in meta with ready=0.
    submit(b, "alpha", "wait-msg")?;
    declare("wait-msg", json!({"kind": "message", "ref": "thread-1"}))?;
    assert_eq!(
        b.get("alpha", "wait-msg", false)?.expect("task").meta["waiting_for"]["kind"],
        json!("message")
    );
    assert_eq!(
        b.wait_candidates(
            "message",
            &HashSet::from(["thread-1".to_string()]),
            Some("alpha")
        )?
        .len(),
        1
    );
    assert!(
        b.pending("alpha")?
            .iter()
            .all(|p| p["task_id"] != json!("wait-msg"))
    );
    assert!(b.clear_waiting_for("alpha", "wait-msg")?);
    assert!(!b.clear_waiting_for("alpha", "wait-msg")?);

    // Time wait satisfied through injected clock.
    submit(b, "alpha", "wait-time")?;
    let until = "2026-01-02T05:05:00+09:00";
    declare("wait-time", json!({"kind": "time", "until": until}))?;
    assert_eq!(
        b.satisfy_due_time_waits("alpha", parse_iso_utc(until), None)?,
        1
    );
    assert!(b.waiting_rows("alpha")?.is_empty());
    assert_eq!(
        b.get("alpha", "wait-time", false)?.expect("task").status,
        "pending"
    );
    let activity_file = f.root.join("animas/alpha/activity_log/2026-01-02.jsonl");
    let activity = fs::read_to_string(&activity_file)?;
    assert!(activity.contains("task_wait_resumed"));

    // External job wait satisfied only when jobs/<key>/exit exists.
    submit(b, "alpha", "wait-job")?;
    let job_key = "0123456789abcdef0123456789abcdef";
    let job_ref = format!("job:{job_key}");
    declare("wait-job", json!({"kind": "external", "ref": job_ref}))?;
    assert_eq!(
        b.satisfy_due_time_waits("alpha", None, Some(&f.root.join("jobs")))?,
        0
    );
    fs::create_dir_all(f.root.join("jobs").join(job_key))?;
    fs::write(f.root.join("jobs").join(job_key).join("exit"), "0\n")?;
    assert_eq!(
        b.satisfy_due_time_waits("alpha", None, Some(&f.root.join("jobs")))?,
        1
    );
    assert_eq!(
        b.get("alpha", "wait-job", false)?.expect("task").meta["job_result"],
        json!(job_key)
    );
    assert!(
        b.pending("alpha")?
            .iter()
            .any(|p| p["task_id"] == json!("wait-job"))
    );

    // log_wait_resume helper writes a v1-compatible entry directly.
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("animas/alpha");
    log_wait_resume(&dir, NOW, "t9", &json!({"kind": "task", "ref": "ref9"}))?;
    let direct = fs::read_to_string(dir.join("activity_log/2026-01-02.jsonl"))?;
    assert!(direct.contains(r#""type": "task_wait_resumed""#));
    assert!(direct.contains(r#""ctx": "task:t9""#));
    Ok(())
}

#[test]
fn recent_result_refs_returns_only_recent_done_tokens() -> Result<()> {
    let f = fixture()?;
    let b = &f.board;
    submit(b, "alpha", "done-task")?;
    submit(b, "alpha", "cancel-task")?;
    let done_token = claim_token(b, "alpha", "done-task")?;
    assert!(b.finish(&done_token, "done", "completed", Some("ok"), "", false)?);
    let cancel_token = claim_token(b, "alpha", "cancel-task")?;
    assert!(b.finish(&cancel_token, "cancelled", "cancelled", None, "", false)?);
    let past = parse_iso_utc("2026-01-01T00:00:00Z").expect("past");
    let refs = b.recent_result_refs("alpha", past)?;
    assert_eq!(refs, vec![("done-task".to_string(), done_token)]);
    let future = parse_iso_utc("2026-01-03T00:00:00Z").expect("future");
    assert!(b.recent_result_refs("alpha", future)?.is_empty());
    let tmp = tempfile::tempdir()?;
    let ro = Board::open_read_only(tmp.path())?;
    assert!(ro.recent_result_refs("alpha", past)?.is_empty());
    Ok(())
}

#[test]
fn require_task_store_ready_checks_import_marker_and_legacy_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let anima = root.join("animas").join("alpha");
    fs::create_dir_all(anima.join("state"))?;
    require_task_store_ready(&anima)?;

    fs::write(anima.join("state").join("task_queue.jsonl"), "   \n")?;
    require_task_store_ready(&anima)?;
    fs::write(anima.join("state").join("task_queue.jsonl"), "{}\n")?;
    let expected = crate::rt::assets::t("task_store.migration_required", &[("name", "alpha")]);
    assert_err_contains(require_task_store_ready(&anima), &expected);
    fs::write(anima.join("state").join("task_queue.jsonl"), "")?;
    fs::create_dir_all(anima.join("state").join("pending").join("nested"))?;
    fs::write(
        anima
            .join("state")
            .join("pending")
            .join("nested")
            .join("a.json"),
        "x",
    )?;
    assert_err_contains(require_task_store_ready(&anima), &expected);
    fs::write(
        anima
            .join("state")
            .join("pending")
            .join("nested")
            .join("a.json"),
        "",
    )?;
    require_task_store_ready(&anima)?;

    Board::open(root)?;
    require_task_store_ready(&anima)?;
    fs::write(anima.join("state").join("task_queue.jsonl"), "{}\n")?;
    assert_err_contains(require_task_store_ready(&anima), &expected);
    let db = connect(&root.join("shared").join("taskboard.sqlite3"), false)?;
    db.execute(
        "INSERT INTO task_imports(anima,imported_at,source_path,report_json) VALUES('alpha','2026-01-02T03:04:05+09:00','x','{}')",
        [],
    )?;
    require_task_store_ready(&anima)?;
    Ok(())
}
