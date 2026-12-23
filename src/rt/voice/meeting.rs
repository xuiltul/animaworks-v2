//! WP rt-voice VO3b-1a: meeting profile, settings, attendees, keyterms and
//! speaker labelling (the parts of v1 `core/voice/meeting.py` outside
//! `VoiceMeeting`), plus `meeting_speakers`.
//!
//! `VoiceMeeting` itself is VO3b-1b; the session hooks and internal routes are
//! VO3b-2.

#![allow(dead_code)] // VO3b-1b

use chrono::{DateTime, FixedOffset, Utc};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

pub use crate::rt::voice::meeting_speakers::Diarize;
use crate::rt::voice::meeting_speakers::{
    BYTES_PER_SECOND, HeardUtterance, LABEL_PREFIX, MeetingSpeakers, SpeakerLine, UNLABELED,
};

pub const PARTICIPANT_LABEL: &str = "参加者";
pub const GAP_NOTICE: &str = "[接続断により一部欠落]";
/// Said at once when the Anima is called, before it thinks (`meeting.json` "ack"; "" turns it off).
pub const DEFAULT_ACK: &str = "はい";
/// The Anima's whole reply when its name only came up in others' talk: nothing is said.
pub const SILENT_REPLY: &str = "[silent]";
/// A wake word followed (after one of these) by a pause or the end is a call: 「さくら、」「さくらさん？」.
pub const HONORIFICS: &[&str] = &["さん", "ちゃん", "くん", "君", "様", "さま", "san", "chan"];
pub const CALL_MARKS: &[char] = &['ー', '~'];
pub const CHAT_MAX_CHARS: usize = 1000;
pub const CHAT_WAIT_SEC: f64 = 15.0;
/// The board: Markdown the meeting sees through screen sharing (opening the share takes some seconds).
pub const BOARD_MAX_CHARS: usize = 8000;
pub const BOARD_WAIT_SEC: f64 = 40.0;
/// How much of a board goes into the meeting's record (and the prompts that quote it).
pub const BOARD_LOG_CHARS: usize = 1000;
/// The page only says whether it will leave: it leaves once the Anima's voice has finished,
/// which is after the turn that asked (and is waiting for this answer) has ended.
pub const LEAVE_WAIT_SEC: f64 = 5.0;
/// A meeting saved on disk is continued only if the bridge comes back within this.
pub const RESTORE_MAX_AGE: Duration = Duration::from_secs(30 * 60);
pub const SAVE_DELAY_SEC: f64 = 2.0;

pub const MEETING_PROFILE_FILE: &str = "meeting.json";

// VO3b-1b-2: delivery to the Anima's inbox (v1 `_default_inject` / `_deliver`).

/// What one meeting chunk says to the Anima's inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingDelivery {
    pub content: String,
    pub source: String,
    pub source_message_id: String,
    pub external_channel_id: String,
    pub external_thread_ts: String,
    pub intent: String,
}

/// Posts one chunk into the Anima's inbox; the default uses its Messenger inbox.
pub type InjectFn =
    Arc<dyn Fn(MeetingDelivery) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// Asks the meeting bridge page something; `None` means it did not answer in time.
pub type PageAsk = Arc<dyn Fn(Value, f64) -> BoxFuture<'static, Option<Value>> + Send + Sync>;

/// v1 `_default_inject`: deliver through the meeting Anima's Messenger.
pub fn default_inject(anima_name: &str) -> InjectFn {
    default_inject_in(anima_name, &crate::rt::paths::data_dir())
}

/// Same as [`default_inject`] with an explicit data directory (testable without env).
pub fn default_inject_in(anima_name: &str, data_dir: &Path) -> InjectFn {
    let anima_name = anima_name.to_string();
    let shared_dir = crate::rt::paths::shared_dir_in(data_dir);
    Arc::new(move |delivery| {
        let anima_name = anima_name.clone();
        let shared_dir = shared_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let messenger = crate::rt::messenger::Messenger::new(shared_dir, anima_name)?;
                messenger.receive_external(crate::rt::messenger::ExternalReceive {
                    content: &delivery.content,
                    source: &delivery.source,
                    source_message_id: &delivery.source_message_id,
                    external_user_id: "",
                    external_channel_id: &delivery.external_channel_id,
                    external_thread_ts: &delivery.external_thread_ts,
                    intent: &delivery.intent,
                })?;
                Ok(())
            })
            .await
            .map_err(|e| anyhow::anyhow!("meeting inject task failed: {e}"))?
        })
    })
}

/// NFKC + casefold (without dropping whitespace; v1 `unicodedata.normalize` + `.casefold`).
fn fold_text(text: &str) -> String {
    icu_normalizer::ComposingNormalizer::new_nfkc()
        .normalize(text)
        .to_lowercase()
}

/// v1 `_normalize`: NFKC + casefold + drop all whitespace.
pub fn normalize(text: &str) -> String {
    fold_text(text)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Python `unicodedata.category(c)[0] == "P"`.
fn is_punctuation(c: char) -> bool {
    static PUNCT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{P}").unwrap());
    let mut buf = [0u8; 4];
    PUNCT.is_match(c.encode_utf8(&mut buf))
}

/// v1 `_strings`: a comma-separated string or a list/tuple of values, trimmed, non-empty.
pub fn strings(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::String(text) => text
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| value_to_string(v).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Python `str(v)` for JSON scalar/values used by `_strings`.
fn value_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Python `str(value or "").strip()` over a JSON value.
fn truthy_str(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) if s.is_empty() => String::new(),
        Some(serde_json::Value::Bool(false)) => String::new(),
        Some(serde_json::Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(serde_json::Value::Array(a)) if a.is_empty() => String::new(),
        Some(serde_json::Value::Object(o)) if o.is_empty() => String::new(),
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Bool(true)) => "True".to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

/// How one Anima attends meetings: `animas/<name>/meeting.json` (every key optional).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeetingProfile {
    /// The name shown in the meeting and used in prompts.
    pub display_name: String,
    /// What it answers to (its name always counts too).
    pub wake_words: Vec<String>,
    /// Words that contain a wake word but are not a call (taken out before matching).
    pub wake_exclude: Vec<String>,
    pub tts_provider: String,
    pub tts_voice_id: String,
    /// The meeting picture (`realistic` / `anime`), for the bridge page.
    pub look: String,
    /// Vocabulary hints for speech recognition.
    pub keyterms: Vec<String>,
    /// Said once on joining (`{name}` is the display name; `""` for none).
    pub greeting: Option<String>,
    /// Added to every call (how to handle requests in meetings).
    pub instructions: String,
    /// Said at once when called, before the Anima thinks (`None` -> default `はい`; `Some("")` turns it off).
    pub ack: Option<String>,
}

impl MeetingProfile {
    pub fn from_dict(data: &serde_json::Value) -> MeetingProfile {
        let Some(map) = data.as_object() else {
            return MeetingProfile::default();
        };
        let tts = map.get("tts").and_then(|v| v.as_object());
        MeetingProfile {
            display_name: truthy_str(map.get("display_name")),
            wake_words: strings(map.get("wake_words").unwrap_or(&serde_json::Value::Null)),
            wake_exclude: strings(map.get("wake_exclude").unwrap_or(&serde_json::Value::Null)),
            tts_provider: truthy_str(tts.and_then(|m| m.get("provider"))),
            tts_voice_id: truthy_str(tts.and_then(|m| m.get("voice_id"))),
            look: truthy_str(map.get("look")),
            keyterms: strings(map.get("keyterms").unwrap_or(&serde_json::Value::Null)),
            greeting: map
                .get("greeting")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string()),
            instructions: truthy_str(map.get("instructions")),
            ack: map
                .get("ack")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string()),
        }
    }
}

