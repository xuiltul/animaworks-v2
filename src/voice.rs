//! Voice WebSocket and meeting-profile endpoints.
//!
//! `/ws/voice/{name}` runs the v1 `VoiceSession` through `VoiceSessionApi`
//! (VO3a-1 route and session outline).  Meetings, the front lane and the
//! session internals are filled by VO3b / VO3c / VO3a-2..4.

use crate::Shared;
use crate::rt::voice::meeting::{
    Diarize, MeetingClock, MeetingProfile, MeetingSettings, VoiceMeeting, default_inject_in,
    keyterms_for, load_meeting_profile,
};
use crate::rt::voice::session::{
    VoiceSession, VoiceSessionApi, VoiceSessionParams, VoiceStt, VoiceTransport,
};
use crate::rt::voice::stt::ElevenLabsStt;
use crate::web_chat::{ChatBackend, IpcItem};
use axum::{
    Json, Router,
    extract::{
        Path, Request, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Installed by tests (and later phone wiring) to replace the real session.
pub type VoiceSessionFactory =
    Arc<dyn Fn(VoiceSessionParams) -> anyhow::Result<Arc<dyn VoiceSessionApi>> + Send + Sync>;

#[derive(Clone)]
struct SttSource {
    v1_dir: Option<std::path::PathBuf>,
    env: BTreeMap<String, String>,
}

type SttKey = (String, String, String, Option<String>);

#[derive(Default)]
pub struct VoiceState {
    pub factory: Option<VoiceSessionFactory>,
    stt_source: Mutex<Option<SttSource>>,
    stt_worker: Mutex<Option<Arc<crate::rt::voice::stt::LocalModelWorker>>>,
    stt_instance: Mutex<Option<(SttKey, Arc<dyn VoiceStt>)>>,
}

impl Clone for VoiceState {
    fn clone(&self) -> Self {
        Self {
            factory: self.factory.clone(),
            stt_source: Mutex::new(
                self.stt_source
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            stt_worker: Mutex::new(
                self.stt_worker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            stt_instance: Mutex::new(
                self.stt_instance
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
        }
    }
}

impl VoiceState {
    /// Capture the server's v1 dir and env snapshot at startup; the local STT
    /// worker is built on the first voice session (v1 `_get_stt` singleton).
    pub fn set_stt_source(
        &self,
        v1_dir: Option<std::path::PathBuf>,
        env: BTreeMap<String, String>,
    ) {
        *self.stt_source.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(SttSource { v1_dir, env });
        *self.stt_worker.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.stt_instance.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The server env snapshot captured with the v1 STT source (TTS provider context).
    pub fn env(&self) -> BTreeMap<String, String> {
        self.stt_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|source| source.env.clone())
            .unwrap_or_default()
    }

    /// v1 `refine_with_llm` through v1's Python, when v1's project dir is known.
    pub fn stt_refiner(&self) -> Option<Arc<dyn crate::rt::voice::stt_refine::SttRefiner>> {
        let source = self.stt_source.lock().unwrap_or_else(|e| e.into_inner());
        let source = source.as_ref()?;
        let v1_dir = source.v1_dir.clone()?;
        Some(Arc::new(
            crate::rt::voice::stt_refine::V1PythonRefiner::for_v1(v1_dir, source.env.clone()),
        ))
    }

    /// One server-owned STT instance per (model, device, compute_type, language).
    pub fn stt(&self, voice_config: &crate::rt::config::VoiceConfig) -> Arc<dyn VoiceStt> {
        let key: SttKey = (
            voice_config.stt_model.clone(),
            voice_config.stt_device.clone(),
            voice_config.stt_compute_type.clone(),
            voice_config.stt_language.clone(),
        );
        {
            let cached = self.stt_instance.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((current, stt)) = cached.as_ref()
                && *current == key
            {
                return stt.clone();
            }
        }
        let worker = {
            let mut slot = self.stt_worker.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                let source = self
                    .stt_source
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_else(|| SttSource {
                        v1_dir: None,
                        env: BTreeMap::new(),
                    });
                let config = crate::rt::voice::stt::WorkerConfig::for_v1(
                    source
                        .v1_dir
                        .unwrap_or_else(|| std::path::PathBuf::from(".")),
                    source.env,
                );
                *slot = Some(Arc::new(crate::rt::voice::stt::LocalModelWorker::new(
                    config,
                )));
            }
            slot.as_ref().unwrap().clone()
        };
        let whisper = crate::rt::voice::stt::LocalWhisper::with_worker(
            crate::rt::voice::stt::LocalWhisperConfig::from_voice_config(voice_config),
            worker,
        );
        let stt: Arc<dyn VoiceStt> = Arc::new(whisper);
        *self.stt_instance.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, stt.clone()));
        stt
    }
}

type ActiveMap = HashMap<String, (u64, mpsc::UnboundedSender<Message>)>;

/// One active connection per anima: id plus the socket writer's queue.
static ACTIVE: LazyLock<Mutex<ActiveMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/voice/meeting-profile/{name}", get(meeting_profile))
        .route("/ws/voice/{name}", get(ws))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains("..") && !name.contains('/')
}

fn strings(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => s.trim().to_owned(),
                other => other.to_string(),
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Build the meeting-profile response from the Anima's `meeting.json`.
/// Invalid or missing JSON is treated like an empty profile, matching v1.
fn meeting_profile_json(name: &str, profile: &Value) -> Value {
    let wake_exclude = strings(profile.get("wake_exclude"));
    let mut wake_words = strings(profile.get("wake_words"));
    let configured = profile["display_name"].as_str().unwrap_or("").trim();
    let display_name = if configured.is_empty() {
        wake_words
            .first()
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    } else {
        configured.to_owned()
    };
    wake_words.retain(|w| w != &display_name);
    {
        wake_words.insert(0, display_name.clone());
    }
    if !wake_words.iter().any(|w| w == name) {
        wake_words.push(name.to_owned());
    }
    let look = profile["look"].as_str().unwrap_or("").trim().to_owned();
    json!({
        "anima": name,
        "display_name": display_name,
        "wake_words": wake_words,
        "wake_exclude": wake_exclude,
        "look": look,
    })
}

pub async fn meeting_profile(
    State(a): State<Shared>,
    Path(name): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    if !valid_name(&name) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let p = a.people.get(&name).ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(read_meeting_profile(&p.dir, name.as_str())?))
}

fn read_meeting_profile(dir: &std::path::Path, name: &str) -> Result<Value, StatusCode> {
    let path = dir.join("meeting.json");
    let bad = StatusCode::SERVICE_UNAVAILABLE;
    let profile = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Ok(m) if m.is_file() && m.len() <= 4_000_000 => {
            let v: Value =
                serde_json::from_reader(fs::File::open(path).map_err(|_| bad)?).map_err(|_| bad)?;
            if !v.is_object() {
                return Err(bad);
            }
            v
        }
        _ => return Err(bad),
    };
    Ok(meeting_profile_json(name, &profile))
}

