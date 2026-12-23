use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxumPath, State};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tempfile::tempdir;

use crate::rt::activity::Clock;
use crate::rt::config::{Config, UserAliasConfig};
use crate::rt::model::Message;

use super::board::{board_name_is_valid, route_to_board};
use super::client::{SlackClient, per_anima_bot_token, shared_bot_token};
use super::dedupe::{DedupState, is_duplicate_ts};
use super::human::{
    HumanRecord, MirrorRecord, aliased_slack_users, record_human, record_human_slack_delivery,
    record_human_slack_thread, record_inbound_slack_mirror, resolve_slack_person,
    strip_thread_context, timeline_month_path,
};
use super::inbound::{AppIdentity, SlackInboundState, handle_event};
use super::notification::{route_thread_reply, sanitize_slack_reply};
use super::text::{
    alias_user_ids, build_slack_annotation, cache_user_name, cached_user_name, clean_slack_markup,
    detect_external_addressees, detect_mention_intent, detect_plain_anima_mentions,
    detect_slack_intent, fetch_thread_context, known_anima_names, mentions_registered_bot,
    resolve_channel_name, resolve_slack_mentions, user_name_snapshot,
};

fn base_clock() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-02-03T04:05:06.123456+09:00").expect("fixed clock")
}

type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

#[derive(Clone)]
struct FakeSlack {
    calls: CallLog,
}

async fn fake_slack_api(
    State(fake): State<FakeSlack>,
    AxumPath(method): AxumPath<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    fake.calls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((method.clone(), body.clone()));
    let response = match method.as_str() {
        "auth.test" => json!({"ok": true, "user_id": "U_BOT"}),
        "conversations.replies" => {
            let cursor = body.get("cursor").and_then(Value::as_str).unwrap_or("");
            if cursor.is_empty() {
                json!({
                    "ok": true,
                    "messages": [{"user": "UDISPLAY", "text": "Parent <#C1|ops>"}],
                    "response_metadata": {"next_cursor": "page2"}
                })
            } else {
                json!({
                    "ok": true,
                    "messages": [{"user": "UREAL", "text": "Child"}],
                    "response_metadata": {"next_cursor": ""}
                })
            }
        }
        "conversations.info" => json!({"ok": true, "channel": {"name": "ops"}}),
        "users.info" => match body.get("user").and_then(Value::as_str).unwrap_or("") {
            "UDISPLAY" => json!({
                "ok": true,
                "user": {
                    "profile": {"display_name": "Display"},
                    "real_name": "Real Name",
                    "name": "display_name"
                }
            }),
            "UREAL" => json!({
                "ok": true,
                "user": {"real_name": "Real Name", "name": "real_name"}
            }),
            "UNAME" => json!({"ok": true, "user": {"name": "name_only"}}),
            "UEMPTY" => json!({"ok": true, "user": {}}),
            "UERR" => json!({"ok": false, "error": "user_not_found"}),
            _ => json!({"ok": false, "error": "unknown_user"}),
        },
        _ => json!({"ok": false, "error": "unknown_method"}),
    };
    Json(response)
}

fn hub_config(company: &str) -> Config {
    let mut config = Config::default();
    config.extra.insert(
        "hub".to_string(),
        json!({"timeline_enabled": true, "company": company}),
    );
    config
}

fn alias_config(slack_user_id: &str) -> Config {
    let mut config = hub_config("Co");
    config.external_messaging.user_aliases.insert(
        "alice".to_string(),
        UserAliasConfig {
            slack_user_id: slack_user_id.to_string(),
            ..UserAliasConfig::default()
        },
    );
    config
}

fn sequential_state(data_dir: &std::path::Path) -> SlackInboundState {
    let counter = Arc::new(AtomicU64::new(1));
    SlackInboundState::new(data_dir)
        .with_clock(base_clock)
        .with_monotonic(|| 100.0)
        .with_id_source(move || format!("{:016x}", counter.fetch_add(1, Ordering::SeqCst)))
}

