use super::*;
use chrono::TimeZone;

fn fixed_clock() -> Clock {
    Arc::new(|| {
        FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .unwrap()
    })
}

#[test]
fn context_labels_match_v1() {
    assert_eq!(activity_context_from_trigger("heartbeat", ""), "heartbeat");
    assert_eq!(activity_context_from_trigger("inbox:x", "chat"), "inbox");
    assert_eq!(activity_context_from_trigger("task:a", ""), "task:a");
    assert_eq!(activity_context_from_trigger("cron:b", ""), "cron:b");
    assert_eq!(activity_context_from_trigger("message:hi", ""), "chat");
    assert_eq!(activity_context_from_trigger("goal:g0123456789", ""), "chat");
    assert_eq!(activity_context_from_trigger("manual", ""), "chat");
    assert_eq!(activity_context_from_trigger("", "chat"), "chat");
    assert_eq!(activity_context_from_trigger("", "heartbeat"), "heartbeat");
    assert_eq!(activity_context_from_trigger("custom", ""), "custom");
}

#[test]
fn log_serializes_truthy_fields_in_v1_order() {
    let dir = tempfile::tempdir().unwrap();
    let logger = ActivityLogger::with_clock_arc(dir.path().join("anima"), fixed_clock());
    let mut meta = Map::new();
    meta.insert("k".into(), json!("v"));
    let entry = logger
        .log(
            "message_sent",
            ActivityFields {
                content: "hi".into(),
                summary: "s".into(),
                from_person: "a".into(),
                to_person: "b".into(),
                channel: "c".into(),
                tool: "t".into(),
                via: "v".into(),
                ctx: Some("chat".into()),
                meta,
                origin: "o".into(),
                origin_chain: vec!["z".into()],
                safe: false,
            },
        )
        .unwrap();
    assert_eq!(entry.ts, "2026-01-02T03:04:05+09:00");
    let dict = entry.to_dict();
    let keys: Vec<&str> = dict.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "ts",
            "type",
            "content",
            "summary",
            "channel",
            "tool",
            "via",
            "meta",
            "origin",
            "origin_chain",
            "ctx",
            "from",
            "to"
        ]
    );
    let content =
        fs::read_to_string(dir.path().join("anima/activity_log/2026-01-02.jsonl")).unwrap();
    assert_eq!(
        content,
        "{\"ts\": \"2026-01-02T03:04:05+09:00\", \"type\": \"message_sent\", \"content\": \"hi\", \"summary\": \"s\", \"channel\": \"c\", \"tool\": \"t\", \"via\": \"v\", \"meta\": {\"k\": \"v\"}, \"origin\": \"o\", \"origin_chain\": [\"z\"], \"ctx\": \"chat\", \"from\": \"a\", \"to\": \"b\"}\n"
    );
}

