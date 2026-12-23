//! WP rt-voice VO3b-2b: v1 `VoiceSession` meeting hooks.
//!
//! Mirrors `core/voice/session.py` lines for the meeting mode: the ordered
//! meeting STT worker, reply/pending handling, transport reply tap, page
//! requests (screen/chat/board/leave), acknowledgement, and close/release.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::rt::voice::meeting::{PageAsk, VoiceMeeting, parse_attendees};
use crate::rt::voice::session::{
    MIN_SPEECH_BYTES, SILENCE_RMS_THRESHOLD, SessionState, VoiceSession, VoiceTransport,
    VoiceTurnTiming, monotonic_secs, normalized_rms_from_pcm16, voice_turn_log_line, wav_seconds,
};
use crate::rt::voice::stt::PCM16_SAMPLE_RATE;

/// v1 `MEETING_LABEL_WAIT_SEC`.
pub const MEETING_LABEL_WAIT_SEC: f64 = 1.0;
/// v1 `MEETING_BUSY_POLL_SEC`.
pub const MEETING_BUSY_POLL_SEC: f64 = 0.2;
/// v1 `MEETING_SCREEN_WAIT_SEC`.
pub const MEETING_SCREEN_WAIT_SEC: f64 = 3.0;
/// v1 `MEETING_SCREEN_MAX_B64`.
pub const MEETING_SCREEN_MAX_B64: usize = 4 * 1024 * 1024;
/// v1 `_MEETING_SCREEN_TYPES`.
pub const MEETING_SCREEN_TYPES: [&str; 3] = ["image/jpeg", "image/png", "image/webp"];

/// One utterance handed from `speech_end` to the ordered meeting STT worker.
#[derive(Debug, Clone)]
pub(super) struct MeetingUtterance {
    pub(super) audio: Vec<u8>,
    pub(super) from_person: String,
    pub(super) started_at: DateTime<FixedOffset>,
}

/// v1 `_MeetingTranscriptTap`: copies the Anima's spoken replies into the meeting log.
pub(super) struct MeetingTranscriptTap {
    pub(super) inner: Arc<dyn VoiceTransport>,
    pub(super) meeting: Arc<VoiceMeeting>,
    pub(super) parts: StdMutex<Vec<String>>,
}

impl MeetingTranscriptTap {
    fn record_event(&self, event: &Value) {
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            return;
        };
        match kind {
            "response_start" => {
                self.parts.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
            "response_text" => {
                // v1 `str(event.get("text") or "")`: falsy values become empty,
                // while `true` stringifies as Python's `"True"`.
                let part = match event.get("text") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::Bool(false)) => String::new(),
                    Some(Value::Bool(true)) => "True".to_string(),
                    Some(Value::Number(number))
                        if number.as_f64().is_some_and(|value| value == 0.0) =>
                    {
                        String::new()
                    }
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Array(values)) if values.is_empty() => String::new(),
                    Some(Value::Object(values)) if values.is_empty() => String::new(),
                    Some(other) => other.to_string(),
                };
                self.parts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(part);
            }
            "response_done" => {
                let text = {
                    let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
                    let text = parts.join("");
                    parts.clear();
                    text
                };
                if !text.trim().is_empty() {
                    self.meeting.add_own(&text, false, false);
                }
            }
            _ => {}
        }
    }
}

impl VoiceTransport for MeetingTranscriptTap {
    fn send_event(&self, event: Value) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.record_event(&event);
            self.inner.send_event(event).await
        })
    }

    fn send_audio(&self, data: Vec<u8>) -> BoxFuture<'_, anyhow::Result<()>> {
        self.inner.send_audio(data)
    }
}