#[allow(dead_code)] // VO3b: meeting wake filter
fn addressed(profile: &Value, text: &str) -> bool {
    let fold = |s: &str| {
        icu_normalizer::ComposingNormalizer::new_nfkc()
            .normalize(s)
            .to_lowercase()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    let mut normalized = fold(text);
    let mut exclude = strings(profile.get("wake_exclude"))
        .iter()
        .map(|s| fold(s))
        .collect::<Vec<_>>();
    exclude.sort_by_key(|x| std::cmp::Reverse(x.chars().count()));
    for word in exclude {
        if !word.is_empty() {
            normalized = normalized.replace(&word, "\0")
        }
    }
    strings(profile.get("wake_words")).iter().any(|word| {
        let w = fold(word);
        !w.is_empty() && normalized.contains(&w)
    })
}

/// Outbound transport for `/ws/voice`: queues frames to the socket writer task.
struct WsVoiceTransport {
    tx: mpsc::UnboundedSender<Message>,
}

impl VoiceTransport for WsVoiceTransport {
    fn send_event(&self, event: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.tx
                .send(Message::Text(event.to_string().into()))
                .map_err(|_| anyhow::anyhow!("voice websocket closed"))
        })
    }

    fn send_audio(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.tx
                .send(Message::Binary(data.into()))
                .map_err(|_| anyhow::anyhow!("voice websocket closed"))
        })
    }
}

fn unavailable_chat_backend() -> ChatBackend {
    Arc::new(
        |_name: String, _params: String, _input: Value, _tx: mpsc::Sender<IpcItem>| {
            Box::pin(async { Err(anyhow::anyhow!("chat backend unavailable")) })
        },
    )
}

struct BuiltSession {
    session: Arc<dyn VoiceSessionApi>,
    meeting: Option<Arc<VoiceMeeting>>,
    resumed: bool,
}

