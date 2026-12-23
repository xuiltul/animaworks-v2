//! Twilio Media Streams WebSocket endpoint and transport, ported from v1
//! `server/routes/phone_stream.py` and `core/phone/stream_transport.py`.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::rt::assets::t;
use crate::rt::config::{Config, PhoneConfig};
use crate::rt::paths;
use crate::rt::phone::PhoneState;
use crate::rt::phone::session::PHONE_SESSIONS;
use crate::rt::phone::speech::{mulaw_to_pcm16, upsample_8k_to_16k, wav_to_mulaw_frames};
use crate::rt::phone::stream_tokens::PHONE_STREAM_TOKENS;
use crate::rt::phone::twilio;
use crate::rt::voice::session::{
    VoiceSession, VoiceSessionApi, VoiceSessionParams, VoiceTransport,
};
use crate::rt::voice::stt::local::{LocalModelWorker, LocalVad};
use crate::rt::voice::stt::turn::{TurnDetector, TurnDetectorEvent, TurnEventType, Vad};
use crate::web_chat::{ChatBackend, IpcItem};

/// v1 `server/routes/phone_stream.py::_public_stream_url`.
pub fn public_stream_url(public_base_url: &str, raw_query: &str) -> Result<String, String> {
    let base = public_base_url.trim();
    let (raw_scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| "phone.public_base_url must be an absolute HTTP(S) URL".to_string())?;
    let scheme = raw_scheme.to_ascii_lowercase();
    if (scheme != "http" && scheme != "https") || rest.is_empty() {
        return Err("phone.public_base_url must be an absolute HTTP(S) URL".to_string());
    }
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let netloc = &rest[..auth_end];
    if netloc.is_empty() {
        return Err("phone.public_base_url must be an absolute HTTP(S) URL".to_string());
    }
    let after_auth = &rest[auth_end..];
    let path_end = after_auth.find(['?', '#']).unwrap_or(after_auth.len());
    let base_path = after_auth[..path_end].trim_end_matches('/');
    let ws_scheme = if scheme == "https" { "wss" } else { "ws" };
    let mut url = format!("{ws_scheme}://{netloc}{base_path}/api/webhooks/twilio/stream");
    if !raw_query.is_empty() {
        url.push('?');
        url.push_str(raw_query);
    }
    Ok(url)
}

/// v1 `_valid_optional_signature`: Twilio's signature header is optional, but
/// when present it must verify against the public WSS URL (including query).
fn valid_optional_signature(
    state: &PhoneState,
    phone: &PhoneConfig,
    headers: &HeaderMap,
    raw_query: &str,
) -> bool {
    let signature = headers
        .get("X-Twilio-Signature")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if signature.is_empty() {
        return true;
    }
    let (_account_sid, auth_token) = twilio::get_twilio_credentials_at(phone, state.data_dir());
    let Some(auth_token) = auth_token.filter(|token| !token.is_empty()) else {
        return false;
    };
    let Ok(url) = public_stream_url(&phone.public_base_url, raw_query) else {
        return false;
    };
    twilio::validate_signature(&auth_token, &url, &[], signature)
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        Value::Number(number) => number.to_string(),
        _ => value.to_string(),
    }
}

/// Python `str(value or "")`: all falsy values collapse to an empty string.
fn python_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(text)) if text.is_empty() => String::new(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(map)) if map.is_empty() => String::new(),
        Some(value) => python_str(value),
    }
}

fn python_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Bool(true) => Some(1),
        Value::Bool(false) => Some(0),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(integer)
            } else if let Some(float) = number.as_f64() {
                if float.is_nan() || float.is_infinite() {
                    None
                } else {
                    Some(float as i64)
                }
            } else {
                None
            }
        }
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// v1 `_valid_media_format`: omitted fields default to the documented mono
/// 8 kHz µ-law format; explicit mismatches or unparseable ints are rejected.
pub fn valid_media_format(start: &serde_json::Map<String, Value>) -> bool {
    let Some(media_format) = start.get("mediaFormat") else {
        return true;
    };
    let Some(media_format) = media_format.as_object() else {
        return true;
    };
    let encoding = media_format
        .get("encoding")
        .map(python_str)
        .unwrap_or_else(|| "audio/x-mulaw".to_string())
        .to_lowercase();
    let sample_rate = match media_format.get("sampleRate") {
        Some(value) => python_int(Some(value)),
        None => Some(8_000),
    };
    let channels = match media_format.get("channels") {
        Some(value) => python_int(Some(value)),
        None => Some(1),
    };
    encoding == "audio/x-mulaw" && sample_rate == Some(8_000) && channels == Some(1)
}

