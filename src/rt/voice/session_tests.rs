use super::session::{
    MAX_AUDIO_BUFFER_BYTES, MIN_SPEECH_BYTES, SilenceGate, VoiceSession, VoiceSessionApi,
    VoiceSessionParams, VoiceStt, VoiceTransport, VoiceTurnTiming, elapsed_seconds, is_self_echo,
    normalize_probe_text, normalized_rms_from_pcm16, voice_turn_log_line, wav_seconds,
    without_repeated_filler,
};
use crate::rt::config::VoiceConfig;
use crate::rt::voice::emotion_style::{WEB, emotion_style_for, reads_latin, voice_mode_suffix};
use crate::rt::voice::stt::Transcript;
use crate::rt::voice::tts::{TtsChunkStream, TtsError, TtsFuture, TtsProvider};
use crate::web_chat::{ChatBackend, IpcItem};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct RecordingTransport {
    events: Mutex<Vec<Value>>,
    audio: Mutex<Vec<Vec<u8>>>,
}

impl RecordingTransport {
    pub(super) fn events(&self) -> Vec<Value> {
        self.events.lock().unwrap().clone()
    }

    pub(super) fn audio(&self) -> Vec<Vec<u8>> {
        self.audio.lock().unwrap().clone()
    }
}

impl VoiceTransport for RecordingTransport {
    fn send_event(&self, event: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        self.events.lock().unwrap().push(event);
        Box::pin(async { Ok(()) })
    }

    fn send_audio(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        self.audio.lock().unwrap().push(data);
        Box::pin(async { Ok(()) })
    }
}

pub(super) type ScriptedResponse = Result<Transcript, String>;

pub(super) struct ScriptedStt {
    streaming: bool,
    responses: Mutex<VecDeque<ScriptedResponse>>,
    calls: Mutex<Vec<(Vec<u8>, Option<String>)>>,
}

impl ScriptedStt {
    pub(super) fn new(streaming: bool, responses: Vec<ScriptedResponse>) -> Self {
        Self {
            streaming,
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<(Vec<u8>, Option<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl VoiceStt for ScriptedStt {
    fn supports_streaming(&self) -> bool {
        self.streaming
    }

    fn transcribe_buffer(
        &self,
        pcm16: Vec<u8>,
        initial_prompt: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<Transcript>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((pcm16, initial_prompt));
            match self.responses.lock().unwrap().pop_front() {
                Some(Ok(transcript)) => Ok(transcript),
                Some(Err(message)) => Err(anyhow::anyhow!(message)),
                None => Ok(Transcript::default()),
            }
        })
    }
}

pub(super) fn transcript(text: &str) -> ScriptedResponse {
    Ok(Transcript {
        raw_text: text.to_string(),
        language: Some("ja".to_string()),
        ..Default::default()
    })
}

pub(super) fn noop_chat() -> ChatBackend {
    Arc::new(
        |_anima: String, _method: String, _params: Value, _tx: mpsc::Sender<IpcItem>| {
            Box::pin(async { Ok(()) })
        },
    )
}

#[derive(Default)]
pub(super) struct ChatCalls {
    calls: Mutex<Vec<(String, String, Value)>>,
}

impl ChatCalls {
    pub(super) fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

pub(super) fn scripted_chat(calls: Arc<ChatCalls>, chunks: Vec<Value>, done: Value) -> ChatBackend {
    Arc::new(move |anima, method, params, tx| {
        let calls = calls.clone();
        let chunks = chunks.clone();
        let done = done.clone();
        Box::pin(async move {
            calls.calls.lock().unwrap().push((anima, method, params));
            for chunk in chunks {
                if tx.send(IpcItem::Chunk(chunk)).await.is_err() {
                    return Ok(());
                }
            }
            let _ = tx.send(IpcItem::Done(done)).await;
            Ok(())
        })
    })
}

pub(super) struct FakeTts {
    prefers_whole: bool,
    healthy: bool,
    script: Mutex<VecDeque<Vec<Vec<u8>>>>,
    calls: Mutex<Vec<String>>,
    health_calls: Mutex<usize>,
}

impl FakeTts {
    pub(super) fn new(prefers_whole: bool, healthy: bool) -> Self {
        Self {
            prefers_whole,
            healthy,
            script: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            health_calls: Mutex::new(0),
        }
    }

    pub(super) fn with_chunks(self, chunks: Vec<Vec<Vec<u8>>>) -> Self {
        Self {
            script: Mutex::new(chunks.into()),
            ..self
        }
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl TtsProvider for FakeTts {
    fn prefers_whole_reply(&self) -> bool {
        self.prefers_whole
    }

    fn synthesize<'a>(
        &'a self,
        text: &'a str,
        _config: &'a crate::rt::phone::speech::TtsConfig,
    ) -> TtsChunkStream<'a> {
        self.calls.lock().unwrap().push(text.to_string());
        let chunks = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![format!("audio:{text}").into_bytes()]);
        let items: Vec<Result<Vec<u8>, TtsError>> = chunks.into_iter().map(Ok).collect();
        Box::pin(futures_util::stream::iter(items))
    }

    fn synthesize_full<'a>(
        &'a self,
        text: &'a str,
        _config: &'a crate::rt::phone::speech::TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>> {
        Box::pin(async move { Ok(format!("audio:{text}").into_bytes()) })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<crate::rt::voice::tts::VoiceInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            *self.health_calls.lock().unwrap() += 1;
            self.healthy
        })
    }
}

