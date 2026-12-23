use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use ring::hmac;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderValue, Request as WsRequest};

use crate::rt::phone::PhoneState;
use crate::rt::phone::routes;
use crate::rt::phone::session::{PHONE_SESSIONS, SessionKind};
use crate::rt::phone::speech::{
    TWILIO_FRAME_BYTES, mulaw_to_pcm16, pcm16_to_mulaw, split_mulaw_frames, upsample_8k_to_16k,
    wav_to_mulaw_frames,
};
use crate::rt::phone::stream::{
    PhoneVad, SharedSocket, StreamSocket, TwilioMediaStreamTransport, public_stream_url,
    valid_media_format,
};
use crate::rt::phone::stream_tokens::PHONE_STREAM_TOKENS;
use crate::rt::voice::session::{VoiceSessionApi, VoiceSessionParams, VoiceTransport};
use crate::rt::voice::stt::turn::TurnDetector;
use crate::voice::{VoiceSessionFactory, VoiceState};
use crate::web_events::EventHub;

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
    Close,
}

#[derive(Clone, Debug)]
struct ParamsSnapshot {
    anima: String,
    channel: String,
    from_person: String,
    thread_id: Option<String>,
    proactive_enabled: Option<bool>,
}

#[derive(Clone, Default)]
struct FakeControl {
    calls: Arc<Mutex<Vec<Call>>>,
    params: Arc<Mutex<Vec<ParamsSnapshot>>>,
}

impl FakeControl {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

struct FakeSession {
    control: FakeControl,
    transport: Arc<dyn VoiceTransport>,
    speak_audio: Option<Vec<u8>>,
}

impl FakeSession {
    fn record(&self, call: Call) {
        self.control.calls.lock().unwrap().push(call);
    }
}

impl VoiceSessionApi for FakeSession {
    fn handle_audio_chunk(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::Audio(data));
            Ok(())
        })
    }

    fn handle_speech_end(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::SpeechEnd);
            Ok(())
        })
    }

    fn handle_interrupt(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::Interrupt);
            Ok(())
        })
    }

    fn handle_barge_probe(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::BargeProbe);
            Ok(())
        })
    }

    fn handle_discard_audio(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::DiscardAudio);
            Ok(())
        })
    }

    fn speak_text(&self, text: String) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        let audio = self.speak_audio.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::SpeakText(text));
            if let Some(wav) = audio {
                self.transport.send_audio(wav).await?;
            }
            Ok(())
        })
    }

    fn greet_and_speak(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::Greet);
            Ok(())
        })
    }

    fn handle_page_answer(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::PageAnswer(data));
            Ok(())
        })
    }

    fn handle_meeting_left(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control.calls.lock().unwrap().push(Call::MeetingLeft);
            Ok(())
        })
    }

    fn handle_meeting_participants(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        let control = self.control.clone();
        Box::pin(async move {
            control
                .calls
                .lock()
                .unwrap()
                .push(Call::MeetingParticipants(data));
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        self.record(Call::Close);
        Box::pin(async { Ok(()) })
    }
}

fn fake_factory(control: FakeControl, speak_audio: Option<Vec<u8>>) -> VoiceSessionFactory {
    Arc::new(move |params: VoiceSessionParams| {
        control.params.lock().unwrap().push(ParamsSnapshot {
            anima: params.anima_name.clone(),
            channel: params.channel.clone(),
            from_person: params.from_person.clone(),
            thread_id: params.thread_id.clone(),
            proactive_enabled: params.proactive_enabled,
        });
        let session = Arc::new(FakeSession {
            control: control.clone(),
            transport: params.transport.clone(),
            speak_audio: speak_audio.clone(),
        });
        Ok(session as Arc<dyn VoiceSessionApi>)
    })
}

#[derive(Clone, Default)]
struct RecordingSocket {
    sent: Arc<Mutex<Vec<Value>>>,
    close: Arc<Mutex<Option<(u16, String)>>>,
}

impl RecordingSocket {
    fn shared(&self) -> SharedSocket {
        SharedSocket::new(Box::new(self.clone()))
    }

    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.sent.lock().unwrap().clear();
    }
}

