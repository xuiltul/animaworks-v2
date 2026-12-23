//! SL2 tests: fake Slack Web API + WebSocket, Socket Mode client and gateway.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration as ChronoDuration, FixedOffset};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::gateway::SlackGatewayManager;
use super::inbound::{AppIdentity, SlackInboundState};
use super::socket::SocketModeClient;

const WAIT: Duration = Duration::from_secs(5);

type Calls = Arc<Mutex<Vec<Value>>>;
type Scripts = Arc<Mutex<HashMap<String, Vec<Vec<Value>>>>>;

#[derive(Clone)]
struct FakeSlack {
    ws_base: String,
    calls: Calls,
    opens: Arc<Mutex<Vec<String>>>,
    connections: Arc<Mutex<Vec<Value>>>,
    conn_counts: Arc<Mutex<HashMap<String, usize>>>,
    acks: Arc<Mutex<Vec<Value>>>,
    scripts: Scripts,
    active: Arc<AtomicUsize>,
    fail_auth: Arc<AtomicBool>,
    ack_before_update: Arc<AtomicBool>,
}

impl FakeSlack {
    fn new(ws_base: String) -> Self {
        Self {
            ws_base,
            calls: Arc::new(Mutex::new(Vec::new())),
            opens: Arc::new(Mutex::new(Vec::new())),
            connections: Arc::new(Mutex::new(Vec::new())),
            conn_counts: Arc::new(Mutex::new(HashMap::new())),
            acks: Arc::new(Mutex::new(Vec::new())),
            scripts: Arc::new(Mutex::new(HashMap::new())),
            active: Arc::new(AtomicUsize::new(0)),
            fail_auth: Arc::new(AtomicBool::new(false)),
            ack_before_update: Arc::new(AtomicBool::new(false)),
        }
    }

    fn set_scripts(&self, token: &str, scripts: Vec<Vec<Value>>) {
        self.scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token.to_string(), scripts);
    }

    fn open_count(&self, token: &str) -> usize {
        self.opens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|item| item.as_str() == token)
            .count()
    }

    fn connection_count(&self, token: &str) -> usize {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|item| item["token"].as_str() == Some(token))
            .count()
    }

    fn ack_ids(&self, token: &str) -> Vec<String> {
        self.acks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|item| item["token"].as_str() == Some(token))
            .filter_map(|item| item["envelope_id"].as_str().map(str::to_string))
            .collect()
    }

    fn has_ack(&self, envelope_id: &str) -> bool {
        self.acks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|item| item["envelope_id"].as_str() == Some(envelope_id))
    }

    fn auth_calls(&self, token: &str) -> usize {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|item| {
                item["method"].as_str() == Some("auth.test")
                    && item["token"].as_str() == Some(token)
            })
            .count()
    }
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or("")
        .to_string()
}