/// The Anima's meeting profile; empty (all defaults) when missing or unreadable.
pub fn load_meeting_profile(animas_dir: &std::path::Path, anima_name: &str) -> MeetingProfile {
    let path = animas_dir.join(anima_name).join(MEETING_PROFILE_FILE);
    if !path.is_file() {
        return MeetingProfile::default();
    }
    match std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    {
        Some(value) => MeetingProfile::from_dict(&value),
        None => {
            eprintln!(
                "Meeting profile unreadable ({}): invalid JSON or read error",
                path.display()
            );
            MeetingProfile::default()
        }
    }
}

/// Per-connection meeting parameters (from the bridge page's query string).
#[derive(Debug, Clone, PartialEq)]
pub struct MeetingSettings {
    pub anima_name: String,
    pub display_name: String,
    pub title: String,
    pub meeting_id: String,
    pub wake_words: Vec<String>,
    pub chunk_interval_seconds: f64,
    pub chunk_max_chars: usize,
    pub context_lines: usize,
    pub resume_grace_seconds: f64,
    /// Speaker labelling: how often, and how much audio per diarization request.
    pub speaker_interval_seconds: f64,
    pub speaker_batch_seconds: f64,
    /// The conversation given to the Anima on a call (the newest part, when longer).
    pub context_max_chars: usize,
    /// `None`: the plain introduction; `Some("")`: no greeting.
    pub greeting: Option<String>,
    pub wake_exclude: Vec<String>,
    pub instructions: String,
    pub ack: String,
}

impl MeetingSettings {
    /// Build settings from the query parameters (strings) over the Anima's profile.
    pub fn from_query(
        anima_name: &str,
        params: &std::collections::HashMap<String, String>,
        profile: Option<&MeetingProfile>,
    ) -> MeetingSettings {
        let default_profile = MeetingProfile::default();
        let profile = profile.unwrap_or(&default_profile);
        let get = |key: &str, default: &str| -> String {
            match params.get(key) {
                Some(value) if !value.is_empty() => value.trim().to_string(),
                _ => default.to_string(),
            }
        };
        let query_wake = get("wake", "");
        let mut words: Vec<String> = query_wake
            .split(',')
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() {
            words = profile.wake_words.clone();
        }
        let mut display = {
            let q = get("display_name", "");
            if !q.is_empty() {
                q
            } else if !profile.display_name.is_empty() {
                profile.display_name.clone()
            } else if let Some(first) = words.first() {
                first.clone()
            } else {
                anima_name.to_string()
            }
        };
        if display.is_empty() {
            display = anima_name.to_string();
        }
        if !words.contains(&display) {
            words.insert(0, display.clone());
        }
        if !words.contains(&anima_name.to_string()) {
            words.push(anima_name.to_string());
        }
        let interval = get("chunk_seconds", "60")
            .parse::<f64>()
            .unwrap_or(60.0)
            .clamp(10.0, 600.0);
        let grace = get("resume_seconds", "90")
            .parse::<f64>()
            .unwrap_or(90.0)
            .clamp(0.0, 600.0);
        MeetingSettings {
            anima_name: anima_name.to_string(),
            display_name: display,
            title: get(
                "title",
                &crate::rt::assets::t("zoom.bridge_default_title", &[]),
            ),
            meeting_id: get("meeting_id", "voice-bridge"),
            wake_words: words,
            chunk_interval_seconds: interval,
            chunk_max_chars: 4000,
            context_lines: 15,
            resume_grace_seconds: grace,
            speaker_interval_seconds: 30.0,
            speaker_batch_seconds: 90.0,
            context_max_chars: 24000,
            greeting: profile.greeting.clone(),
            wake_exclude: profile.wake_exclude.clone(),
            instructions: profile.instructions.clone(),
            ack: profile
                .ack
                .clone()
                .unwrap_or_else(|| DEFAULT_ACK.to_string()),
        }
    }
}

/// Someone in the meeting as the meeting client shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attendee {
    pub name: String,
    /// `None`: the client did not say.
    pub muted: Option<bool>,
}

/// The bridge page's list (`[{"name", "muted"}]`), cleaned; `[]` when it is not one.
pub fn parse_attendees(entries: &serde_json::Value) -> Vec<Attendee> {
    let Some(list) = entries.as_array() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in list.iter().take(200) {
        let Some(map) = entry.as_object() else {
            continue;
        };
        let raw_name = truthy_str(map.get("name"));
        let name: String = raw_name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect();
        let muted = match map.get("muted") {
            Some(serde_json::Value::Bool(b)) => Some(*b),
            _ => None,
        };
        if !name.is_empty() {
            found.push(Attendee { name, muted });
        }
    }
    found
}

/// Write a file only this user can read, replacing the old one in one step.
pub fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let temporary = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    Ok(())
}

/// Vocabulary hints for STT: the wake words plus caller-supplied terms.
pub fn keyterms_for<S: AsRef<str>>(
    settings: &MeetingSettings,
    extra: impl IntoIterator<Item = S>,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let terms = settings
        .wake_words
        .iter()
        .map(|s| s.as_str())
        .chain(std::iter::once(settings.display_name.as_str()));
    for term in terms {
        let term = term.trim();
        if !term.is_empty() && seen.insert(term.to_string()) {
            out.push(term.to_string());
        }
    }
    for term in extra {
        let term = term.as_ref().trim();
        if !term.is_empty() && seen.insert(term.to_string()) {
            out.push(term.to_string());
        }
    }
    out
}

/// v1 `now_local`/`clock`: the meeting reads its local time through this.
pub type MeetingClock = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;

/// Every plain field of v1 `VoiceMeeting.__init__` (VO3b-1b-1 subset; part 2
/// fills the session hooks). Never held across an `.await`.
struct MeetingState {
    buffer: Vec<String>,
    buffer_chars: usize,
    recent: VecDeque<String>,
    seq: u64,
    delivered: u64,
    gap_pending: bool,
    heard: bool,
    closed: bool,
    attached: usize,
    lines: Vec<SpeakerLine>,
    pending: Vec<HeardUtterance>,
    speakers: Option<Arc<tokio::sync::Mutex<MeetingSpeakers>>>,
    speaker_failures: u32,
    given: Vec<SpeakerLine>,
    calls: u64,
    attendees: Vec<Attendee>,
    mic_log: Vec<(DateTime<Utc>, Vec<String>)>,
    name_votes: IndexMap<String, Vec<(String, f64)>>,
    board: bool,
    state_dir: Option<PathBuf>,
    speakers_saved: i64,
    restored_speakers: Option<serde_json::Value>,
    inject_fn: Option<InjectFn>,
    page: Option<PageAsk>,
    server_url: String,
    flush_task: Option<tokio::task::JoinHandle<()>>,
    release_task: Option<tokio::task::JoinHandle<()>>,
    save_handle: Option<tokio::task::JoinHandle<()>>,
}

/// Running log, wake-word gate and inbox delivery for one attended meeting.
pub struct VoiceMeeting {
    pub settings: MeetingSettings,
    pub meeting_uuid: String,
    clock: MeetingClock,
    started: DateTime<FixedOffset>,
    wake: Vec<String>,
    /// Longest first, so a longer excluded word is taken out before a shorter one inside it.
    wake_exclude: Vec<String>,
    state: Mutex<MeetingState>,
    /// v1 `_lock`: one flush at a time.
    flush_lock: tokio::sync::Mutex<()>,
    /// v1 `_speaker_lock`.
    speaker_lock: tokio::sync::Mutex<()>,
    speaker_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Serializes state-file writes and deletes across async/blocking save tasks.
    save_lock: Mutex<()>,
}

type MeetingKey = (String, String);
/// Meetings that are attended or waiting for their bridge to reconnect (v1 `_OPEN_MEETINGS`).
static OPEN_MEETINGS: LazyLock<Mutex<IndexMap<MeetingKey, Arc<VoiceMeeting>>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

impl VoiceMeeting {
    pub fn new(
        settings: MeetingSettings,
        clock: MeetingClock,
        state_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_inject(settings, None, clock, state_dir)
    }