/// Socket sink shared by the WebSocket loop and the media transport.
pub trait StreamSocket: Send {
    fn send_json(&mut self, value: Value) -> BoxFuture<'_, anyhow::Result<()>>;
    fn send_close(&mut self, code: u16, reason: &str) -> BoxFuture<'_, anyhow::Result<()>>;
}

struct AxumStreamSocket {
    sink: futures_util::stream::SplitSink<WebSocket, Message>,
}

impl StreamSocket for AxumStreamSocket {
    fn send_json(&mut self, value: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let text = serde_json::to_string(&value)?;
            self.sink
                .send(Message::Text(text.into()))
                .await
                .map_err(|err| anyhow!("phone websocket send failed: {err}"))
        })
    }

    fn send_close(&mut self, code: u16, reason: &str) -> BoxFuture<'_, anyhow::Result<()>> {
        let reason = reason.to_string();
        Box::pin(async move {
            self.sink
                .send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await
                .map_err(|err| anyhow!("phone websocket close failed: {err}"))
        })
    }
}

/// Cloneable sender around the single WebSocket sink mutex. Holding the guard
/// lets the transport check its generation/closed flags atomically with a send.
#[derive(Clone)]
pub struct SharedSocket {
    inner: Arc<AsyncMutex<Box<dyn StreamSocket>>>,
}

impl SharedSocket {
    pub fn new(socket: Box<dyn StreamSocket>) -> Self {
        Self {
            inner: Arc::new(AsyncMutex::new(socket)),
        }
    }

    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, Box<dyn StreamSocket>> {
        self.inner.lock().await
    }

    pub async fn send_close(&self, code: u16, reason: &str) -> anyhow::Result<()> {
        self.inner.lock().await.send_close(code, reason).await
    }
}

type CustomVadFn =
    Arc<dyn Fn(Vec<u8>, u32) -> BoxFuture<'static, anyhow::Result<f32>> + Send + Sync>;

/// Server-side VAD for phone streams. Production uses the local worker
/// (`scripts/voice/local_models_worker.py`); tests can inject a fixed or
/// deterministic energy heuristic without spawning a worker.
#[derive(Clone)]
pub enum PhoneVad {
    Local(Arc<LocalModelWorker>),
    Fixed(f32),
    Energy(i32),
    Custom(CustomVadFn),
}

impl PhoneVad {
    pub fn local(worker: Arc<LocalModelWorker>) -> Self {
        Self::Local(worker)
    }

    pub fn fixed(probability: f32) -> Self {
        Self::Fixed(probability)
    }

    pub fn energy(threshold: i32) -> Self {
        Self::Energy(threshold)
    }

    pub fn custom<F>(func: F) -> Self
    where
        F: Fn(Vec<u8>, u32) -> BoxFuture<'static, anyhow::Result<f32>> + Send + Sync + 'static,
    {
        Self::Custom(Arc::new(func))
    }
}

impl Vad for PhoneVad {
    async fn speech_probability(&self, frame: &[u8], sample_rate: u32) -> anyhow::Result<f32> {
        match self {
            Self::Local(worker) => {
                LocalVad::with_worker(worker.clone())
                    .speech_probability(frame, sample_rate)
                    .await
            }
            Self::Fixed(probability) => Ok(*probability),
            Self::Energy(threshold) => {
                let mut peak = 0i32;
                for chunk in frame.chunks_exact(2) {
                    let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
                    peak = peak.max(sample.abs());
                }
                Ok(if peak > *threshold { 0.9 } else { 0.0 })
            }
            Self::Custom(func) => func(frame.to_vec(), sample_rate).await,
        }
    }
}