async fn fake_api(
    State(fake): State<FakeSlack>,
    AxumPath(method): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    let token = bearer(&headers);
    let params: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut header_names = Vec::new();
    if headers.get("authorization").is_some() {
        header_names.push(json!("authorization"));
    }
    if headers.get("content-type").is_some() {
        header_names.push(json!("content-type"));
    }
    fake.calls
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(json!({
            "method": method,
            "token": token,
            "body": params,
            "headers": header_names,
        }));
    let response = match method.as_str() {
        "apps.connections.open" => {
            fake.opens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(token.clone());
            json!({
                "ok": true,
                "url": format!("{}/socket?token={token}", fake.ws_base),
            })
        }
        "auth.test" => {
            if fake.fail_auth.load(Ordering::SeqCst) {
                json!({"ok": false, "error": "invalid_auth"})
            } else {
                let (uid, team) = match token.as_str() {
                    "xoxb-sakura" => ("U_BOT_SAKURA", "Team Sakura"),
                    "xoxb-sumire" => ("U_BOT_SUMIRE", "Team Sumire"),
                    "xoxb-shared" => ("U_BOT_SHARED", "Team Shared"),
                    "xoxb-shared-token" => ("U_SHARED", "Team"),
                    "xoxb-sumire-token" => ("U_SUMIRE", "Team"),
                    _ => ("U_BOT", "Team"),
                };
                json!({"ok": true, "user_id": uid, "team": team})
            }
        }
        "conversations.info" => {
            let channel = params.get("channel").and_then(Value::as_str).unwrap_or("");
            let name = match channel {
                "C_MAPPED" => "ops",
                "C_APP" => "app-room",
                "C_BOARD" => "board-room",
                "C_CLOUD" => "cloud-log",
                "C_HUMAN" => "human-room",
                _ => "",
            };
            json!({"ok": true, "channel": {"name": name}})
        }
        "conversations.replies" => {
            let channel = params.get("channel").and_then(Value::as_str).unwrap_or("");
            let ts = params.get("ts").and_then(Value::as_str).unwrap_or("");
            if channel == "C_NOTIF" && ts == "1700000000.000999" {
                json!({
                    "ok": true,
                    "messages": [
                        {
                            "user": "U_PARENT",
                            "text": "Approval needed for deploy\nplease reply",
                            "ts": "1700000000.000999",
                        },
                        {
                            "user": "U004",
                            "text": "Thread reply *approved* _now_ ~old~ <@UEXT01>",
                            "ts": "1700000003.000300",
                        }
                    ],
                    "response_metadata": {"next_cursor": ""}
                })
            } else {
                json!({"ok": true, "messages": [], "response_metadata": {"next_cursor": ""}})
            }
        }
        "users.info" => {
            let user_id = params.get("user").and_then(Value::as_str).unwrap_or("");
            match user_id {
                "UEXT01" => json!({
                    "ok": true,
                    "user": {
                        "profile": {"display_name": "External Person"},
                        "real_name": "External Person"
                    }
                }),
                "U_PARENT" => json!({
                    "ok": true,
                    "user": {"profile": {"display_name": "Parent User"}, "real_name": "Parent User"}
                }),
                "U_SUMIRE" => json!({
                    "ok": true,
                    "user": {"profile": {"display_name": "Sumire"}, "real_name": "Sumire"}
                }),
                "U_SHARED" => json!({
                    "ok": true,
                    "user": {"profile": {"display_name": "Shared Bot"}, "real_name": "Shared Bot"}
                }),
                "U_ALICE" => json!({
                    "ok": true,
                    "user": {"profile": {"display_name": "Alice"}, "real_name": "Alice"}
                }),
                _ => json!({"ok": false, "error": "user_not_found"}),
            }
        }
        "chat.update" => {
            let acks = Arc::clone(&fake.acks);
            let ack_ok = tokio::time::timeout(WAIT, async move {
                loop {
                    if acks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|item| item["envelope_id"].as_str() == Some("env-interactive-1"))
                    {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or(false);
            fake.ack_before_update.store(ack_ok, Ordering::SeqCst);
            json!({"ok": true})
        }
        "chat.postMessage" | "chat.postEphemeral" | "views.open" => json!({"ok": true}),
        _ => json!({"ok": false, "error": "unknown_method"}),
    };
    Json(response)
}

async fn fake_ws(
    State(fake): State<FakeSlack>,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let token = query.get("token").cloned().unwrap_or_default();
    ws.on_upgrade(move |socket| async move {
        fake.active.fetch_add(1, Ordering::SeqCst);
        handle_socket(socket, fake.clone(), token).await;
        fake.active.fetch_sub(1, Ordering::SeqCst);
    })
}

async fn handle_socket(mut socket: WebSocket, fake: FakeSlack, token: String) {
    let index = {
        let mut counts = fake.conn_counts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = counts.entry(token.clone()).or_insert(0);
        let index = *entry;
        *entry += 1;
        index
    };
    fake.connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(json!({"token": token, "index": index}));
    let script = fake
        .scripts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token)
        .and_then(|scripts| scripts.get(index))
        .cloned()
        .unwrap_or_default();

    let hello = json!({"type": "hello", "num_connections": 1});
    if socket
        .send(WsMessage::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    for envelope in script {
        let text = envelope.to_string();
        if socket.send(WsMessage::Text(text.into())).await.is_err() {
            return;
        }
    }
    while let Some(message) = socket.next().await {
        match message {
            Ok(WsMessage::Text(text)) => {
                if let Ok(value) = serde_json::from_str::<Value>(text.as_str())
                    && let Some(envelope_id) = value.get("envelope_id").and_then(Value::as_str)
                {
                    fake.acks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(json!({"token": token, "envelope_id": envelope_id}));
                }
            }
            Ok(WsMessage::Close(_)) | Err(_) => break,
            _ => {}
        }
    }
}

async fn start_fake_slack() -> (FakeSlack, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake Slack");
    let addr = listener.local_addr().expect("addr");
    let fake = FakeSlack::new(format!("ws://{addr}"));
    let app = Router::new()
        .route("/api/{method}", post(fake_api))
        .route("/socket", get(fake_ws))
        .with_state(fake.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve fake Slack");
    });
    (fake, format!("http://{addr}"))
}

async fn wait_until(mut condition: impl FnMut() -> bool, label: &str) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

fn fixture(parts: &[&str]) -> std::path::PathBuf {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/rt");
    for part in parts {
        path.push(part);
    }
    path
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap_or_else(|e| {
        panic!("read {}: {e}", path.display());
    }))
    .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dst");
    for entry in fs::read_dir(src).expect("read src") {
        let entry = entry.expect("entry");
        let target = dst.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy file");
        }
    }
}