fn session_with_channel(
    transport: Arc<RecordingTransport>,
    stt: Arc<ScriptedStt>,
    tts: Arc<dyn TtsProvider>,
    chat: ChatBackend,
    channel: &str,
    thread_id: Option<String>,
) -> VoiceSession {
    let params = VoiceSessionParams::new(
        "test-anima".to_string(),
        transport,
        stt,
        tts,
        chat,
        PathBuf::from("/nonexistent-animas-dir"),
        VoiceConfig::default(),
        channel,
        "human",
        thread_id,
        None,
    );
    VoiceSession::new(params)
}

fn session_with(
    transport: Arc<RecordingTransport>,
    stt: Arc<ScriptedStt>,
    tts: Arc<FakeTts>,
    chat: ChatBackend,
    thread_id: Option<String>,
) -> VoiceSession {
    session_with_channel(transport, stt, tts, chat, "web", thread_id)
}

fn session(transport: Arc<RecordingTransport>, stt: Arc<ScriptedStt>) -> VoiceSession {
    session_with(
        transport,
        stt,
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        None,
    )
}

/// Non-silent PCM16 mono at 16 kHz (i16 sample 1000, little endian).
pub(super) fn speech_pcm(bytes: usize) -> Vec<u8> {
    assert_eq!(bytes % 2, 0);
    let sample = 1000_i16.to_le_bytes();
    sample.iter().copied().cycle().take(bytes).collect()
}

pub(super) fn wav_header(rate: u32, channels: u16, sample_width: u16, data_len: u32) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(b"RIFF");
    data.extend_from_slice(&(36 + data_len).to_le_bytes());
    data.extend_from_slice(b"WAVE");
    data.extend_from_slice(b"fmt ");
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&channels.to_le_bytes());
    data.extend_from_slice(&rate.to_le_bytes());
    data.extend_from_slice(&(rate * channels as u32 * sample_width as u32).to_le_bytes());
    data.extend_from_slice(&(channels * sample_width).to_le_bytes());
    data.extend_from_slice(&(sample_width * 8).to_le_bytes());
    data.extend_from_slice(b"data");
    data.extend_from_slice(&data_len.to_le_bytes());
    data
}

#[tokio::test]
async fn audio_chunks_then_speech_end_emits_transcript_and_records_text() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let session = session(transport.clone(), stt.clone());

    let first = speech_pcm(9000);
    let second = speech_pcm(9000);
    session.handle_audio_chunk(first.clone()).await.unwrap();
    session.handle_audio_chunk(second.clone()).await.unwrap();
    assert!(transport.events().is_empty());

    session.handle_speech_end().await.unwrap();

    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "transcript", "text": "こんにちは"}),
            json!({"type": "response_start"}),
            json!({"type": "emotion", "emotion": "neutral"}),
            json!({"type": "response_done", "emotion": "neutral"}),
        ]
    );
    assert_eq!(
        session.answered_texts().await,
        vec!["こんにちは".to_string()]
    );
    let calls = stt.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, [first, second].concat());
    assert_eq!(calls[0].1, None);
    assert!(transport.audio().is_empty());
}