#[derive(Clone, Copy)]
enum DetectorAction {
    SetPlayback(bool),
    ResolveBarge(bool),
    Reset,
}

struct DetectorSlot<V: Vad> {
    detector: Option<TurnDetector<V>>,
    deferred: Vec<DetectorAction>,
}

fn apply_detector_action<V: Vad>(detector: &mut TurnDetector<V>, action: DetectorAction) {
    match action {
        DetectorAction::SetPlayback(active) => detector.set_playback_active(active),
        DetectorAction::ResolveBarge(interrupt) => detector.resolve_barge_verdict(interrupt),
        DetectorAction::Reset => detector.reset(),
    }
}

/// v1 `TwilioMediaStreamTransport`: sends µ-law media/mark frames, tracks
/// pending marks, applies barge verdicts, and owns the turn detector state.
pub struct TwilioMediaStreamTransport<V: Vad> {
    socket: SharedSocket,
    detector: Mutex<DetectorSlot<V>>,
    stream_sid: String,
    pending_marks: Mutex<HashSet<String>>,
    mark_counter: AtomicU64,
    generation: AtomicU64,
    closed: AtomicBool,
}

impl<V: Vad> TwilioMediaStreamTransport<V> {
    pub fn new(socket: SharedSocket, detector: TurnDetector<V>, stream_sid: &str) -> Self {
        Self {
            socket,
            detector: Mutex::new(DetectorSlot {
                detector: Some(detector),
                deferred: Vec::new(),
            }),
            stream_sid: stream_sid.to_string(),
            pending_marks: Mutex::new(HashSet::new()),
            mark_counter: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub fn pending_marks(&self) -> HashSet<String> {
        self.pending_marks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn is_playback_active(&self) -> bool {
        let slot = self.detector.lock().unwrap_or_else(|e| e.into_inner());
        slot.detector
            .as_ref()
            .is_some_and(TurnDetector::is_playback_active)
    }

    fn queue_detector_action(&self, action: DetectorAction) {
        let mut slot = self.detector.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(detector) = slot.detector.as_mut() {
            apply_detector_action(detector, action);
        } else {
            slot.deferred.push(action);
        }
    }

    /// Feed 16 kHz PCM16 bytes to the detector. The detector is taken out of
    /// the std mutex across the async VAD await so the connection future stays
    /// `Send`; synchronous transport actions queued meanwhile are applied in
    /// order when it is restored.
    pub async fn feed(&self, pcm: &[u8]) -> anyhow::Result<Vec<TurnDetectorEvent>> {
        let mut detector = {
            let mut slot = self.detector.lock().unwrap_or_else(|e| e.into_inner());
            slot.detector
                .take()
                .ok_or_else(|| anyhow!("phone stream detector is busy"))?
        };
        let result = detector.feed(pcm).await;
        let mut slot = self.detector.lock().unwrap_or_else(|e| e.into_inner());
        for action in slot.deferred.drain(..) {
            apply_detector_action(&mut detector, action);
        }
        slot.detector = Some(detector);
        result
    }

    pub fn handle_mark(&self, name: &str) {
        if name.is_empty() {
            return;
        }
        let now_empty = {
            let mut marks = self.pending_marks.lock().unwrap_or_else(|e| e.into_inner());
            if !marks.remove(name) {
                return;
            }
            marks.is_empty()
        };
        if now_empty {
            self.queue_detector_action(DetectorAction::SetPlayback(false));
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.pending_marks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.queue_detector_action(DetectorAction::Reset);
    }

    async fn send_audio_inner(
        &self,
        frames: &[Vec<u8>],
        mark_name: &str,
        generation: u64,
    ) -> anyhow::Result<()> {
        for frame in frames {
            let mut socket = self.socket.lock().await;
            if self.closed.load(Ordering::SeqCst)
                || generation != self.generation.load(Ordering::SeqCst)
            {
                return Ok(());
            }
            let payload = STANDARD.encode(frame);
            socket
                .send_json(json!({
                    "event": "media",
                    "streamSid": self.stream_sid,
                    "media": {"payload": payload},
                }))
                .await?;
        }
        let mut socket = self.socket.lock().await;
        if self.closed.load(Ordering::SeqCst)
            || generation != self.generation.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        socket
            .send_json(json!({
                "event": "mark",
                "streamSid": self.stream_sid,
                "mark": {"name": mark_name},
            }))
            .await
    }

    async fn send_audio_impl(&self, data: Vec<u8>) -> anyhow::Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let frames = wav_to_mulaw_frames(&data).map_err(|err| anyhow!(err))?;
        if frames.is_empty() {
            return Ok(());
        }
        let generation = self.generation.load(Ordering::SeqCst);
        let counter = self.mark_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let mark_name = format!("voice-{counter}");
        self.pending_marks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(mark_name.clone());
        self.queue_detector_action(DetectorAction::SetPlayback(true));
        match self.send_audio_inner(&frames, &mark_name, generation).await {
            Ok(()) => Ok(()),
            Err(err) => {
                let now_empty = {
                    let mut marks = self.pending_marks.lock().unwrap_or_else(|e| e.into_inner());
                    marks.remove(&mark_name);
                    marks.is_empty()
                };
                if now_empty {
                    self.queue_detector_action(DetectorAction::SetPlayback(false));
                }
                eprintln!("phone stream audio send failed: {err:#}");
                Err(err)
            }
        }
    }
}

impl<V: Vad + Send + 'static> VoiceTransport for TwilioMediaStreamTransport<V> {
    fn send_event(&self, event: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            if event.get("type").and_then(Value::as_str) != Some("barge_verdict") {
                return Ok(());
            }
            let interrupt = event
                .get("interrupt")
                .map(|value| match value {
                    Value::Null => false,
                    Value::Bool(flag) => *flag,
                    Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
                    Value::String(text) => !text.is_empty(),
                    _ => true,
                })
                .unwrap_or(false);
            if interrupt {
                self.generation.fetch_add(1, Ordering::SeqCst);
                self.pending_marks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                self.queue_detector_action(DetectorAction::ResolveBarge(true));
                if self.closed.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let mut socket = self.socket.lock().await;
                if !self.closed.load(Ordering::SeqCst) {
                    socket
                        .send_json(json!({
                            "event": "clear",
                            "streamSid": self.stream_sid,
                        }))
                        .await?;
                }
                return Ok(());
            }
            self.queue_detector_action(DetectorAction::ResolveBarge(false));
            let no_pending = self
                .pending_marks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
            if no_pending {
                self.queue_detector_action(DetectorAction::SetPlayback(false));
            }
            Ok(())
        })
    }