fn collect_tree(data: &Path, dir: &Path, only_jsonl: bool, out: &mut BTreeMap<String, String>) {
    if !dir.exists() {
        return;
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").path())
        .collect();
    entries.sort();
    let data_text = data.to_string_lossy().to_string();
    for path in entries {
        if path.is_dir() {
            collect_tree(data, &path, only_jsonl, out);
        } else if !only_jsonl || path.extension().and_then(OsStr::to_str) == Some("jsonl") {
            let rel = path
                .strip_prefix(data)
                .expect("strip data")
                .to_string_lossy()
                .replace('\\', "/");
            let content = fs::read_to_string(&path)
                .expect("read file")
                .replace(&data_text, "<DATA>");
            out.insert(format!("<DATA>/{rel}"), content);
        }
    }
}

fn normalized_map(data: &Path, dir: &Path, only_jsonl: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    collect_tree(data, dir, only_jsonl, &mut out);
    out
}

fn expected_map(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .expect("map object")
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                value.as_str().expect("string file").to_string(),
            )
        })
        .collect()
}

fn events_envelope(envelope_id: &str, api_app_id: &str, event: Value) -> Value {
    json!({
        "type": "events_api",
        "envelope_id": envelope_id,
        "payload": {
            "type": "event_callback",
            "api_app_id": api_app_id,
            "event": event,
        }
    })
}

fn event_clock(base: DateTime<FixedOffset>, offset_secs: i64) -> SlackInboundStateClock {
    SlackInboundStateClock {
        now: Arc::new(Mutex::new(base + ChronoDuration::seconds(offset_secs))),
    }
}

struct SlackInboundStateClock {
    now: Arc<Mutex<DateTime<FixedOffset>>>,
}

impl SlackInboundStateClock {
    fn state(&self, data: &Path, base_url: &str) -> SlackInboundState {
        let now = Arc::clone(&self.now);
        let state = SlackInboundState::new(data)
            .with_clock(move || *now.lock().unwrap_or_else(|e| e.into_inner()))
            .with_monotonic(|| 1000.0)
            .with_slack_base_url(base_url);
        state.register_bot_user("__shared__", "U_SHARED");
        state.register_bot_user("sumire", "U_SUMIRE");
        state
    }
}

struct EventReplay<'a> {
    token: &'a str,
    app_token: &'a str,
    app: AppIdentity,
    envelope_id: &'a str,
    envelope: Value,
    base_offset_secs: i64,
    pre_cached_names: &'a [(&'a str, &'a str)],
    expected_inbox: BTreeMap<String, String>,
    expected_activity: BTreeMap<String, String>,
}

