//! Golden comparison for `collect_all` against `scripts/golden/external_tasks.py`.
//!
//! The v1 fixture records both snapshots and every HTTP/CLI boundary request.
//! Rust runs against a local axum fake and a fake `gh` executable, using only
//! synthetic credentials, temporary SQLite caches, and fixed timestamps.

use super::*;
use crate::rt::config::Config;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const FIXTURE_PARTS: [&str; 2] = ["system", "external_tasks"];
const SLACK_MENTION_TS: &str = "1797336000.000100";
const SLACK_DM_TS: &str = "1797577200.000100";
const SLACK_CLOSED_TS: &str = "1797235200.000200";
const SLACK_CLOSED_THREAD: &str = "1797235100.000000";
const SLACK_CLOSED_REPLY_TS: &str = "1797235300.000000";
const SLACK_OLD_TS: &str = "1796893200.000100";
const CHATWORK_TASK_LIMIT: i64 = 1_797_238_800;
const CHATWORK_MENTION_SEND: i64 = 1_797_249_600;
const CHATWORK_DM_SEND: i64 = 1_797_616_800;
const CHATWORK_CLOSED_SEND: i64 = 1_797_235_200;
const CHATWORK_REPLY_SEND: i64 = 1_797_238_800;
const CHATWORK_TOALL_SEND: i64 = 1_797_577_200;
const CHATWORK_OLD_SEND: i64 = 1_796_893_200;

struct FakeState {
    requests: std::sync::Mutex<Vec<Value>>,
    fail_slack: AtomicBool,
    fail_chatwork: AtomicBool,
}

type Shared = Arc<FakeState>;

fn record_request(state: &FakeState, method: &str, uri: &Uri, headers: &HeaderMap, body: &str) {
    let mut header_names: Vec<String> = headers
        .iter()
        .filter_map(|(key, value)| {
            let name = key.as_str().to_ascii_lowercase();
            let allowed = matches!(
                name.as_str(),
                "accept" | "authorization" | "content-type" | "x-chatworktoken"
            );
            // reqwest always inserts `Accept: */*` as a transport default;
            // v1 only records an explicit Accept header.
            if allowed && !(name == "accept" && value == "*/*") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    header_names.sort();
    header_names.dedup();
    state.requests.lock().unwrap().push(json!({
        "method": method,
        "path": uri.path(),
        "query": uri.query().unwrap_or(""),
        "body": body,
        "header_names": header_names,
    }));
}

async fn fake_handler(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body_text = String::from_utf8_lossy(&body).into_owned();
    record_request(&state, method.as_str(), &uri, &headers, &body_text);
    match (method.as_str(), uri.path()) {
        ("POST", "/api/auth.test") => {
            if state.fail_slack.load(Ordering::SeqCst) {
                Json(json!({"ok": false, "error": "invalid_auth"})).into_response()
            } else {
                Json(json!({"ok": true, "user_id": "U1", "user": "bot"})).into_response()
            }
        }
        ("POST", "/api/conversations.info") => Json(json!({
            "ok": true,
            "channel": {"id": "D1", "name": "", "is_im": true, "user": "U2"}
        }))
        .into_response(),
        ("POST", "/api/users.info") => Json(json!({
            "ok": true,
            "user": {
                "id": "U2",
                "name": "bob",
                "real_name": "Bob Real",
                "profile": {"display_name": "Bob"}
            }
        }))
        .into_response(),
        ("GET", "/v2/my/tasks") => {
            if state.fail_chatwork.load(Ordering::SeqCst) {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "boom"})),
                )
                    .into_response()
            } else {
                Json(json!([
                    {
                        "task_id": "t-open-1",
                        "room": {"room_id": 101, "name": "Ops"},
                        "body": "Restart [info] server",
                        "limit_time": CHATWORK_TASK_LIMIT,
                        "message_id": "m-open-1",
                    },
                    {
                        "task_id": "t-open-2",
                        "room": {"room_id": 102},
                        "body": "[To:999] no room name",
                        "created_at": "2026-12-18T09:00:00+00:00",
                    },
                    {
                        "task_id": null,
                        "room": {"room_id": 103, "name": "Ignored"},
                        "body": "missing task id",
                    }
                ]))
                .into_response()
            }
        }
        ("GET", "/v2/me") => Json(json!({"account_id": 999, "name": "Owner"})).into_response(),
        ("POST", "/token") => Json(json!({
            "access_token": "fresh-synthetic-access-token",
            "expires_in": 3600,
            "token_type": "Bearer"
        }))
        .into_response(),
        ("GET", "/gmail/v1/users/me/messages") => Json(json!({
            "messages": [
                {"id": "msg-1", "threadId": "thread-1"},
                {"id": "msg-2", "threadId": "thread-2"},
                {"id": "msg-3", "threadId": "thread-3"}
            ]
        }))
        .into_response(),
        ("GET", "/gmail/v1/users/me/messages/msg-1") => Json(json!({
            "id": "msg-1",
            "threadId": "thread-1",
            "payload": {
                "headers": [
                    {"name": "From", "value": "Alice Smith <alice@example.com>"},
                    {"name": "To", "value": "owner@example.com"},
                    {"name": "Subject", "value": "Quarterly report"},
                    {"name": "Date", "value": "Fri, 18 Dec 2026 09:00:00 +0000"}
                ]
            }
        }))
        .into_response(),
        ("GET", "/gmail/v1/users/me/messages/msg-2") => Json(json!({
            "id": "msg-2",
            "threadId": "thread-2",
            "payload": {
                "headers": [
                    {"name": "From", "value": "bob@example.com"},
                    {"name": "To", "value": "owner@example.com"},
                    {"name": "Date", "value": "Thu, 17 Dec 2026 08:30:00 -0500"}
                ]
            }
        }))
        .into_response(),
        ("GET", "/gmail/v1/users/me/messages/msg-3") => Json(json!({
            "id": "msg-3",
            "threadId": "thread-3"
        }))
        .into_response(),
        _ => (StatusCode::NOT_FOUND, Json(json!({}))).into_response(),
    }
}