    pub fn new_with_inject(
        settings: MeetingSettings,
        inject: Option<InjectFn>,
        clock: MeetingClock,
        state_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        let meeting_uuid = format!(
            "bridge-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let started = clock();
        let wake: Vec<String> = settings
            .wake_words
            .iter()
            .map(|x| normalize(x))
            .filter(|w| !w.is_empty())
            .collect();
        let mut seen = HashSet::new();
        let mut wake_exclude: Vec<String> = settings
            .wake_exclude
            .iter()
            .map(|x| normalize(x))
            .filter(|w| !w.is_empty() && seen.insert(w.clone()))
            .collect();
        wake_exclude.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
        let context_lines = settings.context_lines.max(1);
        let state = MeetingState {
            buffer: Vec::new(),
            buffer_chars: 0,
            recent: VecDeque::with_capacity(context_lines),
            seq: 1,
            delivered: 0,
            gap_pending: false,
            heard: false,
            closed: false,
            attached: 0,
            lines: Vec::new(),
            pending: Vec::new(),
            speakers: None,
            speaker_failures: 0,
            given: Vec::new(),
            calls: 0,
            attendees: Vec::new(),
            mic_log: Vec::new(),
            name_votes: IndexMap::new(),
            board: false,
            state_dir,
            speakers_saved: -1,
            restored_speakers: None,
            inject_fn: inject,
            page: None,
            server_url: String::new(),
            flush_task: None,
            release_task: None,
            save_handle: None,
        };
        Arc::new(VoiceMeeting {
            settings,
            meeting_uuid,
            clock,
            started,
            wake,
            wake_exclude,
            state: Mutex::new(state),
            flush_lock: tokio::sync::Mutex::new(()),
            speaker_lock: tokio::sync::Mutex::new(()),
            speaker_task: Mutex::new(None),
            save_lock: Mutex::new(()),
        })
    }

    // ── Lines ────────────────────────────────────────────────

    fn line(&self, speaker: &str, text: &str) -> String {
        format!(
            "{}({}): {}",
            speaker,
            (self.clock)().format("%H:%M:%S"),
            text
        )
    }

    fn append_state(&self, state: &mut MeetingState, line: String) -> bool {
        state.buffer.push(line.clone());
        state.buffer_chars += line.chars().count() + 1;
        state.recent.push_back(line);
        let keep = self.settings.context_lines.max(1);
        while state.recent.len() > keep {
            state.recent.pop_front();
        }
        state.buffer_chars >= self.settings.chunk_max_chars.max(1)
    }

    fn schedule_flush(self: &Arc<Self>) {
        if tokio::runtime::Handle::try_current().is_ok() {
            let this = Arc::clone(self);
            drop(tokio::spawn(async move {
                this.flush().await;
            }));
        }
    }

    /// Save soon (a few seconds' changes go in one write, v1 `_mark_dirty`).
    fn mark_dirty(self: &Arc<Self>) {
        if tokio::runtime::Handle::try_current().is_err() {
            let should_save = {
                let state = self.state.lock().unwrap();
                state.state_dir.is_some() && !state.closed && state.save_handle.is_none()
            };
            if should_save {
                self.save();
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.state_dir.is_none() || state.closed || state.save_handle.is_some() {
            return;
        }
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(SAVE_DELAY_SEC)).await;
            let should_save = {
                let mut state = this.state.lock().unwrap();
                state.save_handle = None;
                !state.closed
            };
            if should_save {
                let this2 = Arc::clone(&this);
                let _ = tokio::task::spawn_blocking(move || this2.save()).await;
            }
        });
        state.save_handle = Some(handle);
    }

    pub fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    /// Record a participant utterance; flush early when the chunk is full.
    ///
    /// With `audio` (16 kHz mono PCM16) and speaker labelling on, the
    /// utterance waits for its speaker; otherwise it is logged as a participant.
    pub fn add_utterance(
        self: &Arc<Self>,
        text: &str,
        audio: Option<&[u8]>,
        started_at: Option<DateTime<FixedOffset>>,
    ) -> String {
        let text = text.trim().to_string();
        let audio = audio.unwrap_or(&[]);
        let at = match started_at {
            Some(at) => at,
            None => {
                let seconds = audio.len() as f64 / BYTES_PER_SECOND as f64;
                let duration = chrono::Duration::from_std(Duration::from_secs_f64(seconds))
                    .unwrap_or_default();
                (self.clock)() - duration
            }
        };
        let at_utc = at.with_timezone(&Utc);
        let speaker = self
            .only_speaker(at_utc)
            .unwrap_or_else(|| PARTICIPANT_LABEL.to_string());
        let line = self.line(&speaker, &text);
        let full = {
            let mut state = self.state.lock().unwrap();
            state.heard = true;
            if state.speakers.is_some() && !audio.is_empty() {
                state
                    .pending
                    .push(HeardUtterance::new(at_utc, audio.to_vec(), &text));
            } else {
                state.lines.push(SpeakerLine::new(
                    (self.clock)().with_timezone(&Utc),
                    PARTICIPANT_LABEL,
                    &text,
                ));
            }
            self.append_state(&mut state, line.clone())
        };
        if full {
            self.schedule_flush();
        }
        self.mark_dirty();
        line
    }