async fn replay_event(
    fake: &FakeSlack,
    base_url: &str,
    base_time: DateTime<FixedOffset>,
    case: EventReplay<'_>,
) {
    crate::rt::messenger::reset_external_dedupe();
    let temp = tempdir().expect("tempdir");
    let data = temp.path().join("data");
    copy_tree(&fixture(&["slack_inbound", "seed", "data"]), &data);
    fs::create_dir_all(data.join("animas/sakura")).expect("sakura dir");
    fs::create_dir_all(data.join("animas/sumire")).expect("sumire dir");
    fake.set_scripts(case.token, vec![vec![case.envelope]]);
    let clock = event_clock(base_time, case.base_offset_secs);
    let state = clock.state(&data, base_url);
    for (uid, name) in case.pre_cached_names {
        super::text::cache_user_name(&state, uid, name);
    }
    let client = SocketModeClient::new(state, case.app, case.app_token)
        .with_reconnect(Duration::from_millis(10), Duration::from_millis(50));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task: JoinHandle<anyhow::Result<()>> =
        tokio::spawn(async move { client.run(shutdown_rx).await });

    wait_until(
        || {
            fake.has_ack(case.envelope_id)
                && case
                    .expected_inbox
                    .keys()
                    .all(|key| data.join(key.trim_start_matches("<DATA>/")).is_file())
                && case
                    .expected_activity
                    .keys()
                    .all(|key| data.join(key.trim_start_matches("<DATA>/")).is_file())
        },
        case.envelope_id,
    )
    .await;

    assert_eq!(
        fake.ack_ids(case.token),
        vec![case.envelope_id.to_string()],
        "acks for {}",
        case.envelope_id
    );
    assert_eq!(
        normalized_map(&data, &data.join("shared/inbox"), false),
        case.expected_inbox,
        "inbox for {}",
        case.envelope_id
    );
    assert_eq!(
        normalized_map(&data, &data.join("animas"), true),
        case.expected_activity,
        "activity for {}",
        case.envelope_id
    );

    shutdown_tx.send(true).expect("shutdown");
    tokio::time::timeout(WAIT, task)
        .await
        .expect("client shutdown timed out")
        .expect("join client")
        .expect("socket run");
}

