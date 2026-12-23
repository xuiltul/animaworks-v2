//! Tests for board actions, notice queueing/digests, and wake callbacks.
use super::tests_support::*;
use crate::rt::board::actions::{
    BoardActionError, find_task_matches, notify_task_delegator, notify_task_owner, resolve_task,
    run_board_action, task_delegator,
};
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::store::Board;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::fs;

fn submit_custom(board: &Board, anima: &str, id: &str, source: &str, relay: &[&str]) -> Result<()> {
    let mut e: TaskEntry = entry(id, "pending", Map::new());
    e.assignee = anima.to_string();
    e.source = source.to_string();
    e.relay_chain = relay.iter().map(|s| s.to_string()).collect();
    board.submit(anima, e, &input_payload(id), false)?;
    Ok(())
}

#[test]
fn action_resolution_aliases_ambiguity_and_delegator() -> Result<()> {
    let Fixture {
        root,
        _tmp,
        board,
        clock: _,
    } = fixture()?;
    submit(&board, "alpha", "shared")?;
    submit(&board, "beta", "shared")?;
    submit(&board, "alpha", "unique")?;
    submit(&board, "alpha", "target")?;
    board.alias("beta", "myalias", "alpha", "target")?;
    board.alias("beta", "unique", "alpha", "unique")?;

    let unique = find_task_matches(&board, "unique", None)?;
    assert_eq!(unique.len(), 1);
    assert_eq!(unique[0]["anima"], json!("alpha"));
    assert_eq!(unique[0]["task_id"], json!("unique"));
    assert_eq!(unique[0]["requested_id"], json!("unique"));
    assert_eq!(unique[0]["entry"]["task_id"], json!("unique"));
    // Direct row and alias pointing at the same row dedupe.
    let direct_and_alias = resolve_task(&board, "unique")?;
    assert_eq!(direct_and_alias["task_id"], json!("unique"));

    let aliased = find_task_matches(&board, "myalias", None)?;
    assert_eq!(aliased.len(), 1);
    assert_eq!(aliased[0]["anima"], json!("alpha"));
    assert_eq!(aliased[0]["task_id"], json!("target"));
    assert_eq!(aliased[0]["requested_id"], json!("myalias"));
    assert_eq!(find_task_matches(&board, "myalias", Some("beta"))?.len(), 0);
    assert_eq!(
        find_task_matches(&board, "myalias", Some("alpha"))?.len(),
        1
    );

    let ambiguous = resolve_task(&board, "shared").unwrap_err();
    assert_eq!(ambiguous.exit_code, 2);
    assert!(ambiguous.payload.is_none());
    assert!(ambiguous.message.starts_with("task ID is ambiguous ("));
    assert!(ambiguous.message.contains("alpha/shared"));
    assert!(ambiguous.message.contains("beta/shared"));
    assert!(
        ambiguous
            .message
            .ends_with("); use task show ID --anima OWNER")
    );

    let missing = resolve_task(&board, "ghost").unwrap_err();
    assert_eq!(missing.exit_code, 1);
    assert_eq!(missing.message, "task not found: ghost");
    assert_eq!(find_task_matches(&board, "ghost", None)?.len(), 0);

    let animas_dir = root.join("animas");
    let anima_entry = json!({"source": "anima", "relay_chain": ["alpha", "gamma"]});
    assert_eq!(
        task_delegator(&anima_entry, "alpha", &animas_dir),
        Some("gamma".to_string())
    );
    assert_eq!(
        task_delegator(
            &json!({"source": "anima", "relay_chain": ["missing", "gamma"]}),
            "alpha",
            &animas_dir
        ),
        None
    );
    assert_eq!(
        task_delegator(
            &json!({"source": "anima", "relay_chain": [42, "gamma"]}),
            "alpha",
            &animas_dir
        ),
        Some("gamma".to_string())
    );
    assert_eq!(
        task_delegator(
            &json!({"source": "anima", "relay_chain": ["alpha"]}),
            "alpha",
            &animas_dir
        ),
        None
    );
    assert_eq!(
        task_delegator(
            &json!({"source": "human", "relay_chain": ["gamma"]}),
            "alpha",
            &animas_dir
        ),
        None
    );
    assert_eq!(
        task_delegator(
            &json!({"source": "anima", "relay_chain": "gamma"}),
            "alpha",
            &animas_dir
        ),
        None
    );
    assert_eq!(
        task_delegator(&json!({"source": "anima"}), "alpha", &animas_dir),
        None
    );

    let shared = root.join("shared");
    assert_eq!(
        notify_task_owner(&shared, "alpha", "alpha", "unique", "note", "self", NOW),
        None
    );
    assert!(!shared.join("task_notices").exists());
    assert_eq!(
        notify_task_owner(&shared, "alpha", "beta", "unique", "note", "detail", NOW),
        None
    );
    let owner_notice = shared.join("task_notices").join("alpha__beta.jsonl");
    let record: Value = serde_json::from_str(fs::read_to_string(&owner_notice)?.trim())?;
    assert_eq!(record["target"], json!("unique"));
    assert_eq!(record["detail"], json!("detail"));

    assert_eq!(
        notify_task_delegator(
            &shared,
            &animas_dir,
            "alpha",
            "beta",
            &json!({"source": "anima", "relay_chain": ["gamma"]}),
            "bwork",
            "cancel",
            "reason",
            NOW,
        ),
        None
    );
    let delegator_notice = shared.join("task_notices").join("alpha__gamma.jsonl");
    let record: Value = serde_json::from_str(fs::read_to_string(&delegator_notice)?.trim())?;
    assert_eq!(record["target"], json!("beta/bwork"));
    assert_eq!(
        notify_task_delegator(
            &shared,
            &animas_dir,
            "gamma",
            "beta",
            &json!({"source": "anima", "relay_chain": ["gamma"]}),
            "bwork",
            "cancel",
            "reason",
            NOW,
        ),
        None
    );
    assert_eq!(fs::read_to_string(&delegator_notice)?.lines().count(), 1);
    assert_eq!(
        notify_task_delegator(
            &shared,
            &animas_dir,
            "alpha",
            "beta",
            &json!({"source": "human", "relay_chain": ["gamma"]}),
            "bwork",
            "cancel",
            "reason",
            NOW,
        ),
        None
    );
    Ok(())
}