fn sample_message(id: &str, from: &str, content: &str) -> Message {
    Message {
        id: id.to_string(),
        thread_id: String::new(),
        reply_to: String::new(),
        from_person: from.to_string(),
        to_person: "sakura".to_string(),
        kind: "message".to_string(),
        content: content.to_string(),
        attachments: Vec::new(),
        intent: "question".to_string(),
        timestamp: "2026-02-03T04:05:06.123456+09:00".to_string(),
        source: "slack".to_string(),
        source_message_id: String::new(),
        external_user_id: "U_ALICE".to_string(),
        external_channel_id: "C1".to_string(),
        external_thread_ts: String::new(),
        origin_chain: Vec::new(),
        meta: Map::new(),
    }
}

#[test]
fn state_builders_identity_and_dedupe_helpers() {
    let dir = tempdir().expect("tempdir");
    let clock: Clock = Arc::new(base_clock);
    let state = SlackInboundState::new(dir.path())
        .with_clock_arc(clock)
        .with_monotonic(|| 42.0)
        .with_id_source(|| "fixed-id".to_string())
        .with_slack_base_url("http://example.test///");
    assert_eq!(state.data_dir(), dir.path());
    assert_eq!(
        state.clock()().to_rfc3339(),
        "2026-02-03T04:05:06.123456+09:00"
    );
    assert_eq!(state.monotonic_secs(), 42.0);
    assert_eq!(state.next_id(), "fixed-id");
    assert_eq!(super::client::slack_base_url(&state), "http://example.test");
    state.register_bot_user("sakura", "U_BOT");
    assert_eq!(
        state.bot_user_ids().get("sakura").map(String::as_str),
        Some("U_BOT")
    );
    state.remove_bot_user("sakura");
    assert!(state.bot_user_ids().is_empty());
    assert!(state.dedupe_state().is_empty());
    assert!(state.board_dedupe_state().is_empty());

    let shared = AppIdentity::shared("U_SHARED");
    assert_eq!(shared.name, "__shared__");
    assert_eq!(shared.bot_user_id, "U_SHARED");
    assert_eq!(shared.token, "");
    let per_anima = AppIdentity::per_anima("sumire", "U_SUM");
    assert_eq!(per_anima.name, "sumire");
    assert_eq!(per_anima.bot_user_id, "U_SUM");
    let default_identity = AppIdentity::default();
    assert_eq!(default_identity.app_id, "");

    let mut dedupe = DedupState::default();
    assert!(!dedupe.is_duplicate_ts("h", "1", 100.0));
    assert!(dedupe.is_duplicate_ts("h", "1", 100.0));
    assert_eq!(dedupe.snapshot_keys(100.0), vec!["h:1".to_string()]);
    assert!(dedupe.snapshot_keys(111.0).is_empty());
    assert!(!dedupe.is_duplicate_ts("", "2", 111.0));
    assert_eq!(dedupe.snapshot_keys(111.0), vec!["2".to_string()]);
    let shared_dedupe = Arc::new(Mutex::new(DedupState::default()));
    assert!(!is_duplicate_ts(&shared_dedupe, "n", "3", 200.0));
    assert!(is_duplicate_ts(&shared_dedupe, "n", "3", 200.0));
    assert_eq!(
        shared_dedupe
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_keys(200.0),
        vec!["n:3".to_string()]
    );
}