#[tokio::test]
async fn streaming_on_emits_partials_and_final_text() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        true,
        vec![
            transcript("こんにちは"),
            transcript("こんにちは世界"),
            transcript("こんにちは世界"),
        ],
    ));
    let session = session(transport.clone(), stt.clone());

    // Each chunk is 0.5 s: the first decode has no agreement yet, the second
    // commits "こんにちは" through LocalAgreement-2.
    session.handle_audio_chunk(speech_pcm(16000)).await.unwrap();
    assert!(transport.events().is_empty());
    session.handle_audio_chunk(speech_pcm(16000)).await.unwrap();

    assert_eq!(
        transport.events(),
        vec![json!({"type": "transcript_partial", "text": "こんにちは"})]
    );

    session.handle_speech_end().await.unwrap();

    let events = transport.events();
    assert_eq!(events.len(), 5);
    assert_eq!(
        events[0],
        json!({"type": "transcript_partial", "text": "こんにちは"})
    );
    assert_eq!(
        events[1],
        json!({"type": "transcript", "text": "こんにちは世界"})
    );
    assert_eq!(events[2], json!({"type": "response_start"}));
    assert_eq!(events[3], json!({"type": "emotion", "emotion": "neutral"}));
    assert_eq!(
        events[4],
        json!({"type": "response_done", "emotion": "neutral"})
    );
    assert_eq!(
        session.answered_texts().await,
        vec!["こんにちは世界".to_string()]
    );

    let calls = stt.calls();
    assert_eq!(calls.len(), 3);
    // Finalize passes the committed tail as initial_prompt.
    assert_eq!(calls[2].1.as_deref(), Some("こんにちは"));
}

#[tokio::test]
async fn streaming_off_transcribes_whole_utterance_once_at_speech_end() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("おはよう")]));
    let session = session(transport.clone(), stt.clone());

    let first = speech_pcm(8000);
    let second = speech_pcm(12000);
    session.handle_audio_chunk(first.clone()).await.unwrap();
    session.handle_audio_chunk(second.clone()).await.unwrap();
    assert!(transport.events().is_empty());
    assert!(stt.calls().is_empty());

    session.handle_speech_end().await.unwrap();

    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "transcript", "text": "おはよう"}),
            json!({"type": "response_start"}),
            json!({"type": "emotion", "emotion": "neutral"}),
            json!({"type": "response_done", "emotion": "neutral"}),
        ]
    );
    let calls = stt.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, [first, second].concat());
}

#[tokio::test]
async fn empty_too_short_and_silent_audio_skip_without_events() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![]));
    let session = session(transport.clone(), stt.clone());

    // No audio at all.
    session.handle_speech_end().await.unwrap();
    // Shorter than MIN_SPEECH_BYTES (0.35 s = 11200 bytes).
    session
        .handle_audio_chunk(speech_pcm(MIN_SPEECH_BYTES - 2))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();
    // Long enough, but below SILENCE_RMS_THRESHOLD.
    session.handle_audio_chunk(vec![0u8; 20_000]).await.unwrap();
    session.handle_speech_end().await.unwrap();

    assert!(transport.events().is_empty());
    assert!(stt.calls().is_empty());
    assert!(session.answered_texts().await.is_empty());
}

#[tokio::test]
async fn stt_failure_sends_v1_error_event() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        false,
        vec![Err("worker exploded".to_string())],
    ));
    let session = session(transport.clone(), stt.clone());

    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    assert_eq!(
        transport.events(),
        vec![json!({
            "type": "error",
            "message": crate::rt::assets::t("voice.stt_failed", &[]),
        })]
    );
    assert!(session.answered_texts().await.is_empty());
}

#[test]
fn constants_match_v1() {
    assert_eq!(MIN_SPEECH_BYTES, 11200);
    assert_eq!(MAX_AUDIO_BUFFER_BYTES, 1_920_000);
}

#[test]
fn wav_seconds_matches_v1() {
    let mut wav = wav_header(24_000, 1, 2, 24_000);
    wav.extend_from_slice(&vec![0u8; 24_000]);
    assert_eq!(wav_seconds(&wav), Some(0.5));
    assert_eq!(wav_seconds(b"not wav"), None);
    assert_eq!(wav_seconds(b""), None);
}

#[test]
fn normalized_rms_matches_v1() {
    assert_eq!(normalized_rms_from_pcm16(&[]), 0.0);
    assert_eq!(normalized_rms_from_pcm16(&[0x01]), 0.0);
    assert_eq!(normalized_rms_from_pcm16(&vec![0u8; 20_000]), 0.0);

    let speech = speech_pcm(20_000);
    let expected = 1000.0 / 32768.0;
    assert!((normalized_rms_from_pcm16(&speech) - expected).abs() < 1e-12);

    // Downsample step 4 once above 64,000 samples: half of the sampled
    // positions are non-zero and half are zero.
    let mut mixed = vec![0u8; 64_008 * 2];
    for sample in (0..64_008).step_by(8) {
        mixed[sample * 2..sample * 2 + 2].copy_from_slice(&1000_i16.to_le_bytes());
    }
    let expected_mixed = (1000.0 / 32768.0) / 2.0_f64.sqrt();
    assert!((normalized_rms_from_pcm16(&mixed) - expected_mixed).abs() < 1e-12);
}