    fn send_audio(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.send_audio_impl(data).await })
    }
}

fn unavailable_chat_backend() -> ChatBackend {
    Arc::new(
        |_name: String, _params: String, _input: Value, _tx: tokio::sync::mpsc::Sender<IpcItem>| {
            Box::pin(async { Err(anyhow::anyhow!("chat backend unavailable")) })
        },
    )
}

fn build_session(
    app: &crate::App,
    config: &Config,
    anima: &str,
    transport: Arc<dyn VoiceTransport>,
) -> anyhow::Result<Arc<dyn VoiceSessionApi>> {
    let phone = &config.phone;
    let animas_dir = paths::animas_dir_in(&app.root);
    let chat = app.chat.backend().unwrap_or_else(unavailable_chat_backend);
    let stt = app.voice.stt(&config.voice);
    let thread_id = (!phone.thread_id.is_empty()).then(|| phone.thread_id.clone());
    // v1 `build_voice_session`: the per-Anima TTS provider; a failure closes 1011 like v1's.
    let tts_config =
        crate::rt::phone::speech::load_per_anima_voice(&animas_dir, anima, &config.voice);
    let tts = crate::rt::voice::tts::create_tts_provider_with_context(
        &tts_config.provider,
        &config.voice,
        crate::rt::voice::tts::ProviderContext::new(app.root.clone(), app.voice.env()),
    )
    .map_err(|error| anyhow::anyhow!("TTS provider init failed for {anima}: {error}"))?;
    let tts: Arc<dyn crate::rt::voice::tts::TtsProvider> = Arc::from(tts);
    let params = VoiceSessionParams::new(
        anima.to_string(),
        transport,
        stt,
        tts,
        chat,
        animas_dir,
        config.voice.clone(),
        "phone",
        &phone.from_person,
        thread_id,
        Some(false),
    )
    .with_human_notification(config.human_notification.clone(), app.voice.env())
    .with_report_delegations_on_close(true)
    .with_stt_refiner(app.voice.stt_refiner());
    match &app.voice.factory {
        Some(factory) => factory(params),
        None => Ok(Arc::new(VoiceSession::new(params))),
    }
}

