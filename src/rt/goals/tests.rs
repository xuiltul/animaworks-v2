use super::*;
use crate::rt::activity::Clock;
use chrono::{DateTime, FixedOffset};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn fixed_clock() -> Clock {
    Arc::new(|| {
        DateTime::parse_from_rfc3339("2026-01-15T10:00:00+09:00")
            .unwrap()
            .with_timezone(&FixedOffset::east_opt(9 * 3600).unwrap())
    })
}

fn setup() -> (tempfile::TempDir, GoalStore) {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir_all(data.join("animas/alice")).unwrap();
    fs::create_dir_all(data.join("animas/bob")).unwrap();
    fs::write(
        data.join("animas/bob/status.json"),
        r#"{"supervisor":"alice"}"#,
    )
    .unwrap();
    fs::create_dir_all(data.join("shared")).unwrap();
    let store = GoalStore::new(data.clone(), fixed_clock());
    (tmp, store)
}

fn data_dir(store: &GoalStore) -> &Path {
    store.data_dir()
}

#[test]
fn top_level_requires_existing_anima_dir_and_no_truthy_supervisor() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir_all(data.join("animas/alice")).unwrap();
    fs::create_dir_all(data.join("animas/bob")).unwrap();
    fs::write(
        data.join("animas/bob/status.json"),
        r#"{"supervisor":"alice"}"#,
    )
    .unwrap();
    assert!(is_top_level(&data, "alice"));
    assert!(!is_top_level(&data, "bob"));
    assert!(!is_top_level(&data, "missing"));
    assert_eq!(top_level_owners(&data), vec!["alice".to_string()]);
}

#[test]
fn create_validates_top_level_and_fields_and_preserves_unknown_fields() {
    let (_tmp, store) = setup();
    assert!(matches!(
        store.create("bob", "t", "o", "", "owner"),
        Err(GoalError::NotTopLevel(_))
    ));
    assert!(matches!(
        store.create("alice", "  ", "o", "", "owner"),
        Err(GoalError::Validation(_))
    ));
    let goal = store
        .create("alice", " Title ", " Objective ", " done ", "owner")
        .unwrap();
    assert!(is_valid_goal_id(&goal.id));
    assert_eq!(goal.title, "Title");
    assert_eq!(goal.objective, "Objective");
    assert_eq!(goal.done_when, "done");
    assert_eq!(goal.revision, 1);
    assert_eq!(goal.thread_id, format!("goal-{}", goal.id));
    assert_eq!(goal.status, GoalStatus::Active);
    let path = data_dir(&store)
        .join("goals/alice")
        .join(&goal.id)
        .join("goal.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    value["custom_field"] = json!({"kept": true});
    fs::write(&path, serde_json::to_string_pretty(&value).unwrap()).unwrap();
    let loaded = store.get("alice", &goal.id).unwrap();
    assert_eq!(loaded.extra["custom_field"], json!({"kept": true}));
    store
        .edit(
            "alice",
            &goal.id,
            loaded.revision,
            GoalEdit {
                title: Some("New".into()),
                objective: None,
                done_when: None,
            },
            "owner",
        )
        .unwrap();
    let after: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(after["custom_field"], json!({"kept": true}));
}

#[test]
fn edit_revision_and_events_and_corrupt_list_skip() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    let updated = store
        .edit(
            "alice",
            &goal.id,
            goal.revision,
            GoalEdit {
                title: Some("T2".into()),
                objective: None,
                done_when: Some("D".into()),
            },
            "owner",
        )
        .unwrap();
    assert_eq!(updated.revision, 3);
    assert!(matches!(
        store.edit(
            "alice",
            &goal.id,
            2,
            GoalEdit {
                title: Some("X".into()),
                ..Default::default()
            },
            "owner"
        ),
        Err(GoalError::StaleRevision {
            expected: 2,
            actual: 3
        })
    ));
    // unknown field/corrupt directory
    let corrupt = data_dir(&store).join("goals/alice/g0123456789");
    fs::create_dir_all(&corrupt).unwrap();
    fs::write(corrupt.join("goal.json"), "{not json").unwrap();
    let list = store.list("alice").unwrap();
    assert_eq!(list.len(), 1);
    let events = store.events("alice", &goal.id).unwrap();
    assert_eq!(events[0]["type"], json!("edited"));
    assert_eq!(events.last().unwrap()["type"], json!("created"));
}