#[test]
fn normalize_probe_text_matches_v1() {
    assert_eq!(normalize_probe_text("ＡＢＣ、１２３！"), "abc123");
    assert_eq!(normalize_probe_text("こんにちは！"), "こんにちは");
    assert_eq!(normalize_probe_text("Hello, World!"), "helloworld");
    assert_eq!(normalize_probe_text("   ...   "), "");
}

#[test]
fn is_self_echo_matches_v1() {
    assert!(is_self_echo(
        "こんにちは、今日はいい天気ですね",
        &["今日はいい天気ですね。散歩に行きませんか".to_string()]
    ));
    assert!(!is_self_echo(
        "ちょっと待って",
        &["今日はいい天気ですね。散歩に行きませんか".to_string()]
    ));
    let empty: [String; 0] = [];
    assert!(!is_self_echo("今日はいい天気ですね", &empty));
    assert!(is_self_echo("天気", &["今日はいい天気です".to_string()]));
    assert!(!is_self_echo("待て", &["今日はいい天気です".to_string()]));
    assert!(!is_self_echo("", &["今日はいい天気です".to_string()]));
}

#[test]
fn silence_gate_matches_v1() {
    let mut marker = SilenceGate::new("[silent]");
    assert_eq!(marker.feed("`[sil"), "");
    assert_eq!(marker.feed("ent]`"), "");
    assert!(marker.silent);
    assert_eq!(marker.feed("more"), "");
    assert_eq!(marker.flush(), "");

    let mut text = SilenceGate::new("[silent]");
    assert_eq!(text.feed("こんにちは"), "こんにちは");
    assert_eq!(text.feed("世界"), "世界");
    assert!(!text.silent);
    assert_eq!(text.flush(), "");

    let mut short = SilenceGate::new("[silent]");
    assert_eq!(short.feed("`[sil"), "");
    assert_eq!(short.flush(), "`[sil");
    assert!(!short.silent);
}

#[tokio::test]
async fn speech_end_full_agent_tts_streams_audio_then_emotion_and_response_done() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let tts = Arc::new(FakeTts::new(false, true).with_chunks(vec![
        vec![b"one-a".to_vec(), b"one-b".to_vec()],
        vec![b"two-a".to_vec()],
    ]));
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        chat_calls.clone(),
        vec![
            json!({"type": "thinking_start"}),
            json!({"type": "text_delta", "text": "こんにちは。"}),
            json!({"type": "thinking_end"}),
            json!({"type": "text_delta", "text": "今日はいい天気です。"}),
            json!({"type": "cycle_done", "cycle_result": {"emotion": "smile"}}),
        ],
        json!({"response": "ignored", "cycle_result": {"emotion": "ignored"}}),
    );
    let session = session_with(transport.clone(), stt.clone(), tts.clone(), chat, None);

    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    assert_eq!(
        tts.calls(),
        vec![
            "こんにちは。".to_string(),
            "今日はいい天気です。".to_string(),
        ]
    );
    assert_eq!(
        transport.audio(),
        vec![b"one-a".to_vec(), b"one-b".to_vec(), b"two-a".to_vec()]
    );
    let events = transport.events();
    assert_eq!(
        events[0],
        json!({"type": "transcript", "text": "こんにちは"})
    );
    assert_eq!(events[1], json!({"type": "response_start"}));
    let deltas: Vec<(Value, Value)> = events
        .iter()
        .filter(|event| event["type"] == "response_text")
        .map(|event| (event["text"].clone(), event["done"].clone()))
        .collect();
    assert_eq!(
        deltas,
        vec![
            (json!("こんにちは。"), json!(false)),
            (json!("今日はいい天気です。"), json!(false)),
        ]
    );
    let thinking: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "thinking_status")
        .map(|event| event["thinking"].clone())
        .collect();
    assert_eq!(thinking, vec![json!(true), json!(false)]);
    let tts_starts: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "tts_start")
        .map(|event| event["text"].clone())
        .collect();
    assert_eq!(
        tts_starts,
        vec![json!("こんにちは。"), json!("今日はいい天気です。")]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "tts_done")
            .count(),
        2
    );
    assert_eq!(
        events[events.len() - 2],
        json!({"type": "emotion", "emotion": "smile"})
    );
    assert_eq!(
        events[events.len() - 1],
        json!({"type": "response_done", "emotion": "smile"})
    );

    let calls = chat_calls.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "test-anima");
    assert_eq!(calls[0].1, "process_message");

    let reply_chars = "こんにちは。".chars().count() + "今日はいい天気です。".chars().count();
    let log = session.last_turn_log().await.unwrap();
    assert!(log.starts_with("voice_turn anima=test-anima channel=web transcript=\"こんにちは\" "));
    assert!(log.contains(&format!("reply_chars={reply_chars}")));
    assert!(log.contains("ask_anima=false"));
    assert!(!log.contains("n/a"));
}