    /// Record what the Anima itself said in the meeting (`chat`: wrote in the
    /// meeting chat, `board`: on the board).
    pub fn add_own(self: &Arc<Self>, text: &str, chat: bool, board: bool) {
        let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            return;
        }
        if chat {
            text = format!("[チャットに書き込み] {text}");
        } else if board {
            text = format!("[ボードに記載] {text}");
        }
        let full = {
            let mut state = self.state.lock().unwrap();
            let at = (self.clock)().with_timezone(&Utc);
            state
                .lines
                .push(SpeakerLine::new(at, &self.settings.display_name, &text));
            let line = self.line(&self.settings.display_name, &text);
            self.append_state(&mut state, line)
        };
        if full {
            self.schedule_flush();
        }
        self.mark_dirty();
    }

    // ── Attendees ────────────────────────────────────────────

    /// The Anima's own entry in the meeting client ("さくら（AI）").
    pub fn is_self_name(&self, name: &str) -> bool {
        let n = normalize(name);
        let me = normalize(&self.settings.display_name);
        !me.is_empty() && (n == me || (n.starts_with(&me) && n[me.len()..].contains("ai")))
    }

    /// Who is in the meeting now, and whose microphone is on (from the bridge page).
    pub fn note_attendees(&self, attendees: Vec<Attendee>) {
        let mut state = self.state.lock().unwrap();
        state.attendees = attendees.clone();
        let mut could_speak: Vec<String> = attendees
            .iter()
            .filter(|a| !self.is_self_name(&a.name) && a.muted != Some(true))
            .map(|a| a.name.clone())
            .collect();
        could_speak.sort();
        let changed = match state.mic_log.last() {
            Some((_, last)) => last != &could_speak,
            None => true,
        };
        if changed {
            state
                .mic_log
                .push(((self.clock)().with_timezone(&Utc), could_speak));
            if state.mic_log.len() > 2000 {
                let excess = state.mic_log.len() - 2000;
                state.mic_log.drain(..excess);
            }
        }
    }

    /// The one person whose microphone was on around `at`; None when several, none or unknown.
    fn only_speaker(&self, at: DateTime<Utc>) -> Option<String> {
        let state = self.state.lock().unwrap();
        only_speaker_in(&state.mic_log, at)
    }

    /// A voice label heard while only one microphone was on counts toward that person.
    fn vote_names(&self, lines: &[SpeakerLine]) {
        let mut state = self.state.lock().unwrap();
        for line in lines {
            if !line.speaker.starts_with(LABEL_PREFIX) || line.speaker == UNLABELED {
                continue;
            }
            if let Some(name) = only_speaker_in(&state.mic_log, line.at) {
                let votes = state.name_votes.entry(line.speaker.clone()).or_default();
                let weight = line.text.chars().count() as f64;
                if let Some(entry) = votes.iter_mut().find(|(n, _)| n == &name) {
                    entry.1 += weight;
                } else {
                    votes.push((name, weight));
                }
            }
        }
    }

    fn name_of(&self, label: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let votes = state.name_votes.get(label)?;
        if votes.is_empty() {
            return None;
        }
        let mut best: Option<(&String, f64)> = None;
        let mut sum = 0.0;
        for (name, weight) in votes {
            sum += *weight;
            match best {
                Some((_, best_weight)) if *weight <= best_weight => {}
                _ => best = Some((name, *weight)),
            }
        }
        let (name, weight) = best?;
        if weight >= 6.0 && weight >= 0.7 * sum {
            Some(name.clone())
        } else {
            None
        }
    }

    /// How a line's speaker is shown to the Anima: a name when known, else the voice label.
    fn who(&self, line: &SpeakerLine) -> String {
        if line.speaker == self.settings.display_name {
            return line.speaker.clone();
        }
        self.name_of(&line.speaker)
            .or_else(|| self.only_speaker(line.at))
            .unwrap_or_else(|| line.speaker.clone())
    }

    fn attendee_note(&self) -> String {
        let attendees = self.state.lock().unwrap().attendees.clone();
        if attendees.is_empty() {
            return String::new();
        }
        let mut shown = Vec::new();
        for a in &attendees {
            if self.is_self_name(&a.name) {
                shown.push(crate::rt::assets::t(
                    "zoom.bridge_attendee_self",
                    &[("name", &a.name)],
                ));
            } else {
                let mic = crate::rt::assets::t(
                    match a.muted {
                        None => "zoom.bridge_mic_unknown",
                        Some(true) => "zoom.bridge_mic_off",
                        Some(false) => "zoom.bridge_mic_on",
                    },
                    &[],
                );
                shown.push(crate::rt::assets::t(
                    "zoom.bridge_attendee",
                    &[("name", &a.name), ("mic", &mic)],
                ));
            }
        }
        let separator = crate::rt::assets::t("zoom.bridge_attendee_separator", &[]);
        crate::rt::assets::t(
            "zoom.bridge_attendees",
            &[("names", &shown.join(&separator))],
        )
    }

    // ── Speaker labelling ────────────────────────────────────

    /// Label utterances with speakers (a resumed meeting keeps its speakers).
    pub fn use_speakers(self: &Arc<Self>, diarize: Diarize) {
        let mut state = self.state.lock().unwrap();
        if state.speakers.is_none() {
            let mut speakers = MeetingSpeakers::new(diarize);
            if let Some(saved) = state.restored_speakers.clone()
                && json_truthy(&saved)
            {
                speakers.restore_state(&saved);
                state.speakers_saved = speakers.version as i64;
            }
            state.speakers = Some(Arc::new(tokio::sync::Mutex::new(speakers)));
        }
        drop(state);
        self.start_speaker_loop();
    }

    // VO3b-1b-2: the flush task gates the speaker loop (v1 `_flush_task`).
    fn start_speaker_loop(self: &Arc<Self>) {
        let enabled = {
            let state = self.state.lock().unwrap();
            state.speakers.is_some() && !state.closed && state.flush_task.is_some()
        };
        if !enabled {
            return;
        }
        let mut task = self.speaker_task.lock().unwrap();
        let finished = task
            .as_ref()
            .map(|handle| handle.is_finished())
            .unwrap_or(true);
        if finished {
            let this = Arc::clone(self);
            *task = Some(tokio::spawn(async move {
                this.speaker_loop().await;
            }));
        }
    }

    async fn speaker_loop(self: Arc<Self>) {
        while !self.state.lock().unwrap().closed {
            tokio::time::sleep(Duration::from_secs_f64(
                self.settings.speaker_interval_seconds,
            ))
            .await;
            self.label_pending().await;
        }
    }

    /// Give the waiting utterances their speakers (a batch of up to speaker_batch_seconds).
    pub async fn label_pending(self: &Arc<Self>) {
        let (speakers, batch) = {
            let state = self.state.lock().unwrap();
            let Some(speakers) = state.speakers.clone() else {
                return;
            };
            let mut batch = Vec::new();
            let mut seconds = 0.0;
            for utterance in &state.pending {
                if !batch.is_empty()
                    && seconds + utterance.seconds() > self.settings.speaker_batch_seconds
                {
                    break;
                }
                batch.push(utterance.clone());
                seconds += utterance.seconds();
            }
            (speakers, batch)
        };
        if batch.is_empty() {
            return;
        }
        let result = {
            let mut speakers = speakers.lock().await;
            speakers.label(&batch).await
        };
        let lines_for_vote = {
            let mut state = self.state.lock().unwrap();
            let lines = match result {
                Ok(lines) => lines,
                Err(e) => {
                    state.speaker_failures += 1;
                    eprintln!(
                        "Meeting speakers: diarization failed ({}): {e}",
                        state.speaker_failures
                    );
                    if state.speaker_failures < 3 {
                        return;
                    }
                    // keep the log moving: these stay without a speaker
                    batch
                        .iter()
                        .filter(|u| !u.text.is_empty())
                        .map(|u| SpeakerLine::new(u.at, UNLABELED, &u.text))
                        .collect()
                }
            };
            state.speaker_failures = 0;
            state.pending.drain(..batch.len());
            state.lines.extend(lines.iter().cloned());
            state.lines.sort_by_key(|line| line.at);
            lines
        };
        self.vote_names(&lines_for_vote);
        self.mark_dirty();
    }

    /// Everything said so far, oldest first (utterances without a speaker yet included).
    pub fn conversation(&self) -> Vec<SpeakerLine> {
        let state = self.state.lock().unwrap();
        let mut all = state.lines.clone();
        for u in &state.pending {
            if !u.text.is_empty() {
                all.push(SpeakerLine::new(u.at, UNLABELED, &u.text));
            }
        }
        all.sort_by_key(|line| line.at);
        all
    }

    // ── Addressing ───────────────────────────────────────────

    /// True when the utterance contains one of the wake words (outside the excluded words).
    pub fn is_addressed(&self, text: &str) -> bool {
        let mut normalized = normalize(text);
        for word in &self.wake_exclude {
            normalized = normalized.replace(word, "\0");
        }
        self.wake.iter().any(|word| normalized.contains(word))
    }

    /// True when a wake word calls the Anima: followed by a pause mark or the end,
    /// not by more words.
    pub fn is_called(&self, text: &str) -> bool {
        let mut folded = fold_text(text);
        folded = folded.trim_end().to_string();
        for word in &self.wake_exclude {
            folded = folded.replace(word, "\0");
        }
        for word in &self.wake {
            let mut start = folded.find(word);
            while let Some(index) = start {
                let mut rest = &folded[index + word.len()..];
                for honorific in HONORIFICS {
                    if rest.starts_with(honorific) {
                        rest = &rest[honorific.len()..];
                        break;
                    }
                }
                let first = rest.chars().next();
                if first.is_none()
                    || matches!(first, Some(c) if CALL_MARKS.contains(&c) || is_punctuation(c))
                {
                    return true;
                }
                let char_len = folded[index..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(1);
                let next = index + char_len;
                if next >= folded.len() {
                    break;
                }
                start = folded[next..].find(word).map(|found| found + next);
            }
        }
        false
    }

    pub fn recent_lines(&self) -> Vec<String> {
        self.state.lock().unwrap().recent.iter().cloned().collect()
    }

    /// Lines not given to the Anima yet (newest part if too long), and whether it is the first call.
    fn conversation_since_last_call(self: &Arc<Self>) -> (Vec<String>, bool) {
        let (first, new) = {
            let mut state = self.state.lock().unwrap();
            let first = state.calls == 0;
            state.calls += 1;
            let mut all = state.lines.clone();
            for u in &state.pending {
                if !u.text.is_empty() {
                    all.push(SpeakerLine::new(u.at, UNLABELED, &u.text));
                }
            }
            all.sort_by_key(|line| line.at);
            let new: Vec<SpeakerLine> = all
                .into_iter()
                .filter(|line| !state.given.contains(line))
                .collect();
            // a line without a speaker is given again once it has one
            for line in &new {
                if line.speaker != UNLABELED {
                    state.given.push(line.clone());
                }
            }
            (first, new)
        };
        self.mark_dirty();
        let rendered: Vec<String> = new
            .iter()
            .map(|line| {
                format!(
                    "{}({}): {}",
                    self.who(line),
                    line.at
                        .with_timezone(self.started.offset())
                        .format("%H:%M:%S"),
                    line.text
                )
            })
            .collect();
        let mut kept: Vec<String> = Vec::new();
        let mut size = 0usize;
        for line in rendered.iter().rev() {
            size += line.chars().count() + 1;
            if size > self.settings.context_max_chars && !kept.is_empty() {
                kept.push(crate::rt::assets::t("zoom.bridge_omitted", &[]));
                break;
            }
            kept.push(line.clone());
        }
        kept.reverse();
        (kept, first)
    }

    /// The turn text sent to the Anima when its name comes up.
    ///
    /// `screen`: a picture of the meeting client's window, taken when the
    /// Anima was called, goes with the turn. `acked`: the acknowledgement has
    /// been said for it.
    #[allow(clippy::too_many_arguments)]
    pub fn addressed_prompt(self: &Arc<Self>, text: &str, screen: bool, acked: bool) -> String {
        let s = &self.settings;
        let (lines, first) = self.conversation_since_last_call();
        let (speakers_on, mic_log, page_set, board, server_url) = {
            let state = self.state.lock().unwrap();
            (
                state.speakers.is_some(),
                !state.mic_log.is_empty(),
                state.page.is_some(),
                state.board,
                state.server_url.clone(),
            )
        };
        let since = if first {
            crate::rt::assets::t("zoom.bridge_since_start", &[])
        } else {
            crate::rt::assets::t("zoom.bridge_since_last_call", &[])
        };
        let named = crate::rt::assets::t("zoom.bridge_named_by_mic", &[]);
        let about = if speakers_on {
            let mut about = String::new();
            if mic_log {
                about.push_str(&named);
            }
            about.push_str(&crate::rt::assets::t(
                "zoom.bridge_about_voices",
                &[("prefix", LABEL_PREFIX), ("unlabeled", UNLABELED)],
            ));
            about
        } else if mic_log {
            format!(
                "{named}{}",
                crate::rt::assets::t(
                    "zoom.bridge_about_mic_only",
                    &[("label", PARTICIPANT_LABEL)]
                )
            )
        } else {
            crate::rt::assets::t("zoom.bridge_about_none", &[("label", PARTICIPANT_LABEL)])
        };
        let body = if lines.is_empty() {
            crate::rt::assets::t("zoom.bridge_no_lines", &[])
        } else {
            lines.join("\n")
        };
        let mut instructions = String::new();
        if !s.instructions.is_empty() {
            instructions.push_str(&s.instructions);
            instructions.push('\n');
        }
        if acked && !s.ack.is_empty() {
            instructions.push_str(&crate::rt::assets::t(
                "zoom.bridge_ack_given",
                &[("ack", &s.ack)],
            ));
            instructions.push('\n');
        }
        instructions.push_str(&crate::rt::assets::t("zoom.bridge_emotion_face", &[]));
        instructions.push('\n');
        if page_set {
            instructions.push_str(&crate::rt::assets::t(
                "zoom.bridge_chat_and_leave",
                &[("server", &server_url)],
            ));
            instructions.push('\n');
            if board {
                let max = BOARD_MAX_CHARS.to_string();
                instructions.push_str(&crate::rt::assets::t(
                    "zoom.bridge_board",
                    &[("server", &server_url), ("max", &max)],
                ));
                instructions.push('\n');
            }
        }
        if screen {
            instructions.push_str(&crate::rt::assets::t("zoom.bridge_screen", &[]));
            instructions.push('\n');
        }
        let attendees = self.attendee_note();
        if !attendees.is_empty() {
            instructions.push_str(&attendees);
            instructions.push('\n');
        }
        crate::rt::assets::t(
            "zoom.bridge_addressed",
            &[
                ("title", &s.title),
                ("meeting_id", &s.meeting_id),
                ("name", &s.display_name),
                ("silent", SILENT_REPLY),
                ("instructions", &instructions),
                ("since", &since),
                ("about", &about),
                ("body", &body),
                ("text", text.trim()),
            ],
        )
    }

    /// Said once on joining: the profile's greeting, a plain introduction when it sets none, "" for none.
    pub fn greeting(&self) -> String {
        let name = &self.settings.display_name;
        match &self.settings.greeting {
            Some(greeting) => greeting.replace("{name}", name),
            None => crate::rt::assets::t("zoom.bridge_greeting", &[("name", name)]),
        }
    }

    // ── Session hooks ────────────────────────────────────────

    /// Test/diagnostic hook: replace how chunks are delivered.
    pub fn set_inject(&self, inject: Option<InjectFn>) {
        self.state.lock().unwrap().inject_fn = inject;
    }

    /// The configured server URL the bridge page asks the Anima to call (no trailing slash).
    pub fn set_server_url(&self, url: impl Into<String>) {
        let url = url.into();
        self.state.lock().unwrap().server_url = url.trim().trim_end_matches('/').to_string();
    }

    pub fn server_url(&self) -> String {
        self.state.lock().unwrap().server_url.clone()
    }

    /// How to ask the bridge page something (None: the page cannot reach the meeting client).
    pub fn set_page(&self, ask: Option<PageAsk>, board: bool) {
        let mut state = self.state.lock().unwrap();
        state.page = ask;
        state.board = board && state.page.is_some();
    }

    /// Clear the page only when it is still the ask this session installed
    /// (v1 `_close_meeting`: a reconnected bridge may already have its own page there).
    pub fn clear_page(&self, ask: &PageAsk) {
        let mut state = self.state.lock().unwrap();
        if state
            .page
            .as_ref()
            .is_some_and(|page| Arc::ptr_eq(page, ask))
        {
            state.page = None;
            state.board = false;
        }
    }

    /// How many sessions are currently attached (the connection release guard in tests).
    pub fn attached_count(&self) -> usize {
        self.state.lock().unwrap().attached
    }

    /// Whether this meeting has been closed (ended or its reconnect grace elapsed).
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    pub async fn show_board(self: &Arc<Self>, text: &str) -> Value {
        let text = text.trim().to_string();
        if text.chars().count() > BOARD_MAX_CHARS {
            return json!({
                "ok": false,
                "shared": false,
                "error": format!("too long (at most {BOARD_MAX_CHARS} characters)"),
            });
        }
        let (page, board) = {
            let state = self.state.lock().unwrap();
            (state.page.clone(), state.board)
        };
        let Some(page) = page.filter(|_| board) else {
            return json!({
                "ok": false,
                "shared": false,
                "error": "this meeting has no board",
            });
        };
        let answer = page(
            json!({"type": "meeting_board", "text": text}),
            BOARD_WAIT_SEC,
        )
        .await;
        let Some(answer) = answer else {
            return json!({
                "ok": false,
                "shared": false,
                "error": "no answer from the meeting page",
            });
        };
        let ok = answer.get("ok") == Some(&Value::Bool(true));
        let shared = answer.get("shared") == Some(&Value::Bool(true));
        let mut result = Map::new();
        result.insert("ok".to_string(), Value::Bool(ok));
        result.insert("shared".to_string(), Value::Bool(shared));
        if let Some(error) = answer.get("error").filter(|v| json_truthy(v)) {
            result.insert("error".to_string(), Value::String(value_to_string(error)));
        }
        if ok && !text.is_empty() {
            let logged: String = if text.chars().count() <= BOARD_LOG_CHARS {
                text.clone()
            } else {
                format!(
                    "{}…",
                    text.chars().take(BOARD_LOG_CHARS).collect::<String>()
                )
            };
            self.add_own(&logged, false, true);
        }
        Value::Object(result)
    }

    pub async fn post_chat(self: &Arc<Self>, text: &str) -> Value {
        let text = text.trim().to_string();
        if text.is_empty() {
            return json!({"posted": false, "error": "empty text"});
        }
        if text.chars().count() > CHAT_MAX_CHARS {
            return json!({
                "posted": false,
                "error": format!("too long (at most {CHAT_MAX_CHARS} characters)"),
            });
        }
        let page = self.state.lock().unwrap().page.clone();
        let Some(page) = page else {
            return json!({
                "posted": false,
                "error": "the meeting page cannot reach the meeting chat",
            });
        };
        let answer = page(json!({"type": "meeting_chat", "text": text}), CHAT_WAIT_SEC).await;
        let Some(answer) = answer else {
            return json!({"posted": false, "error": "no answer from the meeting page"});
        };
        if answer.get("posted") == Some(&Value::Bool(true)) {
            self.add_own(&text, true, false);
            return json!({"posted": true});
        }
        let error = answer
            .get("error")
            .filter(|v| json_truthy(v))
            .map(value_to_string)
            .unwrap_or_else(|| "not posted".to_string());
        json!({"posted": false, "error": error})
    }

    pub async fn request_leave(self: &Arc<Self>) -> Value {
        let (closed, page) = {
            let state = self.state.lock().unwrap();
            (state.closed, state.page.clone())
        };
        if closed {
            return json!({"leaving": false, "error": "not in a meeting"});
        }
        let Some(page) = page else {
            return json!({
                "leaving": false,
                "error": "the meeting page cannot leave the meeting",
            });
        };
        let answer = page(json!({"type": "meeting_leave"}), LEAVE_WAIT_SEC).await;
        let Some(answer) = answer else {
            return json!({"leaving": false, "error": "no answer from the meeting page"});
        };
        if answer.get("leaving") == Some(&Value::Bool(true)) {
            eprintln!(
                "Meeting bridge {}: the Anima leaves the meeting",
                self.meeting_uuid
            );
            return json!({"leaving": true});
        }
        let error = answer
            .get("error")
            .filter(|v| json_truthy(v))
            .map(value_to_string)
            .unwrap_or_else(|| "the meeting page will not leave".to_string());
        json!({"leaving": false, "error": error})
    }

    // ── Lifecycle ────────────────────────────────────────────

    /// Join the open meeting with this id, or open a new one.
    pub fn attach(
        settings: MeetingSettings,
        inject: Option<InjectFn>,
        clock: MeetingClock,
        state_dir: Option<PathBuf>,
    ) -> (Arc<Self>, bool) {
        let key = (settings.anima_name.clone(), settings.meeting_id.clone());
        let mut open = OPEN_MEETINGS.lock().unwrap();
        let existing = open.get(&key).cloned();
        let (meeting, resumed) = match existing {
            Some(existing) if !existing.state.lock().unwrap().closed => (existing, true),
            _ => {
                let restored = state_dir.as_deref().and_then(|dir| {
                    Self::restore(settings.clone(), inject.clone(), clock.clone(), dir)
                });
                match restored {
                    Some(restored) => (restored, true),
                    None => (
                        Self::new_with_inject(settings, inject, clock, state_dir),
                        false,
                    ),
                }
            }
        };
        let already = open
            .get(&key)
            .map(|stored| Arc::ptr_eq(stored, &meeting))
            .unwrap_or(false);
        if !already {
            open.insert(key, Arc::clone(&meeting));
        }
        drop(open);
        let mut state = meeting.state.lock().unwrap();
        if let Some(task) = state.release_task.take() {
            task.abort();
            if state.heard {
                state.gap_pending = true;
            }
        }
        state.attached += 1;
        drop(state);
        (meeting, resumed)
    }

    pub async fn release(self: &Arc<Self>) {
        let grace = {
            let mut state = self.state.lock().unwrap();
            state.attached = state.attached.saturating_sub(1);
            if state.attached > 0 || state.closed || state.release_task.is_some() {
                return;
            }
            self.settings.resume_grace_seconds
        };
        if grace <= 0.0 {
            self.close().await;
            return;
        }
        let this = Arc::clone(self);
        let mut state = self.state.lock().unwrap();
        if state.closed || state.release_task.is_some() {
            return;
        }
        let handle = tokio::spawn(async move {
            this.close_after(grace).await;
        });
        state.release_task = Some(handle);
    }

    async fn close_after(self: Arc<Self>, grace: f64) {
        tokio::time::sleep(Duration::from_secs_f64(grace.max(0.0))).await;
        {
            let mut state = self.state.lock().unwrap();
            state.release_task = None;
        }
        self.close().await;
    }

    /// Server shutdown: stop here and keep the meeting on disk.
    pub async fn suspend(self: &Arc<Self>) {
        let (closed, has_state_dir) = {
            let state = self.state.lock().unwrap();
            (state.closed, state.state_dir.is_some())
        };
        if closed {
            return;
        }
        if !has_state_dir {
            self.close().await;
            return;
        }
        let (release, flush, speaker, save) = {
            let mut state = self.state.lock().unwrap();
            let release = state.release_task.take();
            let flush = state.flush_task.take();
            let save = state.save_handle.take();
            drop(state);
            let speaker = self.speaker_task.lock().unwrap().take();
            (release, flush, speaker, save)
        };
        for handle in [release, flush, speaker].into_iter().flatten() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = save {
            handle.abort();
            let _ = handle.await;
        }
        let this = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || this.save()).await;
        self.state.lock().unwrap().closed = true;
        remove_open_meeting(self);
        eprintln!(
            "Meeting bridge {} kept for the restarted server",
            self.meeting_uuid
        );
    }

    // ── Delivery ─────────────────────────────────────────────

    pub fn start(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            if state.flush_task.is_none() && !state.closed {
                let this = Arc::clone(self);
                state.flush_task = Some(tokio::spawn(async move {
                    this.flush_loop().await;
                }));
            }
        }
        self.start_speaker_loop();
    }

    async fn flush_loop(self: Arc<Self>) {
        loop {
            if self.state.lock().unwrap().closed {
                break;
            }
            tokio::time::sleep(Duration::from_secs_f64(
                self.settings.chunk_interval_seconds.max(0.0),
            ))
            .await;
            self.flush().await;
        }
    }

    fn header(&self, seq: u64) -> String {
        let s = &self.settings;
        format!(
            "[Zoom会議実況 チャンク#{seq} | 会議: {} ({}) | {}〜]",
            s.title,
            s.meeting_id,
            self.started.format("%H:%M")
        )
    }

    async fn deliver(&self, content: &str, source_seq: &str, intent: &str) -> bool {
        let inject = self
            .state
            .lock()
            .unwrap()
            .inject_fn
            .clone()
            .unwrap_or_else(|| default_inject(&self.settings.anima_name));
        let delivery = MeetingDelivery {
            content: content.to_string(),
            source: "zoom".to_string(),
            source_message_id: format!("{}:{}", self.meeting_uuid, source_seq),
            external_channel_id: self.settings.meeting_id.clone(),
            external_thread_ts: format!("zoom-{}", self.meeting_uuid),
            intent: intent.to_string(),
        };
        match inject(delivery).await {
            Ok(()) => true,
            Err(e) => {
                eprintln!(
                    "Meeting bridge: failed to deliver {} for {}: {e}",
                    source_seq, self.meeting_uuid
                );
                false
            }
        }
    }

    pub async fn flush(self: &Arc<Self>) -> bool {
        let _flush_guard = self.flush_lock.lock().await;
        let (lines, seq, gap) = {
            let mut state = self.state.lock().unwrap();
            if state.buffer.is_empty() || !state.heard {
                return true;
            }
            let lines = std::mem::take(&mut state.buffer);
            let seq = state.seq;
            let gap = state.gap_pending;
            state.buffer_chars = 0;
            state.seq += 1;
            state.gap_pending = false;
            (lines, seq, gap)
        };
        let mut body: Vec<String> = if gap {
            let mut body = Vec::with_capacity(lines.len() + 1);
            body.push(GAP_NOTICE.to_string());
            body.extend(lines.iter().cloned());
            body
        } else {
            lines.clone()
        };
        let attendees = self.attendee_note();
        if !attendees.is_empty() {
            body.insert(0, attendees);
        }
        let content = format!(
            "{}
{}",
            self.header(seq),
            body.join(
                "
"
            )
        );
        let ok = self
            .deliver(&content, &seq.to_string(), "meeting_transcript")
            .await;
        if ok {
            self.state.lock().unwrap().delivered += 1;
            self.mark_dirty();
        } else {
            let mut state = self.state.lock().unwrap();
            let newer = std::mem::take(&mut state.buffer);
            state.buffer_chars += lines
                .iter()
                .map(|line| line.chars().count() + 1)
                .sum::<usize>();
            let mut restored = lines;
            restored.extend(newer);
            state.buffer = restored;
            state.gap_pending = gap;
        }
        ok
    }

    pub async fn close(self: &Arc<Self>) {
        let (flush, speaker, save) = {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return;
            }
            state.closed = true;
            let flush = state.flush_task.take();
            let save = state.save_handle.take();
            drop(state);
            let speaker = self.speaker_task.lock().unwrap().take();
            (flush, speaker, save)
        };
        remove_open_meeting(self);
        if let Some(handle) = save {
            handle.abort();
            let _ = handle.await;
        }
        for handle in [flush, speaker].into_iter().flatten() {
            handle.abort();
            let _ = handle.await;
        }
        self.flush().await;
        let delivered = self.state.lock().unwrap().delivered;
        if delivered > 0 {
            let s = &self.settings;
            let header = format!(
                "[Zoom会議終了 | 会議: {} ({}) | 全{}チャンク配信済み]",
                s.title, s.meeting_id, delivered
            );
            let body = crate::rt::assets::t("zoom.meeting_ended_body", &[]);
            let _ = self
                .deliver(
                    &format!(
                        "{header}
{body}"
                    ),
                    "end",
                    "meeting_ended",
                )
                .await;
        }
        let this = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || this.forget_saved()).await;
        eprintln!(
            "Meeting bridge {} closed ({} chunks delivered)",
            self.meeting_uuid, delivered
        );
    }

    // ── Kept on disk ─────────────────────────────────────────

    pub fn save(&self) {
        let _save_guard = self.save_lock.lock().unwrap();
        let (state_dir, snapshot, speakers, speakers_saved) = {
            let state = self.state.lock().unwrap();
            let Some(state_dir) = state.state_dir.clone() else {
                return;
            };
            let now = (self.clock)();
            let offset = self.started.offset();
            let line_value = |item: &SpeakerLine| -> Value {
                json!([
                    item.at.with_timezone(offset).to_rfc3339(),
                    item.speaker,
                    item.text
                ])
            };
            let lines: Vec<Value> = state.lines.iter().map(line_value).collect();
            let given: Vec<Value> = state.given.iter().map(line_value).collect();
            let pending: Vec<Value> = state
                .pending
                .iter()
                .filter(|u| !u.text.is_empty())
                .map(|u| json!([u.at.with_timezone(offset).to_rfc3339(), u.text]))
                .collect();
            let mut name_votes = Map::new();
            for (label, votes) in &state.name_votes {
                let mut inner = Map::new();
                for (name, weight) in votes {
                    inner.insert(name.clone(), json!(weight));
                }
                name_votes.insert(label.clone(), Value::Object(inner));
            }
            let mut map = Map::new();
            map.insert("version".to_string(), json!(1));
            map.insert("saved_at".to_string(), json!(now.to_rfc3339()));
            map.insert("meeting_uuid".to_string(), json!(self.meeting_uuid));
            map.insert("started".to_string(), json!(self.started.to_rfc3339()));
            map.insert("seq".to_string(), json!(state.seq));
            map.insert("delivered".to_string(), json!(state.delivered));
            map.insert("heard".to_string(), json!(state.heard));
            map.insert("calls".to_string(), json!(state.calls));
            map.insert("buffer".to_string(), json!(state.buffer.clone()));
            map.insert("lines".to_string(), Value::Array(lines));
            map.insert("given".to_string(), Value::Array(given));
            map.insert("pending".to_string(), Value::Array(pending));
            map.insert("name_votes".to_string(), Value::Object(name_votes));
            (
                state_dir,
                Value::Object(map),
                state.speakers.clone(),
                state.speakers_saved,
            )
        };
        let path = meeting_state_path(&state_dir, &self.settings);
        let text = python_json_dumps(&snapshot);
        if let Err(e) = ensure_state_dir(&state_dir).and_then(|_| write_private(&path, &text)) {
            eprintln!(
                "Meeting bridge {}: could not save its state: {e}",
                self.meeting_uuid
            );
            return;
        }
        if let Some(speakers) = speakers {
            let exported = {
                let Ok(guard) = speakers.try_lock() else {
                    return;
                };
                let version = guard.version;
                if version as i64 == speakers_saved {
                    return;
                }
                (version, guard.export_state())
            };
            let speaker_path = speakers_state_path(&path);
            let speaker_text = python_json_dumps(&exported.1);
            match write_private(&speaker_path, &speaker_text) {
                Ok(()) => {
                    self.state.lock().unwrap().speakers_saved = exported.0 as i64;
                }
                Err(e) => {
                    eprintln!(
                        "Meeting bridge {}: could not save its speakers: {e}",
                        self.meeting_uuid
                    );
                }
            }
        }
    }

    pub fn forget_saved(&self) {
        let _save_guard = self.save_lock.lock().unwrap();
        let state_dir = self.state.lock().unwrap().state_dir.clone();
        let Some(state_dir) = state_dir else {
            return;
        };
        let path = meeting_state_path(&state_dir, &self.settings);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(speakers_state_path(&path));
    }

    /// The meeting saved for this id, if it was saved recently.
    pub fn restore(
        settings: MeetingSettings,
        inject: Option<InjectFn>,
        clock: MeetingClock,
        state_dir: &Path,
    ) -> Option<Arc<Self>> {
        let path = meeting_state_path(state_dir, &settings);
        if !path.is_file() {
            return None;
        }
        let mut meeting = Self::new_with_inject(
            settings,
            inject,
            clock.clone(),
            Some(state_dir.to_path_buf()),
        );
        let saved_at = {
            let inner = Arc::get_mut(&mut meeting).expect("new meeting is unique");
            match load_saved_state(inner, &path) {
                Ok(saved_at) => saved_at,
                Err(e) => {
                    eprintln!("Meeting bridge: saved state unreadable: {e}");
                    inner.forget_saved();
                    return None;
                }
            }
        };
        let max_age = chrono::Duration::from_std(RESTORE_MAX_AGE).unwrap_or_default();
        if (clock)() - saved_at > max_age {
            meeting.forget_saved();
            meeting.state.lock().unwrap().state_dir = None;
            if tokio::runtime::Handle::try_current().is_ok() {
                let this = Arc::clone(&meeting);
                drop(tokio::spawn(async move {
                    this.close().await;
                }));
            }
            eprintln!(
                "Meeting bridge {}: saved state too old, closing it",
                meeting.meeting_uuid
            );
            return None;
        }
        {
            let mut state = meeting.state.lock().unwrap();
            state.gap_pending = state.heard;
        }
        eprintln!(
            "Meeting bridge {}: continued from its saved state",
            meeting.meeting_uuid
        );
        Some(meeting)
    }
}