impl StreamSocket for RecordingSocket {
    fn send_json(&mut self, value: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        let sent = self.sent.clone();
        Box::pin(async move {
            sent.lock().unwrap().push(value);
            Ok(())
        })
    }

    fn send_close(&mut self, code: u16, reason: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let close = self.close.clone();
        let reason = reason.to_string();
        Box::pin(async move {
            *close.lock().unwrap() = Some((code, reason));
            Ok(())
        })
    }
}

fn wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn make_transport() -> (TwilioMediaStreamTransport<PhoneVad>, RecordingSocket) {
    let recording = RecordingSocket::default();
    let detector = TurnDetector::new(PhoneVad::fixed(0.0)).with_redemption_ms(1200);
    let transport = TwilioMediaStreamTransport::new(recording.shared(), detector, "MZ-1");
    (transport, recording)
}

#[tokio::test]
async fn transport_sends_mulaw_media_marks_and_tracks_pending_marks() {
    let (transport, recording) = make_transport();
    assert!(transport.pending_marks().is_empty());
    assert!(!transport.is_playback_active());

    let wav_data = wav(8_000, &vec![1_000i16; 320]);
    let frames = wav_to_mulaw_frames(&wav_data).unwrap();
    assert_eq!(frames.len(), 2);
    assert!(frames.iter().all(|frame| frame.len() == TWILIO_FRAME_BYTES));

    transport.send_audio(wav_data.clone()).await.unwrap();
    let sent = recording.sent();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["event"], "media");
    assert_eq!(sent[0]["streamSid"], "MZ-1");
    assert_eq!(
        STANDARD
            .decode(sent[0]["media"]["payload"].as_str().unwrap())
            .unwrap(),
        frames[0]
    );
    assert_eq!(sent[1]["event"], "media");
    assert_eq!(
        STANDARD
            .decode(sent[1]["media"]["payload"].as_str().unwrap())
            .unwrap(),
        frames[1]
    );
    assert_eq!(
        sent[2],
        json!({
            "event": "mark",
            "streamSid": "MZ-1",
            "mark": {"name": "voice-1"},
        })
    );
    assert_eq!(
        transport.pending_marks(),
        HashSet::from(["voice-1".to_string()])
    );
    assert!(transport.is_playback_active());

    transport.handle_mark("unknown");
    transport.handle_mark("");
    assert!(transport.is_playback_active());
    transport.handle_mark("voice-1");
    assert!(transport.pending_marks().is_empty());
    assert!(!transport.is_playback_active());

    transport.send_audio(wav_data).await.unwrap();
    let sent = recording.sent();
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[5]["mark"]["name"], "voice-2");
}

#[tokio::test]
async fn transport_interrupt_clears_marks_generation_and_close_ignores_sends() {
    let (transport, recording) = make_transport();
    let wav_data = wav(8_000, &vec![1_000i16; 160]);
    transport.send_audio(wav_data.clone()).await.unwrap();
    transport.send_audio(wav_data.clone()).await.unwrap();
    assert_eq!(
        transport.pending_marks(),
        HashSet::from(["voice-1".to_string(), "voice-2".to_string()])
    );

    recording.clear();
    transport
        .send_event(json!({"type": "status", "interrupt": true}))
        .await
        .unwrap();
    assert!(recording.sent().is_empty());
    transport
        .send_event(json!({"type": "barge_verdict", "interrupt": false}))
        .await
        .unwrap();
    assert!(recording.sent().is_empty());
    assert!(transport.is_playback_active());
    assert_eq!(transport.pending_marks().len(), 2);

    transport
        .send_event(json!({"type": "barge_verdict", "interrupt": true}))
        .await
        .unwrap();
    assert_eq!(
        recording.sent(),
        vec![json!({"event": "clear", "streamSid": "MZ-1"})]
    );
    assert!(transport.pending_marks().is_empty());
    assert!(!transport.is_playback_active());

    transport.send_audio(wav_data.clone()).await.unwrap();
    let sent = recording.sent();
    assert_eq!(sent.last().unwrap()["mark"]["name"], "voice-3");
    assert_eq!(transport.pending_marks().len(), 1);

    transport.close();
    assert!(transport.pending_marks().is_empty());
    assert!(!transport.is_playback_active());
    recording.clear();
    transport.send_audio(wav_data).await.unwrap();
    transport
        .send_event(json!({"type": "barge_verdict", "interrupt": true}))
        .await
        .unwrap();
    assert!(recording.sent().is_empty());
    assert!(transport.pending_marks().is_empty());
}