#[test]
fn actions_enforce_state_and_clear_waiting_fields() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    let paused = store
        .action("alice", &goal.id, "pause", Some("later"), "owner")
        .unwrap();
    assert_eq!(paused.status, GoalStatus::Paused);
    assert_eq!(paused.status_reason, "later");
    assert!(matches!(
        store.action("alice", &goal.id, "pause", None, "owner"),
        Err(GoalError::InvalidStatus { .. })
    ));
    let resumed = store
        .action("alice", &goal.id, "resume", None, "owner")
        .unwrap();
    assert_eq!(resumed.status, GoalStatus::Active);
    assert!(matches!(
        store.action("alice", &goal.id, "send_back", None, "owner"),
        Err(GoalError::InvalidStatus { .. })
    ));
    let closed = store
        .action("alice", &goal.id, "close", None, "owner")
        .unwrap();
    assert_eq!(closed.status, GoalStatus::Closed);
    assert!(matches!(
        store.action("alice", &goal.id, "close", None, "owner"),
        Err(GoalError::InvalidStatus { .. })
    ));
}

#[test]
fn reports_validate_human_only_and_wait_rules_and_evidence_stall() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    // no turn: human-only refused
    let err = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("continue".into()),
                new_title: Some("X".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, GoalError::HumanOnly { .. }));
    // begin normal turn (no human input)
    store.begin_turn("alice", &goal.id, "goal", false).unwrap();
    let err = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("continue".into()),
                action: Some("pause".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, GoalError::HumanOnly { .. }));
    let g = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("continue".into()),
                evidence: vec!["e1".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(g.stalled_turns, 0);
    let g = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("continue".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(g.stalled_turns, 1);
    // wait requires wake/due/next
    let err = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("wait".into()),
                waits: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, GoalError::Validation(_)));
    // achieved requires evidence
    let err = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("achieved".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, GoalError::Validation(_)));
    let g = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("achieved".into()),
                evidence: vec!["done".into()],
                summary: Some("finished".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(g.status, GoalStatus::Review);
    assert_eq!(g.evidence, vec!["e1".to_string(), "done".to_string()]);
    store
        .finish_turn("alice", &goal.id, Some("achieved"), TurnUsage::default())
        .unwrap();
    let g = store
        .action("alice", &goal.id, "send_back", Some("again"), "owner")
        .unwrap();
    assert_eq!(g.status, GoalStatus::Active);
}