fn ensure_state_dir(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
    }
    Ok(())
}

fn meeting_state_path(state_dir: &Path, settings: &MeetingSettings) -> PathBuf {
    let key = format!("{}__{}", settings.anima_name, settings.meeting_id);
    let safe: String = key
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    state_dir.join(format!("{safe}.json"))
}

fn speakers_state_path(path: &Path) -> PathBuf {
    path.with_extension("speakers.json")
}

fn python_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Python `json.dumps(value, ensure_ascii=False)` (default separators/order).
fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_json_string(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_json_dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", python_json_string(key), python_json_dumps(value))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn parse_datetime_value(value: &Value, field: &str) -> Result<DateTime<FixedOffset>, String> {
    let text = value
        .as_str()
        .ok_or_else(|| format!("{field} is not a string"))?;
    DateTime::parse_from_rfc3339(text).map_err(|e| format!("{field} is unreadable ({e})"))
}

fn parse_speaker_line(item: &Value) -> Result<SpeakerLine, String> {
    let entry = item
        .as_array()
        .ok_or_else(|| "saved line is not a list".to_string())?;
    if entry.len() != 3 {
        return Err("saved line is not a 3-item list".to_string());
    }
    let at = parse_datetime_value(&entry[0], "saved line time")?.with_timezone(&Utc);
    let speaker = value_to_string(&entry[1]);
    let text = value_to_string(&entry[2]);
    Ok(SpeakerLine::new(at, &speaker, &text))
}

fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| number.as_f64().map(|f| f as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn load_saved_state(
    meeting: &mut VoiceMeeting,
    path: &Path,
) -> Result<DateTime<FixedOffset>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let value: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let root = value
        .as_object()
        .ok_or_else(|| "saved state is not an object".to_string())?;
    let field = |key: &str| -> Result<&Value, String> {
        root.get(key).ok_or_else(|| format!("missing {key}"))
    };
    let saved_at = parse_datetime_value(field("saved_at")?, "saved_at")?;
    let meeting_uuid = value_to_string(field("meeting_uuid")?);
    let started = parse_datetime_value(field("started")?, "started")?;
    let seq = py_int(field("seq")?)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| "invalid seq".to_string())?;
    let delivered = py_int(field("delivered")?)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| "invalid delivered".to_string())?;
    let heard = json_truthy(field("heard")?);
    let calls = py_int(field("calls")?)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| "invalid calls".to_string())?;
    let buffer: Vec<String> = field("buffer")?
        .as_array()
        .ok_or_else(|| "buffer is not a list".to_string())?
        .iter()
        .map(value_to_string)
        .collect();
    let buffer_chars = buffer.iter().map(|line| line.chars().count() + 1).sum();
    let mut lines: Vec<SpeakerLine> = field("lines")?
        .as_array()
        .ok_or_else(|| "lines is not a list".to_string())?
        .iter()
        .map(parse_speaker_line)
        .collect::<Result<Vec<_>, _>>()?;
    for item in field("pending")?
        .as_array()
        .ok_or_else(|| "pending is not a list".to_string())?
    {
        let entry = item
            .as_array()
            .ok_or_else(|| "saved pending item is not a list".to_string())?;
        if entry.len() != 2 {
            return Err("saved pending item is not a 2-item list".to_string());
        }
        let at = parse_datetime_value(&entry[0], "pending time")?.with_timezone(&Utc);
        let text = value_to_string(&entry[1]);
        lines.push(SpeakerLine::new(at, UNLABELED, &text));
    }
    lines.sort_by_key(|line| line.at);
    let mut given: Vec<SpeakerLine> = Vec::new();
    for line in field("given")?
        .as_array()
        .ok_or_else(|| "given is not a list".to_string())?
    {
        let line = parse_speaker_line(line)?;
        if !given.contains(&line) {
            given.push(line);
        }
    }
    let mut name_votes: IndexMap<String, Vec<(String, f64)>> = IndexMap::new();
    if let Some(votes_value) = root.get("name_votes") {
        let votes_map = votes_value
            .as_object()
            .ok_or_else(|| "name_votes is not an object".to_string())?;
        for (label, inner_value) in votes_map {
            let inner_map = inner_value
                .as_object()
                .ok_or_else(|| "name_votes entry is not an object".to_string())?;
            let mut votes = Vec::new();
            for (name, weight_value) in inner_map {
                let weight = py_float(weight_value)
                    .ok_or_else(|| "name_votes weight is invalid".to_string())?;
                votes.push((name.clone(), weight));
            }
            name_votes.insert(label.clone(), votes);
        }
    }
    let speakers_path = speakers_state_path(path);
    let restored_speakers = if speakers_path.is_file() {
        let text = std::fs::read_to_string(&speakers_path).map_err(|e| e.to_string())?;
        Some(serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?)
    } else {
        None
    };
    meeting.meeting_uuid = meeting_uuid;
    meeting.started = started;
    let mut state = meeting.state.lock().unwrap();
    state.seq = seq;
    state.delivered = delivered;
    state.heard = heard;
    state.calls = calls;
    state.buffer = buffer;
    state.buffer_chars = buffer_chars;
    state.lines = lines;
    state.given = given;
    state.name_votes = name_votes;
    if let Some(saved) = restored_speakers {
        state.restored_speakers = Some(saved);
    }
    Ok(saved_at)
}