#[test]
fn run_board_action_claim_lease_notes_done_cancel_and_owner_filter() -> Result<()> {
    let Fixture {
        root,
        _tmp,
        board,
        clock: _,
    } = fixture()?;
    let animas_dir = root.join("animas");
    let shared = root.join("shared");
    submit(&board, "alpha", "t1")?;
    submit(&board, "alpha", "tdone")?;
    TaskQueueManager::new(root.join("animas").join("alpha"), false)?
        .update_status("tdone", "done", None)?;
    submit_custom(&board, "alpha", "t2", "anima", &["gamma"])?;
    submit_custom(&board, "alpha", "t4", "anima", &["gamma"])?;
    submit(&board, "beta", "t3")?;
    submit(&board, "alpha", "sameid")?;
    submit(&board, "beta", "sameid")?;

    let unknown = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "wat",
        "t1",
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(unknown.exit_code, 2);
    assert_eq!(unknown.message, "unknown board action: wat");

    let no_ttl = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "claim",
        "t1",
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(no_ttl.exit_code, 2);
    assert_eq!(no_ttl.message, "TTL must be greater than 0");
    let zero_ttl = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "claim",
        "t1",
        Some(0),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(zero_ttl.exit_code, 2);
    let no_task = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "claim",
        "ghost",
        Some(60),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(no_task.exit_code, 1);
    assert_eq!(no_task.message, "task not found: ghost");
    let inactive = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "claim",
        "tdone",
        Some(60),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(inactive.exit_code, 1);
    assert_eq!(inactive.message, "task is not active: tdone");

    let no_lease_note = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "note",
        "t1",
        None,
        Some("hello"),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(no_lease_note.exit_code, 2);
    assert_eq!(
        no_lease_note.message,
        "claim a lease before changing another anima's task"
    );

    let claimed = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "claim",
        "t1",
        Some(60),
        None,
        None,
        false,
    )?;
    assert_eq!(claimed["ok"], json!(true));
    assert_eq!(claimed["lease"]["holder"], json!("alpha"));
    assert_eq!(claimed["lease"]["anima"], json!("alpha"));
    assert_eq!(
        claimed["lease"]["acquired_at"],
        json!("2026-01-01T18:04:05+00:00")
    );
    assert_eq!(
        claimed["lease"]["expires_at"],
        json!("2026-01-01T18:05:05+00:00")
    );
    assert!(
        claimed["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("Lease acquired for alpha/t1 until "))
    );

    let conflict = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "claim",
        "t1",
        Some(30),
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(conflict.exit_code, 2);
    assert!(conflict.message.starts_with("Lease held by alpha until "));
    assert_eq!(conflict.payload.as_ref().unwrap()["ok"], json!(false));
    assert_eq!(
        conflict.payload.as_ref().unwrap()["lease"]["holder"],
        json!("alpha")
    );

    let leased_note = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "note",
        "t1",
        None,
        Some("hello"),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(leased_note.exit_code, 2);
    assert!(
        leased_note
            .message
            .starts_with("task is leased by alpha until ")
    );

    let override_note = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "note",
        "t1",
        None,
        Some("override note"),
        None,
        true,
    )?;
    assert_eq!(override_note["status"], json!("pending"));
    assert_eq!(override_note["note"], json!("override note"));
    assert_eq!(override_note["lease"]["holder"], json!("alpha"));
    let entry = board.get("alpha", "t1", false)?.expect("t1");
    let notes = entry.meta["notes"].as_array().expect("notes");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["by"], json!("beta"));
    assert_eq!(notes[0]["text"], json!("override note"));
    assert!(
        notes[0]["ts"]
            .as_str()
            .is_some_and(|ts| ts.ends_with("+00:00"))
    );
    let notice = shared.join("task_notices").join("beta__alpha.jsonl");
    let record: Value = serde_json::from_str(fs::read_to_string(&notice)?.trim())?;
    assert_eq!(record["target"], json!("t1"));
    assert_eq!(record["action"], json!("note"));
    assert_eq!(record["detail"], json!("override note"));

    let empty_note = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "t1",
        None,
        Some("   "),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(empty_note.exit_code, 2);
    assert_eq!(empty_note.message, "note/reason must not be empty");
    let missing_text = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "t1",
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(missing_text.message, "note/reason must not be empty");

    let release_wrong = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "release",
        "t1",
        None,
        None,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(release_wrong.exit_code, 1);
    assert_eq!(release_wrong.message, "No lease held by beta for alpha/t1");
    assert_eq!(release_wrong.payload.as_ref().unwrap()["ok"], json!(false));
    assert_eq!(
        release_wrong.payload.as_ref().unwrap()["owner"],
        json!("alpha")
    );
    assert_eq!(
        release_wrong.payload.as_ref().unwrap()["task_id"],
        json!("t1")
    );
    let released = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "release",
        "t1",
        None,
        None,
        None,
        false,
    )?;
    assert_eq!(released["ok"], json!(true));
    assert_eq!(released["owner"], json!("alpha"));
    assert_eq!(released["task_id"], json!("t1"));
    assert_eq!(released["message"], json!("Lease released for alpha/t1"));

    // The owner may write without a lease and without a notice to self.
    let owner_note = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "t1",
        None,
        Some("owner note"),
        None,
        false,
    )?;
    assert_eq!(owner_note["lease"], Value::Null);
    let entry = board.get("alpha", "t1", false)?.expect("t1");
    assert_eq!(entry.meta["notes"].as_array().map(Vec::len), Some(2));

    let done = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "done",
        "t1",
        None,
        Some("finished"),
        None,
        false,
    )?;
    assert_eq!(done["ok"], json!(true));
    assert_eq!(done["status"], json!("done"));
    assert_eq!(
        done["message"],
        json!("Task alpha/t1 done recorded (status: done)")
    );
    let entry = board.get("alpha", "t1", false)?.expect("t1");
    assert_eq!(entry.status, "done");
    assert_eq!(entry.meta["notes"].as_array().map(Vec::len), Some(3));

    let unchanged = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "t1",
        None,
        Some("after"),
        None,
        false,
    )?;
    assert_eq!(unchanged["ok"], json!(true));
    assert_eq!(unchanged["unchanged"], json!(true));
    assert_eq!(unchanged["status"], json!("done"));
    assert_eq!(
        unchanged["message"],
        json!("Task is already done; unchanged")
    );
    let entry = board.get("alpha", "t1", false)?.expect("t1");
    assert_eq!(entry.meta["notes"].as_array().map(Vec::len), Some(3));

    let cancelled = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "cancel",
        "t2",
        None,
        Some("nope"),
        None,
        false,
    )?;
    assert_eq!(cancelled["status"], json!("cancelled"));
    let delegator_notice = shared.join("task_notices").join("alpha__gamma.jsonl");
    let record: Value = serde_json::from_str(fs::read_to_string(&delegator_notice)?.trim())?;
    assert_eq!(record["target"], json!("alpha/t2"));
    assert_eq!(record["action"], json!("cancel"));
    assert_eq!(record["detail"], json!("nope"));
    let done_delegator = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "done",
        "t4",
        None,
        Some("completed"),
        None,
        false,
    )?;
    assert_eq!(done_delegator["status"], json!("done"));

    let restricted = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "claim",
        "t3",
        Some(60),
        None,
        Some("alpha"),
        false,
    )
    .unwrap_err();
    assert_eq!(restricted.exit_code, 1);
    assert_eq!(restricted.message, "task not found: t3");
    let owner_claimed = run_board_action(
        &board,
        &animas_dir,
        "beta",
        "claim",
        "t3",
        Some(60),
        None,
        Some("beta"),
        false,
    )?;
    assert_eq!(owner_claimed["lease"]["holder"], json!("beta"));

    let ambiguous = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "sameid",
        None,
        Some("note"),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(ambiguous.exit_code, 2);
    assert!(ambiguous.message.contains("alpha/sameid"));
    assert!(ambiguous.message.contains("beta/sameid"));
    let disambiguated = run_board_action(
        &board,
        &animas_dir,
        "alpha",
        "note",
        "sameid",
        None,
        Some("note"),
        Some("alpha"),
        false,
    )?;
    assert_eq!(disambiguated["task_id"], json!("sameid"));
    assert_eq!(disambiguated["owner"], json!("alpha"));

    let converted: BoardActionError = anyhow::anyhow!("storage down").into();
    assert_eq!(converted.message, "storage down");
    assert_eq!(converted.exit_code, 3);
    assert!(converted.payload.is_none());
    assert_eq!(converted.to_string(), "storage down");
    let direct = BoardActionError::new("bad", 2, Some(json!({"ok": false})));
    assert_eq!(direct.message, "bad");
    assert_eq!(direct.exit_code, 2);
    assert_eq!(direct.payload, Some(json!({"ok": false})));
    Ok(())
}