#[test]
fn socket_mode_dispatches_events_acks_and_reconnects_with_golden_results() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    runtime.block_on(async {
        let (fake, base_url) = start_fake_slack().await;
        let events = read_json(&fixture(&["slack_inbound", "events.json"]));
        let base_time =
            DateTime::parse_from_rfc3339(events["base_time"].as_str().expect("base_time"))
                .expect("parse base_time");
        let golden = read_json(&fixture(&["slack_inbound", "snapshot.json"]));
        let mapped_event = events["events"][0]["event"].clone();
        let mention_event = events["events"][1]["event"].clone();
        let thread_event = events["events"][3]["event"].clone();

        // 1) Mapped channel message + disconnect refresh_requested -> one reconnect.
        crate::rt::messenger::reset_external_dedupe();
        let temp = tempdir().expect("tempdir");
        let data = temp.path().join("data");
        copy_tree(&fixture(&["slack_inbound", "seed", "data"]), &data);
        fs::create_dir_all(data.join("animas/sakura")).expect("sakura dir");
        fs::create_dir_all(data.join("animas/sumire")).expect("sumire dir");
        fake.set_scripts(
            "xapp-mapped",
            vec![
                vec![
                    events_envelope("env-event-1", "A_SHARED", mapped_event.clone()),
                    json!({
                        "type": "disconnect",
                        "envelope_id": "env-disconnect-1",
                        "reason": "refresh_requested",
                    }),
                ],
                Vec::new(),
            ],
        );
        let clock = event_clock(base_time, 0);
        let state = clock.state(&data, &base_url);
        let app = AppIdentity {
            name: "__shared__".to_string(),
            app_id: String::new(),
            bot_user_id: "U_SHARED".to_string(),
            token: "xoxb-shared-token".to_string(),
        };
        let client = SocketModeClient::new(state, app, "xapp-mapped")
            .with_reconnect(Duration::from_millis(10), Duration::from_millis(50));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task: JoinHandle<anyhow::Result<()>> =
            tokio::spawn(async move { client.run(shutdown_rx).await });
        wait_until(
            || {
                fake.has_ack("env-event-1")
                    && fake.has_ack("env-disconnect-1")
                    && fake.connection_count("xapp-mapped") >= 2
                    && data
                        .join("shared/inbox/sakura/20260203_040506_123456.json")
                        .is_file()
            },
            "mapped event and reconnect",
        )
        .await;
        assert_eq!(fake.open_count("xapp-mapped"), 2, "reconnect count");
        assert_eq!(
            fake.connection_count("xapp-mapped"),
            2,
            "one reconnect after disconnect"
        );
        let mapped_ack_ids = fake.ack_ids("xapp-mapped");
        assert!(mapped_ack_ids.contains(&"env-event-1".to_string()));
        assert!(mapped_ack_ids.contains(&"env-disconnect-1".to_string()));
        assert_eq!(mapped_ack_ids.len(), 2);
        let mut expected_inbox = BTreeMap::new();
        expected_inbox.insert(
            "<DATA>/shared/inbox/sakura/20260203_040506_123456.json".to_string(),
            golden["mapped_channel_message"]["inbox"]
                ["<DATA>/shared/inbox/sakura/20260203_040506_123456.json"]
                .as_str()
                .expect("golden inbox")
                .to_string(),
        );
        assert_eq!(
            normalized_map(&data, &data.join("shared/inbox"), false),
            expected_inbox,
            "mapped inbox equals SL1 golden"
        );
        assert_eq!(
            normalized_map(&data, &data.join("animas"), true),
            expected_map(&golden["mapped_channel_message"]["activity"]),
            "mapped activity equals SL1 golden"
        );
        shutdown_tx.send(true).expect("shutdown");
        tokio::time::timeout(WAIT, task)
            .await
            .expect("client shutdown timed out")
            .expect("join")
            .expect("run");

        // 2) app_mention through a per-Anima socket connection.
        let mut mention_inbox = BTreeMap::new();
        mention_inbox.insert(
            "<DATA>/shared/inbox/sumire/20260203_040507_123456.json".to_string(),
            golden["app_mention_per_anima_app"]["inbox"]
                ["<DATA>/shared/inbox/sumire/20260203_040507_123456.json"]
                .as_str()
                .expect("golden inbox")
                .to_string(),
        );
        replay_event(
            &fake,
            &base_url,
            base_time,
            EventReplay {
                token: "xapp-sumire",
                app_token: "xapp-sumire",
                app: AppIdentity {
                    name: "__shared__".to_string(),
                    app_id: String::new(),
                    bot_user_id: "U_SUMIRE".to_string(),
                    token: "xoxb-sumire-token".to_string(),
                },
                envelope_id: "env-mention-1",
                envelope: events_envelope("env-mention-1", "A_SUMIRE", mention_event),
                base_offset_secs: 1,
                pre_cached_names: &[],
                expected_inbox: mention_inbox,
                expected_activity: expected_map(&golden["app_mention_per_anima_app"]["activity"]),
            },
        )
        .await;

        // 3) Thread reply produces both inbox and activity matching SL1 golden.
        let mut thread_inbox = BTreeMap::new();
        thread_inbox.insert(
            "<DATA>/shared/inbox/sumire/20260203_040509_123456.json".to_string(),
            golden["thread_reply_to_notification"]["inbox"]
                ["<DATA>/shared/inbox/sumire/20260203_040509_123456.json"]
                .as_str()
                .expect("golden inbox")
                .to_string(),
        );
        let thread_activity_key = "<DATA>/animas/sumire/activity_log/2026-02-03.jsonl";
        let mut thread_activity = BTreeMap::new();
        thread_activity.insert(
            thread_activity_key.to_string(),
            golden["thread_reply_to_notification"]["activity"][thread_activity_key]
                .as_str()
                .expect("golden activity")
                .to_string(),
        );
        replay_event(
            &fake,
            &base_url,
            base_time,
            EventReplay {
                token: "xapp-thread",
                app_token: "xapp-thread",
                app: AppIdentity {
                    name: "__shared__".to_string(),
                    app_id: String::new(),
                    bot_user_id: "U_SHARED".to_string(),
                    token: "xoxb-shared-token".to_string(),
                },
                envelope_id: "env-thread-1",
                envelope: events_envelope("env-thread-1", "A_SHARED", thread_event),
                base_offset_secs: 3,
                pre_cached_names: &[("UEXT01", "External Person")],
                expected_inbox: thread_inbox,
                expected_activity: thread_activity,
            },
        )
        .await;

        // 4) Interactive button click: ack before dispatch, map/inbox/activity and
        //    chat.update equal the interactive golden fixture.
        crate::rt::messenger::reset_external_dedupe();
        let temp = tempdir().expect("tempdir");
        let data = temp.path().join("data");
        copy_tree(&fixture(&["slack_interactive", "seed", "data"]), &data);
        fs::create_dir_all(data.join("animas/sakura")).expect("sakura dir");
        let interactive_payloads = read_json(&fixture(&["slack_interactive", "payloads.json"]));
        let interactive_golden = read_json(&fixture(&["slack_interactive", "snapshot.json"]));
        let interactive_base =
            DateTime::parse_from_rfc3339(interactive_payloads["base_time"].as_str().expect("time"))
                .expect("parse base_time");
        let action = interactive_payloads["cases"][0]["payload"].clone();
        fake.set_scripts(
            "xapp-interactive",
            vec![vec![json!({
                "type": "interactive",
                "envelope_id": "env-interactive-1",
                "payload": action.to_string(),
            })]],
        );
        let clock = event_clock(interactive_base, 0);
        let state = clock.state(&data, &base_url);
        let app = AppIdentity {
            name: "__shared__".to_string(),
            app_id: String::new(),
            bot_user_id: "U_SHARED".to_string(),
            token: "xoxb-shared-token".to_string(),
        };
        let client = SocketModeClient::new(state, app, "xapp-interactive")
            .with_reconnect(Duration::from_millis(10), Duration::from_millis(50));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task: JoinHandle<anyhow::Result<()>> =
            tokio::spawn(async move { client.run(shutdown_rx).await });
        wait_until(
            || {
                fake.has_ack("env-interactive-1")
                    && fake
                        .calls
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|call| call["method"].as_str() == Some("chat.update"))
                    && data
                        .join("animas/sakura/activity_log/2026-02-03.jsonl")
                        .is_file()
            },
            "interactive click",
        )
        .await;
        assert!(
            fake.ack_before_update.load(Ordering::SeqCst),
            "ack must be sent before dispatching interactive payload"
        );
        assert_eq!(
            fake.ack_ids("xapp-interactive"),
            vec!["env-interactive-1".to_string()]
        );
        let map_text = fs::read_to_string(data.join("run/interaction_map.json")).expect("map");
        assert_eq!(
            map_text,
            interactive_golden["approve"]["interaction_map"]
                .as_str()
                .expect("golden map")
        );
        assert_eq!(
            normalized_map(&data, &data.join("shared/inbox"), false),
            expected_map(&interactive_golden["approve"]["inbox"]),
            "interactive inbox"
        );
        assert_eq!(
            normalized_map(&data, &data.join("animas"), true),
            expected_map(&interactive_golden["approve"]["activity"]),
            "interactive activity"
        );
        let chat_updates: Vec<Value> = fake
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|call| call["method"].as_str() == Some("chat.update"))
            .map(|call| {
                json!({
                    "method": "chat.update",
                    "params": call["body"],
                    "headers": call["headers"],
                })
            })
            .collect();
        let expected_calls = Value::Array(chat_updates);
        assert_eq!(
            serde_json::to_string(&expected_calls).expect("serialize"),
            serde_json::to_string(&interactive_golden["approve"]["recorded"])
                .expect("serialize golden"),
            "recorded Slack requests"
        );
        shutdown_tx.send(true).expect("shutdown");
        tokio::time::timeout(WAIT, task)
            .await
            .expect("client shutdown timed out")
            .expect("join")
            .expect("run");
    });
}