#[test]
fn board_routing_and_name_validation() {
    let dir = tempdir().expect("tempdir");
    let channels = dir.path().join("shared").join("channels");
    fs::create_dir_all(&channels).expect("channels dir");
    fs::write(channels.join("ops.meta.json"), "{}").expect("meta");
    fs::write(channels.join("closed.jsonl"), "").expect("closed jsonl");
    fs::write(channels.join("closed.meta.json"), r#"{"closed": true}"#).expect("closed meta");
    fs::write(channels.join("broken.jsonl"), "").expect("broken jsonl");
    fs::write(channels.join("broken.meta.json"), "{").expect("broken meta");
    fs::write(
        channels.join("dupe.jsonl"),
        "{\"request_id\": \"slack:3.0\"}\n",
    )
    .expect("dupe jsonl");

    let mut config = Config::default();
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_OPS".to_string(), "ops".to_string());
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_CLOSED".to_string(), "closed".to_string());
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_BROKEN".to_string(), "broken".to_string());
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_DUPE".to_string(), "dupe".to_string());
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_MISSING".to_string(), "missing".to_string());
    config
        .external_messaging
        .slack
        .board_mapping
        .insert("C_BAD".to_string(), "Bad".to_string());

    assert!(board_name_is_valid("ops"));
    assert!(board_name_is_valid("a_1-2"));
    assert!(board_name_is_valid(&"a".repeat(31)));
    assert!(!board_name_is_valid(&"a".repeat(32)));
    assert!(!board_name_is_valid(""));
    assert!(!board_name_is_valid("Ops"));
    assert!(!board_name_is_valid("bad name"));
    assert!(!board_name_is_valid("9bad"));

    let state = sequential_state(dir.path());
    assert!(route_to_board(
        &state, &config, "C_OPS", "hello", "Alice", "1.0", "user"
    ));
    let lines: Vec<Value> = fs::read_to_string(channels.join("ops.jsonl"))
        .expect("ops jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("board json"))
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["text"], "hello");
    assert_eq!(lines[0]["from"], "Alice");
    assert_eq!(lines[0]["source"], "slack");
    assert_eq!(lines[0]["id"], "0000000000000001");
    assert_eq!(lines[0]["kind"], "external_user");
    assert_eq!(lines[0]["request_id"], "slack:1.0");
    assert_eq!(lines[0]["ts"], "2026-02-03T04:05:06.123456+09:00");

    assert!(!route_to_board(
        &state, &config, "C_OPS", "again", "Alice", "1.0", "user"
    ));
    assert!(route_to_board(
        &state, &config, "C_OPS", "bot text", "", "2.0", "bot"
    ));
    let lines: Vec<Value> = fs::read_to_string(channels.join("ops.jsonl"))
        .expect("ops jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("board json"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["from"], "slack");
    assert_eq!(lines[1]["kind"], "external_bot");

    assert!(!route_to_board(
        &state, &config, "C_CLOSED", "closed", "Alice", "9.0", "user"
    ));
    assert_eq!(
        fs::read_to_string(channels.join("closed.jsonl")).expect("closed"),
        ""
    );
    assert!(!route_to_board(
        &state, &config, "C_BROKEN", "broken", "Alice", "10.0", "user"
    ));
    assert_eq!(
        fs::read_to_string(channels.join("broken.jsonl")).expect("broken"),
        ""
    );
    assert!(!route_to_board(
        &state, &config, "C_DUPE", "dupe", "Alice", "3.0", "user"
    ));
    assert_eq!(
        fs::read_to_string(channels.join("dupe.jsonl"))
            .expect("dupe")
            .lines()
            .count(),
        1
    );
    assert!(!route_to_board(
        &state,
        &config,
        "C_MISSING",
        "missing",
        "Alice",
        "4.0",
        "user"
    ));
    assert!(!route_to_board(
        &state, &config, "C_BAD", "bad", "Alice", "5.0", "user"
    ));
    assert!(state.board_dedupe_state().contains(&"5.0".to_string()));
}

#[test]
fn human_timeline_and_mirror_helpers() {
    let config = alias_config(" U_ALICE ");
    let aliases = aliased_slack_users(&config);
    assert_eq!(aliases.get("U_ALICE").map(String::as_str), Some("alice"));
    assert_eq!(
        resolve_slack_person(&config, "U_ALICE").as_deref(),
        Some("alice")
    );
    assert_eq!(resolve_slack_person(&config, ""), None);
    assert_eq!(resolve_slack_person(&config, "U_OTHER"), None);
    let ids = alias_user_ids(&config);
    assert_eq!(ids, BTreeSet::from([" U_ALICE ".to_string()]));

    assert_eq!(strip_thread_context(""), "");
    assert_eq!(
        strip_thread_context("[Thread context — x]\n  A: hi\n[/Thread context]\n\nhello\n"),
        "hello"
    );
    assert_eq!(
        strip_thread_context(
            "[Thread context — first]\n  A: one\n[/Thread context]\n\nhello\n[Thread context — second]\n  B: two\n[/Thread context]\n"
        ),
        "hello\n[Thread context — second]\n  B: two\n[/Thread context]"
    );
    assert_eq!(strip_thread_context("hello\n[slack:DM]\n"), "hello");

    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("animas/sakura")).expect("sakura dir");
    fs::write(
        dir.path().join("animas/sakura/status.json"),
        r#"{"company": "Co"}"#,
    )
    .expect("sakura status");
    fs::create_dir_all(dir.path().join("animas/sumire")).expect("sumire dir");
    fs::write(
        dir.path().join("animas/sumire/status.json"),
        r#"{"company": "Other"}"#,
    )
    .expect("sumire status");
    let timeline_path = dir.path().join("shared/timeline/2026-02.jsonl");
    fs::create_dir_all(dir.path().join("shared/timeline")).expect("timeline dir");
    let seed_about = "tl_0123456789abcdef";
    fs::write(
        &timeline_path,
        format!("{{\"id\": \"{seed_about}\", \"company\": \"Co\", \"kind\": \"notified\", \"key\": \"notif-key-1\"}}\n"),
    )
    .expect("timeline seed");
    assert_eq!(
        timeline_month_path(dir.path(), "2026-02-03T04:05:06+09:00"),
        timeline_path
    );

    let record_config = alias_config("U_ALICE");
    let state = sequential_state(dir.path());
    let missing_about = "tl_00000000000000aa";
    let invalid = [
        HumanRecord {
            person: "",
            anima: "sakura",
            text: "hello",
            via: "slack",
            about: None,
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "sakura",
            text: "   ",
            via: "slack",
            about: None,
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "sakura",
            text: "hello",
            via: "bad via",
            about: None,
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "sakura",
            text: "hello",
            via: "slack",
            about: Some("TL_0123456789ABCDEF"),
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "sakura",
            text: "hello",
            via: "slack",
            about: Some(missing_about),
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "sumire",
            text: "hello",
            via: "slack",
            about: None,
            reference: None,
        },
        HumanRecord {
            person: "alice",
            anima: "missing",
            text: "hello",
            via: "slack",
            about: None,
            reference: None,
        },
    ];
    for record in invalid {
        assert!(record_human(&state, &record_config, record).is_none());
    }
    assert_eq!(
        fs::read_to_string(&timeline_path)
            .expect("timeline")
            .lines()
            .count(),
        1
    );

    let id = record_human(
        &state,
        &record_config,
        HumanRecord {
            person: "alice",
            anima: "sakura",
            text: "  hello  ",
            via: "slack",
            about: Some(seed_about),
            reference: Some("msg-1"),
        },
    )
    .expect("record human");
    assert_eq!(id, "tl_0000000000000001");
    let lines: Vec<Value> = fs::read_to_string(&timeline_path)
        .expect("timeline")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("timeline json"))
        .collect();
    assert_eq!(lines.len(), 2);
    let item = &lines[1];
    assert_eq!(item["id"], id);
    assert_eq!(item["from"], "alice");
    assert_eq!(item["company"], "Co");
    assert_eq!(item["kind"], "human");
    assert_eq!(item["text"], "hello");
    assert_eq!(item["about"], seed_about);
    assert_eq!(item["ref"], "msg-1");
    assert_eq!(item["to"], "sakura");
    assert_eq!(item["via"], "slack");
    assert_eq!(item["source"], "human");
    assert_eq!(item["urgent"], false);

    let msg = sample_message("msg-2", "slack:U_ALICE", "raw");
    record_human_slack_delivery(
        &state,
        &record_config,
        Some(&msg),
        "sakura",
        " raw text ",
        "U_ALICE",
    );
    let last = fs::read_to_string(&timeline_path)
        .expect("timeline")
        .lines()
        .last()
        .map(|line| serde_json::from_str::<Value>(line).expect("timeline json"))
        .expect("last timeline");
    assert_eq!(last["from"], "alice");
    assert_eq!(last["text"], "raw text");
    assert_eq!(last["via"], "slack");
    assert_eq!(last["ref"], "msg-2");
    assert_eq!(last["about"], Value::Null);

    let count_before = fs::read_to_string(&timeline_path)
        .expect("timeline")
        .lines()
        .count();
    record_human_slack_delivery(&state, &record_config, None, "sakura", "raw", "U_ALICE");
    record_human_slack_delivery(
        &state,
        &record_config,
        Some(&msg),
        "sakura",
        "raw",
        "U_OTHER",
    );
    assert_eq!(
        fs::read_to_string(&timeline_path)
            .expect("timeline")
            .lines()
            .count(),
        count_before
    );

    let thread_msg = sample_message("msg-3", "slack:U_ALICE", "reply");
    record_human_slack_thread(
        &state,
        &record_config,
        Some(&thread_msg),
        "sakura",
        "approved",
        "U_ALICE",
        Some(seed_about),
    );
    let last = fs::read_to_string(&timeline_path)
        .expect("timeline")
        .lines()
        .last()
        .map(|line| serde_json::from_str::<Value>(line).expect("timeline json"))
        .expect("last timeline");
    assert_eq!(last["text"], "approved");
    assert_eq!(last["via"], "slack_thread");
    assert_eq!(last["about"], seed_about);
    assert_eq!(last["ref"], "msg-3");

    let mirror_state = sequential_state(dir.path());
    let mirror_text =
        "[Thread context — x]\n  A: hi\n[/Thread context]\n\nhello mirror\n[slack:C1]";
    record_inbound_slack_mirror(
        &mirror_state,
        &record_config,
        MirrorRecord {
            anima_name: "sakura",
            text: mirror_text,
            slack_user_id: "U_ALICE",
            channel_id: "C1",
            thread_ts: "",
            source_message_id: "1700.0",
        },
    );
    let activity_path = dir
        .path()
        .join("animas/sakura/activity_log/2026-02-03.jsonl");
    let lines: Vec<Value> = fs::read_to_string(&activity_path)
        .expect("activity")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("activity json"))
        .collect();
    let activity = lines.last().expect("last activity");
    assert_eq!(activity["type"], "human_reply");
    assert_eq!(activity["content"], "hello mirror");
    assert_eq!(activity["from"], "U_ALICE");
    assert_eq!(activity["channel"], "slack");
    assert_eq!(activity["ctx"], "chat");
    assert_eq!(activity["meta"]["thread_ts"], "1700.0");
    assert_eq!(activity["meta"]["external_channel_id"], "C1");
    assert_eq!(activity["meta"]["mirror"], "slack_inbound");

    let lines_before = fs::read_to_string(&activity_path)
        .expect("activity")
        .lines()
        .count();
    record_inbound_slack_mirror(
        &mirror_state,
        &record_config,
        MirrorRecord {
            anima_name: "sakura",
            text: "hello",
            slack_user_id: "U_OTHER",
            channel_id: "C1",
            thread_ts: "1700.0",
            source_message_id: "1701.0",
        },
    );
    record_inbound_slack_mirror(
        &mirror_state,
        &record_config,
        MirrorRecord {
            anima_name: "sakura",
            text: "[Thread context — x]\n  A: hi\n[/Thread context]\n",
            slack_user_id: "U_ALICE",
            channel_id: "C1",
            thread_ts: "1700.0",
            source_message_id: "1702.0",
        },
    );
    assert_eq!(
        fs::read_to_string(&activity_path)
            .expect("activity")
            .lines()
            .count(),
        lines_before
    );
}