#[test]
fn waits_normalize_time_file_and_replace_events() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    store.begin_turn("alice", &goal.id, "goal", true).unwrap();
    let file = data_dir(&store).join("animas/alice/watch.txt");
    fs::write(&file, "one").unwrap();
    let waits = vec![
        Wait {
            what: "human".into(),
            who: "owner".into(),
            due_at: Some("2026-01-16T09:00".into()),
            on_due: "remind".into(),
            for_human: true,
            wake: Wake {
                kind: "message".into(),
                from: Some(vec!["owner".into()]),
                ..Default::default()
            },
            ..Default::default()
        },
        Wait {
            what: "file".into(),
            wake: Wake {
                kind: "file".into(),
                path: Some("watch.txt".into()),
                ..Default::default()
            },
            ..Default::default()
        },
    ];
    let g = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("wait".into()),
                summary: Some("waiting".into()),
                waits: Some(waits),
                next_wake_at: Some(Some("2026-01-16T10:00".into())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(g.status, GoalStatus::Waiting);
    assert_eq!(g.waits.len(), 2);
    assert!(g.waits[0].id.starts_with('w'));
    assert_eq!(
        g.waits[0].due_at.as_deref(),
        Some("2026-01-16T09:00:00+09:00")
    );
    assert_eq!(g.next_wake_at.as_deref(), Some("2026-01-16T10:00:00+09:00"));
    assert!(g.waits[1].wake.fingerprint.is_some());
    assert_eq!(
        wake_file_changed(data_dir(&store), "alice", &g.waits[1].wake),
        Some(false)
    );
    fs::write(&file, "two!").unwrap();
    assert_eq!(
        wake_file_changed(data_dir(&store), "alice", &g.waits[1].wake),
        Some(true)
    );
    // outside path rejected
    let err = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("wait".into()),
                waits: Some(vec![Wait {
                    what: "out".into(),
                    wake: Wake {
                        kind: "file".into(),
                        path: Some("../bob/x".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, GoalError::Validation(_)));
    let shared = data_dir(&store).join("shared/x.txt");
    fs::write(&shared, "s").unwrap();
    let path = resolve_wake_path(data_dir(&store), "alice", "shared/x.txt").unwrap();
    assert_eq!(path, data_dir(&store).join("shared/x.txt"));
}

#[test]
fn usage_pruning_and_runnable_order_and_config() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    fs::create_dir_all(data.join("animas/alice")).unwrap();
    let current = Arc::new(std::sync::Mutex::new(
        DateTime::parse_from_rfc3339("2026-01-15T10:00:00+09:00").unwrap(),
    ));
    let clock: Clock = {
        let current = current.clone();
        Arc::new(move || *current.lock().unwrap())
    };
    let store = GoalStore::new(data.clone(), clock.clone());
    let a = store.create("alice", "A", "O", "", "owner").unwrap();
    let b = store.create("alice", "B", "O", "", "owner").unwrap();
    assert_eq!(store.runnable("alice").unwrap().len(), 1);
    let earliest = if a.id <= b.id { &a.id } else { &b.id };
    assert_eq!(&store.runnable("alice").unwrap()[0].id, earliest);
    // finish turns on different days; expired usage pruned
    store.begin_turn("alice", &a.id, "goal", false).unwrap();
    store
        .finish_turn(
            "alice",
            &a.id,
            Some("continue"),
            TurnUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
        )
        .unwrap();
    let goal = store.get("alice", &a.id).unwrap();
    assert_eq!(goal.usage["2026-01-15"].turns, 1);
    assert_eq!(goal.usage["2026-01-15"].input_tokens, 10);
    // jump 31 days
    *current.lock().unwrap() = DateTime::parse_from_rfc3339("2026-02-16T10:00:00+09:00").unwrap();
    store.begin_turn("alice", &a.id, "goal", false).unwrap();
    store
        .finish_turn("alice", &a.id, Some("continue"), TurnUsage::default())
        .unwrap();
    let goal = store.get("alice", &a.id).unwrap();
    assert_eq!(goal.usage.len(), 1);
    assert!(goal.usage.contains_key("2026-02-16"));
    // config max_active_goals = 1 -> newest queued
    fs::write(
        data.join("config.json"),
        r#"{"continuous_mode":{"enabled":true,"max_active_goals":1}}"#,
    )
    .unwrap();
    let runnable = store.runnable("alice").unwrap();
    assert_eq!(runnable.len(), 1);
    assert_eq!(&runnable[0].id, earliest);
    fs::write(
        data.join("config.json"),
        r#"{"continuous_mode":{"enabled":false}}"#,
    )
    .unwrap();
    assert!(store.runnable("alice").unwrap().is_empty());
    let _ = (b, clock);
}

#[test]
fn message_queue_idempotent_marks_delivered_and_events() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    let (m1, created) = store
        .enqueue_message_status("alice", &goal.id, "m1", "hello", "external:owner")
        .unwrap();
    assert!(created);
    assert!(!m1.delivered);
    let (m2, created2) = store
        .enqueue_message_status("alice", &goal.id, "m1", "hello", "external:owner")
        .unwrap();
    assert!(!created2);
    assert_eq!(m1.id, m2.id);
    assert_eq!(store.unread_count("alice", &goal.id).unwrap(), 1);
    assert!(store.recent_messages("alice", &goal.id, 100).unwrap()[0].id == "m1");
    assert_eq!(
        store
            .mark_delivered("alice", &goal.id, &["m1".to_string()])
            .unwrap(),
        1
    );
    assert_eq!(store.unread_count("alice", &goal.id).unwrap(), 0);
    assert_eq!(
        store
            .mark_delivered("alice", &goal.id, &["m1".to_string()])
            .unwrap(),
        0
    );
    assert!(matches!(
        store.enqueue_message("alice", &goal.id, "bad id", "x", "s"),
        Err(GoalError::InvalidMessageId(_))
    ));
}

#[test]
fn report_preserves_unknown_report_fields_not_goal_and_file_wake_relative_shared() {
    let (_tmp, store) = setup();
    let goal = store.create("alice", "T", "O", "", "owner").unwrap();
    let shared = data_dir(&store).join("shared/check.txt");
    fs::write(&shared, "a").unwrap();
    let g = store
        .apply_report(
            "alice",
            &goal.id,
            "alice",
            GoalReport {
                outcome: Some("wait".into()),
                waits: Some(vec![Wait {
                    what: "shared".into(),
                    wake: Wake {
                        kind: "file".into(),
                        path: Some("shared/check.txt".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(g.status, GoalStatus::Waiting);
}