fn remove_open_meeting(meeting: &Arc<VoiceMeeting>) {
    let key = (
        meeting.settings.anima_name.clone(),
        meeting.settings.meeting_id.clone(),
    );
    let mut open = OPEN_MEETINGS.lock().unwrap();
    let same = open
        .get(&key)
        .map(|stored| Arc::ptr_eq(stored, meeting))
        .unwrap_or(false);
    if same {
        open.shift_remove(&key);
    }
}

fn attending_last(anima_name: &str) -> Option<Arc<VoiceMeeting>> {
    let open = OPEN_MEETINGS.lock().unwrap();
    let mut attending = Vec::new();
    let mut reachable = Vec::new();
    for ((anima, _), meeting) in open.iter() {
        if anima != anima_name {
            continue;
        }
        let page_present = {
            let state = meeting.state.lock().unwrap();
            if state.closed {
                continue;
            }
            state.page.is_some()
        };
        attending.push(Arc::clone(meeting));
        if page_present {
            reachable.push(Arc::clone(meeting));
        }
    }
    if reachable.is_empty() {
        attending.pop()
    } else {
        reachable.pop()
    }
}

/// Server shutdown: keep every attended meeting for the restarted server instead of ending it.
pub async fn suspend_open_meetings() {
    let meetings: Vec<Arc<VoiceMeeting>> =
        OPEN_MEETINGS.lock().unwrap().values().cloned().collect();
    for meeting in meetings {
        meeting.suspend().await;
    }
}