#[tokio::test]
async fn notification_reply_and_sanitizer() {
    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("animas/sakura")).expect("sakura dir");
    fs::write(
        dir.path().join("animas/sakura/status.json"),
        r#"{"company": "Co"}"#,
    )
    .expect("status");
    fs::create_dir_all(dir.path().join("run")).expect("run dir");
    let seed_about = "tl_0123456789abcdef";
    fs::create_dir_all(dir.path().join("shared/timeline")).expect("timeline dir");
    fs::write(
        dir.path().join("shared/timeline/2026-02.jsonl"),
        format!(
            "{{\"id\": \"{seed_about}\", \"company\": \"Co\", \"kind\": \"notified\", \"key\": \"notif-key-1\", \"callback_id\": \"cb-123\"}}\n"
        ),
    )
    .expect("timeline seed");
    let mapping = json!({
        "1700000000.000999": {
            "anima": "sakura",
            "channel": "C_NOTIF",
            "notification_text": "Approval needed for deploy\nplease reply",
            "notification_key": "notif-key-1",
            "callback_id": "cb-123"
        }
    });
    fs::write(
        dir.path().join("run/notification_map.json"),
        mapping.to_string(),
    )
    .expect("mapping");

    let config = alias_config("U_ALICE");
    let state = sequential_state(dir.path());
    cache_user_name(&state, "U_ALICE", "Alice");
    cache_user_name(&state, "U1", "Alice");
    assert_eq!(
        cached_user_name(&state, "U_ALICE").as_deref(),
        Some("Alice")
    );
    assert_eq!(
        user_name_snapshot(&state)
            .get("U_ALICE")
            .map(String::as_str),
        Some("Alice")
    );

    let sanitized = sanitize_slack_reply(&state, "<@U1> *bold* _ital_ ~strike~ `code`").await;
    assert_eq!(sanitized, "@Alice bold ital strike code");
    assert_eq!(sanitize_slack_reply(&state, "   ").await, "");
    let long = sanitize_slack_reply(&state, &"x".repeat(4001)).await;
    assert_eq!(long.chars().count(), 4000);

    let event = json!({
        "thread_ts": "1700000000.000999",
        "text": "Yes _please_ *go*",
        "user": "U_ALICE",
        "channel": "C_NOTIF"
    });
    let route = route_thread_reply(&state, &config, "", &event).await;
    assert!(route.routed);
    let message_id = route.message_id.expect("message id");
    let inbox_path = dir
        .path()
        .join("shared/inbox/sakura")
        .join(format!("{message_id}.json"));
    let message: Value =
        serde_json::from_str(&fs::read_to_string(&inbox_path).expect("inbox")).expect("inbox json");
    assert_eq!(
        message["content"],
        "[Thread context — this is a reply to a call_human notification]\n  sakura: Approval needed for deploy please reply\n[/Thread context]\n\nYes please go"
    );
    assert_eq!(message["intent"], "question");
    assert_eq!(message["source"], "slack");
    assert_eq!(message["external_thread_ts"], "1700000000.000999");

    let timeline: Vec<Value> = fs::read_to_string(dir.path().join("shared/timeline/2026-02.jsonl"))
        .expect("timeline")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("timeline json"))
        .collect();
    let human = timeline.last().expect("human item");
    assert_eq!(human["from"], "alice");
    assert_eq!(human["text"], "Yes please go");
    assert_eq!(human["via"], "slack_thread");
    assert_eq!(human["about"], seed_about);
    assert_eq!(human["ref"], message_id);

    let activity: Vec<Value> = fs::read_to_string(
        dir.path()
            .join("animas/sakura/activity_log/2026-02-03.jsonl"),
    )
    .expect("activity")
    .lines()
    .map(|line| serde_json::from_str::<Value>(line).expect("activity json"))
    .collect();
    let activity = activity.last().expect("activity line");
    assert_eq!(activity["type"], "human_reply");
    assert_eq!(activity["content"], "Yes please go");
    assert_eq!(activity["from"], "Alice");
    assert_eq!(activity["via"], "slack");
    assert_eq!(activity["meta"]["thread_ts"], "1700000000.000999");
    assert_eq!(activity["meta"]["callback_id"], "cb-123");
    assert!(
        dir.path()
            .join("animas/sakura/state/external_reply_grants.json")
            .is_file()
    );

    assert!(
        !route_thread_reply(&state, &config, "", &json!({"text": "x"}))
            .await
            .routed
    );
    assert!(
        !route_thread_reply(
            &state,
            &config,
            "",
            &json!({"thread_ts": "1700000000.000999", "text": "   ", "user": "U_ALICE"})
        )
        .await
        .routed
    );
    assert!(
        !route_thread_reply(
            &state,
            &config,
            "",
            &json!({"thread_ts": "unknown", "text": "x"})
        )
        .await
        .routed
    );
    fs::write(
        dir.path().join("run/notification_map.json"),
        json!({"bad": {"channel": "C1"}}).to_string(),
    )
    .expect("malformed mapping");
    assert!(
        !route_thread_reply(
            &state,
            &config,
            "",
            &json!({"thread_ts": "bad", "text": "x"})
        )
        .await
        .routed
    );
}