#[tokio::test]
async fn tts_unhealthy_sends_v1_error_and_text_only_reply() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let tts = Arc::new(FakeTts::new(false, false));
    let chat = scripted_chat(
        Arc::new(ChatCalls::default()),
        vec![json!({"type": "text_delta", "text": "こんにちは。"})],
        json!({"cycle_result": {"emotion": "sad"}}),
    );
    let session = session_with(transport.clone(), stt, tts.clone(), chat, None);

    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    assert!(tts.calls().is_empty());
    assert!(transport.audio().is_empty());
    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "transcript", "text": "こんにちは"}),
            json!({"type": "error", "message": "TTS unavailable"}),
            json!({"type": "response_start"}),
            json!({"type": "response_text", "text": "こんにちは。", "done": false}),
            json!({"type": "emotion", "emotion": "sad"}),
            json!({"type": "response_done", "emotion": "sad"}),
        ]
    );
}

#[tokio::test]
async fn whole_reply_provider_synthesizes_whole_reply_once() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let tts = Arc::new(
        FakeTts::new(true, true).with_chunks(vec![vec![b"whole-a".to_vec(), b"whole-b".to_vec()]]),
    );
    let chat = scripted_chat(
        Arc::new(ChatCalls::default()),
        vec![
            json!({"type": "text_delta", "text": "こんにちは。"}),
            json!({"type": "text_delta", "text": "今日はいい天気です。"}),
        ],
        json!({"cycle_result": {"emotion": "happy"}}),
    );
    let session = session_with(transport.clone(), stt, tts.clone(), chat, None);

    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    assert_eq!(
        tts.calls(),
        vec!["こんにちは。今日はいい天気です。".to_string()]
    );
    assert_eq!(
        transport.audio(),
        vec![b"whole-a".to_vec(), b"whole-b".to_vec()]
    );
    let events = transport.events();
    let tts_starts: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "tts_start")
        .map(|event| event["text"].clone())
        .collect();
    assert_eq!(tts_starts, vec![json!("こんにちは。今日はいい天気です。")]);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "tts_done")
            .count(),
        1
    );
    let deltas: Vec<Value> = events
        .iter()
        .filter(|event| event["type"] == "response_text")
        .map(|event| event["text"].clone())
        .collect();
    assert_eq!(
        deltas,
        vec![json!("こんにちは。"), json!("今日はいい天気です。")]
    );
    assert_eq!(
        events[events.len() - 2],
        json!({"type": "emotion", "emotion": "happy"})
    );
    assert_eq!(
        events[events.len() - 1],
        json!({"type": "response_done", "emotion": "happy"})
    );
}

#[test]
fn repeated_filler_is_removed() {
    assert_eq!(
        without_repeated_filler("うん、今日はいい天気です", "うん、"),
        "今日はいい天気です"
    );
    assert_eq!(
        without_repeated_filler("  うん、  そうですね", "うん、"),
        "そうですね"
    );
    assert_eq!(
        without_repeated_filler("なるほど そうですね", "なるほど。"),
        "そうですね"
    );
    assert_eq!(without_repeated_filler("うん、", "うん、"), "うん、");
    assert_eq!(without_repeated_filler("別の話", "うん、"), "別の話");
    assert_eq!(without_repeated_filler(" 別の話 ", "うん、"), " 別の話 ");
}

#[tokio::test]
async fn process_message_params_match_v1() {
    let voice_config = VoiceConfig::default();
    let provider = voice_config.default_tts_provider.clone();
    let suffix = voice_mode_suffix(
        WEB,
        emotion_style_for(Some(&provider)),
        reads_latin(Some(&provider)),
    );

    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        chat_calls.clone(),
        vec![],
        json!({"cycle_result": {"emotion": "neutral"}}),
    );
    let session = session_with(
        transport,
        stt,
        Arc::new(FakeTts::new(false, false)),
        chat,
        Some("thread-42".to_string()),
    );
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    let calls = chat_calls.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "test-anima");
    assert_eq!(calls[0].1, "process_message");
    assert_eq!(
        calls[0].2,
        json!({
            "message": format!("こんにちは{suffix}"),
            "from_person": "human",
            "intent": "",
            "stream": true,
            "voice_mode": true,
            "images": [],
            "attachment_paths": [],
            "thread_id": "thread-42",
        })
    );

    let default_transport = Arc::new(RecordingTransport::default());
    let default_calls = Arc::new(ChatCalls::default());
    let default_session = session_with(
        default_transport,
        Arc::new(ScriptedStt::new(false, vec![transcript("おはよう")])),
        Arc::new(FakeTts::new(false, false)),
        scripted_chat(
            default_calls.clone(),
            vec![],
            json!({"cycle_result": {"emotion": "neutral"}}),
        ),
        Some("default".to_string()),
    );
    default_session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    default_session.handle_speech_end().await.unwrap();
    let default_calls = default_calls.calls();
    assert_eq!(default_calls.len(), 1);
    assert_eq!(
        default_calls[0].2,
        json!({
            "message": format!("おはよう{suffix}"),
            "from_person": "human",
            "intent": "",
            "stream": true,
            "voice_mode": true,
            "images": [],
            "attachment_paths": [],
        })
    );
}

