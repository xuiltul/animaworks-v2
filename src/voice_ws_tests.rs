use crate::{
    App,
    rt::voice::session::{VoiceSessionApi, VoiceSessionParams},
    voice::VoiceState,
    web_events::EventHub,
};
use axum::Router;
use futures_util::{SinkExt as _, future::BoxFuture};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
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

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Audio(Vec<u8>),
    SpeechEnd,
    Interrupt,
    BargeProbe,
    DiscardAudio,
    PageAnswer(Value),
    MeetingLeft,
    MeetingParticipants(Value),
    SpeakText(String),
    Greet,
    Screen(bool),
    Close,
}

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Recorder {
    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
}

struct FakeSession {
    rec: Recorder,
}

impl VoiceSessionApi for FakeSession {
    fn handle_audio_chunk(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::Audio(data));
            Ok(())
        })
    }

    fn handle_speech_end(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::SpeechEnd);
            Ok(())
        })
    }

    fn handle_interrupt(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::Interrupt);
            Ok(())
        })
    }

    fn handle_barge_probe(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::BargeProbe);
            Ok(())
        })
    }

    fn handle_discard_audio(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::DiscardAudio);
            Ok(())
        })
    }

    fn speak_text(&self, text: String) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::SpeakText(text));
            Ok(())
        })
    }

    fn greet_and_speak(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::Greet);
            Ok(())
        })
    }

    fn handle_page_answer(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::PageAnswer(data));
            Ok(())
        })
    }

    fn handle_meeting_left(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::MeetingLeft);
            Ok(())
        })
    }

    fn handle_meeting_participants(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::MeetingParticipants(data));
            Ok(())
        })
    }

    fn enable_meeting_screen(&self, board: bool) {
        self.rec.record(Call::Screen(board));
    }

    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.rec.record(Call::Close);
            Ok(())
        })
    }
}

fn fake_voice(rec: Recorder) -> VoiceState {
    let mut voice = VoiceState::default();
    voice.factory = Some(Arc::new(
        move |_params: VoiceSessionParams| -> anyhow::Result<Arc<dyn VoiceSessionApi>> {
            Ok(Arc::new(FakeSession { rec: rec.clone() }) as Arc<dyn VoiceSessionApi>)
        },
    ));
    voice
}

struct WsFixture {
    _tmp: TempDir,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for WsFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_fixture(read_only: bool, auth: &Value, voice: VoiceState) -> WsFixture {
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
    let events = EventHub::with_hooks(
        Arc::new(|| 1000.0),
        Duration::from_secs(30),
        Duration::from_secs(60),
    );
    let app = Arc::new(App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
            &(data.clone()),
        )),
        c1b: Default::default(),
        system: Default::default(),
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
        media_proxy: Default::default(),
        voice,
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
        _tmp: tmp,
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
    });
    auth
}

fn local_trust_auth() -> Value {
    let mut auth = with_sessions(seed_auth());
    auth["auth_mode"] = json!("local_trust");
    auth
}

fn password_auth() -> Value {
    let mut auth = with_sessions(seed_auth());
    auth["auth_mode"] = json!("password");
    auth["trust_localhost"] = json!(false);
    auth
}

fn voice_request_url(
    host: &str,
    name: &str,
    query: Option<&str>,
    cookie: Option<&str>,
) -> WsRequest<()> {
    let url = match query {
        Some(query) if !query.is_empty() => format!("ws://{host}/ws/voice/{name}?{query}"),
        _ => format!("ws://{host}/ws/voice/{name}"),
    };
    let mut request = url.into_client_request().unwrap();
    request.headers_mut().insert(
        "Origin",
        HeaderValue::from_str(&format!("http://{host}")).unwrap(),
    );
    if let Some(value) = cookie {
        request
            .headers_mut()
            .insert("cookie", HeaderValue::from_str(value).unwrap());
    }
    request
}