#[test]
fn token_resolution_wrappers() {
    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("shared")).expect("shared");
    fs::write(
        dir.path().join("shared/credentials.json"),
        r#"{"SLACK_BOT_TOKEN": "xoxb-shared", "SLACK_BOT_TOKEN__sumire": "xoxb-sumire"}"#,
    )
    .expect("credentials");
    assert_eq!(shared_bot_token(dir.path()), "xoxb-shared");
    assert_eq!(per_anima_bot_token(dir.path(), "sumire"), "xoxb-sumire");
    assert_eq!(per_anima_bot_token(dir.path(), ""), "");
}

#[test]
fn text_helpers_cover_intent_markup_and_plain_mentions() {
    assert_eq!(detect_slack_intent("hi", "D1", ""), "question");
    assert_eq!(
        detect_slack_intent("hi <@U_BOT>", "C1", "U_BOT"),
        "question"
    );
    assert_eq!(detect_slack_intent("hi", "C1", "U_BOT"), "");
    let aliases = BTreeSet::from(["U_ALI".to_string()]);
    assert_eq!(
        detect_mention_intent("hi <@U_BOT>", "U_BOT", &aliases),
        "question"
    );
    assert_eq!(
        detect_mention_intent("hi <@U_ALI>", "U_BOT", &aliases),
        "question"
    );
    assert_eq!(detect_mention_intent("hi", "U_BOT", &aliases), "");

    let bots = IndexMap::from([
        ("sumire".to_string(), "U_SUM".to_string()),
        ("shared".to_string(), "U_SHARED".to_string()),
        ("empty".to_string(), String::new()),
    ]);
    assert!(mentions_registered_bot("hi <@U_SUM>", &bots, &[]));
    assert!(!mentions_registered_bot("hi <@U_SUM>", &bots, &["sumire"]));
    assert!(!mentions_registered_bot(
        "hi <@U_SHARED>",
        &bots,
        &["shared"]
    ));
    assert!(!mentions_registered_bot("hi", &bots, &[]));

    let mut alias_map = IndexMap::new();
    alias_map.insert("U1".to_string(), "Alice".to_string());
    assert_eq!(
        clean_slack_markup(
            "Hi <@U1> in <#C2|ops> <#C3> <https://ex.test|Link> <https://bare.test> &amp;",
            &alias_map
        ),
        "Hi @Alice in #ops #C3 Link (https://ex.test) https://bare.test &"
    );
    assert_eq!(clean_slack_markup("", &alias_map), "");

    let dm = build_slack_annotation("D1", false, "", &[]);
    assert_eq!(dm, "[slack:DM]\n");
    let mentioned = build_slack_annotation("C1", true, "ops", &["Ext".to_string()]);
    assert!(mentioned.contains("#ops"));
    assert!(!mentioned.contains("@Ext"));
    let no_mention = build_slack_annotation("C1", false, "ops", &["Ext".to_string()]);
    assert!(no_mention.contains("#ops"));
    assert!(no_mention.contains("@Ext"));
    let no_channel = build_slack_annotation("C1", false, "", &[]);
    assert!(!no_channel.is_empty());

    let mut config = Config::default();
    config.external_messaging.user_aliases.insert(
        "alice".to_string(),
        UserAliasConfig {
            slack_user_id: "U_ALI".to_string(),
            ..UserAliasConfig::default()
        },
    );
    config
        .external_messaging
        .user_aliases
        .insert("empty".to_string(), UserAliasConfig::default());
    assert_eq!(
        alias_user_ids(&config),
        BTreeSet::from(["U_ALI".to_string()])
    );

    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("animas/sakura")).expect("sakura dir");
    fs::write(dir.path().join("animas/sakura/IDENTITY.md"), "sakura").expect("identity");
    fs::create_dir_all(dir.path().join("animas/sumire")).expect("sumire dir");
    fs::write(dir.path().join("animas/sumire/IDENTITY.md"), "sumire").expect("identity");
    fs::write(
        dir.path().join("animas/sumire/status.json"),
        r#"{"enabled": false}"#,
    )
    .expect("status");
    fs::create_dir_all(dir.path().join("animas/other")).expect("other dir");
    let state = SlackInboundState::new(dir.path()).with_monotonic(|| 0.0);
    assert_eq!(known_anima_names(&state), vec!["sakura".to_string()]);
    assert_eq!(
        detect_plain_anima_mentions(&state, "hi @Sakura and @sumire and @nobody"),
        vec!["sakura".to_string()]
    );
    assert!(detect_plain_anima_mentions(&state, "no mentions").is_empty());
    assert!(detect_plain_anima_mentions(&state, "").is_empty());
    cache_user_name(&state, "U_CACHE", "Cached");
    assert_eq!(
        cached_user_name(&state, "U_CACHE").as_deref(),
        Some("Cached")
    );
    assert_eq!(
        user_name_snapshot(&state)
            .get("U_CACHE")
            .map(String::as_str),
        Some("Cached")
    );
}