#[test]
fn split_mulaw_frames_pads_with_silence_and_empty_stays_empty() {
    assert!(split_mulaw_frames(&[]).is_empty());
    let frames = split_mulaw_frames(&[1, 2, 3]);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].len(), TWILIO_FRAME_BYTES);
    assert_eq!(&frames[0][..3], &[1, 2, 3]);
    assert!(frames[0][3..].iter().all(|byte| *byte == 0xff));

    let exact = vec![7u8; TWILIO_FRAME_BYTES];
    assert_eq!(split_mulaw_frames(&exact), vec![exact]);
}

#[test]
fn public_stream_url_and_media_format_match_v1() {
    assert_eq!(
        public_stream_url("https://phone.example.test/base/", "CallSid=CA1&foo=bar",).unwrap(),
        "wss://phone.example.test/base/api/webhooks/twilio/stream?CallSid=CA1&foo=bar"
    );
    assert_eq!(
        public_stream_url("http://phone.example.test", "").unwrap(),
        "ws://phone.example.test/api/webhooks/twilio/stream"
    );
    assert!(public_stream_url("ftp://phone.example.test", "").is_err());
    assert!(public_stream_url("phone.example.test", "").is_err());

    let object = |value: Value| value.as_object().unwrap().clone();
    assert!(valid_media_format(&object(json!({}))));
    assert!(valid_media_format(&object(json!({"mediaFormat": null}))));
    assert!(valid_media_format(&object(json!({"mediaFormat": {}}))));
    assert!(valid_media_format(&object(json!({
        "mediaFormat": {
            "encoding": "AUDIO/X-MULAW",
            "sampleRate": "8000",
            "channels": "1",
        }
    }))));
    assert!(!valid_media_format(&object(json!({
        "mediaFormat": {"encoding": "audio/pcm"}
    }))));
    assert!(!valid_media_format(&object(json!({
        "mediaFormat": {"sampleRate": 16000}
    }))));
    assert!(!valid_media_format(&object(json!({
        "mediaFormat": {"channels": 2}
    }))));
    assert!(!valid_media_format(&object(json!({
        "mediaFormat": {"sampleRate": "not-a-number"}
    }))));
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

fn fixed_utc() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00+09:00")
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn phone_config() -> crate::rt::config::PhoneConfig {
    crate::rt::config::PhoneConfig {
        enabled: true,
        anima: "aoi".into(),
        public_base_url: "https://phone.example.test".into(),
        from_number: "+15557654321".into(),
        owner_numbers: vec!["+15551234567".into()],
        from_person: "alex".into(),
        thread_id: "phone".into(),
        pin_vault_key: "AOI_PHONE_PIN".into(),
        account_sid_vault_key: "TWILIO_ACCOUNT_SID".into(),
        auth_token_vault_key: "TWILIO_AUTH_TOKEN".into(),
        alert_max_attempts: 1,
        alert_retry_interval_sec: 0.0,
        turn_timeout_sec: 300.0,
        turn_end_silence_ms: 1200,
    }
}

fn config_with(phone: crate::rt::config::PhoneConfig) -> crate::rt::config::Config {
    let mut config: crate::rt::config::Config = serde_json::from_value(json!({
        "phone": phone,
        "voice": crate::rt::config::VoiceConfig::default(),
    }))
    .unwrap();
    config.locale = "ja".into();
    config
}

struct StreamFixture {
    _tmp: TempDir,
    url: String,
    task: tokio::task::JoinHandle<()>,
    control: FakeControl,
    app: Arc<crate::App>,
}

fn make_fixture(
    phone: crate::rt::config::PhoneConfig,
    speak_audio: Option<Vec<u8>>,
) -> StreamFixture {
    make_fixture_with(phone, speak_audio, None, false)
}

fn make_fixture_with(
    phone: crate::rt::config::PhoneConfig,
    speak_audio: Option<Vec<u8>>,
    twilio_auth_token: Option<&str>,
    read_only: bool,
) -> StreamFixture {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let seed = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_ws/seed/data");
    copy_tree(&seed, &data);
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let vault_dir = tmp.path().join("vault");
    fs::create_dir_all(&vault_dir).unwrap();
    if let Some(token) = twilio_auth_token {
        let vault = crate::rt::vault::VaultManager::new(&vault_dir);
        vault.generate_key().unwrap();
        vault
            .store("shared", "TWILIO_ACCOUNT_SID", "ACtest-account-sid")
            .unwrap();
        vault.store("shared", "TWILIO_AUTH_TOKEN", token).unwrap();
    }
    let data = data.canonicalize().unwrap();
    let events = EventHub::with_hooks(
        Arc::new(|| 1000.0),
        Duration::from_secs(30),
        Duration::from_secs(60),
    );
    let control = FakeControl::default();
    let factory = fake_factory(control.clone(), speak_audio);
    let app = Arc::new(crate::App {
        setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(&data)),
        c1b: Default::default(),
        system: Default::default(),
        root: data.clone(),
        state: state_dir,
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
        voice: {
            let mut voice = VoiceState::default();
            voice.factory = Some(factory);
            voice
        },
    });
    let config = config_with(phone);
    let phone_state = PhoneState::new(vault_dir)
        .with_config(config)
        .with_app(app.clone())
        .with_vad(PhoneVad::energy(500));
    let router = routes::router(phone_state);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    StreamFixture {
        _tmp: tmp,
        url: format!("ws://{addr}/api/webhooks/twilio/stream"),
        task,
        control,
        app,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(url: &str) -> Ws {
    let (ws, _) = connect_async(url).await.expect("stream websocket connect");
    ws
}

async fn send_json(ws: &mut Ws, value: &Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn send_text(ws: &mut Ws, text: &str) {
    ws.send(Message::Text(text.to_string().into()))
        .await
        .unwrap();
}

async fn recv_json(ws: &mut Ws) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("websocket message timeout")
        .expect("websocket closed")
        .expect("websocket error");
    match message {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text message, got {other:?}"),
    }
}

async fn expect_close(ws: &mut Ws, code: u16, reason: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let message = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("websocket close timeout")
            .expect("websocket ended without close frame")
            .expect("websocket error");
        match message {
            Message::Close(Some(frame)) => {
                let actual: u16 = frame.code.into();
                assert_eq!(actual, code);
                assert_eq!(frame.reason.as_str(), reason);
                return;
            }
            Message::Close(None) => panic!("expected close {code} {reason}, got no frame"),
            _ => {}
        }
    }
}

async fn wait_for_calls<F>(fixture: &StreamFixture, mut predicate: F) -> Vec<Call>
where
    F: FnMut(&[Call]) -> bool,
{
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let calls = fixture.control.calls();
            if predicate(&calls) {
                return calls;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recorded calls before timeout")
}

fn create_authed_session(call_sid: &str) {
    PHONE_SESSIONS
        .create(call_sid, "aoi", SessionKind::Inbound, None)
        .unwrap();
    assert!(PHONE_SESSIONS.update(call_sid, |session| session.authenticated = true));
}

fn issue_token(call_sid: &str) -> String {
    PHONE_STREAM_TOKENS.issue(call_sid).unwrap()
}

fn start_event(token: &str, call_sid: &str) -> Value {
    json!({
        "event": "start",
        "start": {
            "streamSid": "MZ-STREAM",
            "callSid": call_sid,
            "customParameters": {"token": token},
            "mediaFormat": {
                "encoding": "audio/x-mulaw",
                "sampleRate": 8000,
                "channels": 1,
            },
        },
    })
}

fn media_payload(sample: i16) -> String {
    let pcm: Vec<u8> = (0..160).flat_map(|_| sample.to_le_bytes()).collect();
    let mulaw = pcm16_to_mulaw(&pcm).unwrap();
    STANDARD.encode(mulaw)
}

fn media_event(payload: &str) -> Value {
    json!({
        "event": "media",
        "streamSid": "MZ-STREAM",
        "media": {"payload": payload},
    })
}

#[tokio::test]
async fn wrong_and_missing_tokens_close_1008() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-WRONG-TOKEN";
    create_authed_session(call_sid);
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event("not-a-token", call_sid)).await;
    expect_close(&mut ws, 1008, "Invalid or expired stream token").await;

    let mut ws = connect(&fixture.url).await;
    send_json(
        &mut ws,
        &json!({
            "event": "start",
            "start": {
                "streamSid": "MZ-STREAM",
                "callSid": call_sid,
                "customParameters": {},
            },
        }),
    )
    .await;
    expect_close(&mut ws, 1008, "Invalid or expired stream token").await;

    let mut ws = connect(&fixture.url).await;
    send_json(
        &mut ws,
        &json!({
            "event": "start",
            "start": {
                "streamSid": "MZ-STREAM",
                "callSid": call_sid,
                "customParameters": {"token": 123},
            },
        }),
    )
    .await;
    expect_close(&mut ws, 1008, "Missing stream credentials").await;
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

#[tokio::test]
async fn unauthenticated_call_closes_1008() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-UNAUTH";
    let token = issue_token(call_sid);
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event(&token, call_sid)).await;
    expect_close(&mut ws, 1008, "Call is not authenticated").await;

    let missing_call_sid = "CA-STREAM-NO-SESSION";
    let token = issue_token(missing_call_sid);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event(&token, missing_call_sid)).await;
    expect_close(&mut ws, 1008, "Call is not authenticated").await;
    fixture.task.abort();
}

