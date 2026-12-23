use super::*;
use chrono::TimeZone;
use serde_json::json;

fn fixed_clock() -> Clock {
    std::sync::Arc::new(|| {
        FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .unwrap()
    })
}

fn temp_data() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir_all(data.join("animas/alice")).unwrap();
    fs::create_dir_all(data.join("shared")).unwrap();
    (dir, data)
}

#[test]
fn send_delivery_id_idempotency_and_archive() {
    let (_guard, data) = temp_data();
    let shared = data.join("shared");
    let alice = Messenger::with_clock_arc(&shared, "alice", fixed_clock()).unwrap();
    let msg = alice
        .send_with(
            "bob",
            "hello",
            SendOptions {
                delivery_id: "deliv-1".into(),
                intent: "report".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(msg.id, "deliv-1");
    assert_eq!(msg.thread_id, "deliv-1");
    assert_eq!(msg.timestamp, "2026-01-02T03:04:05+09:00");
    let path = shared.join("inbox/bob/deliv-1.json");
    assert!(path.is_file());
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("{\n  \"id\": \"deliv-1\","));
    assert!(text.ends_with("\n}") && !text.ends_with("}\n"));
    let again = alice
        .send_with(
            "bob",
            "different",
            SendOptions {
                delivery_id: "deliv-1".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(again.content, "hello");

    // Activity message_sent logged to sender anima dir.
    let log = fs::read_to_string(data.join("animas/alice/activity_log/2026-01-02.jsonl")).unwrap();
    assert!(log.contains("\"type\": \"message_sent\""));
    assert!(log.contains("\"summary\": \"→ bob: hello\""));
    assert!(log.contains("\"intent\": \"report\""));

    let bob = Messenger::with_clock_arc(&shared, "bob", fixed_clock()).unwrap();
    assert!(bob.has_unread());
    assert_eq!(bob.unread_count(), 1);
    let received = bob.receive();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].content, "hello");
    let items = bob.receive_with_paths();
    assert_eq!(bob.archive_paths(&items).unwrap(), 1);
    assert!(!bob.has_unread());
    assert!(shared.join("inbox/bob/processed/deliv-1.json").is_file());
    assert!(bob.find_message_by_id("deliv-1").is_some());
    assert_eq!(bob.messages_in_thread("deliv-1").len(), 1);
}

#[test]
fn invalid_delivery_id_and_invalid_inbox_files() {
    let (_guard, data) = temp_data();
    let shared = data.join("shared");
    let alice = Messenger::with_clock_arc(&shared, "alice", fixed_clock()).unwrap();
    let err = alice
        .send_with(
            "bob",
            "x",
            SendOptions {
                delivery_id: "bad/id".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "Invalid durable delivery ID");

    let inbox = shared.join("inbox/bob");
    fs::create_dir_all(&inbox).unwrap();
    fs::write(inbox.join("bad.json"), "not json").unwrap();
    fs::write(inbox.join("legacy.json"), r#"{"id":"legacy","from":"alice","to":"bob","content":"hi","timestamp":"2026-01-01T00:00:00+09:00"}"#).unwrap();
    let bob = Messenger::with_clock_arc(&shared, "bob", fixed_clock()).unwrap();
    let msgs = bob.receive();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].from_person, "alice");
    assert!(inbox.join("quarantine/bad.json").is_file());
}

#[test]
fn reply_inherits_thread_and_unknown_sender_quarantine() {
    let (_guard, data) = temp_data();
    let shared = data.join("shared");
    // Config has animas alice/bob, so unknown sender gets quarantined.
    let config = json!({"animas": {"alice": {}, "bob": {}}});
    fs::write(
        data.join("config.json"),
        serde_json::to_string(&config).unwrap(),
    )
    .unwrap();
    let alice = Messenger::with_clock_arc(&shared, "alice", fixed_clock()).unwrap();
    let original = alice
        .send_with(
            "bob",
            "question?",
            SendOptions {
                thread_id: "thread-x".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let reply = alice.reply(&original, "answer", "report").unwrap();
    assert_eq!(reply.thread_id, "thread-x");
    assert_eq!(reply.reply_to, original.id);
    assert_eq!(reply.from_person, "alice");

    let bob_inbox = shared.join("inbox/bob");
    fs::write(
            bob_inbox.join("stranger.json"),
            r#"{"id":"s","from":"stranger","to":"bob","content":"hi","timestamp":"2026-01-02T00:00:00+09:00"}"#,
        )
        .unwrap();
    let bob = Messenger::with_clock_arc(&shared, "bob", fixed_clock()).unwrap();
    let msgs = bob.receive();
    assert!(!msgs.iter().any(|m| m.from_person == "stranger"));
    assert!(bob_inbox.join("quarantine/stranger.json").is_file());
}

#[test]
fn new_accessors_move_collision_and_receive_and_archive() {
    use std::os::unix::fs::PermissionsExt;

    let (_guard, data) = temp_data();
    let shared = data.join("shared");
    let bob = Messenger::new(&shared, "bob").unwrap();
    assert_eq!(bob.shared_dir(), shared);
    assert_eq!(bob.anima_name(), "bob");
    assert_eq!(bob.inbox_dir(), shared.join("inbox/bob"));
    assert!(bob.inbox_dir().is_dir());
    assert_eq!(
        fs::metadata(bob.inbox_dir()).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let write_msg = |name: &str, content: &str| {
        let path = bob.inbox_dir().join(format!("{name}.json"));
        let msg = json!({
            "id": name,
            "from": "alice",
            "to": "bob",
            "content": content,
            "timestamp": "2026-01-02T03:00:00+09:00"
        });
        fs::write(path, serde_json::to_string(&msg).unwrap()).unwrap();
    };
    write_msg("m2", "second");
    write_msg("m1", "first");
    let messages = bob.receive_and_archive().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].id, "m1");
    assert_eq!(messages[1].id, "m2");
    assert!(!bob.has_unread());
    assert!(bob.inbox_dir().join("processed/m1.json").is_file());
    assert!(bob.inbox_dir().join("processed/m2.json").is_file());

    let src_dir = data.join("move-src");
    let dest_dir = data.join("move-dest");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dest_dir).unwrap();
    let src = src_dir.join("msg.json");
    fs::write(&src, "one").unwrap();
    fs::write(dest_dir.join("msg.json"), "existing").unwrap();
    let moved = Messenger::move_file_to_dir(&src, &dest_dir).unwrap();
    assert_eq!(moved, dest_dir.join("msg_2.json"));
    assert_eq!(fs::read_to_string(&moved).unwrap(), "one");
    assert!(!src.exists());
    fs::write(&src, "two").unwrap();
    let moved_again = Messenger::move_file_to_dir(&src, &dest_dir).unwrap();
    assert_eq!(moved_again, dest_dir.join("msg_3.json"));
    assert_eq!(fs::read_to_string(&moved_again).unwrap(), "two");
}

#[test]
fn sweep_expired_honors_protection_quarantine_and_archive_cleanup() {
    let (_guard, data) = temp_data();
    let shared = data.join("shared");
    let bob = Messenger::with_clock_arc(&shared, "bob", fixed_clock()).unwrap();
    let inbox = bob.inbox_dir();
    let now = FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
        .unwrap();
    let set_mtime = |path: &Path, secs: u64| {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        let modified = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    };
    let write_msg = |name: &str, value: Value| {
        fs::write(inbox.join(format!("{name}.json")), value.to_string()).unwrap();
    };
    let old_ts = "2026-01-01T00:00:00+09:00";
    write_msg(
        "stale",
        json!({"id":"stale","from":"alice","to":"bob","content":"old","timestamp":old_ts}),
    );
    write_msg(
        "slack_plain",
        json!({"id":"slack_plain","from":"alice","to":"bob","content":"old","source":"slack","timestamp":old_ts}),
    );
    write_msg(
        "delegation",
        json!({"id":"delegation","from":"alice","to":"bob","content":"old","intent":"delegation","timestamp":old_ts}),
    );
    write_msg(
        "human",
        json!({"id":"human","from":"alice","to":"bob","content":"old","source":"human","timestamp":old_ts}),
    );
    write_msg(
        "slack",
        json!({"id":"slack","from":"alice","to":"bob","content":"old","source":"slack","external_channel_id":"c1","timestamp":old_ts}),
    );
    write_msg(
        "fresh",
        json!({"id":"fresh","from":"alice","to":"bob","content":"new","timestamp":"2026-01-02T02:00:00+09:00"}),
    );
    write_msg(
        "future",
        json!({"id":"future","from":"alice","to":"bob","content":"later","timestamp":"2026-01-03T00:00:00+09:00"}),
    );
    write_msg(
        "bad_ts",
        json!({"id":"bad_ts","from":"alice","to":"bob","content":"fallback","timestamp":"not-a-time"}),
    );
    fs::write(inbox.join("bad.json"), "not json").unwrap();

    // Keep moved files fresh enough for archive retention while making
    // bad_ts stale only via its mtime fallback (27h before the sweep now).
    for name in [
        "stale",
        "slack_plain",
        "delegation",
        "human",
        "slack",
        "fresh",
        "future",
        "bad",
    ] {
        let path = inbox.join(format!("{name}.json"));
        set_mtime(&path, now.timestamp() as u64);
    }
    set_mtime(
        &inbox.join("bad_ts.json"),
        (now.timestamp() - 27 * 3600) as u64,
    );
    for (dir_name, file_name) in [
        ("expired", "old_expired.json"),
        ("processed", "old_processed.json"),
        ("quarantine", "old_quarantine.json"),
    ] {
        let dir = inbox.join(dir_name);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file_name);
        fs::write(&path, "{}").unwrap();
        set_mtime(&path, 1_577_836_800);
    }

    let result = bob.sweep_expired(Some(now), 24.0, 7, 30, 30);
    assert_eq!(result["expired"], json!(3));
    assert_eq!(result["protected"], json!(3));
    assert_eq!(result["quarantined"], json!(1));
    assert_eq!(result["deleted_expired"], json!(1));
    assert_eq!(result["deleted_processed"], json!(1));
    assert_eq!(result["deleted_quarantine"], json!(1));
    assert_eq!(result["errors"], json!(0));

    let mut remaining: Vec<String> = fs::read_dir(inbox)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".json"))
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            "delegation.json",
            "fresh.json",
            "future.json",
            "human.json",
            "slack.json"
        ]
    );
    assert!(inbox.join("expired/stale.json").is_file());
    assert!(inbox.join("expired/slack_plain.json").is_file());
    assert!(inbox.join("expired/bad_ts.json").is_file());
    assert!(inbox.join("quarantine/bad.json").is_file());
}