#[tokio::test]
async fn gateway_manages_per_anima_shared_connections_health_and_reload() {
    let (fake, base_url) = start_fake_slack().await;
    let temp = tempdir().expect("tempdir");
    let data = temp.path();
    fs::create_dir_all(data.join("animas/sakura")).expect("sakura dir");
    fs::create_dir_all(data.join("animas/sumire")).expect("sumire dir");
    fs::write(
        data.join("config.json"),
        json!({
            "animas": {"sakura": {}, "sumire": {}},
            "external_messaging": {
                "preferred_channel": "slack",
                "slack": {"enabled": true, "mode": "socket"}
            }
        })
        .to_string(),
    )
    .expect("config");
    fs::create_dir_all(data.join("shared")).expect("shared dir");
    let write_credentials = |entries: Value| {
        fs::write(data.join("shared/credentials.json"), entries.to_string()).expect("credentials");
    };
    write_credentials(json!({
        "SLACK_BOT_TOKEN": "xoxb-shared",
        "SLACK_APP_TOKEN": "xapp-shared",
        "SLACK_BOT_TOKEN__sakura": "xoxb-sakura",
        "SLACK_APP_TOKEN__sakura": "xapp-sakura",
    }));

    let fixed =
        DateTime::parse_from_rfc3339("2026-02-03T04:05:06.123456+09:00").expect("fixed clock");
    let state = SlackInboundState::new(data)
        .with_clock(move || fixed)
        .with_monotonic(|| 1000.0)
        .with_slack_base_url(&base_url);
    let manager = SlackGatewayManager::with_env(state, BTreeMap::new())
        .with_reconnect(Duration::from_millis(20), Duration::from_millis(100))
        .with_connect_timeout(Duration::from_secs(5));

    tokio::time::timeout(WAIT, manager.start())
        .await
        .expect("start timeout")
        .expect("start");
    assert!(manager.is_connected());
    assert_eq!(
        manager.handler_names(),
        vec!["sakura".to_string(), "__shared__".to_string()]
    );
    assert_eq!(fake.open_count("xapp-sakura"), 1);
    assert_eq!(fake.open_count("xapp-shared"), 1);
    wait_until(
        || {
            fake.connection_count("xapp-sakura") == 1
                && fake.connection_count("xapp-shared") == 1
                && fake.active.load(Ordering::SeqCst) == 2
        },
        "per-anima and shared socket connections",
    )
    .await;

    let health = tokio::time::timeout(WAIT, manager.health_check())
        .await
        .expect("health timeout");
    assert_eq!(
        health.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["sakura", "__shared__"]
    );
    assert_eq!(health.get("sakura").expect("sakura")["ok"], true);
    assert_eq!(
        health.get("sakura").expect("sakura")["bot_user_id"],
        "U_BOT_SAKURA"
    );
    assert_eq!(health.get("sakura").expect("sakura")["team"], "Team Sakura");
    assert_eq!(health.get("__shared__").expect("shared")["ok"], true);
    assert_eq!(
        health.get("__shared__").expect("shared")["bot_user_id"],
        "U_BOT_SHARED"
    );
    assert_eq!(
        health.get("__shared__").expect("shared")["team"],
        "Team Shared"
    );

    fake.fail_auth.store(true, Ordering::SeqCst);
    let failed = tokio::time::timeout(WAIT, manager.health_check())
        .await
        .expect("health timeout");
    assert_eq!(failed.get("sakura").expect("sakura")["ok"], false);
    assert!(
        failed.get("sakura").expect("sakura")["error"]
            .as_str()
            .expect("error")
            .contains("auth.test")
    );
    assert_eq!(failed.get("__shared__").expect("shared")["ok"], false);
    fake.fail_auth.store(false, Ordering::SeqCst);

    // Reload: add sumire and remove sakura.
    write_credentials(json!({
        "SLACK_BOT_TOKEN": "xoxb-shared",
        "SLACK_APP_TOKEN": "xapp-shared",
        "SLACK_BOT_TOKEN__sumire": "xoxb-sumire",
        "SLACK_APP_TOKEN__sumire": "xapp-sumire",
    }));
    let reloaded = tokio::time::timeout(WAIT, manager.reload())
        .await
        .expect("reload timeout")
        .expect("reload");
    assert_eq!(reloaded["status"], "ok");
    assert_eq!(reloaded["added"], json!(["sumire"]));
    assert_eq!(reloaded["removed"], json!(["sakura"]));
    assert_eq!(reloaded["active_handlers"], 2);
    assert!(reloaded.get("errors").is_none());
    assert_eq!(fake.open_count("xapp-sumire"), 1);
    wait_until(
        || fake.connection_count("xapp-sumire") == 1 && fake.active.load(Ordering::SeqCst) == 2,
        "reload connection changes",
    )
    .await;

    let health = tokio::time::timeout(WAIT, manager.health_check())
        .await
        .expect("health timeout");
    assert_eq!(
        health.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["sumire", "__shared__"]
    );
    assert_eq!(
        health.get("sumire").expect("sumire")["bot_user_id"],
        "U_BOT_SUMIRE"
    );

    // Reload when disabled stops connections and returns {"status": "disabled"}.
    fs::write(
        data.join("config.json"),
        json!({
            "animas": {"sakura": {}, "sumire": {}},
            "external_messaging": {
                "preferred_channel": "slack",
                "slack": {"enabled": false, "mode": "socket"}
            }
        })
        .to_string(),
    )
    .expect("config disabled");
    let disabled = tokio::time::timeout(WAIT, manager.reload())
        .await
        .expect("reload timeout")
        .expect("reload");
    assert_eq!(disabled, json!({"status": "disabled"}));
    assert!(!manager.is_connected());
    wait_until(
        || fake.active.load(Ordering::SeqCst) == 0,
        "all connections closed after disable",
    )
    .await;
    manager.stop().await;
    assert!(!manager.is_connected());
    assert!(fake.auth_calls("xoxb-shared") >= 2);
}