impl VoiceSession {
    /// v1 `_queue_meeting_utterance` (state lock already held by `speech_end_impl`).
    pub(super) fn queue_meeting_utterance_locked(
        &self,
        state: &mut SessionState,
        from_person: &str,
    ) {
        let audio = std::mem::take(&mut state.audio_buffer);
        state.streamer.reset();
        if state.closed || audio.len() < MIN_SPEECH_BYTES {
            return;
        }
        if normalized_rms_from_pcm16(&audio) < SILENCE_RMS_THRESHOLD {
            return;
        }
        let Some(meeting) = self.params.meeting.as_ref() else {
            return;
        };
        let seconds = audio.len() as f64 / (PCM16_SAMPLE_RATE as f64 * 2.0);
        let started_at = meeting.now()
            - chrono::Duration::from_std(Duration::from_secs_f64(seconds)).unwrap_or_default();
        state.meeting_queue.push_back(MeetingUtterance {
            audio,
            from_person: from_person.to_string(),
            started_at,
        });
        state.meeting_notify.notify_one();
        let need_worker = state
            .meeting_worker
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished);
        if need_worker {
            let session = self.clone();
            state.meeting_worker = Some(tokio::spawn(async move {
                session.meeting_stt_loop().await;
            }));
        }
    }

    async fn meeting_stt_loop(&self) {
        let Some(meeting) = self.params.meeting.clone() else {
            return;
        };
        loop {
            let item = {
                let mut state = self.state.lock().await;
                if state.closed {
                    return;
                }
                match state.meeting_queue.pop_front() {
                    Some(item) => item,
                    None => {
                        let notify = state.meeting_notify.clone();
                        drop(state);
                        notify.notified().await;
                        continue;
                    }
                }
            };
            let result = self
                .params
                .stt
                .transcribe_buffer(item.audio.clone(), None)
                .await;
            let transcript = match result {
                Ok(result) => result,
                Err(error) => {
                    eprintln!("Meeting STT failed ({}): {error}", self.params.anima_name);
                    self.send_error(&crate::rt::assets::t("voice.stt_failed", &[]))
                        .await;
                    continue;
                }
            };
            let text = transcript.raw_text.trim().to_string();
            if text.is_empty() {
                continue;
            }
            meeting.add_utterance(&text, Some(&item.audio), Some(item.started_at));
            if let Err(error) = self
                .params
                .transport
                .send_event(json!({"type": "transcript", "text": text}))
                .await
            {
                eprintln!(
                    "Meeting transcript event send error ({}): {error}",
                    self.params.anima_name
                );
            }
            if !meeting.is_addressed(&text) {
                continue;
            }
            if self.meeting_busy().await {
                eprintln!(
                    "meeting: called while busy, answering after the current reply anima={}",
                    self.params.anima_name
                );
                let mut state = self.state.lock().await;
                state.meeting_pending.push((text, item.from_person));
                let need_pending = state
                    .meeting_pending_task
                    .as_ref()
                    .is_none_or(tokio::task::JoinHandle::is_finished);
                if need_pending {
                    let session = self.clone();
                    state.meeting_pending_task = Some(tokio::spawn(async move {
                        session.meeting_reply_when_free().await;
                    }));
                }
                continue;
            }
            self.start_meeting_reply(&text, &item.from_person).await;
        }
    }

    async fn meeting_busy(&self) -> bool {
        let state = self.state.lock().await;
        let replying = state
            .meeting_reply_task
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        replying || state.processing || state.tts_playing
    }

    async fn start_meeting_reply(&self, text: &str, from_person: &str) {
        let text = text.to_string();
        let from_person = from_person.to_string();
        let session = self.clone();
        let mut state = self.state.lock().await;
        state.meeting_reply_task = Some(tokio::spawn(async move {
            session.meeting_reply(text, from_person).await;
        }));
    }

    async fn take_meeting_pending(&self) -> Option<(String, String)> {
        let mut state = self.state.lock().await;
        if state.meeting_pending.is_empty() {
            return None;
        }
        let pending = std::mem::take(&mut state.meeting_pending);
        let caller = pending
            .last()
            .map(|(_, from)| from.clone())
            .unwrap_or_default();
        let joined = pending
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n");
        Some((joined, caller))
    }

    async fn meeting_reply_when_free(&self) {
        loop {
            if self.state.lock().await.closed {
                return;
            }
            if !self.meeting_busy().await {
                break;
            }
            tokio::time::sleep(Duration::from_secs_f64(MEETING_BUSY_POLL_SEC)).await;
        }
        let pending = self.take_meeting_pending().await;
        if let Some((text, from_person)) = pending
            && !self.state.lock().await.closed
        {
            self.start_meeting_reply(&text, &from_person).await;
        }
    }

    async fn meeting_reply(&self, text: String, from_person: String) {
        let Some(meeting) = self.params.meeting.clone() else {
            return;
        };
        let mut turn = VoiceTurnTiming::new(monotonic_secs());
        turn.delegation_counter_at_start =
            self.front_conversation.delegation_job_counter() as usize;
        {
            let mut state = self.state.lock().await;
            state.active_turn = Some(turn);
            state.processing = true;
        }
        let reply_result: anyhow::Result<()> = async {
            let acked = !meeting.settings.ack.is_empty() && meeting.is_called(&text);
            if acked {
                self.send_meeting_ack().await;
            }
            let screen = self.meeting_screen_images();
            let label = async {
                let _ = tokio::time::timeout(
                    Duration::from_secs_f64(MEETING_LABEL_WAIT_SEC),
                    meeting.label_pending(),
                )
                .await;
            };
            let (images, ()) = tokio::join!(screen, label);
            let mut text = text;
            let mut from_person = from_person;
            if let Some((later, caller)) = self.take_meeting_pending().await {
                text = format!("{text}\n{later}");
                from_person = caller;
            }
            let prompt = meeting.addressed_prompt(&text, !images.is_empty(), acked);
            self.respond_to_text_full(prompt, &from_person, false, images, true)
                .await
        }
        .await;
        if let Err(error) = reply_result {
            eprintln!("Meeting reply failed ({}): {error}", self.params.anima_name);
        }
        let mut state = self.state.lock().await;
        self.finish_meeting_turn_state(&mut state);
    }

    /// v1 `_meeting_reply` finally block (also applied when an unfinished reply
    /// task is cancelled by `_close_meeting`).
    pub(super) fn finish_meeting_turn_state(&self, state: &mut SessionState) {
        state.processing = false;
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
    }

    async fn send_meeting_ack(&self) {
        if self.params.meeting.is_none() || self.voice_filler_phrases.is_empty() {
            return;
        }
        let text = self.voice_filler_phrases[0].clone();
        let path = self.voice_filler_cache_path(&text);
        let cached = std::fs::read(&path).unwrap_or_default();
        let (audio, seconds) = if cached.is_empty() {
            (Vec::new(), None)
        } else {
            let seconds = wav_seconds(&cached);
            if seconds.is_some() {
                (cached, seconds)
            } else {
                (Vec::new(), None)
            }
        };
        let (audio, seconds) = if let Some(seconds) = seconds {
            (audio, seconds)
        } else {
            let provider = self.params.tts_config.provider.clone();
            let Ok(speech) =
                crate::rt::phone::speech::prepare_speech(&text, Some(&provider), None, None)
            else {
                return;
            };
            if speech.spoken.is_empty() {
                return;
            }
            let Ok(audio) = self
                .params
                .tts
                .synthesize_full(&speech.spoken, &self.params.tts_config)
                .await
            else {
                return;
            };
            let Some(seconds) = wav_seconds(&audio) else {
                return;
            };
            (audio, seconds)
        };
        if self
            .params
            .transport
            .send_event(json!({"type": "tts_start", "text": text, "ack": true}))
            .await
            .is_err()
        {
            return;
        }
        if self.params.transport.send_audio(audio).await.is_err() {
            return;
        }
        if self
            .params
            .transport
            .send_event(json!({"type": "tts_done", "ack": true}))
            .await
            .is_err()
        {
            return;
        }
        self.note_playback(seconds);
        let mut state = self.state.lock().await;
        if let Some(turn) = state.active_turn.as_mut() {
            turn.filler = text;
        }
    }

    async fn meeting_screen_images(&self) -> Vec<Value> {
        let screen = self.state.lock().await.meeting_screen;
        if !screen {
            return Vec::new();
        }
        let Some(data) = self
            .ask_page(
                json!({"type": "meeting_screen_request"}),
                MEETING_SCREEN_WAIT_SEC,
            )
            .await
        else {
            eprintln!(
                "meeting: no screen picture within {:.0}s anima={}",
                MEETING_SCREEN_WAIT_SEC, self.params.anima_name
            );
            return Vec::new();
        };
        let media_type = data.get("media_type").and_then(Value::as_str);
        let b64 = data.get("data").and_then(Value::as_str);
        let Some(media_type) = media_type else {
            return Vec::new();
        };
        if !MEETING_SCREEN_TYPES.contains(&media_type) {
            return Vec::new();
        }
        let Some(b64) = b64.filter(|value| !value.is_empty()) else {
            return Vec::new();
        };
        if b64.chars().count() > MEETING_SCREEN_MAX_B64 {
            eprintln!(
                "meeting: screen picture too large ({} chars) anima={}",
                b64.chars().count(),
                self.params.anima_name
            );
            return Vec::new();
        }
        vec![json!({"data": b64, "media_type": media_type})]
    }

    pub(super) async fn ask_page(&self, event: Value, wait_sec: f64) -> Option<Value> {
        let (seq, mut rx) = {
            let mut state = self.state.lock().await;
            state.page_seq += 1;
            let seq = state.page_seq;
            let (tx, rx) = tokio::sync::oneshot::channel();
            state.page_waiters.insert(seq, tx);
            (seq, rx)
        };
        let mut event = match event {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("event".to_string(), other);
                map
            }
        };
        event.insert("id".to_string(), json!(seq));
        let sent = self.params.transport.send_event(Value::Object(event)).await;
        let answer = if sent.is_ok() {
            tokio::time::timeout(Duration::from_secs_f64(wait_sec), &mut rx)
                .await
                .ok()
                .and_then(|result| result.ok())
        } else {
            None
        };
        self.state.lock().await.page_waiters.remove(&seq);
        answer
    }

    /// v1 `enable_meeting_screen`: ask the bridge page for the screen/chat, and add `meeting_leave`.
    pub(super) fn enable_meeting_screen(&self, board: bool) {
        let Some(meeting) = self.params.meeting.clone() else {
            return;
        };
        let session = self.clone();
        let ask: PageAsk = Arc::new(move |event, wait_sec| {
            let session = session.clone();
            Box::pin(async move { session.ask_page(event, wait_sec).await })
        });
        self.enable_meeting_screen_inner(&meeting, ask, board);
    }

    fn enable_meeting_screen_inner(&self, meeting: &Arc<VoiceMeeting>, ask: PageAsk, board: bool) {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(_) => {
                let session = self.clone();
                let meeting = meeting.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let session2 = session.clone();
                        let ask: PageAsk = Arc::new(move |event, wait_sec| {
                            let session = session2.clone();
                            Box::pin(async move { session.ask_page(event, wait_sec).await })
                        });
                        session
                            .enable_meeting_screen_inner_async(&meeting, ask, board)
                            .await;
                    });
                }
                return;
            }
        };
        state.meeting_screen = true;
        state.page_ask = Some(ask.clone());
        drop(state);
        meeting.set_page(Some(ask.clone()), board);
        self.install_meeting_leave_tool(meeting.clone(), ask);
    }

    async fn enable_meeting_screen_inner_async(
        &self,
        meeting: &Arc<VoiceMeeting>,
        ask: PageAsk,
        board: bool,
    ) {
        {
            let mut state = self.state.lock().await;
            state.meeting_screen = true;
            state.page_ask = Some(ask.clone());
        }
        meeting.set_page(Some(ask.clone()), board);
        self.install_meeting_leave_tool(meeting.clone(), ask);
    }

    fn install_meeting_leave_tool(&self, meeting: Arc<VoiceMeeting>, _ask: PageAsk) {
        let session = self.clone();
        self.front_conversation.add_tool(
            crate::rt::voice::front::meeting_leave_tool(),
            move |_args| {
                if session.params.meeting.is_none() {
                    return crate::rt::assets::t(
                        "zoom.front_leave_failed",
                        &[("error", "not in a meeting")],
                    );
                }
                let meeting = meeting.clone();
                let session_for_log = session.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let handle_spawn = handle.spawn(async move {
                        let result = meeting.request_leave().await;
                        let leaving = result
                            .get("leaving")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if !leaving {
                            eprintln!(
                                "meeting: the front lane could not leave anima={}: {result}",
                                session_for_log.params.anima_name
                            );
                        }
                    });
                    if let Ok(mut state) = session.state.try_lock() {
                        state.meeting_leave_task = Some(handle_spawn);
                    }
                }
                crate::rt::assets::t("zoom.front_leave_started", &[])
            },
        );
    }

    pub(super) async fn handle_page_answer_impl(&self, data: Value) {
        let Some(seq) = parse_page_id(&data) else {
            return;
        };
        let waiter = self.state.lock().await.page_waiters.remove(&seq);
        if let Some(tx) = waiter {
            let _ = tx.send(data);
        }
    }

    pub(super) async fn handle_meeting_left_impl(&self) {
        if self.params.meeting.is_none() {
            return;
        }
        eprintln!(
            "meeting: the bridge left the meeting anima={}",
            self.params.anima_name
        );
        self.close_meeting_ended().await;
    }

    pub(super) async fn handle_meeting_participants_impl(&self, data: Value) {
        let Some(meeting) = self.params.meeting.as_ref() else {
            return;
        };
        let participants = data.get("participants").cloned().unwrap_or(Value::Null);
        meeting.note_attendees(parse_attendees(&participants));
    }

    /// v1 `_close_meeting(ended=True)`.
    pub(super) async fn close_meeting_ended(&self) {
        self.close_meeting_with(true).await;
    }

    /// v1 `_close_meeting(ended=False)`.
    pub(super) async fn close_meeting(&self) {
        self.close_meeting_with(false).await;
    }

    async fn close_meeting_with(&self, ended: bool) {
        let (handles, reply_was_running, meeting, ask) = {
            let mut state = self.state.lock().await;
            state.meeting_pending.clear();
            state.page_waiters.clear();
            let reply_was_running = state
                .meeting_reply_task
                .as_ref()
                .is_some_and(|handle| !handle.is_finished());
            let handles = (
                state.meeting_worker.take(),
                state.meeting_pending_task.take(),
                state.meeting_reply_task.take(),
            );
            let ask = state.page_ask.take();
            (handles, reply_was_running, self.params.meeting.clone(), ask)
        };
        for handle in [handles.0, handles.1, handles.2].into_iter().flatten() {
            handle.abort();
            let _ = handle.await;
        }
        if reply_was_running {
            // Aborting a Rust future skips its finalization; mirror v1's
            // cancellation `finally` blocks before proceeding with the close.
            let inner = {
                let mut state = self.state.lock().await;
                if state.respond_turn_active {
                    state.respond_turn_active = false;
                    let done = state.response_done_sent;
                    state.response_done_sent = false;
                    let gate = state.reply_gate.take();
                    Some((
                        done,
                        state.interrupted,
                        gate.is_some_and(|gate| gate.silent),
                    ))
                } else {
                    None
                }
            };
            if let Some((done, interrupted, silent)) = inner {
                if silent {
                    eprintln!(
                        "meeting: stayed silent (the name only came up) anima={}",
                        self.params.anima_name
                    );
                }
                if !done {
                    if !interrupted {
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
                let mut state = self.state.lock().await;
                state.tts_playing = false;
                state.interrupted = false;
                state.splitter.flush();
            }
            let mut state = self.state.lock().await;
            if state.processing || state.active_turn.is_some() {
                self.finish_meeting_turn_state(&mut state);
            }
        }
        let Some(meeting) = meeting else {
            return;
        };
        if let Some(ask) = ask {
            meeting.clear_page(&ask);
        }
        self.front_conversation.remove_tool("meeting_leave");
        if ended {
            meeting.close().await;
        } else {
            meeting.release().await;
        }
    }
}

/// v1 `int(data.get("id") or 0)`, returning `None` when Python raises TypeError/ValueError.
fn parse_page_id(data: &Value) -> Option<i64> {
    let value = data.get("id").unwrap_or(&Value::Null);
    let falsy = match value {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value == 0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
    };
    if falsy {
        return Some(0);
    }
    match value {
        Value::Null | Value::Bool(false) => Some(0),
        Value::Bool(true) => Some(1),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                return Some(value);
            }
            if let Some(value) = number.as_u64() {
                return i64::try_from(value).ok();
            }
            let value = number.as_f64()?;
            if !value.is_finite() {
                return None;
            }
            Some(value.trunc() as i64)
        }
        Value::String(text) => python_int_string(text),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Python's `int(str)` for base 10: surrounding whitespace, an optional sign,
/// and underscores only between digits are accepted.
fn python_int_string(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (sign, digits) = match trimmed.chars().next() {
        Some('+') => (1i8, &trimmed[1..]),
        Some('-') => (-1i8, &trimmed[1..]),
        _ => (1i8, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let chars: Vec<char> = digits.chars().collect();
    let mut cleaned = String::with_capacity(digits.len());
    for (index, character) in chars.iter().copied().enumerate() {
        if character == '_' {
            let previous_is_digit = index > 0 && chars[index - 1].is_ascii_digit();
            let next_is_digit = chars
                .get(index + 1)
                .is_some_and(|next| next.is_ascii_digit());
            if !previous_is_digit || !next_is_digit {
                return None;
            }
            continue;
        }
        if !character.is_ascii_digit() {
            return None;
        }
        cleaned.push(character);
    }
    if cleaned.is_empty() {
        return None;
    }
    let value = cleaned.parse::<u64>().ok()?;
    let signed = if sign < 0 {
        -(value as i128)
    } else {
        value as i128
    };
    i64::try_from(signed).ok()
}
