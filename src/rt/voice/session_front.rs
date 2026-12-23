//! VO3c-2: front-lane, proactive self-speech, delegation reporting and phone filler
//! behavior for [`super::session::VoiceSession`].
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use crate::rt::assets::t;
use crate::rt::config::load_config;
use crate::rt::voice::emotion_style::{PHONE, WEB};
use crate::rt::voice::front::read_memory_tool;
use crate::rt::voice::front_conversation::StreamTurnOptions;
use crate::rt::voice::session::{
    CARRY_TRANSCRIPT_TTL_SEC, IDLE_TICK_SEC, MONOLOGUE_LOG_MAX, MONOLOGUE_MAX_TOKENS,
    MONOLOGUE_TEMPERATURE, SILENCE_RMS_THRESHOLD, VoiceSession, data_dir_from_animas_dir,
    monotonic_secs, normalized_rms_from_pcm16, wav_seconds, without_repeated_filler,
};

static TOPIC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ァ-ヿ一-鿿가-힣A-Za-z0-9_]{2,}").expect("valid proactive topic regex")
});
static HTML_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid html comment regex"));
static TEMP_FILE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// v1 `build_proactive_prompt`: context for an idle self-turn.
pub fn build_proactive_prompt(count: usize, recent: &[String]) -> String {
    if count == 0 {
        return t("voice.idle_first", &[]);
    }
    let mut prompt = t("voice.idle_later", &[]);
    let mut seen: HashSet<String> = HashSet::new();
    let mut topics: Vec<String> = Vec::new();
    for text in recent {
        for matched in TOPIC_RE.find_iter(text) {
            let word = matched.as_str().to_string();
            if seen.insert(word.clone()) {
                topics.push(word);
            }
        }
    }
    if !topics.is_empty() {
        let joined = topics.join(", ");
        prompt.push('\n');
        prompt.push_str(&t("voice.idle_topics", &[("topics", &joined)]));
    }
    prompt
}

#[derive(Debug, Clone)]
pub(super) struct FrontTurnOptions {
    pub record_user: bool,
    pub record: bool,
    pub tools: Option<Vec<Value>>,
    pub keep_history: bool,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    pub drain_results: bool,
}

impl Default for FrontTurnOptions {
    fn default() -> Self {
        Self {
            record_user: true,
            record: true,
            tools: None,
            keep_history: true,
            max_tokens: None,
            temperature: None,
            drain_results: true,
        }
    }
}

impl VoiceSession {
    // ── phone barge-in / carry ─────────────────────────────────────

    pub(super) async fn reply_still_playing(&self) -> bool {
        let state = self.state.lock().await;
        monotonic_secs() < state.playback_end_at
    }

    /// v1 `_cut_off_playing_reply`: play a barge verdict and keep the unanswered
    /// utterance for the next phone turn.
    pub(super) async fn cut_off_playing_reply(&self) -> anyhow::Result<()> {
        let text = {
            let state = self.state.lock().await;
            if state.last_turn_text.is_empty() || !self.reply_still_playing_locked(&state) {
                return Ok(());
            }
            if state.audio_buffer.is_empty()
                || normalized_rms_from_pcm16(&state.audio_buffer) < SILENCE_RMS_THRESHOLD
            {
                return Ok(());
            }
            state.last_turn_text.clone()
        };
        let now = monotonic_secs();
        self.params
            .transport
            .send_event(serde_json::json!({"type": "barge_verdict", "interrupt": true}))
            .await?;
        {
            let mut state = self.state.lock().await;
            state.playback_end_at = 0.0;
        }
        if self.front_conversation.existing_lane().await
            && now - {
                let state = self.state.lock().await;
                state.last_turn_at
            } <= CARRY_TRANSCRIPT_TTL_SEC
        {
            self.carry_unanswered(&text).await;
        }
        {
            let mut state = self.state.lock().await;
            state.last_turn_text.clear();
        }
        eprintln!(
            "reply cut off by caller anima={} channel={}",
            self.params.anima_name, self.params.channel
        );
        Ok(())
    }

    fn reply_still_playing_locked(&self, state: &super::session::SessionState) -> bool {
        monotonic_secs() < state.playback_end_at
    }