#[test]
fn voice_turn_log_fields_match_v1() {
    let mut turn = VoiceTurnTiming::new(10.0);
    turn.transcript = "あ".repeat(70);
    turn.stt_confirmed_at = Some(10.5);
    turn.first_token_at = Some(10.75);
    turn.first_audio_at = Some(11.0);
    turn.reply_chars = 42;
    let transcript_json = serde_json::to_string(&"あ".repeat(60)).unwrap();
    assert_eq!(
        voice_turn_log_line(&turn, "alice", "web"),
        format!(
            "voice_turn anima=alice channel=web transcript={transcript_json} \
             speech_end_to_stt_sec=0.500 stt_to_first_token_sec=0.250 \
             first_token_to_audio_sec=0.250 reply_chars=42 ask_anima=false"
        )
    );
    assert_eq!(elapsed_seconds(None, Some(1.0)), "n/a");
    assert_eq!(elapsed_seconds(Some(1.0), None), "n/a");
    assert_eq!(elapsed_seconds(Some(2.0), Some(1.5)), "0.000");
}

struct BlockingTts {
    started: Arc<tokio::sync::Notify>,
    calls: Mutex<Vec<String>>,
}

impl BlockingTts {
    fn new() -> (Self, Arc<tokio::sync::Notify>) {
        let started = Arc::new(tokio::sync::Notify::new());
        (
            Self {
                started: started.clone(),
                calls: Mutex::new(Vec::new()),
            },
            started,
        )
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl TtsProvider for BlockingTts {
    fn synthesize<'a>(
        &'a self,
        text: &'a str,
        _config: &'a crate::rt::phone::speech::TtsConfig,
    ) -> TtsChunkStream<'a> {
        self.calls.lock().unwrap().push(text.to_string());
        let started = self.started.clone();
        Box::pin(futures_util::stream::unfold((), move |_| {
            let started = started.clone();
            async move {
                started.notify_one();
                futures_util::future::pending::<Option<(Result<Vec<u8>, TtsError>, ())>>().await
            }
        }))
    }

    fn synthesize_full<'a>(
        &'a self,
        _text: &'a str,
        _config: &'a crate::rt::phone::speech::TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<crate::rt::voice::tts::VoiceInfo>> {
        Box::pin(async { Vec::new() })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async { true })
    }
}

#[tokio::test]
async fn interrupt_clears_buffered_audio_and_cancels_probe() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let session = session(transport.clone(), stt.clone());
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_interrupt().await.unwrap();
    session.handle_speech_end().await.unwrap();
    assert!(stt.calls().is_empty());
    assert!(transport.events().is_empty());
}

#[tokio::test]
async fn close_cancels_the_probe_timeout_and_is_idempotent() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("ちょっと待って")]));
    let session = session(transport.clone(), stt.clone());
    session.handle_barge_probe().await.unwrap();
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.close().await.unwrap();
    session.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1600)).await;
    tokio::task::yield_now().await;
    assert!(stt.calls().is_empty());
    assert!(transport.events().is_empty());

    // A closed session ignores fixed speech.
    session.speak_text("こんにちは".to_string()).await.unwrap();
    assert!(transport.events().is_empty());
}

#[tokio::test]
async fn close_stops_the_tts_worker_and_clears_the_queue() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![]));
    let (tts, started) = BlockingTts::new();
    let session = Arc::new(session_with_channel(
        transport.clone(),
        stt,
        Arc::new(tts),
        noop_chat(),
        "web",
        None,
    ));
    let speaking_session = session.clone();
    let speaking =
        tokio::spawn(async move { speaking_session.speak_text("こんにちは".to_string()).await });
    started.notified().await;
    session.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), speaking)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn barge_probe_recognized_speech_interrupts_and_processes_followup() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        false,
        vec![transcript("ちょっと待って"), transcript("ちょっと待って")],
    ));
    let session = session(transport.clone(), stt.clone());
    session.handle_barge_probe().await.unwrap();
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "barge_verdict", "interrupt": true}),
            json!({"type": "transcript", "text": "ちょっと待って"}),
            json!({"type": "response_start"}),
            json!({"type": "emotion", "emotion": "neutral"}),
            json!({"type": "response_done", "emotion": "neutral"}),
        ]
    );
    assert_eq!(stt.calls().len(), 2);
    assert_eq!(stt.calls()[0].0, stt.calls()[1].0);
    assert_eq!(
        session.answered_texts().await,
        vec!["ちょっと待って".to_string()]
    );
}

