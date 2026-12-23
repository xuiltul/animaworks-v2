use crate::{App, web_events::EventHub};
use axum::Router;
use futures_util::SinkExt as _;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderValue, Request as WsRequest},
    },
};
const VALID_TOKEN: &str = "synthetic-valid-session-token";
const EXPIRED_TOKEN: &str = "synthetic-expired-session-token";

fn fixed_utc() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

struct WsFixture {
    tmp: TempDir,
    data: PathBuf,
    app: Arc<App>,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WsFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_fixture(read_only: bool, events: EventHub, auth: &Value) -> WsFixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let data = base.join("data");
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_ws/seed/data");
    copy_tree(&seed, &data);
    fs::create_dir_all(data.join("shared")).unwrap();
    for anima in ["alice", "bob"] {
        fs::create_dir_all(data.join("animas").join(anima).join("attachments")).unwrap();
    }
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    let data = data.canonicalize().unwrap();
    fs::write(
        data.join("auth.json"),
        serde_json::to_string_pretty(auth).unwrap() + "\n",
    )
    .unwrap();
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        root: data.clone(),
        state,
        people: crate::data::profiles(&data).unwrap(),
        db: Mutex::new(Connection::open_in_memory().unwrap()),
        auto: vec![],
        internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
        read_only,
        chat: Default::default(),
        events,
        cli: None,
        now: fixed_utc,
        static_config: crate::web::StaticConfig::default(),
        startup: Default::default(),
        c1b: Default::default(),
        media_proxy: Default::default(),
        voice: Default::default(),
        system: Default::default(),
    });
    let (browser, _private) = crate::web::routers(app.clone(), 18500, Router::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            browser.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    WsFixture {
        tmp,
        data,
        app,
        addr,
        task,
    }
}

fn seed_auth() -> Value {
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/web_ws/seed/data/auth.json");
    serde_json::from_str(&fs::read_to_string(seed).unwrap()).unwrap()
}

fn with_sessions(mut auth: Value) -> Value {
    auth["sessions"] = json!({
        VALID_TOKEN: {"username": "member", "created_at": "2099-01-01T00:00:00+00:00"},
        EXPIRED_TOKEN: {"username": "member", "created_at": "2000-01-01T00:00:00+00:00"},
    });
    auth
}

fn ws_request(host: &str, forwarded_for: Option<&str>, cookie: Option<&str>) -> WsRequest<()> {
    let url = format!("ws://{host}/ws");
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Origin",
        HeaderValue::from_str(&format!("http://{host}")).unwrap(),
    );
    if let Some(value) = forwarded_for {
        request
            .headers_mut()
            .insert("x-forwarded-for", HeaderValue::from_str(value).unwrap());
    }
    if let Some(value) = cookie {
        request
            .headers_mut()
            .insert("cookie", HeaderValue::from_str(value).unwrap());
    }
    request
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_ws_message(ws: &mut Ws) -> Message {
    tokio::time::timeout(Duration::from_secs(2), futures_util::StreamExt::next(ws))
        .await
        .expect("websocket frame before timeout")
        .expect("websocket stream open")
        .expect("valid websocket message")
}

fn server_host(addr: SocketAddr) -> String {
    addr.to_string()
}

async fn expect_unauthorized(ws: &mut Ws) {
    match next_ws_message(ws).await {
        Message::Close(Some(frame)) => {
            let code: u16 = frame.code.into();
            assert_eq!(code, 4001);
            assert_eq!(frame.reason.as_str(), "Unauthorized");
        }
        other => panic!("expected close 4001 Unauthorized, got {other:?}"),
    }
}

async fn wait_for_clients(app: &App, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.events.client_count() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("client count reached expected value");
}

/// (case id, auth.json, X-Forwarded-For, Cookie, accepted)
type AuthCase = (
    &'static str,
    Value,
    Option<&'static str>,
    Option<&'static str>,
    bool,
);