#[tokio::test]
async fn gateway_start_skip_and_missing_handler_guards() {
    let temp = tempdir().expect("tempdir");
    let data = temp.path();
    let fixed =
        DateTime::parse_from_rfc3339("2026-02-03T04:05:06.123456+09:00").expect("fixed clock");
    let state = SlackInboundState::new(data)
        .with_clock(move || fixed)
        .with_monotonic(|| 1000.0)
        .with_slack_base_url("http://127.0.0.1:1");

    fs::write(
        data.join("config.json"),
        json!({"external_messaging": {"slack": {"enabled": false, "mode": "socket"}}}).to_string(),
    )
    .expect("disabled config");
    let manager = SlackGatewayManager::with_env(state.clone(), BTreeMap::new());
    tokio::time::timeout(WAIT, manager.start())
        .await
        .expect("start timeout")
        .expect("disabled start");
    assert!(!manager.is_connected());
    assert!(manager.handler_names().is_empty());

    fs::write(
        data.join("config.json"),
        json!({"external_messaging": {"slack": {"enabled": true, "mode": "socket"}}}).to_string(),
    )
    .expect("enabled config");
    let manager = SlackGatewayManager::with_env(state.clone(), BTreeMap::new());
    let error = tokio::time::timeout(WAIT, manager.start())
        .await
        .expect("start timeout")
        .expect_err("no handlers should error");
    assert!(
        error.to_string().contains("no active handlers"),
        "unexpected error: {error}"
    );
    assert!(!manager.is_connected());

    fs::write(
        data.join("config.json"),
        json!({
            "enclave": {"enabled": true},
            "external_messaging": {"slack": {"enabled": true, "mode": "socket"}}
        })
        .to_string(),
    )
    .expect("enclave config");
    let manager = SlackGatewayManager::with_env(state, BTreeMap::new());
    tokio::time::timeout(WAIT, manager.start())
        .await
        .expect("start timeout")
        .expect("enclave skip");
    assert!(!manager.is_connected());
}