/// Write `text` in the chat of the meeting the Anima is attending through a bridge.
pub async fn post_meeting_chat(anima_name: &str, text: &str) -> Value {
    let Some(meeting) = attending_last(anima_name) else {
        return json!({"posted": false, "error": "not in a meeting"});
    };
    meeting.post_chat(text).await
}

/// Put `text` on the board of the meeting the Anima is attending through a bridge.
pub async fn show_meeting_board(anima_name: &str, text: &str) -> Value {
    let Some(meeting) = attending_last(anima_name) else {
        return json!({"ok": false, "shared": false, "error": "not in a meeting"});
    };
    meeting.show_board(text).await
}

/// Leave the meeting the Anima is attending through a bridge (after its voice has finished).
pub async fn leave_meeting(anima_name: &str) -> Value {
    let Some(meeting) = attending_last(anima_name) else {
        return json!({"leaving": false, "error": "not in a meeting"});
    };
    meeting.request_leave().await
}

fn json_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

fn only_speaker_in(mic_log: &[(DateTime<Utc>, Vec<String>)], at: DateTime<Utc>) -> Option<String> {
    if mic_log.is_empty() {
        return None;
    }
    let start = at - chrono::Duration::seconds(1);
    let end = at + chrono::Duration::seconds(2);
    let mut names: HashSet<String> = HashSet::new();
    let mut before: Option<&Vec<String>> = None;
    for (when, could) in mic_log {
        if *when <= start {
            before = Some(could);
        } else if *when <= end {
            names.extend(could.iter().cloned());
        } else {
            break;
        }
    }
    if let Some(before) = before {
        names.extend(before.iter().cloned());
    }
    if names.len() == 1 {
        names.into_iter().next()
    } else {
        None
    }
}

#[cfg(test)]
#[path = "meeting_tests.rs"]
pub(crate) mod tests;