async fn build_session(
    a: &crate::App,
    name: &str,
    tx: &mpsc::UnboundedSender<Message>,
    query: &HashMap<String, String>,
) -> anyhow::Result<BuiltSession> {
    let animas_dir = crate::rt::paths::animas_dir_in(&a.root);
    let voice_config = crate::rt::config::load_config(a.root.join("config.json"))
        .map(|config| config.voice)
        .unwrap_or_default();
    let chat = a.chat.backend().unwrap_or_else(unavailable_chat_backend);
    let transport: Arc<dyn VoiceTransport> = Arc::new(WsVoiceTransport { tx: tx.clone() });

    let meeting_mode = query.get("mode").map(String::as_str) == Some("meeting");
    let profile = if meeting_mode {
        load_meeting_profile(&animas_dir, name)
    } else {
        MeetingProfile::default()
    };
    let (meeting, resumed) = if meeting_mode {
        let settings = MeetingSettings::from_query(name, query, Some(&profile));
        let clock: MeetingClock = Arc::new(|| chrono::Local::now().fixed_offset());
        let state_dir = Some(a.root.join("run").join("voice-meetings"));
        let inject = Some(default_inject_in(name, &a.root));
        let (meeting, resumed) = VoiceMeeting::attach(settings, inject, clock, state_dir);
        (Some(meeting), resumed)
    } else {
        (None, false)
    };
    if let Some(meeting) = meeting.as_ref() {
        // v1 `server_url()`: the configured server URL, else its default.
        let env = a.voice.env();
        let url = env
            .get("ANIMAWORKS_SERVER_URL")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or("http://localhost:18500");
        meeting.set_server_url(url);
    }

    let built: anyhow::Result<BuiltSession> = (|| {
        let stt: Arc<dyn VoiceStt> = if let Some(meeting) = meeting.as_ref() {
            let mut terms = profile.keyterms.clone();
            if let Some(extra) = query.get("keyterms") {
                terms.extend(extra.split(',').map(|term| term.trim().to_string()));
            } else {
                terms.push(String::new());
            }
            let keyterms = keyterms_for(&meeting.settings, terms);
            let elevenlabs = Arc::new(
                ElevenLabsStt::new(crate::rt::voice::tts::ProviderContext::new(
                    a.root.clone(),
                    a.voice.env(),
                ))
                .with_keyterms(keyterms),
            );
            let diarize_stt = elevenlabs.clone();
            let diarize: Diarize = Arc::new(move |pcm| {
                let stt = diarize_stt.clone();
                Box::pin(async move {
                    stt.diarize_async(&pcm)
                        .await
                        .map_err(|error| anyhow::anyhow!("{error}"))
                })
            });
            meeting.use_speakers(diarize);
            elevenlabs
        } else {
            a.voice.stt(&voice_config)
        };

        let mut tts_config =
            crate::rt::phone::speech::load_per_anima_voice(&animas_dir, name, &voice_config);
        if meeting.is_some() {
            let query_tts = query
                .get("tts")
                .map(String::as_str)
                .filter(|value| !value.is_empty());
            let query_voice = query
                .get("voice")
                .map(String::as_str)
                .filter(|value| !value.is_empty());
            let provider = query_tts.or_else(|| {
                (!profile.tts_provider.is_empty()).then_some(profile.tts_provider.as_str())
            });
            if let Some(provider) = provider {
                let voice = query_voice.map(str::to_string).unwrap_or_else(|| {
                    if query_tts.is_none() {
                        profile.tts_voice_id.clone()
                    } else {
                        String::new()
                    }
                });
                tts_config.provider = provider.trim().to_string();
                tts_config.voice_id = voice.trim().to_string();
            }
        }
        let tts = crate::rt::voice::tts::create_tts_provider_with_context(
            &tts_config.provider,
            &voice_config,
            crate::rt::voice::tts::ProviderContext::new(a.root.clone(), a.voice.env()),
        )
        .map_err(|error| anyhow::anyhow!("TTS provider init failed for {name}: {error}"))?;
        let tts: Arc<dyn crate::rt::voice::tts::TtsProvider> = Arc::from(tts);
        let mut params = VoiceSessionParams::new(
            name.to_owned(),
            transport,
            stt,
            tts,
            chat,
            animas_dir,
            voice_config,
            "web",
            "human",
            None,
            if meeting.is_some() { Some(false) } else { None },
        )
        .with_stt_refiner(a.voice.stt_refiner());
        params.tts_config = tts_config;
        if let Some(meeting) = meeting.as_ref() {
            params = params.with_meeting(meeting.clone());
        }
        let session: Arc<dyn VoiceSessionApi> = match &a.voice.factory {
            Some(factory) => factory(params)?,
            None => Arc::new(VoiceSession::new(params)),
        };
        Ok(BuiltSession {
            session,
            meeting: meeting.clone(),
            resumed,
        })
    })();

    match built {
        Ok(built) => Ok(built),
        Err(error) => {
            if let Some(meeting) = meeting {
                meeting.release().await;
            }
            Err(error)
        }
    }
}

