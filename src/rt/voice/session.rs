//! v1 `core/voice/session.py` `VoiceSession` (VO3a-1 outline, VO3a-2 audio/STT/speech end).
//!
//! The WebSocket route and the phone channel both build a session from
//! [`VoiceSessionParams`], mirroring v1 `core/voice/session_factory.py`.
//! Respond/TTS internals are VO3a-3, probe/interrupt/close are VO3a-4,
//! meetings are VO3b and the front lane is VO3c.
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::{Duration, Instant};

use crate::rt::config::{HumanNotificationConfig, VoiceConfig};
use crate::rt::phone::speech::{
    TtsConfig, load_per_anima_voice, load_per_anima_voice_front, prepare_speech,
};
use crate::rt::voice::emotion_style::{PHONE, WEB, emotion_style_for, reads_latin};
use crate::rt::voice::front_conversation::{
    FrontCallback, FrontConversation, FrontConversationOptions,
};
use crate::rt::voice::sentence_splitter::{StreamingSentenceSplitter, split_sentences};
use crate::rt::voice::stt::{Decoder, PCM16_SAMPLE_RATE, StreamingTranscriber, Transcript};
use crate::rt::voice::tts::TtsProvider;
use crate::web_chat::{ChatBackend, IpcItem};

pub const PCM16_BYTES_PER_SAMPLE: usize = 2;
pub const MIN_SPEECH_SEC: f64 = 0.35;
pub const MIN_SPEECH_BYTES: usize =
    (MIN_SPEECH_SEC * PCM16_SAMPLE_RATE as f64 * PCM16_BYTES_PER_SAMPLE as f64) as usize;
pub const SILENCE_RMS_THRESHOLD: f64 = 0.008;
pub const MAX_AUDIO_BUFFER_BYTES: usize = 60 * 16_000 * 2;
pub const TTS_QUEUE_MAXSIZE: usize = 8;
pub const WHOLE_REPLY_FALLBACK_CHARS: usize = 300;
pub const PROBE_TIMEOUT_SEC: f64 = 1.5;
pub const CARRY_TRANSCRIPT_TTL_SEC: f64 = 10.0;
pub const ECHO_SIMILARITY_THRESHOLD: f64 = 0.5;
pub const PROBE_MIN_CHARS: usize = 3;
pub const SILENT_REPLY: &str = "[silent]";

/// v1 `VoiceSTT` as the session uses it (`transcribe_buffer`, `supports_streaming`).
pub trait VoiceStt: Send + Sync {
    fn supports_streaming(&self) -> bool;
    fn transcribe_buffer(
        &self,
        pcm16: Vec<u8>,
        initial_prompt: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<Transcript>>;
}

impl VoiceStt for crate::rt::voice::stt::LocalWhisper {
    fn supports_streaming(&self) -> bool {
        true
    }

    fn transcribe_buffer(
        &self,
        pcm16: Vec<u8>,
        initial_prompt: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<Transcript>> {
        Box::pin(async move {
            let prompt = initial_prompt.unwrap_or_default();
            self.decode_with_prompt(&pcm16, PCM16_SAMPLE_RATE, None, &prompt)
                .await
        })
    }
}

impl VoiceStt for crate::rt::voice::stt::ElevenLabsStt {
    fn supports_streaming(&self) -> bool {
        false
    }