#[tokio::test]
async fn slack_client_success_pagination_and_text_resolution() {
    let dir = tempdir().expect("tempdir");
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = Router::new()
        .route("/api/{method}", post(fake_slack_api))
        .with_state(FakeSlack {
            calls: calls.clone(),
        });
    let _server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let state = SlackInboundState::new(dir.path())
        .with_clock(base_clock)
        .with_slack_base_url(format!("http://{addr}"));
    let client = SlackClient::new(&state, "tok");
    assert_eq!(client.auth_test().await, "U_BOT");
    let replies = client
        .thread_replies("C1", "1700000000.000999")
        .await
        .expect("replies");
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["text"], "Parent <#C1|ops>");
    assert_eq!(replies[1]["text"], "Child");
    assert_eq!(client.channel_name("C1").await.as_deref(), Some("ops"));
    assert_eq!(client.resolve_user_name("UDISPLAY").await, "Display");
    assert_eq!(client.resolve_user_name("UREAL").await, "Real Name");
    assert_eq!(client.resolve_user_name("UNAME").await, "name_only");
    assert_eq!(client.resolve_user_name("UEMPTY").await, "");
    assert_eq!(client.resolve_user_name("UERR").await, "UERR");

    let logged = calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let reply_calls: Vec<&Value> = logged
        .iter()
        .filter(|(method, _)| method == "conversations.replies")
        .map(|(_, body)| body)
        .collect();
    assert_eq!(reply_calls.len(), 2);
    assert_eq!(reply_calls[0]["limit"], 10);
    assert!(reply_calls[0].get("cursor").is_none());
    assert_eq!(reply_calls[1]["limit"], 10);
    assert_eq!(reply_calls[1]["cursor"], "page2");

    assert_eq!(
        resolve_slack_mentions(&state, "Hi <@UDISPLAY>", "tok").await,
        "Hi @Display"
    );
    assert_eq!(resolve_channel_name(&state, "tok", "C1").await, "ops");
    assert_eq!(resolve_channel_name(&state, "tok", "D1").await, "");
    let bots = IndexMap::new();
    let aliases = BTreeSet::new();
    assert_eq!(
        detect_external_addressees(&state, "Hi <@UDISPLAY>", &bots, &aliases, "tok").await,
        vec!["Display".to_string()]
    );
    assert_eq!(
        detect_external_addressees(&state, "Hi <@UREAL>", &bots, &aliases, "tok").await,
        vec!["Real Name".to_string()]
    );
    assert!(
        detect_external_addressees(&state, "no mentions", &bots, &aliases, "tok")
            .await
            .is_empty()
    );
    let context = fetch_thread_context(&state, "tok", "C1", "1700000000.000999").await;
    assert_eq!(
        context,
        "[Thread context — this message is a reply in a Slack thread]\n  @Display: Parent #ops\n  (1 replies in thread)\n[/Thread context]\n"
    );
    assert_eq!(fetch_thread_context(&state, "", "C1", "1700").await, "");
    assert_eq!(fetch_thread_context(&state, "tok", "C1", "").await, "");
}

