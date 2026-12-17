//! Native voice WebSocket and meeting-profile endpoints.
//!
//! PCM16 audio is accumulated per connection, transcribed with whisper.cpp,
//! answered through the normal chat queue, and returned as a WAV produced by
//! macOS `say` or a loopback Irodori server.  The server launches no Python process.

use crate::{
    Shared,
    meeting::{Access, Action, Meetings},
};
use axum::{Extension, response::IntoResponse};
use axum::{
    Json, Router,
    extract::{
        Path, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::Response,
    routing::get,
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use serde_json::{Value, json};
use std::{env, fs, path::PathBuf, time::Duration};
use tokio::{process::Command, sync::mpsc, task::JoinHandle, time::timeout};
use uuid::Uuid;

const SAMPLE_RATE: u32 = 16_000;
const MAX_AUDIO_BYTES: usize = 60 * SAMPLE_RATE as usize * 2; // 60 s PCM16 mono
const STT_TIMEOUT: Duration = Duration::from_secs(60);
const TTS_TIMEOUT: Duration = Duration::from_secs(60);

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

pub async fn ws(
    State(a): State<Shared>,
    Path(name): Path<String>,
    Extension(meetings): Extension<Meetings>,
    access: Option<Extension<Access>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let grant = if let Some(Extension(access)) = access {
        if crate::meeting::allowed(&a, &name, "join").is_err() {
            return StatusCode::FORBIDDEN.into_response();
        }
        match meetings.join(&name, &access) {
            Ok(rx) => Some((access, rx)),
            Err(e) => return e.into_response(),
        }
    } else {
        None
    };
    upgrade.on_upgrade(move |socket| connection(a, name, socket, meetings, grant))
}

enum OutMsg {
    Json(Value),
    Audio(Vec<u8>),
    Done,
}

struct Out {
    generation: u64,
    msg: OutMsg,
}

async fn send_json(sink: &mut SplitSink<WebSocket, Message>, value: Value) -> bool {
    sink.send(Message::Text(value.to_string().into()))
        .await
        .is_ok()
}

async fn send_out(sink: &mut SplitSink<WebSocket, Message>, msg: OutMsg) -> bool {
    match msg {
        OutMsg::Json(value) => send_json(sink, value).await,
        OutMsg::Audio(bytes) => sink.send(Message::Binary(bytes.into())).await.is_ok(),
        OutMsg::Done => true,
    }
}

fn push_audio(buffer: &mut Vec<u8>, data: &[u8]) {
    if data.len() >= MAX_AUDIO_BYTES {
        buffer.clear();
        buffer.extend_from_slice(&data[data.len() - MAX_AUDIO_BYTES..]);
        return;
    }
    if buffer.len() + data.len() > MAX_AUDIO_BYTES {
        buffer.clear();
    }
    buffer.extend_from_slice(data);
}

async fn connection(
    a: Shared,
    name: String,
    socket: WebSocket,
    meetings: Meetings,
    mut grant: Option<(Access, mpsc::Receiver<Action>)>,
) {
    let (mut sink, mut stream) = socket.split();
    if !valid_name(&name) || !a.people.contains_key(&name) {
        let _ = sink
            .send(Message::Close(Some(CloseFrame {
                code: 4000,
                reason: "Invalid anima name".into(),
            })))
            .await;
        return;
    }
    if !send_json(&mut sink, json!({"type": "status", "state": "loading"})).await
        || !send_json(&mut sink, json!({"type": "status", "state": "ready"})).await
    {
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Out>();
    let mut generation = 0u64;
    let mut task: Option<JoinHandle<()>> = None;
    let mut audio = Vec::new();
    let mut probe = false;
    let meeting = grant.is_some();
    let mut pending: Option<Action> = None;
    let deadline = grant
        .as_ref()
        .map(|g| tokio::time::Instant::from_std(g.0.end));

    loop {
        tokio::select! {
            _=async{tokio::time::sleep_until(deadline.unwrap()).await},if meeting=>break,
            action=async{grant.as_mut().unwrap().1.recv().await},if meeting && pending.as_ref().is_none_or(|x|x.reply.is_closed())=>{
                let Some(action)=action else{break};
                if action.reply.is_closed(){continue}
                if !send_json(&mut sink,action.msg.clone()).await{break}
                pending=Some(action);
            }
            frame = stream.next() => {

                let Some(frame) = frame else { break };
                match frame {
                    Ok(Message::Binary(bytes)) => push_audio(&mut audio, bytes.as_ref()),
                    Ok(Message::Text(text)) => {
                        let text = text.to_string();
                        let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                        match value["type"].as_str() {
                            Some("meeting_left") if meeting=>{
                                meetings.revoke(&grant.as_ref().unwrap().0);
                                let _=sink.send(Message::Close(None)).await;
                                break
                            }
                            Some("meeting_leave_result"|"meeting_chat_result"|"meeting_board_result") if meeting=>{
                                if let Some(action)=pending.as_ref() && value["id"]==action.msg["id"] &&
                                    value["type"]==format!("{}_result",action.msg["type"].as_str().unwrap()) {
                                     let _=pending.take().unwrap().reply.send(value);
                                }
                            }
                            Some("speech_end") => {

                                let data = std::mem::take(&mut audio);
                                if probe {
                                    probe = false;
                                    if data.is_empty() {
                                        if !send_json(&mut sink, json!({"type": "barge_verdict", "interrupt": false})).await { break }
                                    } else {
                                        let (a, name, tx) = (a.clone(), name.clone(), tx.clone());
                                        task = Some(spawn_probe(a, name, data, generation, tx,meeting));
                                    }
                                } else if task.is_none() && !data.is_empty() {
                                    let (a, name, tx) = (a.clone(), name.clone(), tx.clone());
                                    task = Some(spawn_turn(a, name, data, generation, tx,meeting));
                                }
                            }
                            Some("interrupt") => {
                                generation = generation.wrapping_add(1);
                                if let Some(handle) = task.take() {
                                    handle.abort();
                                }
                                while rx.try_recv().is_ok() {}
                                audio.clear();
                                probe = false;
                                if !send_json(&mut sink, json!({"type": "interrupted"})).await { break }
                            }
                            Some("barge_probe") => {
                                if let Some(handle) = task.take() {
                                    handle.abort();
                                }
                                generation = generation.wrapping_add(1);
                                audio.clear();
                                probe = true;
                            }
                            Some("discard_audio") => {
                                audio.clear();
                                probe = false;
                            }
                            _ => {}
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
            out = rx.recv() => {
                let Some(out) = out else { continue };
                if out.generation != generation {
                    continue;
                }
                match out.msg {
                    OutMsg::Done => task = None,
                    msg => {
                        if !send_out(&mut sink, msg).await {
                            break;
                        }
                    }
                }
            }
        }
    }
    if let Some(handle) = task.take() {
        handle.abort();
        let _ = handle.await;
    }
}

fn spawn_turn(
    a: Shared,
    name: String,
    audio: Vec<u8>,
    generation: u64,
    tx: mpsc::UnboundedSender<Out>,
    meeting: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        process_turn(&a, &name, audio, generation, &tx, meeting).await;
        let _ = tx.send(Out {
            generation,
            msg: OutMsg::Done,
        });
    })
}

fn spawn_probe(
    a: Shared,
    name: String,
    audio: Vec<u8>,
    generation: u64,
    tx: mpsc::UnboundedSender<Out>,
    meeting: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let text = transcribe(&a, &audio, meeting.then_some(name.as_str()))
            .await
            .unwrap_or_default();
        if text.trim().is_empty() {
            let _ = tx.send(Out {
                generation,
                msg: OutMsg::Json(json!({"type": "barge_verdict", "interrupt": false})),
            });
        } else {
            let _ = tx.send(Out {
                generation,
                msg: OutMsg::Json(json!({"type": "barge_verdict", "interrupt": true})),
            });
            respond(&a, &name, text, generation, &tx, meeting).await;
        }
        let _ = tx.send(Out {
            generation,
            msg: OutMsg::Done,
        });
    })
}

async fn process_turn(
    a: &Shared,
    name: &str,
    audio: Vec<u8>,
    generation: u64,
    tx: &mpsc::UnboundedSender<Out>,
    meeting: bool,
) {
    let text = match transcribe(a, &audio, meeting.then_some(name)).await {
        Ok(text) if text.trim().is_empty() => return,
        Ok(text) => text,
        Err(message) => {
            let _ = tx.send(Out {
                generation,
                msg: OutMsg::Json(json!({"type": "error", "message": message})),
            });
            return;
        }
    };
    respond(a, name, text, generation, tx, meeting).await;
}

async fn meeting_reply(a: &Shared, name: &str, text: &str) -> crate::Api {
    let p = a.current(name)?;
    crate::meeting::allowed(a, name, "join")?;
    if crate::read_only() {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(front) = crate::voice_route::load(&a.state, &p.dir, name)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .and_then(|r| r.front)
    {
        let reply = front
            .reply(text)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        return Ok(Json(json!({"response":reply})));
    }
    let model = p
        .model
        .strip_prefix("openai/")
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (reply, _) = crate::gateway::complete(&p, "meeting", &p.dir, model, text)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(Json(json!({"response":reply})))
}
async fn respond(
    a: &Shared,
    name: &str,
    text: String,
    generation: u64,
    tx: &mpsc::UnboundedSender<Out>,
    meeting: bool,
) {
    let send = |msg: OutMsg| {
        let _ = tx.send(Out { generation, msg });
    };
    if meeting {
        let Ok(profile) = a
            .current(name)
            .and_then(|p| read_meeting_profile(&p.dir, name))
        else {
            send(OutMsg::Json(
                json!({"type":"error","message":"meeting profile unavailable"}),
            ));
            return;
        };
        if !addressed(&profile, &text) {
            return;
        }
    }
    send(OutMsg::Json(
        json!({"type": "transcript", "text": text.clone()}),
    ));
    send(OutMsg::Json(json!({"type": "response_start"})));

    let result = if meeting {
        meeting_reply(a, name, &text).await
    } else {
        crate::submit(
            State(a.clone()),
            Path((name.to_owned(), "chat".into())),
            Json(crate::Input {
                message: text,
                thread_id: "voice".into(),
                request_id: None,
            }),
        )
        .await
    };

    match result {
        Ok(Json(value)) => {
            let response = value["response"].as_str().unwrap_or("");
            if !response.is_empty() {
                send(OutMsg::Json(
                    json!({"type": "response_text", "text": response, "done": false}),
                ));
                send(OutMsg::Json(json!({"type": "tts_start", "text": response})));
                match synthesize(a, name, response, meeting).await {
                    Ok(wav) => send(OutMsg::Audio(wav)),
                    Err(message) => {
                        send(OutMsg::Json(
                            json!({"type": "tts_error", "message": message}),
                        ));
                    }
                }
                send(OutMsg::Json(json!({"type": "tts_done"})));
            }
            send(OutMsg::Json(
                json!({"type": "emotion", "emotion": "neutral"}),
            ));
            send(OutMsg::Json(
                json!({"type": "response_done", "emotion": "neutral"}),
            ));
        }
        Err(status) => {
            send(OutMsg::Json(json!({
                "type": "error",
                "message": format!("conversation failed ({})", status.as_u16()),
            })));
            send(OutMsg::Json(
                json!({"type": "emotion", "emotion": "neutral"}),
            ));
            send(OutMsg::Json(
                json!({"type": "response_done", "emotion": "neutral"}),
            ));
        }
    }
}

fn wav_bytes(pcm: &[u8]) -> Vec<u8> {
    wav_at(pcm, SAMPLE_RATE)
}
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

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn temp_path(a: &Shared, extension: &str) -> PathBuf {
    let dir = a.state.join("voice");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{}.{}", Uuid::new_v4(), extension))
}

fn phonetic_hint(profile: &Value) -> Option<String> {
    let word = profile["phonetic_hint"].as_str()?;
    ((2..=16).contains(&word.chars().count())
        && word.chars().all(|c| matches!(c, 'ァ'..='ヺ' | 'ー')))
    .then(|| format!("{word}さん、お願いします。"))
}

#[test]
fn prompt_only_accepts_public_katakana() {
    assert!(phonetic_hint(&json!({"phonetic_hint":"--file"})).is_none());
    assert!(phonetic_hint(&json!({"phonetic_hint":"ア\nイ"})).is_none());
    assert!(phonetic_hint(&json!({"phonetic_hint":"アルファ"})).is_some());
}

async fn transcribe(a: &Shared, audio: &[u8], meeting: Option<&str>) -> Result<String, String> {
    let bin = env::var("AW_V2_WHISPER_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "whisper-cli".into());
    let model = env::var("AW_V2_WHISPER_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "AW_V2_WHISPER_MODEL is not set".to_string())?;

    let path = temp_path(a, "wav");
    let _guard = TempFile(path.clone());
    tokio::fs::write(&path, wav_bytes(audio))
        .await
        .map_err(|e| format!("audio temp write failed: {e}"))?;
    let hint = meeting.and_then(|name| {
        let p = a.current(name).ok()?;
        let raw = crate::data::read(&p.dir, "meeting.json").ok()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        let hint = phonetic_hint(&v)?;
        addressed(
            &meeting_profile_json(name, &v),
            v["phonetic_hint"].as_str()?,
        )
        .then_some(hint)
    });
    let text = whisper_output(&bin, &model, &path, audio.len(), hint.as_deref()).await?;
    // Whisper can echo its initial prompt on silence.
    if hint.as_deref() == Some(text.trim()) {
        return Ok(String::new());
    }
    Ok(text)
}

async fn whisper_output(
    bin: &str,
    model: &str,
    path: &std::path::Path,
    pcm_bytes: usize,
    hint: Option<&str>,
) -> Result<String, String> {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .arg("-m")
        .arg(model)
        .arg("-f")
        .arg(path)
        .arg("-l")
        .arg("ja")
        .arg("-nt")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    if let Some(hint) = hint {
        cmd.args(["--prompt", hint]);
    }
    // Whisper consumes 50 encoder frames per second. Leave room for silence
    // on short segments and use the full context on long utterances.
    if env::var("AW_V2_WHISPER_SHORT").as_deref() == Ok("1")
        && pcm_bytes <= 7 * SAMPLE_RATE as usize * 2
    {
        cmd.args(["-ac", "500"]);
    }
    let output = timeout(STT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "speech recognition timed out".to_string())?
        .map_err(|e| format!("speech recognition failed to start: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "speech recognition failed ({}){}",
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn irodori(port: u16, text: &str, voice: &Value) -> Result<Vec<u8>, String> {
    let bad = || "local speech synthesis unavailable".to_string();
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TTS_TIMEOUT)
        .build()
        .map_err(|_| bad())?;
    let voice_id = voice["voice_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let speed = voice["speed"].as_f64().filter(|s| *s > 0.);
    let mut response = http
        .post(format!("http://127.0.0.1:{port}/voice"))
        .json(&json!({"text":text,"voice_id":voice_id,"speed":speed}))
        .send()
        .await
        .map_err(|_| bad())?;
    if !response.status().is_success() {
        return Err(bad());
    }
    let mut wav = vec![];
    while let Some(chunk) = response.chunk().await.map_err(|_| bad())? {
        if wav.len() + chunk.len() > 16 * 1024 * 1024 {
            return Err(bad());
        }
        wav.extend_from_slice(&chunk);
    }
    if wav.len() <= 44 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(bad());
    }
    Ok(wav)
}

async fn synthesize(a: &Shared, name: &str, text: &str, meeting: bool) -> Result<Vec<u8>, String> {
    if meeting {
        crate::meeting::allowed(a, name, "join").map_err(|_| "meeting unavailable")?;
        let p = a.current(name).map_err(|_| "profile unavailable")?;
        if let Some(speech) = crate::voice_route::load(&a.state, &p.dir, name)
            .map_err(|_| "voice route unavailable")?
            .and_then(|r| r.speech)
        {
            return speech
                .audio(text)
                .await
                .map_err(|_| "speech generation failed".to_string());
        }
    }

    if let Ok(port) = env::var("AW_V2_IRODORI_PORT") {
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("invalid speech port")?;
        let profile = a.current(name).map_err(|_| "unknown profile")?;
        if !profile.enabled {
            return Err("disabled".into());
        }
        let raw = crate::data::read(&profile.dir, "status.json").map_err(|_| "voice config")?;
        let v: Value = serde_json::from_str(&raw).map_err(|_| "voice config")?;
        let voice = if v["voice"]["tts_provider"] == "irodori" {
            &v["voice"]
        } else {
            &Value::Null
        };
        return irodori(port, text, voice).await;
    }
    let path = temp_path(a, "wav");
    let _guard = TempFile(path.clone());
    let mut cmd = Command::new("/usr/bin/say");
    cmd.env_clear()
        .arg("-v")
        .arg("Kyoko")
        .arg("-o")
        .arg(&path)
        .arg("--data-format=LEI16@16000")
        .arg(format!(" {text}"))
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    let output = timeout(TTS_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "speech synthesis timed out".to_string())?
        .map_err(|e| format!("speech synthesis failed to start: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "speech synthesis failed ({}){}",
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        ));
    }
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| format!("synthesized audio unreadable: {e}"))?;
    if bytes.is_empty() {
        return Err("speech synthesis returned no audio".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
    fn audio_buffer_is_bounded() {
        let mut buf = Vec::new();
        push_audio(&mut buf, &[1; 10]);
        assert_eq!(buf.len(), 10);
        push_audio(&mut buf, &vec![2; MAX_AUDIO_BYTES]);
        assert_eq!(buf.len(), MAX_AUDIO_BYTES);
        assert!(buf.iter().all(|b| *b == 2));
        push_audio(&mut buf, &vec![3; MAX_AUDIO_BYTES - 5]);
        assert_eq!(buf.len(), MAX_AUDIO_BYTES - 5);
        assert!(buf.iter().all(|b| *b == 3));
    }

    #[test]
    fn wav_header_is_valid_pcm16() {
        let wav = wav_bytes(&[1, 2, 3, 4, 5]);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 4);
        assert_eq!(&wav[44..], &[1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn local_speech_requires_audio() {
        use axum::{Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route(
            "/voice",
            post(|Json(body): Json<Value>| async move {
                if body == json!({"text":"hello","voice_id":"test","speed":1.2}) {
                    wav_bytes(&[1, 2])
                } else {
                    b"invalid".to_vec()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            irodori(port, "hello", &json!({"voice_id":"test","speed":1.2}))
                .await
                .unwrap(),
            wav_bytes(&[1, 2])
        );
        assert!(irodori(port, "hello", &Value::Null).await.is_err());
        server.abort()
    }

    #[tokio::test]
    async fn whisper_cli_is_invoked_with_model_and_wav_file() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("whisper");
        fs::write(
            &script,
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in -m) test \"$2\" = model.bin || exit 2; shift;; -f) test -s \"$2\" || exit 3; shift;; esac; shift; done\nprintf 'こんにちは'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let wav = dir.join("input.wav");
        fs::write(&wav, wav_bytes(&[0, 1, 0, 1])).unwrap();
        let text = whisper_output(script.to_str().unwrap(), "model.bin", &wav, 4, None)
            .await
            .unwrap();
        assert_eq!(text, "こんにちは");
        fs::remove_file(&script).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