    fn transcribe_buffer(
        &self,
        pcm16: Vec<u8>,
        initial_prompt: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<Transcript>> {
        let _ = initial_prompt;
        Box::pin(async move { self.transcribe_buffer(&pcm16).await.map_err(Into::into) })
    }
}

/// v1 `core/voice/transport.py` `VoiceTransport`.
pub trait VoiceTransport: Send + Sync {
    fn send_event(&self, event: serde_json::Value) -> BoxFuture<'_, anyhow::Result<()>>;
    fn send_audio(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>>;
}

/// What the `/ws/voice` route calls on a session (v1 `server/routes/voice.py` 252-304).
pub trait VoiceSessionApi: Send + Sync {
    fn handle_audio_chunk(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_speech_end(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_interrupt(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_barge_probe(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_discard_audio(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn speak_text(&self, text: String) -> BoxFuture<'_, anyhow::Result<()>>;
    fn greet_and_speak(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    // VO3b: meeting pages
    fn enable_meeting_screen(&self, _board: bool) {}
    /// VO3b: whether this session's `close()` releases/ends its attached meeting.
    fn close_handles_meeting(&self) -> bool {
        false
    }
    fn handle_page_answer(&self, data: serde_json::Value) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_meeting_left(&self) -> BoxFuture<'_, anyhow::Result<()>>;
    fn handle_meeting_participants(
        &self,
        data: serde_json::Value,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>>;
}

/// Parameters for constructing a session (v1 `core/voice/session_factory.py`).
pub struct VoiceSessionParams {
    pub anima_name: String,
    pub transport: Arc<dyn VoiceTransport>,
    pub stt: Arc<dyn VoiceStt>,
    pub tts: Arc<dyn TtsProvider>,
    pub chat: ChatBackend,
    pub animas_dir: PathBuf,
    pub voice_config: VoiceConfig,
    pub channel: String,
    pub from_person: String,
    pub thread_id: Option<String>,
    pub tts_config: TtsConfig,
    pub front_model: Option<String>,
    pub front_api_base: Option<String>,
    pub proactive_enabled: Option<bool>,
    pub human_notification_config: Option<HumanNotificationConfig>,
    pub report_delegations_on_close: Option<bool>,
    pub delegation_report_wait_sec: f64,
    pub notification_env: BTreeMap<String, String>,
    /// v1 `refine_with_llm` for `voice_config.stt_refine_enabled` (set with `with_stt_refiner`).
    pub stt_refiner: Option<Arc<dyn crate::rt::voice::stt_refine::SttRefiner>>,
    /// v1 meeting mode (`meeting`): wrap the transport and force meeting handling.
    pub meeting: Option<Arc<crate::rt::voice::meeting::VoiceMeeting>>,
}

impl VoiceSessionParams {
    /// The STT refiner the server owns (`VoiceState::stt_refiner`); `None` keeps the raw text.
    pub fn with_stt_refiner(
        mut self,
        refiner: Option<Arc<dyn crate::rt::voice::stt_refine::SttRefiner>>,
    ) -> Self {
        self.stt_refiner = refiner;
        self
    }

    /// Resolve per-Anima TTS / front settings like v1 `build_voice_session`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        anima_name: String,
        transport: Arc<dyn VoiceTransport>,
        stt: Arc<dyn VoiceStt>,
        tts: Arc<dyn TtsProvider>,
        chat: ChatBackend,
        animas_dir: PathBuf,
        voice_config: VoiceConfig,
        channel: &str,
        from_person: &str,
        thread_id: Option<String>,
        proactive_enabled: Option<bool>,
    ) -> Self {
        let tts_config = load_per_anima_voice(&animas_dir, &anima_name, &voice_config);
        let (front_model, front_api_base) =
            load_per_anima_voice_front(&animas_dir, &anima_name, &voice_config);
        Self {
            anima_name,
            transport,
            stt,
            tts,
            chat,
            animas_dir,
            voice_config,
            channel: channel.to_owned(),
            from_person: from_person.to_owned(),
            thread_id,
            tts_config,
            front_model,
            front_api_base,
            proactive_enabled,
            human_notification_config: None,
            report_delegations_on_close: None,
            delegation_report_wait_sec: 30.0 * 60.0,
            notification_env: BTreeMap::new(),
            stt_refiner: None,
            meeting: None,
        }
    }

    /// Attach the v1 `meeting` session (VO3b); accepts either the meeting or `None`.
    pub fn with_meeting<M: Into<Option<Arc<crate::rt::voice::meeting::VoiceMeeting>>>>(
        mut self,
        meeting: M,
    ) -> Self {
        self.meeting = meeting.into();
        self
    }

    /// Set the v1 close-time delegation notification settings.
    pub fn with_human_notification(
        mut self,
        config: HumanNotificationConfig,
        env: BTreeMap<String, String>,
    ) -> Self {
        self.human_notification_config = Some(config);
        self.notification_env = env;
        self
    }

    /// Override the v1 `report_delegations_on_close` default.
    pub fn with_report_delegations_on_close(mut self, report: bool) -> Self {
        self.report_delegations_on_close = Some(report);
        self
    }
}

static MONOTONIC_BASE: LazyLock<Instant> = LazyLock::new(Instant::now);

pub(super) fn monotonic_secs() -> f64 {
    MONOTONIC_BASE.elapsed().as_secs_f64()
}

/// The v1 data dir is the parent of `animas_dir`; keep a directly supplied dir usable too.
pub(super) fn data_dir_from_animas_dir(animas_dir: &Path) -> PathBuf {
    if animas_dir.file_name().is_some_and(|name| name == "animas") {
        animas_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| animas_dir.to_path_buf())
    } else {
        animas_dir.to_path_buf()
    }
}

/// v1 `_VoiceTurnTiming` (session.py 113-126): timing and text for one turn.
#[allow(dead_code)] // fields read across VO3a-3/VO3c
pub struct VoiceTurnTiming {
    pub speech_end_at: f64,
    pub transcript: String,
    pub stt_confirmed_at: Option<f64>,
    pub first_token_at: Option<f64>,
    pub first_audio_at: Option<f64>,
    pub reply_chars: usize,
    pub ask_anima_called: bool,
    pub delegation_counter_at_start: usize,
    pub filler: String,
}

impl VoiceTurnTiming {
    pub fn new(speech_end_at: f64) -> Self {
        Self {
            speech_end_at,
            transcript: String::new(),
            stt_confirmed_at: None,
            first_token_at: None,
            first_audio_at: None,
            reply_chars: 0,
            ask_anima_called: false,
            delegation_counter_at_start: 0,
            filler: String::new(),
        }
    }
}

/// v1 `_elapsed_seconds`: `"n/a"` unless both endpoints exist.
pub fn elapsed_seconds(start: Option<f64>, end: Option<f64>) -> String {
    match (start, end) {
        (Some(start), Some(end)) => format!("{:.3}", (end - start).max(0.0)),
        _ => "n/a".to_string(),
    }
}

/// v1 `_log_voice_turn` line; kept as a pure formatter so tests can pin its fields.
pub fn voice_turn_log_line(turn: &VoiceTurnTiming, anima_name: &str, channel: &str) -> String {
    let transcript: String = turn.transcript.chars().take(60).collect();
    let transcript_json = serde_json::to_string(&transcript).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "voice_turn anima={anima_name} channel={channel} transcript={transcript_json} \
         speech_end_to_stt_sec={} stt_to_first_token_sec={} first_token_to_audio_sec={} \
         reply_chars={} ask_anima={}",
        elapsed_seconds(Some(turn.speech_end_at), turn.stt_confirmed_at),
        elapsed_seconds(turn.stt_confirmed_at, turn.first_token_at),
        elapsed_seconds(turn.first_token_at, turn.first_audio_at),
        turn.reply_chars,
        if turn.ask_anima_called {
            "true"
        } else {
            "false"
        },
    )
}

fn filler_separators(character: char) -> bool {
    matches!(
        character,
        '、' | ',' | '。' | '.' | '!' | '！' | '?' | '？' | ' '
    )
}

/// v1 `_without_repeated_filler`: drop the turn's filler prefix (and its separators) from `text`.
pub fn without_repeated_filler(text: &str, filler: &str) -> String {
    let core = filler.trim().trim_end_matches(filler_separators);
    let stripped = text.trim_start();
    if !stripped.starts_with(core) {
        return text.to_string();
    }
    let rest = stripped[core.len()..].trim_start_matches(filler_separators);
    if rest.is_empty() {
        text.to_string()
    } else {
        rest.to_string()
    }
}

/// v1 `_wav_seconds`: duration of a complete WAV blob, or `None` if unparseable.
pub fn wav_seconds(data: &[u8]) -> Option<f64> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    let mut rate: Option<u32> = None;
    let mut channels: Option<u16> = None;
    let mut sample_width: Option<u16> = None;
    while offset + 8 <= data.len() {
        let id = &data[offset..offset + 4];
        let size = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().ok()?) as usize;
        let body_start = offset + 8;
        let body_end = body_start.checked_add(size)?;
        if body_end > data.len() {
            return None;
        }
        match id {
            b"fmt " => {
                if size < 16 {
                    return None;
                }
                let fmt = &data[body_start..body_end];
                channels = Some(u16::from_le_bytes(fmt[2..4].try_into().ok()?));
                rate = Some(u32::from_le_bytes(fmt[4..8].try_into().ok()?));
                let bits = u16::from_le_bytes(fmt[14..16].try_into().ok()?);
                sample_width = Some(bits / 8);
            }
            b"data" => {
                let rate = rate?;
                let channels = channels? as usize;
                let sample_width = sample_width? as usize;
                if rate == 0 || channels == 0 || sample_width == 0 {
                    return None;
                }
                let frame_bytes = channels.checked_mul(sample_width)?;
                let frames = size / frame_bytes;
                return Some(frames as f64 / rate as f64);
            }
            _ => {}
        }
        offset = body_end + (size & 1);
    }
    None
}

/// v1 `_normalized_rms_from_pcm16`: normalized RMS of 16-bit mono PCM.
pub fn normalized_rms_from_pcm16(audio_data: &[u8]) -> f64 {
    if audio_data.len() < PCM16_BYTES_PER_SAMPLE {
        return 0.0;
    }
    let sample_count = audio_data.len() / PCM16_BYTES_PER_SAMPLE;
    let step = if sample_count > 64_000 { 4 } else { 1 };
    let mut sum_sq = 0.0_f64;
    let mut count = 0usize;
    for i in (0..sample_count).step_by(step) {
        let start = i * 2;
        let value = i16::from_le_bytes([audio_data[start], audio_data[start + 1]]) as f64 / 32768.0;
        sum_sq += value * value;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    (sum_sq / count as f64).sqrt()
}

fn is_probe_mark(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F
        | 0x0483..=0x0489
        | 0x0591..=0x05BD
        | 0x0610..=0x061A
        | 0x064B..=0x065F
        | 0x0670
        | 0x06D6..=0x06DC
        | 0x0900..=0x0903
        | 0x093A..=0x094F
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF
        | 0x302A..=0x302F
        | 0x3099..=0x309A
        | 0xFE20..=0xFE2F)
}

/// v1 `_normalize_probe_text`: NFKC + casefold, keeping letters, marks and numbers.
pub fn normalize_probe_text(text: &str) -> String {
    let normalized = icu_normalizer::ComposingNormalizer::new_nfkc().normalize(text);
    let folded = normalized.to_lowercase().replace('ß', "ss");
    folded
        .chars()
        .filter(|c| c.is_alphanumeric() || is_probe_mark(*c))
        .collect()
}

fn probe_units(chars: &[char]) -> HashSet<String> {
    if chars.len() <= 2 {
        chars.iter().map(|c| c.to_string()).collect()
    } else {
        chars
            .windows(2)
            .map(|pair| pair.iter().collect::<String>())
            .collect()
    }
}

/// v1 `_is_self_echo`: whether *text* is substantially contained in recent TTS.
pub fn is_self_echo(text: &str, recent: &[String]) -> bool {
    let candidate = normalize_probe_text(text);
    let reference = normalize_probe_text(&recent.concat());
    if candidate.is_empty() || reference.is_empty() {
        return false;
    }
    let candidate_chars: Vec<char> = candidate.chars().collect();
    let reference_chars: Vec<char> = reference.chars().collect();
    let candidate_units = probe_units(&candidate_chars);
    // The short-candidate path compares characters, otherwise bigrams.
    let reference_units = if candidate_chars.len() <= 2 {
        reference_chars
            .iter()
            .map(|c| c.to_string())
            .collect::<HashSet<String>>()
    } else {
        reference_chars
            .windows(2)
            .map(|pair| pair.iter().collect())
            .collect::<HashSet<String>>()
    };
    if candidate_units.is_empty() {
        return false;
    }
    let hits = candidate_units
        .iter()
        .filter(|unit| reference_units.contains(*unit))
        .count();
    let containment = hits as f64 / candidate_units.len() as f64;
    containment >= ECHO_SIMILARITY_THRESHOLD
}

/// v1 `_SilenceGate`: holds back the start of a meeting reply until it is clear
/// whether it is `SILENT_REPLY`.
#[derive(Debug)]
pub struct SilenceGate {
    marker: String,
    held: String,
    decided: bool,
    pub silent: bool,
}

impl SilenceGate {
    pub fn new(marker: &str) -> Self {
        Self {
            marker: marker.to_lowercase(),
            held: String::new(),
            decided: false,
            silent: false,
        }
    }

    /// The text to pass on now: `""` while undecided, and for good once silent.
    pub fn feed(&mut self, delta: &str) -> String {
        if self.silent {
            return String::new();
        }
        if self.decided {
            return delta.to_string();
        }
        self.held.push_str(delta);
        let head = self
            .held
            .trim_start()
            .trim_start_matches('`')
            .to_lowercase();
        if head.starts_with(&self.marker) {
            self.decided = true;
            self.silent = true;
            self.held.clear();
            return String::new();
        }
        if self.marker.starts_with(&head) {
            return String::new();
        }
        self.decided = true;
        std::mem::take(&mut self.held)
    }

    /// The reply has ended: what is still held back.
    pub fn flush(&mut self) -> String {
        self.decided = true;
        let held = std::mem::take(&mut self.held);
        if self.silent { String::new() } else { held }
    }
}

/// Adapter from the session's `VoiceStt` to `StreamingTranscriber`'s `Decoder`.
pub(super) struct SessionSttDecoder {
    stt: Arc<dyn VoiceStt>,
}

impl Decoder for SessionSttDecoder {
    async fn decode(
        &self,
        pcm16: &[u8],
        _sample_rate: u32,
        _language: Option<&str>,
    ) -> anyhow::Result<Transcript> {
        self.stt.transcribe_buffer(pcm16.to_vec(), None).await
    }

    async fn decode_with_prompt(
        &self,
        pcm16: &[u8],
        _sample_rate: u32,
        _language: Option<&str>,
        initial_prompt: &str,
    ) -> anyhow::Result<Transcript> {
        let prompt = (!initial_prompt.is_empty()).then(|| initial_prompt.to_string());
        self.stt.transcribe_buffer(pcm16.to_vec(), prompt).await
    }
}

/// Messages for the single per-session TTS consumer.
enum TtsMsg {
    Text(String),
    /// Barrier for `_drain_tts_queue` (`queue.join()` in v1): ack after prior items ran.
    Drain(tokio::sync::oneshot::Sender<()>),
}

pub(super) struct TtsQueue {
    tx: tokio::sync::mpsc::Sender<TtsMsg>,
    rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<TtsMsg>>>,
    notify: Arc<tokio::sync::Notify>,
}

/// Session state behind a tokio mutex so `handle_speech_end` can run as a task
/// while audio chunks keep arriving.
#[allow(dead_code)] // VO3a-3/4/VO3b/VO3c fields
pub(super) struct SessionState {
    // v1 266-452 fields needed by VO3a-2..4
    pub(super) audio_buffer: Vec<u8>,
    pub(super) streamer: StreamingTranscriber<SessionSttDecoder>,
    pub(super) streaming_enabled: bool,
    pub(super) streaming_busy: bool,
    pub(super) finalizing: bool,
    pub(super) tts_playing: bool,
    pub(super) interrupted: bool,
    pub(super) processing: bool,
    pub(super) recent_tts_text: VecDeque<String>,
    pub(super) probe_active: bool,
    pub(super) probe_started: f64,
    pub(super) probe_generation: u64,
    pub(super) probe_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) probe_followup_pending: bool,
    pub(super) probe_speech_end_at: Option<f64>,
    pub(super) deferred_speech_end: bool,
    pub(super) carry_transcript: String,
    pub(super) carry_at: f64,
    pub(super) last_turn_text: String,
    pub(super) last_turn_at: f64,
    pub(super) tts_available: Option<bool>,
    pub(super) splitter: StreamingSentenceSplitter,
    pub(super) consecutive_tts_failures: usize,
    pub(super) tts_queue: Option<TtsQueue>,
    pub(super) tts_worker: Option<tokio::task::JoinHandle<()>>,
    pub(super) playback_end_at: f64,
    pub(super) active_turn: Option<VoiceTurnTiming>,
    pub(super) reply_gate: Option<SilenceGate>,
    pub(super) respond_turn_active: bool,
    pub(super) response_done_sent: bool,
    pub(super) last_activity: f64,
    pub(super) closed: bool,
    pub(super) last_turn_log: Option<String>,
    // VO3b: meeting fields (`_meeting`, queue, worker, pending, page waiters...)
    pub(super) meeting_queue: VecDeque<crate::rt::voice::session_meeting::MeetingUtterance>,
    pub(super) meeting_notify: Arc<tokio::sync::Notify>,
    pub(super) meeting_worker: Option<tokio::task::JoinHandle<()>>,
    pub(super) meeting_reply_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) meeting_pending_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) meeting_leave_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) meeting_pending: Vec<(String, String)>,
    pub(super) meeting_screen: bool,
    pub(super) page_waiters: HashMap<i64, tokio::sync::oneshot::Sender<Value>>,
    pub(super) page_seq: i64,
    pub(super) page_ask: Option<crate::rt::voice::meeting::PageAsk>,
    // VO3c: front-lane / proactive / delegation fields
    pub(super) proactive_count: usize,
    pub(super) monologue_log: VecDeque<String>,
    pub(super) proactive_delay: f64,
    pub(super) answered: Vec<String>,
}

pub(super) const IDLE_TICK_SEC: f64 = 5.0;
pub(super) const MONOLOGUE_MAX_TOKENS: i64 = 160;
pub(super) const MONOLOGUE_TEMPERATURE: f64 = 0.9;
pub(super) const MONOLOGUE_LOG_MAX: usize = 5;

#[derive(Default)]
pub(super) struct FrontSignals {
    pub delegation_requested: AtomicBool,
}

#[derive(Default)]
pub(super) struct FrontTasks {
    pub idle_watcher: Option<tokio::task::JoinHandle<()>>,
    pub delegation_watcher: Option<tokio::task::JoinHandle<()>>,
    pub filler_cache_task: Option<tokio::task::JoinHandle<()>>,
    pub delegation_report_task: Option<tokio::task::JoinHandle<()>>,
    pub front_closed: bool,
}

/// v1 `core/voice/session.py` `VoiceSession`.
#[derive(Clone)]
pub struct VoiceSession {
    pub(super) params: Arc<VoiceSessionParams>,
    pub(super) state: Arc<tokio::sync::Mutex<SessionState>>,
    pub(super) front_conversation: FrontConversation,
    pub(super) proactive_enabled: bool,
    pub(super) proactive_lead_sec: f64,
    pub(super) report_delegations_on_close: bool,
    pub(super) delegation_report_wait_sec: f64,
    pub(super) voice_filler_phrases: Arc<Vec<String>>,
    pub(super) front_signals: Arc<FrontSignals>,
    pub(super) front_tasks: Arc<StdMutex<FrontTasks>>,
}

impl VoiceSession {
    pub fn new(mut params: VoiceSessionParams) -> Self {
        let streamer = StreamingTranscriber::new(SessionSttDecoder {
            stt: params.stt.clone(),
        });
        let streaming_enabled = params.stt.supports_streaming();
        if let Some(meeting) = params.meeting.clone() {
            params.transport = Arc::new(crate::rt::voice::session_meeting::MeetingTranscriptTap {
                inner: params.transport,
                meeting,
                parts: StdMutex::new(Vec::new()),
            });
        }
        let params = Arc::new(params);
        let state = Arc::new(tokio::sync::Mutex::new(SessionState {
            audio_buffer: Vec::new(),
            streamer,
            streaming_enabled,
            streaming_busy: false,
            finalizing: false,
            tts_playing: false,
            interrupted: false,
            processing: false,
            recent_tts_text: VecDeque::new(),
            probe_active: false,
            probe_started: 0.0,
            probe_generation: 0,
            probe_task: None,
            probe_followup_pending: false,
            probe_speech_end_at: None,
            deferred_speech_end: false,
            carry_transcript: String::new(),
            carry_at: 0.0,
            last_turn_text: String::new(),
            last_turn_at: 0.0,
            tts_available: None,
            splitter: StreamingSentenceSplitter::new(),
            consecutive_tts_failures: 0,
            tts_queue: None,
            tts_worker: None,
            playback_end_at: 0.0,
            active_turn: None,
            reply_gate: None,
            respond_turn_active: false,
            response_done_sent: false,
            last_activity: monotonic_secs(),
            closed: false,
            last_turn_log: None,
            meeting_queue: VecDeque::new(),
            meeting_notify: Arc::new(tokio::sync::Notify::new()),
            meeting_worker: None,
            meeting_reply_task: None,
            meeting_pending_task: None,
            meeting_leave_task: None,
            meeting_pending: Vec::new(),
            meeting_screen: false,
            page_waiters: HashMap::new(),
            page_seq: 0,
            page_ask: None,
            proactive_count: 0,
            monologue_log: VecDeque::new(),
            proactive_delay: params.voice_config.proactive_initial_delay_sec,
            answered: Vec::new(),
        }));

        let proactive_enabled = params.meeting.is_none()
            && params
                .proactive_enabled
                .unwrap_or(params.channel == "web" && params.voice_config.proactive_enabled);
        let report_delegations_on_close = params.report_delegations_on_close.unwrap_or(
            params.channel == "phone"
                || (params.channel == "web"
                    && params.voice_config.notify_delegations_on_web_disconnect),
        );
        let delegation_report_wait_sec = params.delegation_report_wait_sec.clamp(0.0, 30.0 * 60.0);
        let front_model = params
            .front_model
            .clone()
            .filter(|model| !model.is_empty())
            .or_else(|| {
                params
                    .voice_config
                    .front_model
                    .clone()
                    .filter(|m| !m.is_empty())
            });
        let front_api_base = params
            .front_api_base
            .clone()
            .filter(|base| !base.is_empty())
            .or_else(|| {
                params
                    .voice_config
                    .front_api_base
                    .clone()
                    .filter(|b| !b.is_empty())
            });

        let front_signals = Arc::new(FrontSignals::default());
        let signals_for_delegation = front_signals.clone();
        let on_delegation: FrontCallback = Arc::new(move || {
            signals_for_delegation
                .delegation_requested
                .store(true, Ordering::SeqCst);
        });
        let state_for_ask = state.clone();
        let on_ask_anima: FrontCallback = Arc::new(move || {
            let mark = |state: &mut SessionState| {
                if let Some(turn) = state.active_turn.as_mut() {
                    turn.ask_anima_called = true;
                }
            };
            if let Ok(mut guard) = state_for_ask.try_lock() {
                mark(&mut guard);
                return;
            }
            let state = state_for_ask.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut guard = state.lock().await;
                    mark(&mut guard);
                });
            }
        });