#[tokio::test]
async fn slack_client_error_fallbacks() {
    let dir = tempdir().expect("tempdir");
    let state = SlackInboundState::new(dir.path()).with_slack_base_url("http://127.0.0.1:1");
    let client = SlackClient::new(&state, "tok");
    assert_eq!(client.auth_test().await, "");
    assert!(client.thread_replies("C1", "1700").await.is_err());
    assert_eq!(client.channel_name("C1").await, None);
    assert_eq!(client.resolve_user_name("U1").await, "U1");
}

#[tokio::test]
async fn handle_event_accepts_events_api_envelope_and_maps_app_id() {
    let dir = tempdir().expect("tempdir");
    fs::write(
        dir.path().join("config.json"),
        json!({
            "external_messaging": {
                "slack": {
                    "app_id_mapping": {"A123": "sumire"}
                }
            }
        })
        .to_string(),
    )
    .expect("config");
    let state = sequential_state(dir.path());
    let envelope = json!({
        "type": "events_api",
        "api_app_id": "A123",
        "event": {
            "type": "message",
            "subtype": "message_changed",
            "channel": "C1",
            "ts": "1700.0"
        }
    });
    let outcome = handle_event(&state, &AppIdentity::shared(""), &envelope)
        .await
        .expect("handle event");
    assert_eq!(outcome.handler_name, "sumire");
    assert!(!outcome.duplicate);
    assert!(outcome.inbox_message_ids.is_empty());
    assert_eq!(outcome.board_posts, 0);
    assert!(!outcome.notification_routed);
}