fn fixture_dir() -> std::path::PathBuf {
    let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/rt");
    for part in FIXTURE_PARTS {
        path.push(part);
    }
    path
}

fn temp_dir_in_target() -> tempfile::TempDir {
    let target = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&target).unwrap();
    tempfile::tempdir_in(target).unwrap()
}

fn create_slack_db(cache_dir: &Path) {
    fs::create_dir_all(cache_dir).unwrap();
    let conn = rusqlite::Connection::open(cache_dir.join("messages.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE channels (
            channel_id TEXT PRIMARY KEY,
            name TEXT,
            type TEXT,
            is_member INTEGER DEFAULT 0,
            updated_at TEXT
        );
        CREATE TABLE users (
            user_id TEXT PRIMARY KEY,
            name TEXT,
            real_name TEXT,
            is_bot INTEGER DEFAULT 0,
            updated_at TEXT
        );
        CREATE TABLE messages (
            channel_id TEXT,
            ts TEXT,
            user_id TEXT,
            user_name TEXT,
            text TEXT,
            thread_ts TEXT,
            reply_count INTEGER DEFAULT 0,
            ts_epoch REAL,
            send_time_jst TEXT,
            PRIMARY KEY (channel_id, ts)
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels VALUES (?, ?, ?, ?, ?)",
        rusqlite::params![
            "C1",
            "general",
            "public_channel",
            1,
            "2026-12-18T00:00:00+09:00"
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO channels VALUES (?, ?, ?, ?, ?)",
        rusqlite::params![
            "D1",
            Option::<String>::None,
            "im",
            1,
            "2026-12-18T00:00:00+09:00"
        ],
    )
    .unwrap();
    let rows = [
        (
            "C1",
            SLACK_MENTION_TS,
            "U2",
            "Bob",
            "  <@U1> check\n  deploy  ",
            Option::<&str>::None,
            0,
            SLACK_MENTION_TS.parse::<f64>().unwrap(),
            "2026-12-15 21:00",
        ),
        (
            "C1",
            SLACK_CLOSED_TS,
            "U2",
            "Bob",
            "<@U1> already answered",
            Some(SLACK_CLOSED_THREAD),
            0,
            SLACK_CLOSED_TS.parse::<f64>().unwrap(),
            "2026-12-14 17:00",
        ),
        (
            "C1",
            SLACK_CLOSED_THREAD,
            "U2",
            "Bob",
            "thread root",
            Option::<&str>::None,
            1,
            SLACK_CLOSED_THREAD.parse::<f64>().unwrap(),
            "2026-12-14 16:58",
        ),
        (
            "C1",
            SLACK_CLOSED_REPLY_TS,
            "U1",
            "Bot",
            "done",
            Some(SLACK_CLOSED_THREAD),
            0,
            SLACK_CLOSED_REPLY_TS.parse::<f64>().unwrap(),
            "2026-12-14 17:01",
        ),
        (
            "C1",
            SLACK_OLD_TS,
            "U2",
            "Bob",
            "<@U1> old question",
            Option::<&str>::None,
            0,
            SLACK_OLD_TS.parse::<f64>().unwrap(),
            "2026-12-10 18:00",
        ),
        (
            "D1",
            SLACK_DM_TS,
            "U2",
            "Bob",
            "hello privately",
            Option::<&str>::None,
            0,
            SLACK_DM_TS.parse::<f64>().unwrap(),
            "2026-12-18 16:00",
        ),
        (
            "D1",
            "1700000000.000100",
            "U2",
            "Bob",
            "very old dm",
            Option::<&str>::None,
            0,
            1_700_000_000.000_1,
            "2023-11-15 09:13",
        ),
    ];
    for row in rows {
        conn.execute(
            "INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![
                row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8
            ],
        )
        .unwrap();
    }
}

fn create_chatwork_db(cache_dir: &Path) {
    let db_dir = cache_dir.join("999");
    fs::create_dir_all(&db_dir).unwrap();
    let conn = rusqlite::Connection::open(db_dir.join("messages.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE rooms (
            room_id TEXT PRIMARY KEY,
            name TEXT,
            type TEXT,
            updated_at TEXT
        );
        CREATE TABLE messages (
            message_id TEXT,
            room_id TEXT,
            account_id TEXT,
            account_name TEXT,
            body TEXT,
            send_time INTEGER,
            send_time_jst TEXT,
            PRIMARY KEY (room_id, message_id)
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO rooms VALUES (?, ?, ?, ?)",
        rusqlite::params!["101", "Ops", "group", "2026-12-18T00:00:00+09:00"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO rooms VALUES (?, ?, ?, ?)",
        rusqlite::params!["202", "Bob", "direct", "2026-12-18T00:00:00+09:00"],
    )
    .unwrap();
    let rows: [(&str, &str, &str, &str, &str, i64, &str); 6] = [
        (
            "m-mention-1",
            "101",
            "222",
            "Alice",
            "[To:999]\ncheck パスワード: abcd12345",
            CHATWORK_MENTION_SEND,
            "2026-12-14 21:00",
        ),
        (
            "m-closed",
            "101",
            "222",
            "Alice",
            "[To:999]\nclosed",
            CHATWORK_CLOSED_SEND,
            "2026-12-14 17:00",
        ),
        (
            "m-reply",
            "101",
            "999",
            "Owner",
            "done",
            CHATWORK_REPLY_SEND,
            "2026-12-14 18:00",
        ),
        (
            "m-toall",
            "101",
            "222",
            "Alice",
            "[To:999]\n[toall] announce",
            CHATWORK_TOALL_SEND,
            "2026-12-18 16:00",
        ),
        (
            "m-old",
            "101",
            "222",
            "Alice",
            "[To:999]\nold",
            CHATWORK_OLD_SEND,
            "2026-12-10 18:00",
        ),
        (
            "m-dm-1",
            "202",
            "333",
            "Bob",
            "dm question",
            CHATWORK_DM_SEND,
            "2026-12-19 03:00",
        ),
    ];
    for row in rows {
        conn.execute(
            "INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![row.0, row.1, row.2, row.3, row.4, row.5, row.6],
        )
        .unwrap();
    }
}

fn write_gmail_token(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        serde_json::to_string_pretty(&json!({
            "token": "old-synthetic-access-token",
            "refresh_token": "synthetic-refresh-token",
            "token_uri": "https://oauth2.googleapis.com/token",
            "client_id": "synthetic-client-id",
            "client_secret": "synthetic-client-secret",
            "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
            "expiry": "2026-12-19T19:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn write_fake_gh(path: &Path, log_path: &Path) {
    let prs = json!([
        {
            "number": 42,
            "title": "Fix login flow",
            "url": "https://github.com/acme/repo-alpha/pull/42",
            "createdAt": "2026-12-18T09:00:00Z",
            "updatedAt": "2026-12-18T10:00:00Z",
            "repository": {"name": "repo-alpha", "nameWithOwner": "acme/repo-alpha"}
        },
        {
            "title": "Missing number PR",
            "repository": {"name": "repo-alpha"}
        }
    ]);
    let issues = json!([
        {
            "number": 7,
            "title": "Crash on startup",
            "url": "https://github.com/acme/repo-beta/issues/7",
            "createdAt": "2026-12-09T09:00:00Z",
            "updatedAt": "2026-12-10T09:00:00Z",
            "repository": {"name": "repo-beta"}
        },
        {
            "number": 8,
            "title": "Actually a PR",
            "url": "https://github.com/acme/repo-beta/pull/8",
            "createdAt": "2026-12-18T09:00:00Z",
            "updatedAt": "2026-12-18T10:00:00Z",
            "repository": {"name": "repo-beta"}
        },
        {
            "title": "Missing number issue",
            "repository": {"name": "repo-beta"}
        }
    ]);
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {log}\ncase \"$1 $2\" in\n\
         'auth status') exit 0 ;;\n\
         'search prs') cat <<'JSON'\n{prs}\nJSON\n exit 0 ;;\n\
         'search issues') cat <<'JSON'\n{issues}\nJSON\n exit 0 ;;\n\
         esac\nexit 1\n",
        log = shell_quote(&log_path.display().to_string()),
        prs = prs,
        issues = issues,
    );
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read_gh_requests(log_path: &Path) -> Vec<Value> {
    let raw = fs::read_to_string(log_path).unwrap_or_default();
    raw.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            json!({
                "method": "CLI",
                "path": format!("gh {line}"),
                "query": "",
                "body": "",
                "header_names": []
            })
        })
        .collect()
}

fn parse_now(value: &str) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(value).unwrap()
}

#[test]
fn external_tasks_collect_all_matches_v1_golden() {
    let fixture = fixture_dir();
    let temp = temp_dir_in_target();
    let data_dir = temp.path().join("data");
    let home = temp.path().join("home");
    fs::create_dir_all(data_dir.join("shared")).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(data_dir.join("config.json"), "{}").unwrap();

    let slack_cache = data_dir.join("cache").join("slack");
    let chatwork_cache = data_dir.join("cache").join("chatwork");
    create_slack_db(&slack_cache);
    create_chatwork_db(&chatwork_cache);

    let gmail_token = home
        .join(".animaworks")
        .join("credentials")
        .join("gmail")
        .join("token.json");
    write_gmail_token(&gmail_token);
    let mcp_token = home
        .join(".mcp-cache")
        .join("workspace-mcp")
        .join("token.json");
    let credentials = home
        .join(".animaworks")
        .join("credentials")
        .join("gmail")
        .join("credentials.json");

    let state = Arc::new(FakeState {
        requests: std::sync::Mutex::new(Vec::new()),
        fail_slack: AtomicBool::new(false),
        fail_chatwork: AtomicBool::new(false),
    });
    let app = Router::new()
        .fallback(fake_handler)
        .with_state(state.clone());
    let (addr_tx, addr_rx) = std::sync::mpsc::channel::<std::net::SocketAddr>();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server_thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            addr_tx.send(listener.local_addr().unwrap()).unwrap();
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
    });
    let addr = addr_rx.recv().unwrap();
    let base_url = format!("http://{addr}");

    let gh_path = temp.path().join("fake-gh");
    let gh_log = temp.path().join("gh.log");
    write_fake_gh(&gh_path, &gh_log);

    let env = BTreeMap::from([
        (
            "ANIMAWORKS_DATA_DIR".to_string(),
            data_dir.to_string_lossy().to_string(),
        ),
        (
            "ANIMAWORKS_SLACK_CACHE_DIR".to_string(),
            slack_cache.to_string_lossy().to_string(),
        ),
        (
            "ANIMAWORKS_CHATWORK_CACHE_DIR".to_string(),
            chatwork_cache.to_string_lossy().to_string(),
        ),
        (
            "ANIMAWORKS_GH_BIN".to_string(),
            gh_path.to_string_lossy().to_string(),
        ),
        ("HOME".to_string(), home.to_string_lossy().to_string()),
        (
            "ANIMAWORKS_GMAIL_TOKEN_PATH".to_string(),
            gmail_token.to_string_lossy().to_string(),
        ),
        (
            "ANIMAWORKS_GMAIL_MCP_TOKEN_PATH".to_string(),
            mcp_token.to_string_lossy().to_string(),
        ),
        (
            "ANIMAWORKS_GMAIL_CREDENTIALS_PATH".to_string(),
            credentials.to_string_lossy().to_string(),
        ),
        ("ANIMAWORKS_SLACK_BASE_URL".to_string(), base_url.clone()),
        ("ANIMAWORKS_CHATWORK_BASE_URL".to_string(), base_url.clone()),
        ("ANIMAWORKS_GMAIL_BASE_URL".to_string(), base_url.clone()),
        (
            "ANIMAWORKS_GOOGLE_TOKEN_URL".to_string(),
            format!("{base_url}/token"),
        ),
        (
            "SLACK_BOT_TOKEN".to_string(),
            "synthetic-slack-token".to_string(),
        ),
        (
            "CHATWORK_API_TOKEN__owner".to_string(),
            "synthetic-chatwork-token".to_string(),
        ),
        (
            "GMAIL_CLIENT_ID".to_string(),
            "synthetic-client-id".to_string(),
        ),
        (
            "GMAIL_CLIENT_SECRET".to_string(),
            "synthetic-client-secret".to_string(),
        ),
    ]);

    let config = Config::default();
    let sources = Sources::production(&config, &data_dir, &env);
    let store = ExternalTaskStore::for_data_dir(&data_dir);

    let main_snapshot = collect_all(
        &config,
        &store.load(),
        parse_now("2026-12-19T20:00:00+00:00"),
        &sources,
    );
    store.save(&main_snapshot).unwrap();
    let saved = fs::read_to_string(&store.path).unwrap();
    let golden_snapshot = fs::read_to_string(fixture.join("snapshot.json")).unwrap();
    assert_eq!(saved, golden_snapshot, "main snapshot bytes mismatch");
    assert_eq!(
        serde_json::to_value(&main_snapshot).unwrap(),
        serde_json::from_str::<Value>(&golden_snapshot).unwrap()
    );

    let mut main_requests = read_gh_requests(&gh_log);
    main_requests.extend(state.requests.lock().unwrap().clone());
    assert_eq!(
        Value::Array(main_requests),
        serde_json::from_str::<Value>(&fs::read_to_string(fixture.join("requests.json")).unwrap())
            .unwrap(),
        "main requests mismatch"
    );

    state.fail_slack.store(true, Ordering::SeqCst);
    state.fail_chatwork.store(true, Ordering::SeqCst);
    fs::remove_file(&gmail_token).unwrap();
    fs::write(&gh_log, "").unwrap();
    state.requests.lock().unwrap().clear();

    let failure_snapshot = collect_all(
        &config,
        &main_snapshot,
        parse_now("2026-12-19T20:05:00+00:00"),
        &sources,
    );
    store.save(&failure_snapshot).unwrap();
    let failure_saved = fs::read_to_string(&store.path).unwrap();
    let golden_failure = fs::read_to_string(fixture.join("snapshot_failure.json")).unwrap();
    assert_eq!(
        failure_saved, golden_failure,
        "failure snapshot bytes mismatch"
    );
    assert_eq!(
        serde_json::to_value(&failure_snapshot).unwrap(),
        serde_json::from_str::<Value>(&golden_failure).unwrap()
    );

    let mut failure_requests = read_gh_requests(&gh_log);
    failure_requests.extend(state.requests.lock().unwrap().clone());
    assert_eq!(
        Value::Array(failure_requests),
        serde_json::from_str::<Value>(
            &fs::read_to_string(fixture.join("requests_failure.json")).unwrap()
        )
        .unwrap(),
        "failure requests mismatch"
    );

    let _ = shutdown_tx.send(());
    server_thread.join().unwrap();
}