#[tokio::test]
async fn bad_media_format_closes_1003() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-FORMAT";
    create_authed_session(call_sid);
    let token = issue_token(call_sid);
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(
        &mut ws,
        &json!({
            "event": "start",
            "start": {
                "streamSid": "MZ-STREAM",
                "callSid": call_sid,
                "customParameters": {"token": token},
                "mediaFormat": {
                    "encoding": "audio/pcm",
                    "sampleRate": 8000,
                    "channels": 1,
                },
            },
        }),
    )
    .await;
    expect_close(&mut ws, 1003, "Unsupported media format").await;
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

#[tokio::test]
async fn media_before_start_closes_1008() {
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &media_event(&media_payload(8_000))).await;
    expect_close(&mut ws, 1008, "Stream has not been authenticated").await;
    fixture.task.abort();
}

#[tokio::test]
async fn duplicate_start_closes_1008() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-DUP";
    create_authed_session(call_sid);
    let token = issue_token(call_sid);
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event(&token, call_sid)).await;
    send_json(&mut ws, &start_event(&token, call_sid)).await;
    expect_close(&mut ws, 1008, "Duplicate stream start").await;
    let calls = wait_for_calls(&fixture, |calls| calls.contains(&Call::Close)).await;
    assert!(calls.contains(&Call::Close));
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