#[tokio::test]
async fn ws_auth_variants_accept_or_close_4001_and_flush_queued_notifications() {
    let cases: Vec<AuthCase> = vec![
        (
            "local-trust",
            {
                let mut auth = with_sessions(seed_auth());
                auth["auth_mode"] = json!("local_trust");
                auth
            },
            Some("203.0.113.50"),
            None,
            true,
        ),
        (
            "trusted-localhost",
            with_sessions(seed_auth()),
            None,
            None,
            true,
        ),
        (
            "forwarded-outside",
            with_sessions(seed_auth()),
            Some("203.0.113.50"),
            None,
            false,
        ),
        (
            "session-cookie",
            {
                let mut auth = with_sessions(seed_auth());
                auth["auth_mode"] = json!("password");
                auth["trust_localhost"] = json!(false);
                auth
            },
            None,
            Some("session_token=synthetic-valid-session-token"),
            true,
        ),
        (
            "missing-session",
            {
                let mut auth = with_sessions(seed_auth());
                auth["auth_mode"] = json!("password");
                auth["trust_localhost"] = json!(false);
                auth
            },
            None,
            None,
            false,
        ),
    ];
    for (id, auth, forwarded_for, cookie, accepted) in cases {
        let hub = EventHub::with_hooks(
            Arc::new(|| 1000.0),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        hub.emit_notification(json!({"title": "queued"}));
        let fixture = start_fixture(false, hub, &auth).await;
        let host = server_host(fixture.addr);
        let request = ws_request(&host, forwarded_for, cookie);
        let (mut ws, _response) = connect_async(request).await.unwrap();
        if accepted {
            let frame = next_ws_message(&mut ws).await;
            let Message::Text(text) = frame else {
                panic!("{id}: expected queued text frame, got {frame:?}");
            };
            assert_eq!(
                text.as_str(),
                r#"{"type": "anima.proactive_message", "data": {"title": "queued"}}"#,
                "{id}"
            );
            let second = next_ws_message(&mut ws).await;
            let Message::Text(text) = second else {
                panic!("{id}: expected second queued text frame, got {second:?}");
            };
            assert_eq!(
                text.as_str(),
                r#"{"type": "anima.notification", "data": {"title": "queued"}}"#,
                "{id}"
            );
            ws.close(None).await.unwrap();
        } else {
            expect_unauthorized(&mut ws).await;
        }
    }
}

#[tokio::test]
async fn ws_expired_session_only_revokes_when_not_read_only() {
    for read_only in [false, true] {
        let auth = {
            let mut auth = with_sessions(seed_auth());
            auth["auth_mode"] = json!("password");
            auth["trust_localhost"] = json!(false);
            auth
        };
        let hub = EventHub::with_hooks(
            Arc::new(|| 1000.0),
            Duration::from_secs(30),
            Duration::from_secs(60),
        );
        hub.emit_notification(json!({"title": "queued"}));
        let fixture = start_fixture(read_only, hub, &auth).await;
        let host = server_host(fixture.addr);
        let request = ws_request(
            &host,
            None,
            Some("session_token=synthetic-expired-session-token"),
        );
        let (mut ws, _response) = connect_async(request).await.unwrap();
        expect_unauthorized(&mut ws).await;
        let stored: Value =
            serde_json::from_str(&fs::read_to_string(fixture.data.join("auth.json")).unwrap())
                .unwrap();
        let still_there = stored["sessions"]
            .as_object()
            .is_some_and(|sessions| sessions.contains_key(EXPIRED_TOKEN));
        if read_only {
            assert!(still_there, "read-only preview must not persist revocation");
        } else {
            assert!(!still_there, "runtime server removes expired session");
        }
        let _ = &fixture.tmp;
    }
}

#[tokio::test]
async fn ws_broadcasts_to_two_clients_ping_frame_and_pong_handling() {
    let fake_clock = Arc::new(Mutex::new(100.0_f64));
    let clock_read = Arc::clone(&fake_clock);
    let hub = EventHub::with_hooks(
        Arc::new(move || *clock_read.lock().unwrap()),
        Duration::from_secs(30),
        Duration::from_secs(60),
    );
    let mut auth = with_sessions(seed_auth());
    auth["auth_mode"] = json!("local_trust");
    let fixture = start_fixture(false, hub, &auth).await;
    let host = server_host(fixture.addr);

    let (mut ws1, _) = connect_async(ws_request(&host, None, None)).await.unwrap();
    wait_for_clients(&fixture.app, 1).await;
    let (mut ws2, _) = connect_async(ws_request(&host, None, None)).await.unwrap();
    wait_for_clients(&fixture.app, 2).await;

    fixture.app.events.emit("board.post", json!({"id": "p1"}));
    let expected = r#"{"type": "board.post", "data": {"id": "p1"}}"#;
    for ws in [&mut ws1, &mut ws2] {
        let Message::Text(text) = next_ws_message(ws).await else {
            panic!("expected board.post text frame");
        };
        assert_eq!(text.as_str(), expected);
    }

    fixture
        .app
        .events
        .emit_notification(json!({"title": "live"}));
    let expected_frames = [
        r#"{"type": "anima.proactive_message", "data": {"title": "live"}}"#,
        r#"{"type": "anima.notification", "data": {"title": "live"}}"#,
    ];
    for ws in [&mut ws1, &mut ws2] {
        for expected in expected_frames {
            let Message::Text(text) = next_ws_message(ws).await else {
                panic!("expected notification text frame");
            };
            assert_eq!(text.as_str(), expected);
        }
    }

    // At t=170, ws1 sends a pong so only ws2 is stale beyond the 60 s timeout.
    *fake_clock.lock().unwrap() = 170.0;
    ws1.send(Message::Text(r#"{"type": "pong"}"#.into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.app.events.client_count() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Give the handler task time to observe the pong before ticking the hub.
    tokio::time::sleep(Duration::from_millis(20)).await;
    fixture.app.events.heartbeat_tick();
    assert_eq!(fixture.app.events.client_count(), 1);

    let Message::Text(ping) = next_ws_message(&mut ws1).await else {
        panic!("expected heartbeat ping text");
    };
    assert_eq!(ping.as_str(), r#"{"type": "ping", "ts": 170.0}"#);

    fixture
        .app
        .events
        .emit("timeline.item", json!({"id": "tl_1"}));
    let Message::Text(text) = next_ws_message(&mut ws1).await else {
        panic!("expected timeline text frame");
    };
    assert_eq!(
        text.as_str(),
        r#"{"type": "timeline.item", "data": {"id": "tl_1"}}"#
    );
}

/// `/ws/voice/{name}` authenticates in its own route (`ws_auth`, like v1 voice.py), so
/// without a session it upgrades and closes 4001. The read-only preview is still refused
/// by the HTTP guard before upgrading, even under local trust.
#[tokio::test]
async fn ws_voice_authenticates_in_route_and_preview_is_guarded() {
    let mut password = with_sessions(seed_auth());
    password["auth_mode"] = json!("password");
    password["trust_localhost"] = json!(false);
    let hub = EventHub::with_hooks(
        Arc::new(|| 1000.0),
        Duration::from_secs(30),
        Duration::from_secs(60),
    );
    let fixture = start_fixture(false, hub, &password).await;
    let host = server_host(fixture.addr);
    let url = format!("ws://{host}/ws/voice/alice");
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Origin",
        HeaderValue::from_str(&format!("http://{host}")).unwrap(),
    );
    let (mut ws, _) = connect_async(request).await.unwrap();
    expect_unauthorized(&mut ws).await;

    let mut local_trust = with_sessions(seed_auth());
    local_trust["auth_mode"] = json!("local_trust");
    let hub = EventHub::with_hooks(
        Arc::new(|| 1000.0),
        Duration::from_secs(30),
        Duration::from_secs(60),
    );
    let fixture = start_fixture(true, hub, &local_trust).await;
    let host = server_host(fixture.addr);
    let url = format!("ws://{host}/ws/voice/alice");
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Origin",
        HeaderValue::from_str(&format!("http://{host}")).unwrap(),
    );
    match connect_async(request).await {
        Ok(_) => panic!("preview: /ws/voice upgraded without passing the guard"),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 403);
        }
        Err(other) => panic!("preview: unexpected error {other:?}"),
    }
}