fn voice_request(host: &str, name: &str, cookie: Option<&str>) -> WsRequest<()> {
    voice_request_url(host, name, None, cookie)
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

async fn expect_status(ws: &mut Ws, state: &str) {
    match next_ws_message(ws).await {
        Message::Text(text) => {
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(value, json!({"type": "status", "state": state}));
        }
        other => panic!("expected status {state}, got {other:?}"),
    }
}

async fn expect_close(ws: &mut Ws, code: u16, reason: &str) {
    match next_ws_message(ws).await {
        Message::Close(Some(frame)) => {
            let actual: u16 = frame.code.into();
            assert_eq!(actual, code);
            assert_eq!(frame.reason.as_str(), reason);
        }
        other => panic!("expected close {code} {reason}, got {other:?}"),
    }
}

async fn wait_calls(rec: &Recorder, expected: usize) -> Vec<Call> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let calls = rec.calls();
            if calls.len() >= expected {
                return calls;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recorded calls before timeout")
}

#[tokio::test]
async fn invalid_name_closes_4000() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec)).await;
    let host = fixture.addr.to_string();
    let (mut ws, _) = connect_async(voice_request(&host, ".hidden", None))
        .await
        .unwrap();
    expect_close(&mut ws, 4000, "Invalid anima name").await;
}

#[tokio::test]
async fn password_without_cookie_closes_4001() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &password_auth(), fake_voice(rec)).await;
    let host = fixture.addr.to_string();
    let (mut ws, _) = connect_async(voice_request(&host, "alice", None))
        .await
        .unwrap();
    expect_close(&mut ws, 4001, "Unauthorized").await;
}