fn send_event(tx: &mpsc::UnboundedSender<Message>, event: Value) {
    let _ = tx.send(Message::Text(event.to_string().into()));
}

fn send_error(tx: &mpsc::UnboundedSender<Message>, error: &anyhow::Error) {
    send_event(tx, json!({"type": "error", "message": error.to_string()}));
}

fn remove_active(name: &str, id: u64) {
    let mut active = ACTIVE.lock().unwrap();
    if active.get(name).is_some_and(|(current, _)| *current == id) {
        active.remove(name);
    }
}

async fn close_socket(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

pub async fn ws(State(a): State<Shared>, Path(name): Path<String>, req: Request) -> Response {
    let (mut parts, _body) = req.into_parts();
    let upgrade: WebSocketUpgrade = match <WebSocketUpgrade as axum::extract::FromRequestParts<
        Shared,
    >>::from_request_parts(&mut parts, &a)
    .await
    {
        Ok(upgrade) => upgrade,
        Err(rejection) => return IntoResponse::into_response(rejection),
    };
    let auth = crate::web::ws_auth_context(&parts);
    let query = crate::web::raw_query_params(parts.uri.query());
    upgrade.on_upgrade(move |socket| connection(a, name, socket, auth, query))
}

async fn connection(
    a: Shared,
    name: String,
    mut socket: WebSocket,
    auth: crate::web::WsAuthContext,
    query: HashMap<String, String>,
) {
    // v1 `server/routes/voice.py` 155-161: accept, then name guard, then auth.
    if !valid_name(&name) {
        close_socket(&mut socket, 4000, "Invalid anima name").await;
        return;
    }
    if let Err((code, reason)) = crate::web::ws_auth(
        a.root.clone(),
        a.read_only,
        auth.client_ip,
        auth.origin,
        auth.host,
        auth.token,
    )
    .await
    {
        close_socket(&mut socket, code, reason).await;
        return;
    }

    // One writer task owns the sink; the session transport sends frames into
    // its unbounded queue.
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let is_close = matches!(msg, Message::Close(_));
            if sink.send(msg).await.is_err() {
                break;
            }
            if is_close {
                break;
            }
        }
    });

    // v1 1 Anima = 1 active voice session: replace the old connection.
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut active = ACTIVE.lock().unwrap();
        if let Some((_, old_tx)) = active.remove(&name) {
            let _ = old_tx.send(Message::Close(Some(CloseFrame {
                code: 4000,
                reason: "Replaced by new session".into(),
            })));
        }
        active.insert(name.clone(), (id, tx.clone()));
    }

    send_event(&tx, json!({"type": "status", "state": "loading"}));

    let mut session: Option<Arc<dyn VoiceSessionApi>> = None;
    let mut meeting_handle: Option<Arc<VoiceMeeting>> = None;
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    match build_session(&a, &name, &tx, &query).await {
        Ok(built) => {
            // VO3b: `?mode=meeting` attaches VoiceMeeting and uses meeting settings.
            let BuiltSession {
                session: current,
                meeting,
                resumed,
            } = built;
            meeting_handle = meeting.clone();
            if meeting.is_some() && query.get("screen").map(String::as_str) == Some("1") {
                current.enable_meeting_screen(query.get("board").map(String::as_str) == Some("1"));
            }
            session = Some(current.clone());
            send_event(&tx, json!({"type": "status", "state": "ready"}));
            if let Some(meeting) = meeting {
                meeting.start();
                eprintln!(
                    "Voice meeting bridge {} anima={} meeting={} ({})",
                    if resumed { "resumed" } else { "opened" },
                    name,
                    meeting.settings.meeting_id,
                    meeting.meeting_uuid
                );
                let greeting = if resumed {
                    String::new()
                } else {
                    meeting.greeting()
                };
                if !greeting.is_empty() {
                    let greet_session = current.clone();
                    tasks.push(tokio::spawn(async move {
                        if let Err(error) = greet_session.speak_text(greeting).await {
                            eprintln!("Voice meeting greeting failed: {error}");
                        }
                    }));
                }
            } else {
                let greet_session = current.clone();
                tasks.push(tokio::spawn(async move {
                    if let Err(error) = greet_session.greet_and_speak().await {
                        eprintln!("Voice greet_and_speak failed: {error}");
                    }
                }));
            }

            loop {
                let frame = stream.next().await;
                let Some(frame) = frame else { break };
                match frame {
                    Ok(Message::Binary(bytes)) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if let Err(error) = current.handle_audio_chunk(bytes.to_vec()).await {
                            send_error(&tx, &error);
                            break;
                        }
                    }
                    Ok(Message::Text(text)) => {
                        let text = text.to_string();
                        if text.is_empty() {
                            continue;
                        }
                        let Ok(data) = serde_json::from_str::<Value>(&text) else {
                            let preview: String = text.chars().take(100).collect();
                            eprintln!("Invalid JSON in voice WebSocket: {preview}");
                            continue;
                        };
                        let msg_type = data.get("type").and_then(Value::as_str).map(str::to_owned);
                        let mut result = Ok(());
                        match msg_type.as_deref() {
                            Some("speech_end") => {
                                let speech_session = current.clone();
                                tasks.push(tokio::spawn(async move {
                                    if let Err(error) = speech_session.handle_speech_end().await {
                                        eprintln!("Voice handle_speech_end failed: {error}");
                                    }
                                }));
                            }
                            Some("interrupt") => result = current.handle_interrupt().await,
                            Some("barge_probe") => result = current.handle_barge_probe().await,
                            Some("discard_audio") => result = current.handle_discard_audio().await,
                            Some(
                                "meeting_screen"
                                | "meeting_chat_result"
                                | "meeting_board_result"
                                | "meeting_leave_result",
                            ) => result = current.handle_page_answer(data).await,
                            Some("meeting_left") => result = current.handle_meeting_left().await,
                            Some("meeting_participants") => {
                                result = current.handle_meeting_participants(data).await;
                            }
                            Some(_) | None => {}
                        }
                        if let Err(error) = result {
                            send_error(&tx, &error);
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        Err(error) => send_error(&tx, &error),
    }

    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    let session_closes_meeting = session
        .as_ref()
        .is_some_and(|session| session.close_handles_meeting());
    if let Some(session) = session
        && let Err(error) = session.close().await
    {
        eprintln!("Voice session close failed: {error}");
    }
    if let Some(meeting) = meeting_handle {
        // A real VoiceSession closes/ends its meeting inside close(); a test
        // double without meeting ownership needs the route to release it.
        if !session_closes_meeting {
            meeting.release().await;
        }
    }
    remove_active(&name, id);
    drop(tx);
    let _ = writer.await;
}

#[allow(dead_code)] // used by voice_route tests (VO3b)
pub(crate) fn wav_at(pcm: &[u8], rate: u32) -> Vec<u8> {
    let data = if pcm.len().is_multiple_of(2) {
        pcm
    } else {
        &pcm[..pcm.len() - 1]
    };
    let byte_rate = rate * 2;
    let mut out = Vec::with_capacity(44 + data.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meeting_profile_defaults_and_overrides() {
        let v = meeting_profile_json("sakura", &Value::Null);
        assert_eq!(v["anima"], "sakura");
        assert_eq!(v["display_name"], "sakura");
        assert_eq!(v["wake_words"], json!(["sakura"]));
        assert_eq!(v["wake_exclude"], json!([]));
        assert_eq!(v["look"], "");

        let profile = json!({
            "display_name": " さくら ",
            "wake_words": "桜, さくら",
            "wake_exclude": ["桜井"],
            "look": "anime"
        });
        let v = meeting_profile_json("sakura", &profile);
        assert_eq!(v["display_name"], "さくら");
        assert_eq!(v["wake_words"], json!(["さくら", "桜", "sakura"]));
        assert_eq!(v["wake_exclude"], json!(["桜井"]));
        assert_eq!(v["look"], "anime");
    }

    #[test]
    fn wake_filter() {
        let p = meeting_profile_json(
            "alpha",
            &json!({"wake_words":["エイ"],"wake_exclude":["alpha beta","エイト"]}),
        );
        assert!(addressed(&p, "ＡＬ ＰＨＡ、テスト"));
        assert!(!addressed(&p, "alpha beta ｴｲﾄ"));
        assert!(addressed(&p, "alpha beta ｴｲ さん"));
        assert!(!addressed(&p, "unrelated"));
    }

    #[test]
    fn wav_header_is_valid_pcm16() {
        let wav = wav_at(&[1, 2, 3, 4, 5], 16_000);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 4);
        assert_eq!(&wav[44..], &[1, 2, 3, 4]);
    }
}