#[tokio::test]
async fn barge_probe_self_echo_returns_false_verdict() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        false,
        vec![transcript("今日はいい天気ですね")],
    ));
    let session = session(transport.clone(), stt.clone());
    session
        .speak_text("今日はいい天気ですね".to_string())
        .await
        .unwrap();
    let before = transport.events().len();
    session.handle_barge_probe().await.unwrap();
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();

    let events = transport.events();
    assert_eq!(events.len(), before + 1);
    assert_eq!(
        events[before],
        json!({"type": "barge_verdict", "interrupt": false})
    );
    assert_eq!(stt.calls().len(), 1);
    assert!(session.answered_texts().await.is_empty());
}

#[tokio::test]
async fn barge_probe_too_short_returns_false_verdict() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("う")]));
    let session = session(transport.clone(), stt.clone());
    session.handle_barge_probe().await.unwrap();
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();
    assert_eq!(
        transport.events(),
        vec![json!({"type": "barge_verdict", "interrupt": false})]
    );
    assert_eq!(stt.calls().len(), 1);
    assert!(session.answered_texts().await.is_empty());
}

#[tokio::test]
async fn barge_probe_phone_quiet_audio_returns_false_verdict() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("なんとか")]));
    let session = session_with_channel(
        transport.clone(),
        stt.clone(),
        Arc::new(FakeTts::new(false, true)),
        noop_chat(),
        "phone",
        None,
    );
    session.handle_barge_probe().await.unwrap();
    session.handle_audio_chunk(vec![0u8; 20_000]).await.unwrap();
    session.handle_speech_end().await.unwrap();
    assert_eq!(
        transport.events(),
        vec![json!({"type": "barge_verdict", "interrupt": false})]
    );
    assert_eq!(stt.calls().len(), 1);
    assert!(session.answered_texts().await.is_empty());
}

#[tokio::test]
async fn barge_probe_timeout_judges_buffered_speech() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(
        false,
        vec![transcript("ちょっと待って"), transcript("ちょっと待って")],
    ));
    let session = session(transport.clone(), stt.clone());
    session.handle_barge_probe().await.unwrap();
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1600)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        transport.events(),
        vec![json!({"type": "barge_verdict", "interrupt": true})]
    );
    assert_eq!(stt.calls().len(), 1);

    session.handle_speech_end().await.unwrap();
    assert_eq!(stt.calls().len(), 2);
    assert_eq!(
        session.answered_texts().await,
        vec!["ちょっと待って".to_string()]
    );
}

#[tokio::test]
async fn discard_audio_drops_buffered_mic_input_without_touching_the_turn() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")]));
    let session = session(transport.clone(), stt.clone());
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_discard_audio().await.unwrap();
    session.handle_speech_end().await.unwrap();
    assert!(stt.calls().is_empty());
    assert!(transport.events().is_empty());
}

#[tokio::test]
async fn speak_text_streams_fixed_text_events() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![]));
    let tts =
        Arc::new(FakeTts::new(false, true).with_chunks(vec![vec![b"a".to_vec(), b"b".to_vec()]]));
    let session = session_with(transport.clone(), stt, tts.clone(), noop_chat(), None);
    session.speak_text("こんにちは".to_string()).await.unwrap();

    assert_eq!(tts.calls(), vec!["こんにちは".to_string()]);
    assert_eq!(transport.audio(), vec![b"a".to_vec(), b"b".to_vec()]);
    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "response_start"}),
            json!({"type": "response_text", "text": "こんにちは"}),
            json!({"type": "tts_start", "text": "こんにちは"}),
            json!({"type": "tts_done"}),
            json!({"type": "emotion", "emotion": "neutral"}),
            json!({"type": "response_done", "emotion": "neutral"}),
        ]
    );
}