fn parse_start(
    message: &serde_json::Map<String, Value>,
) -> Result<(String, String, String), (u16, &'static str)> {
    let start = message
        .get("start")
        .and_then(Value::as_object)
        .ok_or((1003, "Unsupported media format"))?;
    if !valid_media_format(start) {
        return Err((1003, "Unsupported media format"));
    }
    let stream_sid = python_or_empty(start.get("streamSid"));
    let call_sid = python_or_empty(start.get("callSid"));
    let token = match start
        .get("customParameters")
        .and_then(Value::as_object)
        .and_then(|parameters| parameters.get("token"))
    {
        None => String::new(),
        Some(Value::String(token)) => token.clone(),
        Some(_) => return Err((1008, "Missing stream credentials")),
    };
    if stream_sid.is_empty() || call_sid.is_empty() {
        return Err((1008, "Missing stream credentials"));
    }
    Ok((stream_sid, call_sid, token))
}

async fn connection(socket: WebSocket, state: PhoneState, config: Config) {
    let (sink, mut receiver) = socket.split();
    let shared = SharedSocket::new(Box::new(AxumStreamSocket { sink }));
    let phone_config = &config.phone;

    let mut started = false;
    let mut transport: Option<Arc<TwilioMediaStreamTransport<PhoneVad>>> = None;
    let mut session: Option<Arc<dyn VoiceSessionApi>> = None;
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    let mut close_frame: Option<(u16, &'static str)> = None;

    'connection: while let Some(frame) = receiver.next().await {
        let text = match frame {
            Ok(Message::Text(text)) => text.to_string(),
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(_) => break,
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                close_frame = Some((1003, "Invalid Media Streams message"));
                break;
            }
        };
        let Some(message) = value.as_object() else {
            close_frame = Some((1003, "Invalid Media Streams message"));
            break;
        };
        let event = message.get("event").and_then(Value::as_str);
        match event {
            Some("connected") | Some("dtmf") => {}
            Some("start") => {
                if started {
                    close_frame = Some((1008, "Duplicate stream start"));
                    break;
                }
                let (stream_sid, call_sid, token) = match parse_start(message) {
                    Ok(parts) => parts,
                    Err(close) => {
                        close_frame = Some(close);
                        break;
                    }
                };
                if !PHONE_STREAM_TOKENS.consume(&token, &call_sid) {
                    close_frame = Some((1008, "Invalid or expired stream token"));
                    break;
                }
                let Some(phone_session) = PHONE_SESSIONS.get(&call_sid) else {
                    close_frame = Some((1008, "Call is not authenticated"));
                    break;
                };
                if !phone_session.authenticated {
                    close_frame = Some((1008, "Call is not authenticated"));
                    break;
                }
                let Some(app) = state.app() else {
                    close_frame = Some((1011, "Voice service unavailable"));
                    break;
                };
                let vad = state.vad().unwrap_or_else(|| PhoneVad::energy(500));
                let detector =
                    TurnDetector::new(vad).with_redemption_ms(phone_config.turn_end_silence_ms);
                let transport_arc = Arc::new(TwilioMediaStreamTransport::new(
                    shared.clone(),
                    detector,
                    &stream_sid,
                ));
                let transport_dyn: Arc<dyn VoiceTransport> = transport_arc.clone();
                let built_session =
                    match build_session(app, &config, &phone_session.anima, transport_dyn) {
                        Ok(built) => built,
                        Err(err) => {
                            eprintln!("phone voice session build failed: {err:#}");
                            close_frame = Some((1011, "Voice service error"));
                            transport = Some(transport_arc);
                            break;
                        }
                    };
                started = true;
                transport = Some(transport_arc);
                session = Some(built_session.clone());
                let greeting_session = built_session;
                tasks.push(tokio::spawn(async move {
                    if let Err(err) = greeting_session.speak_text(t("phone.greeting", &[])).await {
                        eprintln!("phone greeting failed: {err:#}");
                    }
                }));
            }
            Some("media") => {
                let (Some(transport_arc), Some(session_arc)) = (&transport, &session) else {
                    close_frame = Some((1008, "Stream has not been authenticated"));
                    break;
                };
                if !started {
                    close_frame = Some((1008, "Stream has not been authenticated"));
                    break;
                }
                let payload = message
                    .get("media")
                    .and_then(Value::as_object)
                    .and_then(|media| media.get("payload"))
                    .and_then(Value::as_str);
                let Some(payload) = payload else {
                    continue;
                };
                let Ok(mulaw) = STANDARD.decode(payload) else {
                    continue;
                };
                let pcm16 = mulaw_to_pcm16(&mulaw);
                let Ok(pcm16_16k) = upsample_8k_to_16k(&pcm16) else {
                    continue;
                };
                let events = match transport_arc.feed(&pcm16_16k).await {
                    Ok(events) => events,
                    Err(err) => {
                        eprintln!("phone stream detector failed: {err:#}");
                        close_frame = Some((1011, "Voice service error"));
                        break;
                    }
                };
                for detector_event in events {
                    let result = match detector_event.kind {
                        TurnEventType::SpeechStart => Ok(()),
                        TurnEventType::Audio => {
                            session_arc
                                .handle_audio_chunk(detector_event.audio.unwrap_or_default())
                                .await
                        }
                        TurnEventType::SpeechEnd => {
                            let speech_session = session_arc.clone();
                            tasks.push(tokio::spawn(async move {
                                if let Err(err) = speech_session.handle_speech_end().await {
                                    eprintln!("phone speech end failed: {err:#}");
                                }
                            }));
                            Ok(())
                        }
                        TurnEventType::Misfire => session_arc.handle_discard_audio().await,
                        TurnEventType::BargeProbe => session_arc.handle_barge_probe().await,
                    };
                    if let Err(err) = result {
                        eprintln!("phone voice session failed: {err:#}");
                        close_frame = Some((1011, "Voice service error"));
                        break 'connection;
                    }
                }
            }
            Some("mark") => {
                if let Some(transport_arc) = &transport {
                    let name = match message.get("mark") {
                        Some(Value::Object(mark)) => match mark.get("name") {
                            Some(value) => python_str(value),
                            None => String::new(),
                        },
                        _ => String::new(),
                    };
                    transport_arc.handle_mark(&name);
                }
            }
            Some("stop") => {
                close_frame = Some((1000, ""));
                break;
            }
            _ => {}
        }
    }

    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    if let Some(active_session) = &session
        && let Err(err) = active_session.close().await
    {
        eprintln!("phone session close failed: {err:#}");
    }
    if let Some(active_transport) = &transport {
        active_transport.close();
    }
    if let Some((code, reason)) = close_frame
        && let Err(err) = shared.send_close(code, reason).await
    {
        eprintln!("phone websocket close failed: {err:#}");
    }
}

/// WebSocket upgrade handler for `/api/webhooks/twilio/stream`.
///
/// Early config/disabled/signature failures reject the handshake before accept
/// (Starlette `websocket.close` before `accept` denies with HTTP 403), matching
/// v1. Post-accept protocol errors close with v1 WebSocket codes/reasons.
pub async fn ws(
    State(state): State<PhoneState>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Ok(config) = state.config() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let phone = &config.phone;
    if !phone.enabled || phone.public_base_url.trim().is_empty() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_optional_signature(&state, phone, &headers, uri.query().unwrap_or("")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade.on_upgrade(move |socket| connection(socket, state, config))
}