#[test]
fn truncates_content_and_resolves_bound_context() {
    let dir = tempfile::tempdir().unwrap();
    let logger = ActivityLogger::with_clock_arc(dir.path().join("anima"), fixed_clock());
    logger.bind_context("heartbeat", "");
    let entry = logger
        .log(
            "tool_use",
            ActivityFields {
                content: "x".repeat(20_001),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(entry.ctx, "heartbeat");
    assert!(
        entry
            .content
            .ends_with("\n... (truncated 20,001 chars → 20,000)")
    );
}

#[test]
fn read_side_aliases_filters_and_paging() {
    let dir = tempfile::tempdir().unwrap();
    let anima = dir.path().join("anima");
    let log_dir = anima.join("activity_log");
    fs::create_dir_all(&log_dir).unwrap();
    let lines = [
        "{\"ts\":\"2026-01-01T00:00:00+09:00\",\"event\":\"dm_sent\",\"content\":\"a\",\"from\":\"alice\",\"to\":\"bob\",\"channel\":\"c\"}",
        "not json",
        "{\"timestamp\":\"2026-01-02T00:00:00+09:00\",\"type\":\"message_received\",\"content\":\"b\",\"from_person\":\"bob\",\"to_person\":\"alice\"}",
        "{\"ts\":\"2026-01-02T01:00:00+09:00\",\"type\":\"heartbeat\",\"content\":\"c\"}",
    ];
    fs::write(log_dir.join("2026-01-01.jsonl"), format!("{}\n", lines[0])).unwrap();
    fs::write(
        log_dir.join("2026-01-02.jsonl"),
        format!("{}\n{}\n{}\n", lines[1], lines[2], lines[3]),
    )
    .unwrap();
    let logger = ActivityLogger::with_clock_arc(anima, fixed_clock());
    let types = vec!["message_sent".to_string()];
    let entries = logger.recent(2, 10, Some(&types), None);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].r#type, "dm_sent");
    assert_eq!(entries[0].from_person, "alice");
    let all = logger.recent(2, 10, None, Some("alice"));
    assert_eq!(all.len(), 2);
    let page = logger.recent_page(2, None, 2, 0, None, None);
    assert_eq!(page.total, 3);
    assert_eq!(page.entries.len(), 2);
    assert!(page.has_more);
    assert_eq!(page.entries[0].r#type, "heartbeat");
}

#[test]
fn constructors_accessors_context_and_json_helpers() {
    let dir = tempfile::tempdir().unwrap();
    let anima = dir.path().join("alice");
    let logger = ActivityLogger::new(&anima);
    assert_eq!(logger.anima_dir(), anima);
    assert_eq!(logger.log_dir(), anima.join("activity_log"));
    assert_eq!(logger.anima_name(), "alice");
    assert_eq!(logger.resolve_context(None), "");
    assert_eq!(logger.resolve_context(Some("explicit")), "explicit");
    logger.bind_context("heartbeat", "chat");
    assert_eq!(logger.resolve_context(None), "heartbeat");
    assert_eq!(logger.resolve_context(Some("override")), "override");
    logger.clear_context();
    assert_eq!(logger.resolve_context(None), "");

    let with_clock = ActivityLogger::with_clock(&anima, || {
        FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .unwrap()
    });
    let entry = with_clock
        .log(
            "message_sent",
            ActivityFields {
                summary: "hello".into(),
                from_person: "alice".into(),
                to_person: "bob".into(),
                ctx: Some("chat".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let api = entry.to_api_dict("");
    assert_eq!(api["id"], "alice:2026-01-02T03:04:05+09:00:message_sent:0");
    assert_eq!(api["anima"], "alice");
    assert_eq!(api["summary"], "hello");
    assert_eq!(api["from_person"], "alice");
    assert_eq!(api["to_person"], "bob");
    assert_eq!(api["ctx"], "chat");
    assert_eq!(entry_json(&entry), entry.to_value());
    assert_eq!(resolve_type_filter(None), None);
    let types = vec![
        "message_sent".to_string(),
        "dm_sent".to_string(),
        "other".to_string(),
    ];
    assert_eq!(
        resolve_type_filter(Some(&types)),
        Some(vec![
            "message_sent".to_string(),
            "dm_sent".to_string(),
            "other".to_string()
        ])
    );
}

const TOOL_USE_PAYLOAD: &str = r#"{"event": "anima.tool_activity", "data": {"name": "alice", "type": "tool_use", "kind": "tool_use", "tool": "Bash", "is_error": true, "summary": "summary", "content": "content", "from_person": "alice", "to_person": "bob", "channel": "chat", "ctx": "chat", "ts": "2026-01-02T03:04:05+09:00", "meta": {"is_error": true}}}"#;

fn sample_entry(event_type: &str) -> ActivityEntry {
    let mut meta = Map::new();
    meta.insert("is_error".into(), json!(true));
    ActivityEntry {
        ts: "2026-01-02T03:04:05+09:00".into(),
        r#type: event_type.into(),
        content: "content".into(),
        summary: "summary".into(),
        from_person: "alice".into(),
        to_person: "bob".into(),
        channel: "chat".into(),
        tool: "Bash".into(),
        via: String::new(),
        meta,
        origin: String::new(),
        origin_chain: Vec::new(),
        ctx: "chat".into(),
        line_number: 0,
        anima_name: "alice".into(),
    }
}

fn fake_limiter(now: Arc<Mutex<f64>>) -> LiveEventRateLimiter {
    let clock: MonotonicClock = Arc::new(move || *now.lock().unwrap());
    LiveEventRateLimiter::with_clock(3.0, 5.0, clock)
}

#[test]
fn live_event_sink_gets_v1_payload_in_key_order() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().canonicalize().unwrap();
    let logger = ActivityLogger::with_clock_arc(data_root.join("animas/alice"), fixed_clock());
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: LiveEventSink = {
        let captured = Arc::clone(&captured);
        Arc::new(move |payload| captured.lock().unwrap().push(payload.clone()))
    };
    let limiter = fake_limiter(Arc::new(Mutex::new(0.0)));
    logger.emit_live_event_inner(&sample_entry("tool_use"), Some(&sink), &limiter);
    let frames = captured.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(serialize_json_compact(&frames[0]), TOOL_USE_PAYLOAD);
    assert!(
        !data_root.join("run/events").exists(),
        "a successful sink must not write a fallback file"
    );
}

#[test]
fn live_event_without_sink_writes_fallback_file_as_raw_json() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().canonicalize().unwrap();
    let logger = ActivityLogger::with_clock_arc(data_root.join("animas/alice"), fixed_clock());
    let limiter = fake_limiter(Arc::new(Mutex::new(0.0)));
    logger.emit_live_event_inner(&sample_entry("tool_use"), None, &limiter);
    let event_dir = data_root.join("run/events/alice");
    let files: Vec<PathBuf> = fs::read_dir(&event_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let name = files[0].file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("ta_") && name.ends_with(".json"));
    assert_eq!(name.len(), "ta_".len() + 8 + ".json".len());
    assert_eq!(fs::read_to_string(&files[0]).unwrap(), TOOL_USE_PAYLOAD);
}

#[test]
fn panicking_sink_falls_back_to_event_file() {
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().canonicalize().unwrap();
    let logger = ActivityLogger::with_clock_arc(data_root.join("animas/alice"), fixed_clock());
    let sink: LiveEventSink = Arc::new(|_| panic!("sink failed"));
    let limiter = fake_limiter(Arc::new(Mutex::new(0.0)));
    logger.emit_live_event_inner(&sample_entry("tool_use"), Some(&sink), &limiter);
    let event_dir = data_root.join("run/events/alice");
    let files: Vec<PathBuf> = fs::read_dir(&event_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(fs::read_to_string(&files[0]).unwrap(), TOOL_USE_PAYLOAD);
}

#[test]
fn live_rate_limiter_drops_then_reports_dropped_and_lifecycle_bypasses() {
    let now = Arc::new(Mutex::new(0.0f64));
    let limiter = fake_limiter(Arc::clone(&now));
    for _ in 0..5 {
        assert_eq!(limiter.allow("alice"), (true, 0));
    }
    assert_eq!(limiter.allow("alice"), (false, 0));
    assert_eq!(limiter.allow("bob"), (true, 0));

    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().canonicalize().unwrap();
    let logger = ActivityLogger::with_clock_arc(data_root.join("animas/alice"), fixed_clock());
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sink: LiveEventSink = {
        let captured = Arc::clone(&captured);
        Arc::new(move |payload| captured.lock().unwrap().push(payload.clone()))
    };

    // Lifecycle types emit even when the bucket is empty and do not consume/drop tokens.
    logger.emit_live_event_inner(&sample_entry("task_updated"), Some(&sink), &limiter);
    assert_eq!(captured.lock().unwrap().len(), 1);
    assert!(
        !captured.lock().unwrap()[0]["data"]
            .as_object()
            .unwrap()
            .contains_key("dropped")
    );

    // One refill token; the next allowed event carries the accumulated drop count last.
    *now.lock().unwrap() = 0.4;
    logger.emit_live_event_inner(&sample_entry("tool_use"), Some(&sink), &limiter);
    {
        let frames = captured.lock().unwrap();
        assert_eq!(frames.len(), 2);
        let data = frames[1]["data"].as_object().unwrap();
        let keys: Vec<&str> = data.keys().map(String::as_str).collect();
        assert_eq!(keys.last(), Some(&"dropped"));
        assert_eq!(data.get("dropped"), Some(&json!(1)));
    }

    // The immediate following event drops again.
    logger.emit_live_event_inner(&sample_entry("tool_use"), Some(&sink), &limiter);
    assert_eq!(captured.lock().unwrap().len(), 2);
}

#[test]
fn event_file_drain_broadcasts_in_order_and_removes_all_files() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("run/events");
    let alice = base.join("alice");
    fs::create_dir_all(&alice).unwrap();
    fs::write(
        alice.join("ta_00000001.json"),
        r#"{"event": "anima.tool_activity", "data": {"name": "alice", "seq": 1}}"#,
    )
    .unwrap();
    fs::write(
        alice.join("ta_00000002.json"),
        r#"{"event": "anima.tool_activity", "data": {"name": "alice", "seq": 2}}"#,
    )
    .unwrap();
    fs::write(alice.join("ta_00000003.json"), "{not json").unwrap();
    fs::write(alice.join("ta_00000004.json"), "[1, 2]").unwrap();

    let hub = crate::web_events::EventHub::new();
    let (_, mut rx) = hub.connect();
    drain_event_files(&base, &hub);
    let mut frames = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        frames.push(frame);
    }
    assert_eq!(frames.len(), 2);
    let first: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(first["type"], "anima.tool_activity");
    assert_eq!(first["data"]["seq"], 1);
    let second: Value = serde_json::from_str(&frames[1]).unwrap();
    assert_eq!(second["type"], "anima.tool_activity");
    assert_eq!(second["data"]["seq"], 2);
    assert_eq!(fs::read_dir(&alice).unwrap().count(), 0);
}