#[tokio::test]
async fn greet_and_speak_streams_greeting_and_emotion() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![]));
    let tts = Arc::new(FakeTts::new(false, true).with_chunks(vec![vec![b"hi".to_vec()]]));
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        chat_calls.clone(),
        vec![],
        json!({"response": " こんにちは ", "emotion": "smile"}),
    );
    let session = session_with(transport.clone(), stt, tts.clone(), chat, None);
    session.greet_and_speak().await.unwrap();

    let calls = chat_calls.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "test-anima");
    assert_eq!(calls[0].1, "greet");
    assert_eq!(calls[0].2, json!({}));
    assert_eq!(tts.calls(), vec!["こんにちは".to_string()]);
    assert_eq!(transport.audio(), vec![b"hi".to_vec()]);
    assert_eq!(
        transport.events(),
        vec![
            json!({"type": "response_start"}),
            json!({"type": "response_text", "text": "こんにちは"}),
            json!({"type": "emotion", "emotion": "smile"}),
            json!({"type": "tts_start", "text": "こんにちは"}),
            json!({"type": "tts_done"}),
            json!({"type": "response_done", "emotion": "smile"}),
        ]
    );
}

#[tokio::test]
async fn greet_and_speak_skips_when_greet_is_empty_or_fails() {
    let transport = Arc::new(RecordingTransport::default());
    let stt = Arc::new(ScriptedStt::new(false, vec![]));
    let tts = Arc::new(FakeTts::new(false, true));
    let chat = scripted_chat(
        Arc::new(ChatCalls::default()),
        vec![],
        json!({"response": "", "emotion": "neutral"}),
    );
    let session = session_with(transport.clone(), stt.clone(), tts.clone(), chat, None);
    session.greet_and_speak().await.unwrap();
    assert!(transport.events().is_empty());
    assert!(tts.calls().is_empty());

    let failing: ChatBackend = Arc::new(|_anima, _method, _params, _tx| {
        Box::pin(async { Err(anyhow::anyhow!("runner down")) })
    });
    let failing_session = session_with(transport.clone(), stt, tts.clone(), failing, None);
    failing_session.greet_and_speak().await.unwrap();
    assert!(transport.events().is_empty());
    assert!(tts.calls().is_empty());
}

struct FakeRefiner {
    calls: Mutex<Vec<(String, String)>>,
    reply: Result<String, String>,
}

impl crate::rt::voice::stt_refine::SttRefiner for FakeRefiner {
    fn refine<'a>(
        &'a self,
        text: &'a str,
        language: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((text.to_string(), language.to_string()));
            self.reply.clone().map_err(|error| anyhow::anyhow!(error))
        })
    }
}

/// v1 session.py 1050-1067: with `stt_refine_enabled` and no streaming, the refined text
/// is what the anima gets; a refine failure keeps the raw text.
async fn refined_message(enabled: bool, reply: Result<String, String>) -> (String, usize) {
    let refiner = Arc::new(FakeRefiner {
        calls: Mutex::new(Vec::new()),
        reply,
    });
    let chat_calls = Arc::new(ChatCalls::default());
    let chat = scripted_chat(
        chat_calls.clone(),
        vec![],
        json!({"cycle_result": {"emotion": "neutral"}}),
    );
    let voice_config = VoiceConfig {
        stt_refine_enabled: enabled,
        ..VoiceConfig::default()
    };
    let params = VoiceSessionParams::new(
        "test-anima".to_string(),
        Arc::new(RecordingTransport::default()),
        Arc::new(ScriptedStt::new(false, vec![transcript("こんにちは")])),
        Arc::new(FakeTts::new(false, false)),
        chat,
        PathBuf::from("/nonexistent-animas-dir"),
        voice_config,
        "web",
        "human",
        None,
        None,
    )
    .with_stt_refiner(Some(refiner.clone()));
    let session = VoiceSession::new(params);
    session
        .handle_audio_chunk(speech_pcm(20_000))
        .await
        .unwrap();
    session.handle_speech_end().await.unwrap();
    let calls = chat_calls.calls();
    assert_eq!(calls.len(), 1);
    let refine_calls = refiner.calls.lock().unwrap().clone();
    if enabled {
        assert_eq!(
            refine_calls,
            vec![("こんにちは".to_string(), "ja".to_string())]
        );
    }
    (
        calls[0].2["message"].as_str().unwrap().to_string(),
        refine_calls.len(),
    )
}

#[tokio::test]
async fn stt_refine_replaces_the_transcript_and_keeps_raw_on_failure() {
    let (message, called) = refined_message(true, Ok("こんばんは".to_string())).await;
    assert!(message.starts_with("こんばんは"), "{message}");
    assert_eq!(called, 1);

    let (message, called) = refined_message(true, Err("ollama down".to_string())).await;
    assert!(message.starts_with("こんにちは"), "{message}");
    assert_eq!(called, 1);

    let (message, called) = refined_message(false, Ok("こんばんは".to_string())).await;
    assert!(message.starts_with("こんにちは"), "{message}");
    assert_eq!(called, 0);
}