        let channel = if params.channel == "phone" {
            PHONE
        } else {
            WEB
        };
        let mut options = FrontConversationOptions::new(
            params.anima_name.clone(),
            params.chat.clone(),
            Some(params.animas_dir.clone()),
        );
        options.front_model = front_model;
        options.front_api_base = front_api_base;
        options.thread_id = params.thread_id.clone();
        options.channel = channel;
        options.emotion_style = emotion_style_for(Some(&params.tts_config.provider));
        options.latin_ok = reads_latin(Some(&params.tts_config.provider));
        options.on_delegation = Some(on_delegation);
        options.on_ask_anima = Some(on_ask_anima);
        let front_conversation = FrontConversation::new(options);

        let voice_filler_phrases = if let Some(meeting) = params.meeting.as_ref() {
            if meeting.settings.ack.is_empty() {
                Vec::new()
            } else {
                vec![meeting.settings.ack.clone()]
            }
        } else if params.channel == "phone" && params.tts.prefers_whole_reply() {
            vec![
                crate::rt::assets::t("phone.voice_filler_1", &[]),
                crate::rt::assets::t("phone.voice_filler_2", &[]),
                crate::rt::assets::t("phone.voice_filler_3", &[]),
            ]
        } else {
            Vec::new()
        };

        let session = Self {
            params: Arc::clone(&params),
            state,
            front_conversation,
            proactive_enabled,
            proactive_lead_sec: params.voice_config.proactive_lead_sec,
            report_delegations_on_close,
            delegation_report_wait_sec,
            voice_filler_phrases: Arc::new(voice_filler_phrases),
            front_signals,
            front_tasks: Arc::new(StdMutex::new(FrontTasks::default())),
        };
        let delegation_session = session.clone();
        session
            .front_conversation
            .set_on_delegation(Some(Arc::new(move || {
                delegation_session
                    .front_signals
                    .delegation_requested
                    .store(true, Ordering::SeqCst);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let session = delegation_session.clone();
                    handle.spawn(async move {
                        session.ensure_delegation_watcher().await;
                    });
                }
            })));
        session.start_voice_filler_cache_task();
        session
    }

    /// Text recorded by the VO3a-3 respond path (tests inspect this).
    pub(crate) async fn answered_texts(&self) -> Vec<String> {
        self.state.lock().await.answered.clone()
    }

    pub(crate) async fn last_turn_log(&self) -> Option<String> {
        self.state.lock().await.last_turn_log.clone()
    }

    async fn maybe_start_streaming_stt(&self, state: &mut SessionState) -> anyhow::Result<()> {
        if state.streaming_busy || state.finalizing || (state.processing && !state.probe_active) {
            return Ok(());
        }
        if !state.streamer.ready() {
            return Ok(());
        }
        state.streaming_busy = true;
        loop {
            if state.finalizing || (state.processing && !state.probe_active) {
                break;
            }
            let committed = match state.streamer.run_decode().await {
                Ok(committed) => committed,
                Err(error) => {
                    eprintln!(
                        "Streaming STT task error ({}): {error}",
                        self.params.anima_name
                    );
                    break;
                }
            };
            if let Some(text) = committed
                && !text.is_empty()
            {
                if state.probe_active {
                    judge_probe_in(
                        state,
                        &text,
                        false,
                        &self.params.transport,
                        &self.params.anima_name,
                        &self.params.channel,
                    )
                    .await?;
                } else {
                    self.params
                        .transport
                        .send_event(json!({"type": "transcript_partial", "text": text}))
                        .await?;
                }
            }
            if !state.streamer.ready() {
                break;
            }
        }
        state.streaming_busy = false;
        Ok(())
    }

    async fn speech_end_impl(&self, from_person: Option<String>) -> anyhow::Result<()> {
        let from_person = from_person.unwrap_or_else(|| self.params.from_person.clone());
        let speech_end_at = monotonic_secs();
        let mut state = self.state.lock().await;
        if state.probe_active {
            state.probe_speech_end_at = Some(speech_end_at);
            drop(state);
            self.finish_probe().await?;
            let mut state = self.state.lock().await;
            if !state.probe_followup_pending {
                state.probe_speech_end_at = None;
            }
            return Ok(());
        }
        // VO3b: meeting branch queues the utterance and returns.
        if self.params.meeting.is_some() {
            self.queue_meeting_utterance_locked(&mut state, &from_person);
            return Ok(());
        }
        if state.probe_followup_pending {
            let deadline = monotonic_secs() + 2.0;
            while state.processing && monotonic_secs() < deadline {
                drop(state);
                tokio::time::sleep(Duration::from_millis(20)).await;
                state = self.state.lock().await;
            }
            if state.processing {
                if self.params.channel == "phone" {
                    state.deferred_speech_end = true;
                }
                return Ok(());
            }
            state.probe_followup_pending = false;
            // The previous turn may have reset the rolling decoder after the probe.
            state.streamer.reset();
        }
        if state.processing {
            state.probe_speech_end_at = None;
            if self.params.channel == "phone" {
                state.deferred_speech_end = true;
                let current = state.active_turn.as_ref();
                let reply_audible = current.is_some_and(|turn| turn.first_audio_at.is_some());
                let loud = !state.audio_buffer.is_empty()
                    && normalized_rms_from_pcm16(&state.audio_buffer) >= SILENCE_RMS_THRESHOLD;
                let abandon = current.is_some() && !state.interrupted && (!reply_audible || loud);
                if abandon {
                    state.interrupted = true;
                    clear_tts_queue_in(&state).await;
                    if reply_audible {
                        self.params
                            .transport
                            .send_event(json!({"type": "barge_verdict", "interrupt": true}))
                            .await?;
                    }
                }
            }
            return Ok(());
        }
        // VO3c: reset proactive count / monologue log / delay.
        state.proactive_count = 0;
        state.monologue_log.clear();
        state.proactive_delay = self.params.voice_config.proactive_initial_delay_sec;
        if self.params.channel == "phone" {
            drop(state);
            self.cut_off_playing_reply().await?;
            state = self.state.lock().await;
        }
        let probe_end = state.probe_speech_end_at.take();
        let mut turn = VoiceTurnTiming::new(probe_end.unwrap_or(speech_end_at));
        // VO3c: turn.delegation_counter_at_start = front_conversation counter.
        turn.delegation_counter_at_start =
            self.front_conversation.delegation_job_counter() as usize;
        state.active_turn = Some(turn);
        state.processing = true;
        drop(state);

        let result = self.do_speech_end(&from_person).await;

        let mut state = self.state.lock().await;
        state.processing = false;
        state.finalizing = false;
        state.streamer.reset();
        state.last_activity = monotonic_secs();
        let log_line = state
            .active_turn
            .as_ref()
            .filter(|turn| turn.stt_confirmed_at.is_some())
            .map(|turn| voice_turn_log_line(turn, &self.params.anima_name, &self.params.channel));
        if let Some(line) = log_line {
            eprintln!("{line}");
            state.last_turn_log = Some(line);
        }
        state.active_turn = None;
        let deferred = state.deferred_speech_end && !state.closed;
        if deferred {
            state.deferred_speech_end = false;
        }
        drop(state);
        result?;
        if deferred {
            return Box::pin(self.speech_end_impl(Some(from_person))).await;
        }
        Ok(())
    }

    async fn do_speech_end(&self, from_person: &str) -> anyhow::Result<()> {
        {
            let mut state = self.state.lock().await;
            state.recent_tts_text.clear();
        }
        let audio_data = {
            let mut state = self.state.lock().await;
            std::mem::take(&mut state.audio_buffer)
        };
        if audio_data.is_empty() {
            return Ok(());
        }
        if audio_data.len() < MIN_SPEECH_BYTES {
            return Ok(());
        }
        let rms = normalized_rms_from_pcm16(&audio_data);
        if rms < SILENCE_RMS_THRESHOLD {
            return Ok(());
        }
        {
            let mut state = self.state.lock().await;
            state.finalizing = true;
        }

        // 1. STT
        let mut streaming_used = false;
        let result = {
            let state = self.state.lock().await;
            if state.streamer.has_content() && self.params.channel != "phone" {
                streaming_used = true;
                match state.streamer.finalize().await {
                    Ok(text) => {
                        let language = state
                            .streamer
                            .last_language()
                            .unwrap_or_else(|| "ja".to_string());
                        Ok((text.trim().to_string(), language))
                    }
                    Err(error) => Err(error),
                }
            } else {
                drop(state);
                let stt = self.params.stt.clone();
                match stt.transcribe_buffer(audio_data.clone(), None).await {
                    Ok(result) => Ok((
                        result.raw_text.trim().to_string(),
                        result
                            .language
                            .filter(|language| !language.is_empty())
                            .unwrap_or_else(|| "ja".to_string()),
                    )),
                    Err(error) => Err(error),
                }
            }
        };
        let (mut text, language) = match result {
            Ok(result) => result,
            Err(error) => {
                eprintln!("STT failed ({}): {error}", self.params.anima_name);
                self.params
                    .transport
                    .send_event(json!({
                        "type": "error",
                        "message": crate::rt::assets::t("voice.stt_failed", &[]),
                    }))
                    .await?;
                return Ok(());
            }
        };
        if text.is_empty() {
            return Ok(());
        }

        // 2. Optional LLM refine (v1 `stt_refine_enabled`; skipped on streaming).
        if !streaming_used && self.params.voice_config.stt_refine_enabled {
            let refined = match &self.params.stt_refiner {
                Some(refiner) => refiner.refine(&text, &language).await,
                None => Err(anyhow::anyhow!("no STT refiner")),
            };
            match refined {
                Ok(refined) => text = refined,
                Err(error) => eprintln!("STT refine failed, using raw: {error}"),
            }
        }

        if self.params.channel == "phone" {
            let mut state = self.state.lock().await;
            if !state.carry_transcript.is_empty() {
                if monotonic_secs() - state.carry_at <= CARRY_TRANSCRIPT_TTL_SEC {
                    text = format!("{} {}", state.carry_transcript, text);
                }
                state.carry_transcript.clear();
            }
        }
        self.respond_to_text(text, from_person).await
    }

    pub(super) async fn interrupted(&self) -> bool {
        self.state.lock().await.interrupted
    }

    /// v1 `_check_tts_health`: cache only a healthy verdict; on failure log and emit the
    /// `TTS unavailable` error event before the response turn starts.
    pub(super) async fn check_tts_health(&self) -> anyhow::Result<bool> {
        {
            let state = self.state.lock().await;
            if state.tts_available == Some(true) {
                return Ok(true);
            }
        }
        let ok = self.params.tts.health_check().await;
        self.state.lock().await.tts_available = Some(ok);
        if !ok {
            eprintln!(
                "TTS unavailable for {} (provider {})",
                self.params.anima_name, self.params.tts_config.provider
            );
            self.params
                .transport
                .send_event(json!({"type": "error", "message": "TTS unavailable"}))
                .await?;
        }
        Ok(ok)
    }

    #[allow(dead_code)] // VO3c: ask-Anima delegation invalidates the cache.
    pub async fn invalidate_tts_health(&self) {
        self.state.lock().await.tts_available = None;
    }

    /// v1 `_note_ask_anima_call` (used once the front lane delegates in VO3c).
    #[allow(dead_code)] // VO3c
    pub async fn note_ask_anima_call(&self) {
        if let Some(turn) = self.state.lock().await.active_turn.as_mut() {
            turn.ask_anima_called = true;
        }
    }

    /// Single full-agent `process_message` stream (v1 `FrontConversation.stream_full_agent` params).
    fn full_agent_stream(
        &self,
        text: &str,
        from_person: &str,
    ) -> tokio::sync::mpsc::Receiver<IpcItem> {
        // VO3c-2: replace with FrontConversation::stream_full_agent.
        self.front_conversation
            .stream_full_agent(text, from_person, None, None)
    }

    pub(super) async fn start_tts_worker(&self) {
        self.stop_tts_worker().await;
        let (tx, rx) = tokio::sync::mpsc::channel::<TtsMsg>(TTS_QUEUE_MAXSIZE);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let notify = Arc::new(tokio::sync::Notify::new());
        let state = self.state.clone();
        let transport = self.params.transport.clone();
        let tts = self.params.tts.clone();
        let tts_config = self.params.tts_config.clone();
        let anima_name = self.params.anima_name.clone();
        let worker = tokio::spawn(tts_consumer_loop(
            rx.clone(),
            notify.clone(),
            state,
            transport,
            tts,
            tts_config,
            anima_name,
        ));
        let mut state = self.state.lock().await;
        state.tts_queue = Some(TtsQueue { tx, rx, notify });
        state.tts_worker = Some(worker);
    }

    pub(super) async fn stop_tts_worker(&self) {
        let (queue, worker) = {
            let mut state = self.state.lock().await;
            (state.tts_queue.take(), state.tts_worker.take())
        };
        drop(queue);
        if let Some(worker) = worker {
            worker.abort();
            let _ = worker.await;
        }
    }

    pub(super) async fn enqueue_tts(&self, sentence: String) {
        if sentence.is_empty() {
            return;
        }
        let target = {
            let state = self.state.lock().await;
            if state.interrupted {
                return;
            }
            state
                .tts_queue
                .as_ref()
                .map(|queue| (queue.tx.clone(), queue.notify.clone()))
        };
        let Some((tx, notify)) = target else {
            return;
        };
        if tx.send(TtsMsg::Text(sentence)).await.is_ok() {
            notify.notify_one();
        }
    }

    pub(super) async fn enqueue_reply_tts(&self, text: &str) {
        if text.is_empty() || self.interrupted().await {
            return;
        }
        if self.params.tts.prefers_whole_reply()
            && text.chars().count() <= WHOLE_REPLY_FALLBACK_CHARS
        {
            self.enqueue_tts(text.to_string()).await;
            return;
        }
        for sentence in split_sentences(text) {
            if self.interrupted().await {
                break;
            }
            self.enqueue_tts(sentence).await;
        }
    }

    /// v1 `_drain_tts_queue`: wait until every already-enqueued sentence was synthesized.
    pub(super) async fn drain_tts_queue(&self) {
        let target = {
            let state = self.state.lock().await;
            state
                .tts_queue
                .as_ref()
                .map(|queue| (queue.tx.clone(), queue.notify.clone()))
        };
        let Some((tx, notify)) = target else {
            return;
        };
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if tx.send(TtsMsg::Drain(ack_tx)).await.is_ok() {
            notify.notify_one();
            let _ = ack_rx.await;
        }
    }

    pub(super) async fn clear_tts_queue(&self) {
        let state = self.state.lock().await;
        clear_tts_queue_in(&state).await;
    }

    pub(super) async fn emit_text_delta(
        &self,
        delta: &str,
        tts_ok: bool,
    ) -> anyhow::Result<String> {
        let delta = {
            let mut state = self.state.lock().await;
            let mut delta = delta.to_string();
            if let Some(gate) = state.reply_gate.as_mut() {
                delta = gate.feed(&delta);
            }
            if delta.is_empty() {
                return Ok(String::new());
            }
            if let Some(turn) = state.active_turn.as_mut() {
                if turn.first_token_at.is_none() {
                    turn.first_token_at = Some(monotonic_secs());
                }
                turn.reply_chars += delta.chars().count();
            }
            delta
        };
        self.params
            .transport
            .send_event(json!({"type": "response_text", "text": delta, "done": false}))
            .await?;
        if tts_ok && !self.params.tts.prefers_whole_reply() {
            let sentences = {
                let mut state = self.state.lock().await;
                state.splitter.feed(&delta)
            };
            for sentence in sentences {
                if self.interrupted().await {
                    break;
                }
                self.enqueue_tts(sentence).await;
            }
        }
        Ok(delta)
    }

    pub(super) async fn release_held_text(
        &self,
        tts_ok: bool,
        response_chunks: &mut Option<Vec<String>>,
    ) -> anyhow::Result<()> {
        let held = {
            let mut state = self.state.lock().await;
            state.reply_gate.as_mut().map(|gate| gate.flush())
        };
        if let Some(held) = held
            && !held.is_empty()
        {
            let sent = self.emit_text_delta(&held, tts_ok).await?;
            if !sent.is_empty()
                && let Some(chunks) = response_chunks.as_mut()
            {
                chunks.push(sent);
            }
        }
        Ok(())
    }

    pub(super) async fn finish_tts_and_response_done(&self, emotion: &str) -> anyhow::Result<()> {
        if !self.interrupted().await {
            self.drain_tts_queue().await;
        }
        self.params
            .transport
            .send_event(json!({"type": "emotion", "emotion": emotion}))
            .await?;
        self.params
            .transport
            .send_event(json!({"type": "response_done", "emotion": emotion}))
            .await?;
        Ok(())
    }

    pub(super) async fn handle_reply_end(
        &self,
        tts_ok: bool,
        prefers_whole: bool,
        response_chunks: &mut Option<Vec<String>>,
        emotion: &str,
    ) -> anyhow::Result<()> {
        self.release_held_text(tts_ok, response_chunks).await?;
        if tts_ok {
            if prefers_whole {
                self.state.lock().await.splitter.flush();
                let joined = response_chunks.take().unwrap_or_default().join("");
                self.enqueue_reply_tts(&joined).await;
            } else {
                let remaining = self.state.lock().await.splitter.flush();
                if let Some(remaining) = remaining {
                    self.enqueue_tts(remaining).await;
                }
            }
        } else {
            self.state.lock().await.splitter.flush();
        }
        self.finish_tts_and_response_done(emotion).await
    }

    pub(super) async fn send_error(&self, message: &str) {
        if let Err(error) = self
            .params
            .transport
            .send_event(json!({"type": "error", "message": message}))
            .await
        {
            eprintln!(
                "Failed to send error event ({}): {error}",
                self.params.anima_name
            );
        }
    }

    async fn finish_probe(&self) -> anyhow::Result<()> {
        let audio_data = {
            let mut state = self.state.lock().await;
            state.finalizing = true;
            state.audio_buffer.clone()
        };
        // v1 awaits the streaming STT task here. In Rust the decode loop runs
        // synchronously under the state lock, so there is no task to await.
        let probe_active = { self.state.lock().await.probe_active };
        if !probe_active {
            self.state.lock().await.finalizing = false;
            return Ok(());
        }
        let text = {
            let state = self.state.lock().await;
            if state.streamer.has_content() {
                match state.streamer.finalize().await {
                    Ok(text) => text.trim().to_string(),
                    Err(error) => {
                        eprintln!("Probe STT failed ({}): {error}", self.params.anima_name);
                        String::new()
                    }
                }
            } else if !audio_data.is_empty() {
                drop(state);
                let stt = self.params.stt.clone();
                match stt.transcribe_buffer(audio_data.clone(), None).await {
                    Ok(result) => result.raw_text.trim().to_string(),
                    Err(error) => {
                        eprintln!("Probe STT failed ({}): {error}", self.params.anima_name);
                        String::new()
                    }
                }
            } else {
                String::new()
            }
        };
        self.state.lock().await.finalizing = false;
        let interrupted = self.judge_probe(&text, true).await?;
        if interrupted {
            Box::pin(self.speech_end_impl(None)).await?;
        }
        Ok(())
    }

    async fn judge_probe(&self, text: &str, final_: bool) -> anyhow::Result<bool> {
        let mut state = self.state.lock().await;
        judge_probe_in(
            &mut state,
            text,
            final_,
            &self.params.transport,
            &self.params.anima_name,
            &self.params.channel,
        )
        .await
    }

    async fn request_greet(&self) -> anyhow::Result<Value> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<IpcItem>(64);
        let backend = self.params.chat.clone();
        let name = self.params.anima_name.clone();
        let mut task = Some(tokio::spawn(backend(
            name,
            "greet".to_string(),
            json!({}),
            tx,
        )));
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(90.0);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(IpcItem::Chunk(_))) => continue,
                Ok(Some(IpcItem::Done(result))) => {
                    if let Some(task) = task.take() {
                        task.abort();
                    }
                    return Ok(result);
                }
                Ok(Some(IpcItem::Error(err_val))) => {
                    if let Some(task) = task.take() {
                        task.abort();
                    }
                    let message = match err_val.get("message") {
                        Some(Value::String(message)) => message.clone(),
                        Some(other) => other.to_string(),
                        None => "Unknown error".to_string(),
                    };
                    return Err(anyhow::anyhow!("Request failed: {message}"));
                }
                Ok(None) => {
                    if let Some(task) = task.take() {
                        return match task.await {
                            Ok(Ok(())) => Err(anyhow::anyhow!("stream incomplete")),
                            Ok(Err(error)) => Err(error),
                            Err(error) => Err(anyhow::anyhow!(error.to_string())),
                        };
                    }
                    return Err(anyhow::anyhow!("stream incomplete"));
                }
                Err(_) => {
                    if let Some(task) = task.take() {
                        task.abort();
                    }
                    return Err(anyhow::anyhow!("greet timed out"));
                }
            }
        }
    }

    /// v1 `speak_text`: fixed text through the shared TTS pipeline (phone greeting).
    async fn speak_text_impl(&self, text: String) -> anyhow::Result<()> {
        {
            let state = self.state.lock().await;
            if state.closed || text.trim().is_empty() || state.tts_playing {
                return Ok(());
            }
        }
        if !self.check_tts_health().await? {
            return Ok(());
        }
        {
            let mut state = self.state.lock().await;
            state.interrupted = false;
            state.tts_playing = true;
        }
        let delivery: anyhow::Result<()> = async {
            self.params
                .transport
                .send_event(json!({"type": "response_start"}))
                .await?;
            self.params
                .transport
                .send_event(json!({"type": "response_text", "text": text}))
                .await?;
            self.start_tts_worker().await;
            self.enqueue_reply_tts(&text).await;
            self.finish_tts_and_response_done("neutral").await?;
            Ok(())
        }
        .await;
        if let Err(error) = &delivery {
            eprintln!(
                "Fixed voice text delivery failed ({}): {error}",
                self.params.anima_name
            );
        }
        self.stop_tts_worker().await;
        {
            let mut state = self.state.lock().await;
            state.tts_playing = false;
            state.last_activity = monotonic_secs();
        }
        Ok(())
    }

    /// v1 `greet_and_speak`: generate a fresh greeting through the ChatBackend.
    async fn greet_and_speak_impl(&self) -> anyhow::Result<()> {
        let result = match self.request_greet().await {
            Ok(result) => result,
            Err(error) => {
                eprintln!("Voice greet skipped ({}): {error}", self.params.anima_name);
                return Ok(());
            }
        };
        let text = match result.get("response") {
            Some(Value::String(text)) => text.trim().to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string().trim().to_string(),
        };
        let processing = { self.state.lock().await.processing };
        if text.is_empty() || processing {
            return Ok(());
        }
        let emotion = result
            .get("emotion")
            .and_then(Value::as_str)
            .unwrap_or("neutral")
            .to_string();
        let tts_ok = self.check_tts_health().await?;
        self.state.lock().await.interrupted = false;
        let delivery: anyhow::Result<()> = async {
            self.params
                .transport
                .send_event(json!({"type": "response_start"}))
                .await?;
            self.params
                .transport
                .send_event(json!({"type": "response_text", "text": text}))
                .await?;
            self.params
                .transport
                .send_event(json!({"type": "emotion", "emotion": emotion}))
                .await?;
            if tts_ok {
                self.state.lock().await.tts_playing = true;
                self.start_tts_worker().await;
                let still_current = {
                    let state = self.state.lock().await;
                    !state.interrupted && !state.processing
                };
                if still_current {
                    self.enqueue_reply_tts(&text).await;
                }
                let still_current = {
                    let state = self.state.lock().await;
                    !state.interrupted && !state.processing
                };
                if still_current {
                    self.drain_tts_queue().await;
                }
            }
            self.params
                .transport
                .send_event(json!({"type": "response_done", "emotion": emotion}))
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = &delivery {
            eprintln!(
                "Voice greet delivery failed ({}): {error}",
                self.params.anima_name
            );
        }
        self.stop_tts_worker().await;
        {
            let mut state = self.state.lock().await;
            state.tts_playing = false;
            state.last_activity = monotonic_secs();
        }
        // v1 `greet_and_speak` ends with `self._ensure_idle_watcher()`.
        self.ensure_idle_watcher();
        Ok(())
    }

    async fn close_impl(&self) -> anyhow::Result<()> {
        {
            let mut state = self.state.lock().await;
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            state.probe_active = false;
            cancel_probe_timeout_in(&mut state);
            state.interrupted = true;
        }
        self.clear_tts_queue().await;
        self.stop_tts_worker().await;
        // VO3b: close/release the meeting here. v1 closes the meeting before
        // `FrontConversation.aclose()`, which `close_front` runs last.
        self.close_meeting().await;
        // v1 `close`: stop the delegation/idle watchers and the filler cache task, start the
        // post-close delegation report, then `FrontConversation.aclose()`.
        self.close_front().await;
        Ok(())
    }

    /// v1 `_respond_to_text` (VO3a-3 full-agent path, VO3c-2 front lane).
    async fn respond_to_text(&self, text: String, from_person: &str) -> anyhow::Result<()> {
        self.respond_to_text_opts(text, from_person, false).await
    }

    pub(super) async fn respond_to_text_opts(
        &self,
        text: String,
        from_person: &str,
        may_stay_silent: bool,
    ) -> anyhow::Result<()> {
        self.respond_to_text_full(text, from_person, true, Vec::new(), may_stay_silent)
            .await
    }

    /// v1 `_respond_to_text` with meeting flags (`send_transcript`, `images`).
    pub(super) async fn respond_to_text_full(
        &self,
        text: String,
        from_person: &str,
        send_transcript: bool,
        images: Vec<Value>,
        may_stay_silent: bool,
    ) -> anyhow::Result<()> {
        {
            let mut state = self.state.lock().await;
            if let Some(turn) = state.active_turn.as_mut() {
                turn.transcript = text.clone();
                turn.stt_confirmed_at = Some(monotonic_secs());
            }
            state.answered.push(text.clone());
        }
        // v1 1096: transcript event before the response turn.
        if send_transcript {
            self.params
                .transport
                .send_event(json!({"type": "transcript", "text": text.clone()}))
                .await?;
        }
        let tts_ok = self.check_tts_health().await?;
        self.params
            .transport
            .send_event(json!({"type": "response_start"}))
            .await?;
        {
            let mut state = self.state.lock().await;
            state.tts_playing = true;
            state.interrupted = false;
            // VO3c: may_stay_silent reply gate.
            state.reply_gate =
                may_stay_silent.then(|| SilenceGate::new(crate::rt::voice::session::SILENT_REPLY));
        }
        let prefers_whole = self.params.tts.prefers_whole_reply();
        let mut response_chunks: Option<Vec<String>> = (tts_ok && prefers_whole).then(Vec::new);
        if tts_ok {
            // VO3c: await self._maybe_send_voice_filler();
            self.maybe_send_voice_filler().await;
            self.start_tts_worker().await;
        }
        {
            let mut state = self.state.lock().await;
            state.respond_turn_active = true;
            state.response_done_sent = false;
        }
        let mut response_done_sent = false;
        let stream_result: anyhow::Result<()> = async {
            if self.front_conversation.enabled() {
                if self.front_conversation.check_health().await {
                    self.ensure_delegation_watcher().await;
                    response_done_sent = self
                        .run_front_turn(
                            &text,
                            from_person,
                            tts_ok,
                            crate::rt::voice::session_front::FrontTurnOptions::default(),
                        )
                        .await?;
                    self.state.lock().await.response_done_sent = response_done_sent;
                    if self.params.channel == "phone" {
                        if self.interrupted().await || !self.front_conversation.last_completed() {
                            self.carry_unanswered(&text).await;
                        } else {
                            let mut state = self.state.lock().await;
                            state.last_turn_text = text.clone();
                            state.last_turn_at = monotonic_secs();
                        }
                    }
                    return Ok(());
                }
                eprintln!(
                    "Voice front unavailable ({}), falling back to process_message",
                    self.params.anima_name
                );
            }
            let images_extra = if images.is_empty() {
                None
            } else {
                Some(json!({"images": images}))
            };
            let mut stream = match images_extra.as_ref().and_then(Value::as_object) {
                Some(extra) => {
                    self.front_conversation
                        .stream_full_agent(&text, from_person, Some(extra), None)
                }
                None => self.full_agent_stream(&text, from_person),
            };
            while let Some(item) = stream.recv().await {
                if self.interrupted().await {
                    break;
                }
                match item {
                    IpcItem::Done(result) => {
                        let emotion = result
                            .get("cycle_result")
                            .and_then(Value::as_object)
                            .and_then(|cycle| cycle.get("emotion"))
                            .and_then(Value::as_str)
                            .unwrap_or("neutral")
                            .to_string();
                        self.handle_reply_end(
                            tts_ok,
                            prefers_whole,
                            &mut response_chunks,
                            &emotion,
                        )
                        .await?;
                        response_done_sent = true;
                        self.state.lock().await.response_done_sent = true;
                        break;
                    }
                    IpcItem::Error(err_val) => {
                        let message = match err_val.get("message") {
                            Some(Value::String(message)) => message.clone(),
                            Some(other) => other.to_string(),
                            None => "Unknown error".to_string(),
                        };
                        self.send_error(&message).await;
                        break;
                    }
                    IpcItem::Chunk(chunk) => {
                        let chunk_data = match chunk {
                            Value::String(text) => json!({"type": "text_delta", "text": text}),
                            other => other,
                        };
                        let Some(chunk_type) = chunk_data.get("type").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        match chunk_type {
                            "keepalive" => {}
                            "text_delta" => {
                                let delta =
                                    chunk_data.get("text").and_then(Value::as_str).unwrap_or("");
                                if !delta.is_empty() {
                                    let sent = self.emit_text_delta(delta, tts_ok).await?;
                                    if !sent.is_empty()
                                        && let Some(chunks) = response_chunks.as_mut()
                                    {
                                        chunks.push(sent);
                                    }
                                }
                            }
                            "thinking_start" => {
                                self.params
                                    .transport
                                    .send_event(
                                        json!({"type": "thinking_status", "thinking": true}),
                                    )
                                    .await?;
                            }
                            "thinking_end" => {
                                self.params
                                    .transport
                                    .send_event(
                                        json!({"type": "thinking_status", "thinking": false}),
                                    )
                                    .await?;
                            }
                            "thinking_delta" => {
                                let delta =
                                    chunk_data.get("text").and_then(Value::as_str).unwrap_or("");
                                if !delta.is_empty() {
                                    self.params
                                        .transport
                                        .send_event(
                                            json!({"type": "thinking_delta", "text": delta}),
                                        )
                                        .await?;
                                }
                            }
                            "cycle_done" => {
                                let emotion = chunk_data
                                    .get("cycle_result")
                                    .and_then(|cycle| cycle.get("emotion"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("neutral")
                                    .to_string();
                                self.handle_reply_end(
                                    tts_ok,
                                    prefers_whole,
                                    &mut response_chunks,
                                    &emotion,
                                )
                                .await?;
                                response_done_sent = true;
                                self.state.lock().await.response_done_sent = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = stream_result {
            eprintln!("Voice response error ({}): {error}", self.params.anima_name);
            self.send_error(&error.to_string()).await;
        }
        self.state.lock().await.reply_gate = None;
        if !response_done_sent {
            if tts_ok && !self.interrupted().await {
                self.drain_tts_queue().await;
            }
            let _ = self
                .params
                .transport
                .send_event(json!({"type": "emotion", "emotion": "neutral"}))
                .await;
            let _ = self
                .params
                .transport
                .send_event(json!({"type": "response_done", "emotion": "neutral"}))
                .await;
        }
        self.stop_tts_worker().await;
        {
            let mut state = self.state.lock().await;
            state.tts_playing = false;
            state.interrupted = false;
            state.respond_turn_active = false;
            state.response_done_sent = false;
            state.splitter.flush();
        }
        Ok(())
    }
}

fn cancel_probe_timeout_in(state: &mut SessionState) {
    if let Some(task) = state.probe_task.take() {
        task.abort();
    }
}

async fn interrupt_in(state: &mut SessionState) {
    state.probe_active = false;
    cancel_probe_timeout_in(state);
    state.interrupted = true;
    state.tts_playing = false;
    state.playback_end_at = 0.0;
    state.audio_buffer.clear();
    state.streamer.reset();
    clear_tts_queue_in(state).await;
}

/// v1 `_judge_probe`: resolve the probe once, notify the browser and return
/// whether the caller's speech interrupted the reply.
async fn judge_probe_in(
    state: &mut SessionState,
    text: &str,
    final_: bool,
    transport: &Arc<dyn VoiceTransport>,
    anima_name: &str,
    channel: &str,
) -> anyhow::Result<bool> {
    if !state.probe_active {
        return Ok(false);
    }
    let normalized = normalize_probe_text(text);
    if !final_ && normalized.chars().count() < PROBE_MIN_CHARS {
        return Ok(false);
    }
    state.probe_active = false;
    cancel_probe_timeout_in(state);
    let truncated: String = text.chars().take(40).collect();
    let probe_text = serde_json::to_string(&truncated).unwrap_or_else(|_| "\"\"".to_string());
    if channel == "phone"
        && !state.audio_buffer.is_empty()
        && normalized_rms_from_pcm16(&state.audio_buffer) < SILENCE_RMS_THRESHOLD
    {
        state.audio_buffer.clear();
        state.streamer.reset();
        transport
            .send_event(json!({"type": "barge_verdict", "interrupt": false}))
            .await?;
        eprintln!(
            "barge_probe verdict interrupt=false reason=quiet anima={anima_name} channel={channel} text={probe_text}"
        );
        return Ok(false);
    }
    if normalized.chars().count() < PROBE_MIN_CHARS {
        state.audio_buffer.clear();
        state.streamer.reset();
        transport
            .send_event(json!({"type": "barge_verdict", "interrupt": false}))
            .await?;
        eprintln!(
            "barge_probe verdict interrupt=false reason=too_short anima={anima_name} channel={channel} text={probe_text}"
        );
        return Ok(false);
    }
    if is_self_echo(
        text,
        &state.recent_tts_text.iter().cloned().collect::<Vec<_>>(),
    ) {
        state.audio_buffer.clear();
        state.streamer.reset();
        transport
            .send_event(json!({"type": "barge_verdict", "interrupt": false}))
            .await?;
        eprintln!(
            "barge_probe verdict interrupt=false reason=self_echo anima={anima_name} channel={channel} text={probe_text}"
        );
        return Ok(false);
    }
    let preserved_audio = state.audio_buffer.clone();
    interrupt_in(state).await;
    state.audio_buffer.extend_from_slice(&preserved_audio);
    state.probe_followup_pending = true;
    transport
        .send_event(json!({"type": "barge_verdict", "interrupt": true}))
        .await?;
    eprintln!(
        "barge_probe verdict interrupt=true reason=recognized_speech anima={anima_name} channel={channel} text={probe_text}"
    );
    Ok(true)
}

async fn probe_timeout_task(
    state: Arc<tokio::sync::Mutex<SessionState>>,
    stt: Arc<dyn VoiceStt>,
    transport: Arc<dyn VoiceTransport>,
    anima_name: String,
    channel: String,
    generation: u64,
) {
    tokio::time::sleep(Duration::from_secs_f64(PROBE_TIMEOUT_SEC)).await;
    let audio_data = {
        let state_lock = state.lock().await;
        if !state_lock.probe_active || state_lock.probe_generation != generation {
            return;
        }
        state_lock.audio_buffer.clone()
    };
    let mut text = String::new();
    if !audio_data.is_empty() {
        match stt.transcribe_buffer(audio_data, None).await {
            Ok(result) => text = result.raw_text.trim().to_string(),
            Err(error) => {
                eprintln!("Probe timeout STT failed ({anima_name}): {error}");
            }
        }
    }
    let mut state_lock = state.lock().await;
    if state_lock.probe_active && state_lock.probe_generation == generation {
        // This task owns the timeout handle now; clear it before judging so
        // `_cancel_probe_timeout` cannot abort the current task.
        state_lock.probe_task = None;
        if let Err(error) = judge_probe_in(
            &mut state_lock,
            &text,
            true,
            &transport,
            &anima_name,
            &channel,
        )
        .await
        {
            eprintln!("Probe timeout judge failed ({anima_name}): {error}");
        }
    }
}

async fn clear_tts_queue_in(state: &SessionState) {
    if let Some(queue) = state.tts_queue.as_ref() {
        let mut rx = queue.rx.lock().await;
        while rx.try_recv().is_ok() {}
    }
}

/// v1 `_tts_consumer_loop`: one consumer per session preserves sentence synth order.
async fn tts_consumer_loop(
    rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<TtsMsg>>>,
    notify: Arc<tokio::sync::Notify>,
    state: Arc<tokio::sync::Mutex<SessionState>>,
    transport: Arc<dyn VoiceTransport>,
    tts: Arc<dyn TtsProvider>,
    tts_config: TtsConfig,
    anima_name: String,
) {
    loop {
        let msg = {
            let mut rx = rx.lock().await;
            match rx.try_recv() {
                Ok(msg) => Some(msg),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return,
            }
        };
        let Some(msg) = msg else {
            notify.notified().await;
            continue;
        };
        match msg {
            TtsMsg::Text(sentence) => {
                let interrupted = state.lock().await.interrupted;
                if !interrupted {
                    synthesize_and_send(
                        &sentence,
                        &state,
                        &transport,
                        &tts,
                        &tts_config,
                        &anima_name,
                    )
                    .await;
                }
            }
            TtsMsg::Drain(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

/// v1 `_synthesize_and_send`: speech-prep, `tts_start`, stream audio frames, `tts_done`.
async fn synthesize_and_send(
    text: &str,
    state: &tokio::sync::Mutex<SessionState>,
    transport: &Arc<dyn VoiceTransport>,
    tts: &Arc<dyn TtsProvider>,
    tts_config: &TtsConfig,
    anima_name: &str,
) {
    let speech_text = match prepare_speech(text, Some(&tts_config.provider), None, None) {
        Ok(speech_text) => speech_text,
        Err(error) => {
            eprintln!("prepare_speech failed ({anima_name}): {error}");
            return;
        }
    };
    let display = speech_text.display;
    if display.is_empty() {
        return;
    }
    let spoken = speech_text.spoken;
    state
        .lock()
        .await
        .recent_tts_text
        .push_back(display.clone());
    if let Err(error) = transport
        .send_event(json!({"type": "tts_start", "text": &display}))
        .await
    {
        eprintln!("TTS event send error ({anima_name}): {error}");
        let _ = transport.send_event(json!({"type": "tts_done"})).await;
        return;
    }
    let mut seconds = 0.0;
    let mut stream = tts.synthesize(&spoken, tts_config);
    while let Some(item) = stream.next().await {
        if state.lock().await.interrupted {
            break;
        }
        match item {
            Ok(chunk) => {
                if let Err(error) = transport.send_audio(chunk.clone()).await {
                    eprintln!("TTS audio send error ({anima_name}): {error}");
                    let _ = transport.send_event(json!({"type": "tts_done"})).await;
                    return;
                }
                {
                    let mut st = state.lock().await;
                    if let Some(turn) = st.active_turn.as_mut()
                        && turn.first_audio_at.is_none()
                    {
                        turn.first_audio_at = Some(monotonic_secs());
                    }
                }
                seconds += wav_seconds(&chunk).unwrap_or(0.0);
            }
            Err(error) => {
                let failures = {
                    let mut st = state.lock().await;
                    st.consecutive_tts_failures += 1;
                    if st.consecutive_tts_failures >= 3 {
                        st.tts_available = None;
                    }
                    st.consecutive_tts_failures
                };
                eprintln!("TTS synthesis failed ({anima_name}, {failures} consecutive): {error}");
                let _ = transport
                    .send_event(json!({"type": "tts_error", "message": "TTS synthesis failed"}))
                    .await;
                let _ = transport.send_event(json!({"type": "tts_done"})).await;
                return;
            }
        }
    }
    let seconds = if seconds > 0.0 {
        seconds
    } else {
        display.chars().count() as f64 / 6.0
    };
    {
        let mut st = state.lock().await;
        st.playback_end_at = st.playback_end_at.max(monotonic_secs()) + seconds.max(0.0);
        st.consecutive_tts_failures = 0;
    }
    if let Err(error) = transport.send_event(json!({"type": "tts_done"})).await {
        eprintln!("TTS event send error ({anima_name}): {error}");
    }
}

impl VoiceSessionApi for VoiceSession {
    fn handle_audio_chunk(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            // We are talking: whatever the mic hears is our own TTS leaking through.
            if state.tts_playing
                && !state.probe_active
                && self.params.channel != "phone"
                && self.params.meeting.is_none()
            {
                return Ok(());
            }
            if state.audio_buffer.len() + data.len() > MAX_AUDIO_BUFFER_BYTES {
                state.audio_buffer.clear();
            }
            state.audio_buffer.extend_from_slice(&data);
            if !state.streamer.committed().is_empty() {
                state.last_activity = monotonic_secs();
            }
            if state.streaming_enabled && state.streamer.feed(&data) {
                self.maybe_start_streaming_stt(&mut state).await?;
            }
            Ok(())
        })
    }

    fn handle_speech_end(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.speech_end_impl(None).await })
    }

    fn handle_interrupt(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            interrupt_in(&mut state).await;
            Ok(())
        })
    }

    fn handle_barge_probe(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            cancel_probe_timeout_in(&mut state);
            state.probe_active = true;
            state.probe_started = monotonic_secs();
            state.probe_generation = state.probe_generation.wrapping_add(1);
            let generation = state.probe_generation;
            state.probe_followup_pending = false;
            state.probe_speech_end_at = None;
            state.audio_buffer.clear();
            state.streamer.reset();
            let state_arc = self.state.clone();
            let stt = self.params.stt.clone();
            let transport = self.params.transport.clone();
            let anima_name = self.params.anima_name.clone();
            let channel = self.params.channel.clone();
            let handle = tokio::spawn(probe_timeout_task(
                state_arc, stt, transport, anima_name, channel, generation,
            ));
            state.probe_task = Some(handle);
            Ok(())
        })
    }

    fn handle_discard_audio(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            let discarded_bytes = state.audio_buffer.len();
            if discarded_bytes > 0 {
                eprintln!(
                    "speech discarded (vad misfire) anima={} channel={} bytes={discarded_bytes}",
                    self.params.anima_name, self.params.channel
                );
            }
            state.audio_buffer.clear();
            state.streamer.reset();
            Ok(())
        })
    }

    fn speak_text(&self, text: String) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.speak_text_impl(text).await })
    }

    fn greet_and_speak(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.greet_and_speak_impl().await })
    }

    fn enable_meeting_screen(&self, board: bool) {
        VoiceSession::enable_meeting_screen(self, board);
    }

    fn close_handles_meeting(&self) -> bool {
        self.params.meeting.is_some()
    }

    fn handle_page_answer(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        // VO3b: meeting page answer.
        Box::pin(async move {
            self.handle_page_answer_impl(data).await;
            Ok(())
        })
    }

    fn handle_meeting_left(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        // VO3b: meeting left.
        Box::pin(async move {
            self.handle_meeting_left_impl().await;
            Ok(())
        })
    }

    fn handle_meeting_participants(&self, data: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        // VO3b: meeting participants.
        Box::pin(async move {
            self.handle_meeting_participants_impl(data).await;
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move { self.close_impl().await })
    }
}