#[tokio::test]
async fn invalid_message_closes_1003() {
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_text(&mut ws, "not json").await;
    expect_close(&mut ws, 1003, "Invalid Media Streams message").await;

    let mut ws = connect(&fixture.url).await;
    send_text(&mut ws, "[1, 2, 3]").await;
    expect_close(&mut ws, 1003, "Invalid Media Streams message").await;
    fixture.task.abort();
}

#[tokio::test]
async fn disabled_phone_rejects_handshake_before_accept() {
    let mut phone = phone_config();
    phone.enabled = false;
    let fixture = make_fixture(phone, None);
    assert!(connect_async(&fixture.url).await.is_err());
    fixture.task.abort();
}

#[tokio::test]
async fn valid_start_greets_sends_media_mark_and_stop_closes_session() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-GREET";
    create_authed_session(call_sid);
    let token = issue_token(call_sid);
    let greeting_wav = wav(24_000, &vec![1_000i16; 480]);
    let fixture = make_fixture(phone_config(), Some(greeting_wav));
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event(&token, call_sid)).await;

    let media = recv_json(&mut ws).await;
    assert_eq!(media["event"], "media");
    assert_eq!(media["streamSid"], "MZ-STREAM");
    let payload = STANDARD
        .decode(media["media"]["payload"].as_str().unwrap())
        .unwrap();
    assert_eq!(payload.len(), TWILIO_FRAME_BYTES);
    let mark = recv_json(&mut ws).await;
    assert_eq!(
        mark,
        json!({
            "event": "mark",
            "streamSid": "MZ-STREAM",
            "mark": {"name": "voice-1"},
        })
    );

    send_json(
        &mut ws,
        &json!({
            "event": "mark",
            "streamSid": "MZ-STREAM",
            "mark": mark["mark"].clone(),
        }),
    )
    .await;
    send_json(&mut ws, &json!({"event": "stop"})).await;
    expect_close(&mut ws, 1000, "").await;

    let calls = wait_for_calls(&fixture, |calls| calls.contains(&Call::Close)).await;
    assert!(calls.contains(&Call::SpeakText(crate::rt::assets::t(
        "phone.greeting",
        &[]
    ))));
    assert!(calls.contains(&Call::Close));
    let params = fixture.control.params.lock().unwrap().clone();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].anima, "aoi");
    assert_eq!(params[0].channel, "phone");
    assert_eq!(params[0].from_person, "alex");
    assert_eq!(params[0].thread_id.as_deref(), Some("phone"));
    assert_eq!(params[0].proactive_enabled, Some(false));
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