#[tokio::test]
async fn loading_then_ready_then_greet() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec.clone())).await;
    let host = fixture.addr.to_string();
    let (mut ws, _) = connect_async(voice_request(&host, "greet", None))
        .await
        .unwrap();
    expect_status(&mut ws, "loading").await;
    expect_status(&mut ws, "ready").await;
    let calls = wait_calls(&rec, 1).await;
    assert_eq!(calls, vec![Call::Greet]);
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn messages_dispatch_in_order_and_invalid_json_stays_open() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec.clone())).await;
    let host = fixture.addr.to_string();
    let (mut ws, _) = connect_async(voice_request(&host, "order", None))
        .await
        .unwrap();
    expect_status(&mut ws, "loading").await;
    expect_status(&mut ws, "ready").await;
    wait_calls(&rec, 1).await;
    rec.clear();

    ws.send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    assert_eq!(wait_calls(&rec, 1).await, vec![Call::Audio(vec![1, 2, 3])]);

    ws.send(Message::Text(r#"{"type":"speech_end"}"#.into()))
        .await
        .unwrap();
    assert_eq!(
        wait_calls(&rec, 2).await,
        vec![Call::Audio(vec![1, 2, 3]), Call::SpeechEnd]
    );

    ws.send(Message::Text(r#"{"type":"interrupt"}"#.into()))
        .await
        .unwrap();
    wait_calls(&rec, 3).await;

    ws.send(Message::Text(r#"{"type":"barge_probe"}"#.into()))
        .await
        .unwrap();
    wait_calls(&rec, 4).await;

    ws.send(Message::Text(r#"{"type":"discard_audio"}"#.into()))
        .await
        .unwrap();
    wait_calls(&rec, 5).await;

    ws.send(Message::Text("{not valid json".into()))
        .await
        .unwrap();
    let participants = json!({
        "type": "meeting_participants",
        "participants": [{"name": "Alice"}]
    });
    ws.send(Message::Text(participants.to_string().into()))
        .await
        .unwrap();
    let calls = wait_calls(&rec, 6).await;
    assert_eq!(
        calls,
        vec![
            Call::Audio(vec![1, 2, 3]),
            Call::SpeechEnd,
            Call::Interrupt,
            Call::BargeProbe,
            Call::DiscardAudio,
            Call::MeetingParticipants(participants),
        ]
    );
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn second_connection_replaces_first() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec)).await;
    let host = fixture.addr.to_string();
    let (mut first, _) = connect_async(voice_request(&host, "replace", None))
        .await
        .unwrap();
    expect_status(&mut first, "loading").await;
    expect_status(&mut first, "ready").await;

    let (mut second, _) = connect_async(voice_request(&host, "replace", None))
        .await
        .unwrap();
    expect_status(&mut second, "loading").await;
    expect_status(&mut second, "ready").await;

    expect_close(&mut first, 4000, "Replaced by new session").await;
    second.close(None).await.unwrap();
}

#[tokio::test]
async fn disconnect_calls_close_once() {
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec.clone())).await;
    let host = fixture.addr.to_string();
    let (mut ws, _) = connect_async(voice_request(&host, "disconnect", None))
        .await
        .unwrap();
    expect_status(&mut ws, "loading").await;
    expect_status(&mut ws, "ready").await;
    wait_calls(&rec, 1).await;
    ws.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !rec.calls().contains(&Call::Close) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("close called before timeout");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let closes = rec
        .calls()
        .into_iter()
        .filter(|call| *call == Call::Close)
        .count();
    assert_eq!(closes, 1);
}

#[derive(Clone, Debug, Default)]
struct CapturedParams {
    has_meeting: bool,
    proactive_enabled: Option<bool>,
    tts_provider: String,
    tts_voice: String,
    wake_words: Vec<String>,
    server_url: String,
}

fn fake_voice_capturing(rec: Recorder, captured: Arc<Mutex<Vec<CapturedParams>>>) -> VoiceState {
    let mut voice = VoiceState::default();
    voice.factory = Some(Arc::new(
        move |params: VoiceSessionParams| -> anyhow::Result<Arc<dyn VoiceSessionApi>> {
            let meeting = params.meeting.as_ref();
            captured.lock().unwrap().push(CapturedParams {
                has_meeting: meeting.is_some(),
                proactive_enabled: params.proactive_enabled,
                tts_provider: params.tts_config.provider.clone(),
                tts_voice: params.tts_config.voice_id.clone(),
                wake_words: meeting
                    .map(|meeting| meeting.settings.wake_words.clone())
                    .unwrap_or_default(),
                server_url: meeting
                    .map(|meeting| meeting.server_url())
                    .unwrap_or_default(),
            });
            Ok(Arc::new(FakeSession { rec: rec.clone() }) as Arc<dyn VoiceSessionApi>)
        },
    ));
    voice
}

#[tokio::test]
async fn meeting_mode_attaches_greets_resumes_and_ends() {
    // The meeting registry is process-global: `suspend_open_meetings` in other tests would
    // suspend this test's meeting, so registry tests run one at a time.
    let _registry = crate::rt::voice::meeting::tests::REGISTRY_TEST_LOCK
        .lock()
        .await;
    let rec = Recorder::default();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let voice = fake_voice_capturing(rec.clone(), captured.clone());
    voice.set_stt_source(
        None,
        BTreeMap::from([(
            "ANIMAWORKS_SERVER_URL".to_string(),
            "http://127.0.0.1:19999/".to_string(),
        )]),
    );
    let fixture = start_fixture(false, &local_trust_auth(), voice).await;
    let host = fixture.addr.to_string();
    let query = "mode=meeting&meeting_id=ws-meeting-1&wake=helper&display_name=Alice&tts=elevenlabs&voice=voice2&screen=1&board=1&resume_seconds=0.5";
    let (mut ws, _) = connect_async(voice_request_url(&host, "alice", Some(query), None))
        .await
        .unwrap();
    expect_status(&mut ws, "loading").await;
    expect_status(&mut ws, "ready").await;
    let calls = wait_calls(&rec, 2).await;
    assert_eq!(calls[0], Call::Screen(true));
    match &calls[1] {
        Call::SpeakText(greeting) => assert!(!greeting.is_empty()),
        other => panic!("expected meeting greeting via SpeakText, got {other:?}"),
    }
    assert!(!calls.contains(&Call::Greet));

    let captured_params = captured.lock().unwrap().clone();
    assert_eq!(captured_params.len(), 1);
    assert!(captured_params[0].has_meeting);
    assert_eq!(captured_params[0].proactive_enabled, Some(false));
    assert_eq!(captured_params[0].tts_provider, "elevenlabs");
    assert_eq!(captured_params[0].tts_voice, "voice2");
    assert_eq!(captured_params[0].wake_words[0], "Alice");
    assert!(
        captured_params[0]
            .wake_words
            .contains(&"helper".to_string())
    );
    assert!(captured_params[0].wake_words.contains(&"alice".to_string()));
    assert_eq!(captured_params[0].server_url, "http://127.0.0.1:19999");

    ws.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !rec.calls().contains(&Call::Close) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    rec.clear();

    // Reconnect within the grace period: resumed, no greeting.
    let resume_query =
        "mode=meeting&meeting_id=ws-meeting-1&wake=helper&display_name=Alice&resume_seconds=0.5";
    let (mut resumed, _) =
        connect_async(voice_request_url(&host, "alice", Some(resume_query), None))
            .await
            .unwrap();
    expect_status(&mut resumed, "loading").await;
    expect_status(&mut resumed, "ready").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        rec.calls().is_empty(),
        "resumed meeting must not greet again: {:?}",
        rec.calls()
    );
    resumed.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !rec.calls().contains(&Call::Close) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    rec.clear();

    // After the grace period the meeting ended, so a new connection opens it and greets.
    tokio::time::sleep(Duration::from_millis(650)).await;
    let (mut reopened, _) =
        connect_async(voice_request_url(&host, "alice", Some(resume_query), None))
            .await
            .unwrap();
    expect_status(&mut reopened, "loading").await;
    expect_status(&mut reopened, "ready").await;
    let calls = wait_calls(&rec, 1).await;
    assert!(matches!(&calls[0], Call::SpeakText(text) if !text.is_empty()));
    assert!(!calls.contains(&Call::Greet));
    reopened.close(None).await.unwrap();
}

#[tokio::test]
async fn meeting_mode_routes_page_answers_and_meeting_left() {
    // The meeting registry is process-global: `suspend_open_meetings` in other tests would
    // suspend this test's meeting, so registry tests run one at a time.
    let _registry = crate::rt::voice::meeting::tests::REGISTRY_TEST_LOCK
        .lock()
        .await;
    let rec = Recorder::default();
    let fixture = start_fixture(false, &local_trust_auth(), fake_voice(rec.clone())).await;
    let host = fixture.addr.to_string();
    let query = "mode=meeting&meeting_id=ws-meeting-2&screen=1";
    let (mut ws, _) = connect_async(voice_request_url(&host, "route-meeting", Some(query), None))
        .await
        .unwrap();
    expect_status(&mut ws, "loading").await;
    expect_status(&mut ws, "ready").await;
    let calls = wait_calls(&rec, 2).await;
    assert_eq!(calls[0], Call::Screen(false));
    assert!(matches!(&calls[1], Call::SpeakText(_)));
    rec.clear();

    let answer =
        json!({"type": "meeting_screen", "id": 1, "media_type": "image/png", "data": "QQ=="});
    ws.send(Message::Text(answer.to_string().into()))
        .await
        .unwrap();
    assert_eq!(wait_calls(&rec, 1).await, vec![Call::PageAnswer(answer)]);
    rec.clear();

    ws.send(Message::Text(r#"{"type":"meeting_left"}"#.into()))
        .await
        .unwrap();
    assert_eq!(wait_calls(&rec, 1).await, vec![Call::MeetingLeft]);
    ws.close(None).await.unwrap();
}

#[tokio::test]
async fn meeting_mode_releases_attached_meeting_when_building_fails() {
    // The meeting registry is process-global: `suspend_open_meetings` in other tests would
    // suspend this test's meeting, so registry tests run one at a time.
    let _registry = crate::rt::voice::meeting::tests::REGISTRY_TEST_LOCK
        .lock()
        .await;
    let rec = Recorder::default();
    let fail_first = Arc::new(Mutex::new(true));
    let mut voice = VoiceState::default();
    let factory_rec = rec.clone();
    voice.factory = Some(Arc::new(
        move |_params: VoiceSessionParams| -> anyhow::Result<Arc<dyn VoiceSessionApi>> {
            let mut fail = fail_first.lock().unwrap();
            if *fail {
                *fail = false;
                return Err(anyhow::anyhow!("factory failed"));
            }
            Ok(Arc::new(FakeSession {
                rec: factory_rec.clone(),
            }) as Arc<dyn VoiceSessionApi>)
        },
    ));
    let fixture = start_fixture(false, &local_trust_auth(), voice).await;
    let host = fixture.addr.to_string();
    let query = "mode=meeting&meeting_id=ws-meeting-3&resume_seconds=0";
    let (mut first, _) = connect_async(voice_request_url(&host, "builderr", Some(query), None))
        .await
        .unwrap();
    expect_status(&mut first, "loading").await;
    match next_ws_message(&mut first).await {
        Message::Text(text) => {
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            assert_eq!(value["type"], "error");
            assert!(
                value["message"]
                    .as_str()
                    .unwrap()
                    .contains("factory failed")
            );
        }
        other => panic!("expected error message, got {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(30)).await;

    // The failed build released the attached meeting (grace 0 closed it), so this is a fresh join.
    let (mut second, _) = connect_async(voice_request_url(&host, "builderr", Some(query), None))
        .await
        .unwrap();
    expect_status(&mut second, "loading").await;
    expect_status(&mut second, "ready").await;
    let calls = wait_calls(&rec, 1).await;
    assert!(matches!(&calls[0], Call::SpeakText(text) if !text.is_empty()));
    assert!(!calls.contains(&Call::Greet));
    second.close(None).await.unwrap();
}
