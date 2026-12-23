//! Streaming STT: rolling PCM16 buffer + LocalAgreement-2 prefix commitment.
//!
//! Port of v1 `core/voice/stt_stream.py`. The decoder stays decoupled from
//! the commit logic; this module compiles and tests without faster-whisper.

use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const PCM16_SAMPLE_RATE: u32 = 16_000;
pub const PCM16_BYTES_PER_SAMPLE: usize = 2;
pub const DEFAULT_MAX_BUFFER_SECONDS: f64 = 30.0;
pub const DEFAULT_DECODE_MIN_SEC: f64 = 0.4;
pub const DEFAULT_MIN_AUDIO_SECONDS: f64 = 0.35;
pub const MAX_INITIAL_PROMPT_CHARS: usize = 200;
pub const MAX_SUFFIX_PREFIX_OVERLAP: usize = 200;

/// One transcript segment as returned by v1 `VoiceSTT.transcribe_buffer`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    #[serde(default)]
    pub start: f64,
    #[serde(default)]
    pub end: f64,
    #[serde(default)]
    pub text: String,
}

/// Decoder result shape shared with v1's `transcribe_buffer` dict.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    #[serde(default)]
    pub raw_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<TranscriptSegment>,
}

/// Async decoder port of v1's `VoiceSTT.transcribe_buffer`.
#[allow(async_fn_in_trait)]
pub trait Decoder {
    async fn decode(
        &self,
        pcm16: &[u8],
        sample_rate: u32,
        language: Option<&str>,
    ) -> Result<Transcript>;

    /// Same decode with the committed tail context v1 passes as
    /// `initial_prompt`. Default ignores the prompt so implementations that
    /// only know the required `decode` signature keep working.
    async fn decode_with_prompt(
        &self,
        pcm16: &[u8],
        sample_rate: u32,
        language: Option<&str>,
        initial_prompt: &str,
    ) -> Result<Transcript> {
        let _ = initial_prompt;
        self.decode(pcm16, sample_rate, language).await
    }
}

/// Character-level common prefix (v1 `common_prefix`).
pub fn common_prefix(left: &str, right: &str) -> String {
    left.chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a)
        .collect()
}

/// LocalAgreement-2 prefix commitment (v1 `local_agreement`).
pub fn local_agreement(previous: &str, current: &str, committed: &str) -> String {
    if committed.is_empty() {
        return common_prefix(previous, current);
    }
    if current.starts_with(committed) && previous.starts_with(committed) {
        return common_prefix(previous, current);
    }
    committed.to_string()
}

/// PCM byte count fully covered by `prefix_text` at segment boundaries.
///
/// Mirrors v1 `_bytes_trimmed_for_prefix`: segment text lengths are counted
/// in characters, the stop segment is not trimmed, and the byte count is
/// aligned down to an even PCM16 sample boundary.
pub fn bytes_trimmed_for_prefix(
    segments: &[TranscriptSegment],
    prefix_text: &str,
    bytes_per_sec: usize,
) -> usize {
    if prefix_text.is_empty() {
        return 0;
    }
    let prefix_chars = prefix_text.chars().count();
    let mut acc: usize = 0;
    let mut end = 0.0_f64;
    for seg in segments {
        let seg_chars = seg.text.chars().count();
        let next_acc = acc + seg_chars;
        if next_acc > prefix_chars {
            break;
        }
        end = if seg.end.is_finite() { seg.end } else { 0.0 };
        acc = next_acc;
    }
    let scaled = end * bytes_per_sec as f64;
    let raw = if scaled.is_finite() && scaled > 0.0 {
        scaled as usize
    } else {
        0
    };
    raw - (raw % PCM16_BYTES_PER_SAMPLE)
}

/// `left + right` with the longest suffix-prefix overlap removed.
pub fn remove_suffix_prefix_overlap(left: &str, right: &str, max_overlap: usize) -> String {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    let limit = left_chars.len().min(right_chars.len()).min(max_overlap);
    for k in (1..=limit).rev() {
        if left_chars[left_chars.len() - k..] == right_chars[..k] {
            let mut out = left_chars.clone();
            out.extend_from_slice(&right_chars[k..]);
            return out.into_iter().collect();
        }
    }
    let mut out = left.to_string();
    out.push_str(right);
    out
}

struct StreamingState {
    buffer: Vec<u8>,
    bytes_since_feed: usize,
    committed: String,
    previous: String,
    last_language: Option<String>,
}