#[tokio::test]
async fn media_frames_reach_session_as_pcm16_and_speech_end_follows_detector() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-MEDIA";
    create_authed_session(call_sid);
    let token = issue_token(call_sid);
    let fixture = make_fixture(phone_config(), None);
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &start_event(&token, call_sid)).await;
    wait_for_calls(&fixture, |calls| {
        calls.iter().any(|call| matches!(call, Call::SpeakText(_)))
    })
    .await;

    let voice_payload = media_payload(8_000);
    let silence_payload = media_payload(0);
    let voice_bytes = STANDARD.decode(&voice_payload).unwrap();
    let mut expected = upsample_8k_to_16k(&mulaw_to_pcm16(&voice_bytes)).unwrap();
    expected.extend(upsample_8k_to_16k(&mulaw_to_pcm16(&voice_bytes)).unwrap());
    let first_frame = expected[..1024].to_vec();

    for _ in 0..30 {
        send_json(&mut ws, &media_event(&voice_payload)).await;
    }
    for _ in 0..80 {
        send_json(&mut ws, &media_event(&silence_payload)).await;
    }
    let calls = wait_for_calls(&fixture, |calls| {
        calls.iter().any(|call| matches!(call, Call::SpeechEnd))
            && calls
                .iter()
                .any(|call| matches!(call, Call::Audio(data) if !data.is_empty()))
    })
    .await;
    let first_audio = calls
        .iter()
        .find_map(|call| match call {
            Call::Audio(data) if !data.is_empty() => Some(data.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(first_audio, first_frame);
    assert!(
        calls.iter().any(
            |call| matches!(call, Call::Audio(data) if data.len() % 2 == 0 && !data.is_empty())
        )
    );

    send_json(&mut ws, &json!({"event": "stop"})).await;
    expect_close(&mut ws, 1000, "").await;
    let calls = wait_for_calls(&fixture, |calls| calls.contains(&Call::Close)).await;
    assert!(calls.contains(&Call::Close));
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

fn sign_twilio(token: &str, url: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, token.as_bytes());
    let tag = hmac::sign(&key, url.as_bytes());
    STANDARD.encode(tag.as_ref())
}

fn request_with_signature(url: &str, signature: Option<&str>) -> WsRequest<()> {
    let mut request = url.into_client_request().unwrap();
    if let Some(signature) = signature {
        request.headers_mut().insert(
            "X-Twilio-Signature",
            HeaderValue::from_str(signature).unwrap(),
        );
    }
    request
}

#[tokio::test]
async fn optional_twilio_signature_is_validated_against_public_stream_url() {
    let _guard = super::tests::phone_lock().await;
    let call_sid = "CA-STREAM-SIG";
    create_authed_session(call_sid);
    let token = issue_token(call_sid);
    let auth_token = "test-twilio-token-not-a-real-secret";
    let fixture = make_fixture_with(phone_config(), None, Some(auth_token), false);
    let external_url = "wss://phone.example.test/api/webhooks/twilio/stream?CallSid=CA1";
    let signature = sign_twilio(auth_token, external_url);

    let request = request_with_signature(&fixture.url, Some("wrong-signature"));
    assert!(connect_async(request).await.is_err());

    let local_url = format!("{}?CallSid=CA1", fixture.url);
    let request = request_with_signature(&local_url, Some(&signature));
    let (mut ws, _) = connect_async(request).await.expect("valid signature");
    send_json(&mut ws, &start_event(&token, call_sid)).await;
    wait_for_calls(&fixture, |calls| {
        calls.iter().any(|call| matches!(call, Call::SpeakText(_)))
    })
    .await;
    send_json(&mut ws, &json!({"event": "stop"})).await;
    expect_close(&mut ws, 1000, "").await;

    // A missing header remains valid even when credentials are configured.
    let mut ws = connect(&fixture.url).await;
    send_json(&mut ws, &json!({"event": "stop"})).await;
    expect_close(&mut ws, 1000, "").await;
    fixture.task.abort();
    PHONE_SESSIONS.discard(call_sid);
}

#[tokio::test]
async fn read_only_preview_refuses_phone_stream_path() {
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request as HttpRequest, StatusCode, header};
    use tower::ServiceExt as _;

    let fixture = make_fixture_with(phone_config(), None, None, true);
    let (browser, _private) = crate::web::routers(fixture.app.clone(), 18500, axum::Router::new());
    let mut request = HttpRequest::builder()
        .method(Method::GET)
        .uri("/api/webhooks/twilio/stream")
        .header(header::HOST, "127.0.0.1:18500")
        .header(header::ORIGIN, "http://127.0.0.1:18500")
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            50000,
        )));
    let response = browser.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    fixture.task.abort();
}

#[tokio::test]
async fn transport_outgoing_frames_match_v1_golden_fixture() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/phone/stream_transport.json");
    let golden: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let recording = RecordingSocket::default();
    let detector = TurnDetector::new(PhoneVad::fixed(0.0)).with_redemption_ms(1200);
    let transport = TwilioMediaStreamTransport::new(recording.shared(), detector, "MZ-STREAM");
    let wav_data = wav(24_000, &vec![1_000i16; 480]);
    transport.send_audio(wav_data).await.unwrap();
    transport
        .send_event(json!({"type": "barge_verdict", "interrupt": true}))
        .await
        .unwrap();
    assert_eq!(Value::Array(recording.sent()), golden);
}