    /// v1 `_carry_unanswered`: remember a cut-off utterance and withdraw unheard jobs.
    pub(super) async fn carry_unanswered(&self, text: &str) {
        {
            let mut state = self.state.lock().await;
            state.carry_transcript = text.to_string();
            state.carry_at = monotonic_secs();
            if let Some(turn) = state.active_turn.as_ref()
                && turn.first_audio_at.is_none()
            {
                let withdrawn = self
                    .front_conversation
                    .withdraw_delegations_after(turn.delegation_counter_at_start as u64);
                if !withdrawn.is_empty() {
                    eprintln!(
                        "ask_anima withdrawn (reply unheard) anima={} jobs={withdrawn:?}",
                        self.params.anima_name
                    );
                }
            }
        }
        let Some(history) = self.front_conversation.lane_history().await else {
            return;
        };
        if history.len() < 2 {
            return;
        }
        let user = &history[history.len() - 2];
        let assistant = &history[history.len() - 1];
        let role_pair = user.get("role").and_then(Value::as_str) == Some("user")
            && assistant.get("role").and_then(Value::as_str) == Some("assistant");
        let content_matches = user
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.ends_with(text));
        if role_pair && content_matches {
            let trimmed = history[..history.len() - 2].to_vec();
            self.front_conversation.set_lane_history(&trimmed).await;
        }
    }

    // ── proactive self-speech ──────────────────────────────────────

    /// v1 `_ensure_idle_watcher`: start the idle watcher when proactive speech is enabled.
    pub(super) fn ensure_idle_watcher(&self) {
        if !self.proactive_enabled || !self.front_conversation.enabled() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut tasks = self.front_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.front_closed
            || tasks
                .idle_watcher
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let session = self.clone();
        tasks.idle_watcher = Some(handle.spawn(async move {
            session.idle_watcher_loop().await;
        }));
    }

    pub(super) async fn should_proactive(&self, processing: Option<bool>) -> bool {
        let state = self.state.lock().await;
        self.should_proactive_locked(&state, processing)
    }

    fn should_proactive_locked(
        &self,
        state: &super::session::SessionState,
        processing: Option<bool>,
    ) -> bool {
        if !self.proactive_enabled || !self.front_conversation.enabled() {
            return false;
        }
        let now = monotonic_secs();
        if now - state.last_activity < state.proactive_delay {
            return false;
        }
        if state.tts_playing {
            return false;
        }
        if now < state.playback_end_at - self.proactive_lead_sec {
            return false;
        }
        if state.streamer.ready() || !state.streamer.committed().is_empty() || state.streaming_busy
        {
            return false;
        }
        if self.front_conversation.has_pending_delegations() {
            return false;
        }
        if self.front_conversation.has_delegation_results() {
            return false;
        }
        !processing.unwrap_or(state.processing)
    }

    async fn idle_watcher_loop(self) {
        loop {
            if self.state.lock().await.closed {
                break;
            }
            tokio::time::sleep(Duration::from_secs_f64(IDLE_TICK_SEC)).await;
            if !self.should_proactive(None).await {
                continue;
            }
            if self.state.lock().await.closed {
                break;
            }
            self.state.lock().await.processing = true;
            let mut turn_ok = false;
            let healthy = self.front_conversation.check_health().await;
            if !healthy {
                let mut state = self.state.lock().await;
                state.last_activity = monotonic_secs();
                state.processing = false;
                continue;
            }
            if self.should_proactive(Some(false)).await {
                let prompt = {
                    let state = self.state.lock().await;
                    build_proactive_prompt(
                        state.proactive_count,
                        &state.monologue_log.iter().cloned().collect::<Vec<_>>(),
                    )
                };
                let tts_ok = self.check_tts_health().await.unwrap_or(false);
                let options = FrontTurnOptions {
                    record_user: false,
                    record: false,
                    tools: Some(vec![read_memory_tool()]),
                    keep_history: false,
                    max_tokens: Some(MONOLOGUE_MAX_TOKENS),
                    temperature: Some(MONOLOGUE_TEMPERATURE),
                    drain_results: false,
                };
                match self.run_front_turn(&prompt, "human", tts_ok, options).await {
                    Ok(ok) => turn_ok = ok,
                    Err(error) => {
                        eprintln!(
                            "Proactive self-turn failed ({}): {error}",
                            self.params.anima_name
                        );
                    }
                }
                if turn_ok {
                    let spoken = self.front_conversation.last_full_text();
                    let said = HTML_COMMENT_RE.replace_all(&spoken, "").trim().to_string();
                    let mut state = self.state.lock().await;
                    state.proactive_count += 1;
                    if !said.is_empty() {
                        let entry: String = said.chars().take(60).collect();
                        state.monologue_log.push_back(entry);
                        while state.monologue_log.len() > MONOLOGUE_LOG_MAX {
                            state.monologue_log.pop_front();
                        }
                    }
                    eprintln!(
                        "Monologue #{} ({}): {}",
                        state.proactive_count,
                        self.params.anima_name,
                        said.chars().take(120).collect::<String>()
                    );
                }
            }
            {
                let mut state = self.state.lock().await;
                state.last_activity = monotonic_secs();
                state.processing = false;
            }
        }
    }

    // ── front turn ─────────────────────────────────────────────────

    pub(super) async fn run_front_turn(
        &self,
        text: &str,
        from_person: &str,
        tts_ok: bool,
        options: FrontTurnOptions,
    ) -> anyhow::Result<bool> {
        let owns_tts_worker = if tts_ok {
            self.state.lock().await.tts_queue.is_none()
        } else {
            false
        };
        if owns_tts_worker {
            self.params
                .transport
                .send_event(serde_json::json!({"type": "response_start"}))
                .await?;
            self.state.lock().await.interrupted = false;
            self.start_tts_worker().await;
            self.state.lock().await.tts_playing = true;
        }

        let inner = async {
            let state_for_stop = self.state.clone();
            let should_stop: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
                state_for_stop
                    .try_lock()
                    .ok()
                    .map(|state| state.interrupted)
                    .unwrap_or(false)
            });
            let stream_options = StreamTurnOptions {
                from_person: from_person.to_string(),
                record_user: options.record_user,
                record: options.record,
                tools: options.tools.clone(),
                keep_history: options.keep_history,
                max_tokens: options.max_tokens,
                temperature: options.temperature,
                drain_results: options.drain_results,
                should_stop: Some(should_stop),
                defer_record: true,
            };
            let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let conversation = self.front_conversation.clone();
            let text_owned = text.to_string();
            let stream_handle = tokio::spawn(async move {
                let mut on_delta = |delta: &str| {
                    let _ = delta_tx.send(delta.to_string());
                };
                conversation
                    .stream_turn(&text_owned, stream_options, &mut on_delta)
                    .await
            });

            let mut delta_error: Option<anyhow::Error> = None;
            while let Some(delta) = delta_rx.recv().await {
                if !self.interrupted().await
                    && let Err(error) = self.emit_text_delta(&delta, tts_ok).await
                {
                    delta_error = Some(error);
                    break;
                }
            }
            let stream_result = if let Some(error) = delta_error {
                stream_handle.abort();
                let _ = stream_handle.await;
                Err(error)
            } else {
                match stream_handle.await {
                    Ok(result) => result,
                    Err(error) => Err(anyhow::anyhow!("front stream task failed: {error}")),
                }
            };
            if let Err(error) = stream_result {
                self.send_error(&error.to_string()).await;
                return Ok(false);
            }
            if self.interrupted().await || !self.front_conversation.last_completed() {
                return Ok(false);
            }

            let full_text = self.front_conversation.last_full_text();
            self.release_held_text(tts_ok, &mut None).await?;
            let silent = {
                let state = self.state.lock().await;
                state.reply_gate.as_ref().is_some_and(|gate| gate.silent)
            };
            let prefers_whole = self.params.tts.prefers_whole_reply();
            if prefers_whole {
                let _ = self.state.lock().await.splitter.flush();
                if tts_ok && !silent {
                    let filler = {
                        let state = self.state.lock().await;
                        state
                            .active_turn
                            .as_ref()
                            .map(|turn| turn.filler.clone())
                            .unwrap_or_default()
                    };
                    let speech_text = without_repeated_filler(&full_text, &filler);
                    self.enqueue_reply_tts(&speech_text).await;
                }
            } else {
                let remaining = self.state.lock().await.splitter.flush();
                if let Some(remaining) = remaining
                    && tts_ok
                {
                    self.enqueue_tts(remaining).await;
                }
            }
            self.front_conversation.record_pending_turn().await;
            if full_text.trim().is_empty() {
                eprintln!(
                    "Voice front turn produced no text ({})",
                    self.params.anima_name
                );
                return Ok(false);
            }
            self.state.lock().await.last_activity = monotonic_secs();
            let emotion = self.front_conversation.last_emotion();
            self.finish_tts_and_response_done(&emotion).await?;
            if tts_ok || self.params.channel != "phone" {
                let ids = self.front_conversation.last_drained_delegation_ids();
                self.front_conversation
                    .mark_delegation_results_reported(&ids);
            }
            Ok(true)
        }
        .await;

        if owns_tts_worker {
            if !matches!(inner, Ok(true)) {
                let _ = self.state.lock().await.splitter.flush();
                let _ = self
                    .params
                    .transport
                    .send_event(serde_json::json!({"type": "emotion", "emotion": "neutral"}))
                    .await;
                let _ = self
                    .params
                    .transport
                    .send_event(serde_json::json!({"type": "response_done", "emotion": "neutral"}))
                    .await;
            }
            self.stop_tts_worker().await;
            self.state.lock().await.tts_playing = false;
        }
        inner
    }

    // ── delegation watcher ─────────────────────────────────────────

    pub(super) async fn ensure_delegation_watcher(&self) {
        if self.state.lock().await.closed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut tasks = self.front_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.front_closed
            || tasks
                .delegation_watcher
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let session = self.clone();
        tasks.delegation_watcher = Some(handle.spawn(async move {
            session.delegation_watcher_loop().await;
        }));
    }

    async fn delegation_watcher_loop(self) {
        loop {
            if self.state.lock().await.closed {
                return;
            }
            self.front_conversation.wait_delegation_done().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            {
                let state = self.state.lock().await;
                if state.processing || state.tts_playing {
                    continue;
                }
            }
            if self.state.lock().await.closed
                || !self.front_conversation.existing_lane().await
                || !self.front_conversation.enabled()
            {
                continue;
            }
            if !self.front_conversation.check_health().await {
                continue;
            }
            let results = self.front_conversation.drain_delegation_results();
            let result_ids = self.front_conversation.last_drained_delegation_ids();
            if results.is_empty() {
                continue;
            }
            let prompt = self.front_conversation.delegation_report_prompt(&results);
            let tts_ok = self.check_tts_health().await.unwrap_or(false);
            let reported = match self
                .run_front_turn(
                    &prompt,
                    &self.params.from_person,
                    tts_ok,
                    FrontTurnOptions::default(),
                )
                .await
            {
                Ok(ok) => ok,
                Err(error) => {
                    eprintln!(
                        "ask_anima self-turn failed ({}): {error}",
                        self.params.anima_name
                    );
                    false
                }
            };
            if reported && (tts_ok || self.params.channel != "phone") {
                self.front_conversation
                    .mark_delegation_results_reported(&result_ids);
            }
        }
    }

    // ── phone filler ───────────────────────────────────────────────

    pub(super) fn note_playback(&self, seconds: f64) {
        let now = monotonic_secs();
        let state = self.state.clone();
        let seconds = seconds.max(0.0);
        // `_note_playback` is synchronous in v1; use a tiny spawned update if locked.
        if let Ok(mut guard) = state.try_lock() {
            guard.playback_end_at = guard.playback_end_at.max(now) + seconds;
            return;
        }
        let handle = tokio::runtime::Handle::try_current();
        if let Ok(handle) = handle {
            handle.spawn(async move {
                let mut guard = state.lock().await;
                guard.playback_end_at = guard.playback_end_at.max(now) + seconds;
            });
        }
    }

    pub(super) fn voice_filler_cache_path(&self, text: &str) -> PathBuf {
        let provider = &self.params.tts_config.provider;
        let voice_id = &self.params.tts_config.voice_id;
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest;
        hasher.update(format!("{provider}\0{voice_id}\0{text}").as_bytes());
        let digest = hasher.finalize();
        let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        data_dir_from_animas_dir(&self.params.animas_dir)
            .join("cache")
            .join("voice_fillers")
            .join(format!("{key}.wav"))
    }

    pub(super) fn start_voice_filler_cache_task(&self) {
        if self.voice_filler_phrases.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut tasks = self.front_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.front_closed
            || tasks
                .filler_cache_task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        let session = self.clone();
        tasks.filler_cache_task = Some(handle.spawn(async move {
            session.prepare_voice_filler_cache().await;
        }));
    }

    async fn prepare_voice_filler_cache(&self) {
        for text in self.voice_filler_phrases.iter() {
            let path = self.voice_filler_cache_path(text);
            if path.is_file()
                && let Ok(cached_audio) = std::fs::read(&path)
                && wav_seconds(&cached_audio).is_some()
            {
                continue;
            }
            let provider = self.params.tts_config.provider.clone();
            let spoken =
                match crate::rt::phone::speech::prepare_speech(text, Some(&provider), None, None) {
                    Ok(speech) => speech.spoken,
                    Err(error) => {
                        eprintln!(
                            "Voice filler speech prep failed ({}): {error}",
                            self.params.anima_name
                        );
                        continue;
                    }
                };
            if spoken.is_empty() {
                continue;
            }
            let audio = match self
                .params
                .tts
                .synthesize_full(&spoken, &self.params.tts_config)
                .await
            {
                Ok(audio) => audio,
                Err(error) => {
                    eprintln!(
                        "Voice filler synthesis failed ({}): {error}",
                        self.params.anima_name
                    );
                    continue;
                }
            };
            if audio.is_empty() || wav_seconds(&audio).is_none() {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            if let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!(
                    "Voice filler cache mkdir failed ({}): {error}",
                    self.params.anima_name
                );
                continue;
            }
            let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let temporary_path = path.with_file_name(format!(
                "{}.{id}.tmp",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
            let result = std::fs::write(&temporary_path, &audio)
                .and_then(|_| std::fs::rename(&temporary_path, &path));
            let _ = std::fs::remove_file(&temporary_path);
            if let Err(error) = result {
                eprintln!(
                    "Voice filler cache write failed ({}): {error}",
                    self.params.anima_name
                );
            }
        }
    }

    pub(super) async fn maybe_send_voice_filler(&self) {
        if self.params.channel != "phone"
            || !self.params.tts.prefers_whole_reply()
            || self.voice_filler_phrases.is_empty()
        {
            return;
        }
        let mut available: Vec<(String, Vec<u8>, f64)> = Vec::new();
        for text in self.voice_filler_phrases.iter() {
            let path = self.voice_filler_cache_path(text);
            let Ok(audio) = std::fs::read(&path) else {
                continue;
            };
            let Some(seconds) = wav_seconds(&audio) else {
                continue;
            };
            available.push((text.clone(), audio, seconds));
        }
        if available.is_empty() {
            return;
        }
        let index = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as usize % available.len())
            .unwrap_or(0);
        let (text, audio, seconds) = available.swap_remove(index);
        {
            let mut state = self.state.lock().await;
            if let Some(turn) = state.active_turn.as_mut() {
                turn.filler = text.clone();
            }
            state.recent_tts_text.push_back(text.clone());
        }
        if self.params.transport.send_audio(audio).await.is_err() {
            return;
        }
        self.note_playback(if seconds > 0.0 {
            seconds
        } else {
            text.chars().count() as f64 / 6.0
        });
        eprintln!(
            "voice_filler anima={} text={text:?} cached=true",
            self.params.anima_name
        );
    }

    // ── close front-lane part ──────────────────────────────────────

    /// v1 `close` front-lane portion. VO3a-4's `close` must call this (see notes).
    pub(super) async fn close_front(&self) {
        let (idle, delegation, filler) = {
            let mut tasks = self.front_tasks.lock().unwrap_or_else(|e| e.into_inner());
            if tasks.front_closed {
                return;
            }
            tasks.front_closed = true;
            (
                tasks.idle_watcher.take(),
                tasks.delegation_watcher.take(),
                tasks.filler_cache_task.take(),
            )
        };
        for mut task in [idle, delegation, filler].into_iter().flatten() {
            task.abort();
            let _ = (&mut task).await;
        }
        {
            let mut state = self.state.lock().await;
            state.closed = true;
            state.interrupted = true;
        }
        self.clear_tts_queue().await;
        self.stop_tts_worker().await;

        if self.report_delegations_on_close
            && let Some(human_config) = self.params.human_notification_config.clone()
            && self.front_conversation.has_unreported_delegations()
        {
            let data_dir = data_dir_from_animas_dir(&self.params.animas_dir);
            let mut config = load_config(Some(data_dir.as_path())).unwrap_or_default();
            config.human_notification = human_config;
            let conversation = self.front_conversation.clone();
            let env = self.params.notification_env.clone();
            let channel = if self.params.channel == "phone" {
                Some(PHONE)
            } else {
                Some(WEB)
            };
            let wait_timeout = self.delegation_report_wait_sec;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let task = handle.spawn(async move {
                    conversation
                        .notify_unreported_delegations(
                            &data_dir,
                            &config,
                            &env,
                            channel,
                            wait_timeout,
                        )
                        .await;
                });
                self.front_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .delegation_report_task = Some(task);
            }
        }
        self.front_conversation.aclose().await;
    }
}