/// Rolling-audio streaming transcriber with LocalAgreement-2 committing.
pub struct StreamingTranscriber<D: Decoder> {
    decoder: D,
    sample_rate: u32,
    bytes_per_sec: usize,
    max_bytes: usize,
    decode_min_bytes: usize,
    min_audio_bytes: usize,
    state: Mutex<StreamingState>,
}

impl<D: Decoder> StreamingTranscriber<D> {
    pub fn new(decoder: D) -> Self {
        Self::with_params(
            decoder,
            PCM16_SAMPLE_RATE,
            DEFAULT_MAX_BUFFER_SECONDS,
            DEFAULT_DECODE_MIN_SEC,
            DEFAULT_MIN_AUDIO_SECONDS,
        )
    }

    pub fn with_params(
        decoder: D,
        sample_rate: u32,
        max_buffer_seconds: f64,
        decode_min_sec: f64,
        min_audio_seconds: f64,
    ) -> Self {
        let bytes_per_sec = sample_rate as usize * PCM16_BYTES_PER_SAMPLE;
        let max_bytes = seconds_to_bytes(max_buffer_seconds, bytes_per_sec);
        let decode_min_bytes = seconds_to_bytes(decode_min_sec, bytes_per_sec);
        let min_audio_bytes = seconds_to_bytes(min_audio_seconds, bytes_per_sec);
        Self {
            decoder,
            sample_rate,
            bytes_per_sec,
            max_bytes,
            decode_min_bytes,
            min_audio_bytes,
            state: Mutex::new(StreamingState {
                buffer: Vec::new(),
                bytes_since_feed: 0,
                committed: String::new(),
                previous: String::new(),
                last_language: None,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, StreamingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ready_locked(&self, state: &StreamingState) -> bool {
        state.bytes_since_feed >= self.decode_min_bytes
            && state.buffer.len() >= self.min_audio_bytes
    }

    /// Append PCM16 audio to the rolling buffer; returns true when a decode
    /// is due. An empty slice always returns false (v1 behavior).
    pub fn feed(&self, audio: &[u8]) -> bool {
        if audio.is_empty() {
            return false;
        }
        let mut state = self.lock_state();
        state.buffer.extend_from_slice(audio);
        state.bytes_since_feed += audio.len();
        if state.buffer.len() > self.max_bytes {
            let excess = state.buffer.len() - self.max_bytes;
            state.buffer.drain(..excess);
        }
        self.ready_locked(&state)
    }

    pub fn ready(&self) -> bool {
        let state = self.lock_state();
        self.ready_locked(&state)
    }

    pub fn has_content(&self) -> bool {
        !self.lock_state().buffer.is_empty()
    }

    pub fn committed(&self) -> String {
        self.lock_state().committed.clone()
    }

    pub fn last_language(&self) -> Option<String> {
        self.lock_state().last_language.clone()
    }

    fn initial_prompt(committed: &str) -> String {
        if committed.is_empty() {
            return String::new();
        }
        let chars: Vec<char> = committed.chars().collect();
        let start = chars.len().saturating_sub(MAX_INITIAL_PROMPT_CHARS);
        chars[start..].iter().collect()
    }

    /// Run one decode step if due; returns newly committed text or `None`.
    pub async fn run_decode(&self) -> Result<Option<String>> {
        let (snapshot, base_committed, base_previous) = {
            let mut state = self.lock_state();
            if !self.ready_locked(&state) {
                return Ok(None);
            }
            state.bytes_since_feed = 0;
            (
                state.buffer.clone(),
                state.committed.clone(),
                state.previous.clone(),
            )
        };
        let prompt = Self::initial_prompt(&base_committed);
        let result = self
            .decoder
            .decode_with_prompt(&snapshot, self.sample_rate, None, &prompt)
            .await?;
        let mut state = self.lock_state();
        let new_committed =
            self.merge_decode_result(&mut state, &result, &base_committed, &base_previous);
        if new_committed == state.committed {
            return Ok(None);
        }
        state.committed = new_committed.clone();
        Ok(Some(new_committed))
    }

    fn merge_decode_result(
        &self,
        state: &mut StreamingState,
        result: &Transcript,
        base_committed: &str,
        base_previous: &str,
    ) -> String {
        let new_full = result.raw_text.trim();
        if let Some(lang) = result.language.as_deref()
            && !lang.is_empty()
        {
            state.last_language = Some(lang.to_string());
        }
        let candidate_total =
            remove_suffix_prefix_overlap(base_committed, new_full, MAX_SUFFIX_PREFIX_OVERLAP);
        let new_committed = local_agreement(base_previous, &candidate_total, base_committed);
        let added = new_committed
            .strip_prefix(base_committed)
            .unwrap_or(&new_committed);
        if !added.is_empty() {
            let trim = bytes_trimmed_for_prefix(&result.segments, added, self.bytes_per_sec);
            if trim > 0 && trim <= state.buffer.len() {
                state.buffer.drain(..trim);
            }
        }
        state.previous = candidate_total;
        new_committed
    }

    /// Decode the remainder, reset state, and return the complete final text
    /// with any committed/tail boundary overlap collapsed.
    pub async fn finalize(&self) -> Result<String> {
        let (snapshot, committed) = {
            let state = self.lock_state();
            (state.buffer.clone(), state.committed.clone())
        };
        let mut tail = String::new();
        let mut lang: Option<String> = None;
        if !snapshot.is_empty() {
            let prompt = Self::initial_prompt(&committed);
            let result = self
                .decoder
                .decode_with_prompt(&snapshot, self.sample_rate, None, &prompt)
                .await?;
            tail = result.raw_text.trim().to_string();
            lang = result.language;
        }
        {
            let mut state = self.lock_state();
            if let Some(l) = lang
                && !l.is_empty()
            {
                state.last_language = Some(l);
            }
            state.buffer.clear();
            state.committed.clear();
            state.previous.clear();
            state.bytes_since_feed = 0;
        }
        Ok(
            remove_suffix_prefix_overlap(&committed, &tail, MAX_SUFFIX_PREFIX_OVERLAP)
                .trim()
                .to_string(),
        )
    }

    /// Drop buffered audio and state (barge-in / interrupt).
    pub fn reset(&self) {
        let mut state = self.lock_state();
        state.buffer.clear();
        state.bytes_since_feed = 0;
        state.committed.clear();
        state.previous.clear();
    }
}

fn seconds_to_bytes(seconds: f64, bytes_per_sec: usize) -> usize {
    if seconds.is_finite() && seconds > 0.0 {
        (seconds * bytes_per_sec as f64) as usize
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct OnlyDecode;

    impl Decoder for OnlyDecode {
        async fn decode(
            &self,
            pcm16: &[u8],
            sample_rate: u32,
            language: Option<&str>,
        ) -> Result<Transcript> {
            Ok(Transcript {
                raw_text: format!("{sample_rate}:{language:?}:{}", pcm16.len()),
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn new_matches_v1_defaults_and_default_prompt_delegates_to_decode() {
        let transcriber = StreamingTranscriber::new(OnlyDecode);
        assert_eq!(transcriber.sample_rate, PCM16_SAMPLE_RATE);
        assert_eq!(transcriber.bytes_per_sec, 32_000);
        assert_eq!(transcriber.max_bytes, 30 * 32_000);
        assert_eq!(transcriber.decode_min_bytes, 12_800);
        assert_eq!(transcriber.min_audio_bytes, 11_200);
        assert_eq!(seconds_to_bytes(0.0, 32_000), 0);
        assert_eq!(seconds_to_bytes(-1.0, 32_000), 0);
        assert_eq!(seconds_to_bytes(f64::INFINITY, 32_000), 0);
        assert_eq!(seconds_to_bytes(0.5, 32_000), 16_000);
        let decoded = transcriber
            .decoder
            .decode_with_prompt(&[1, 2, 3], 8_000, Some("en"), "ignored")
            .await
            .unwrap();
        assert_eq!(decoded.raw_text, "8000:Some(\"en\"):3");
    }

    #[test]
    fn initial_prompt_keeps_trailing_200_chars() {
        let long: String = (0..250)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let prompt = StreamingTranscriber::<OnlyDecode>::initial_prompt(&long);
        assert_eq!(prompt.chars().count(), 200);
        assert_eq!(prompt, long.chars().skip(50).collect::<String>());
        assert_eq!(StreamingTranscriber::<OnlyDecode>::initial_prompt(""), "");
        assert_eq!(
            StreamingTranscriber::<OnlyDecode>::initial_prompt("短い"),
            "短い"
        );
    }
}
