//! Server-side turn detection: Silero VAD frames + browser-compatible state
//! machine. Port of v1 `core/voice/turn_detector.py`.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u32 = 16_000;
pub const SAMPLES_PER_FRAME: usize = 512;
pub const BYTES_PER_SAMPLE: usize = 2;
pub const FRAME_BYTES: usize = SAMPLES_PER_FRAME * BYTES_PER_SAMPLE;
pub const FRAME_MS: i64 = (SAMPLES_PER_FRAME as i64 * 1000) / SAMPLE_RATE as i64;

pub const POSITIVE_SPEECH_THRESHOLD: f32 = 0.5;
pub const NEGATIVE_SPEECH_THRESHOLD: f32 = 0.35;
pub const MIN_SPEECH_MS: i64 = 400;
pub const REDEMPTION_MS: i64 = 1400;
pub const PRE_SPEECH_PAD_MS: i64 = 800;
pub const BARGE_PROB_THRESHOLD: f32 = 0.75;
pub const BARGE_MIN_MS: i64 = 600;
pub const ECHO_TAIL_MS: i64 = 1200;
const PRE_SPEECH_PAD_FRAMES: usize = ((PRE_SPEECH_PAD_MS + FRAME_MS - 1) / FRAME_MS) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEventType {
    SpeechStart,
    Audio,
    SpeechEnd,
    Misfire,
    BargeProbe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnDetectorEvent {
    pub kind: TurnEventType,
    pub audio: Option<Vec<u8>>,
}

/// Per-frame speech probability source (v1 `probability_fn` or Silero VAD).
#[allow(async_fn_in_trait)]
pub trait Vad {
    async fn speech_probability(&self, frame: &[u8], sample_rate: u32) -> Result<f32>;
}

fn default_clock() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// State machine for speech start, redemption, playback suppression and
/// barge-in probing. Generic over the `Vad` implementation because async
/// trait methods are not object-safe without a boxed-future shim.
pub struct TurnDetector<V: Vad> {
    vad: V,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    redemption_ms: i64,
    pcm_buffer: Vec<u8>,
    pre_speech_frames: VecDeque<Vec<u8>>,
    speech_active: bool,
    playback_candidate: bool,
    barge_probe_sent: bool,
    held_audio: Vec<u8>,
    carry_audio: Vec<u8>,
    voiced_ms: i64,
    silence_ms: i64,
    barge_candidate_ms: i64,
    playback_active: bool,
    pub playback_ended_at: Option<f64>,
}

impl<V: Vad> TurnDetector<V> {
    pub fn new(vad: V) -> Self {
        Self::with_clock_and_redemption(vad, default_clock, REDEMPTION_MS)
    }

    pub fn with_clock<F>(vad: V, clock: F) -> Self
    where
        F: Fn() -> f64 + Send + Sync + 'static,
    {
        Self::with_clock_and_redemption(vad, clock, REDEMPTION_MS)
    }

    fn with_clock_and_redemption<F>(vad: V, clock: F, redemption_ms: i64) -> Self
    where
        F: Fn() -> f64 + Send + Sync + 'static,
    {
        Self {
            vad,
            clock: Box::new(clock),
            redemption_ms,
            pcm_buffer: Vec::new(),
            pre_speech_frames: VecDeque::with_capacity(PRE_SPEECH_PAD_FRAMES),
            speech_active: false,
            playback_candidate: false,
            barge_probe_sent: false,
            held_audio: Vec::new(),
            carry_audio: Vec::new(),
            voiced_ms: 0,
            silence_ms: 0,
            barge_candidate_ms: 0,
            playback_active: false,
            playback_ended_at: None,
        }
    }

    pub fn with_redemption_ms(mut self, redemption_ms: i64) -> Self {
        self.redemption_ms = redemption_ms;
        self
    }

    pub fn is_playback_active(&self) -> bool {
        self.playback_active
    }

    pub fn set_playback_active(&mut self, active: bool) {
        if active == self.playback_active {
            return;
        }
        if active {
            self.playback_active = true;
            self.playback_ended_at = None;
            return;
        }
        self.playback_active = false;
        self.playback_ended_at = Some((self.clock)());
        if self.speech_active && self.playback_candidate && !self.barge_probe_sent {
            if self.voiced_ms >= MIN_SPEECH_MS / 2 {
                self.playback_candidate = false;
                let held = std::mem::take(&mut self.held_audio);
                self.carry_audio.extend_from_slice(&held);
            } else {
                self.reset_segment();
                self.pre_speech_frames.clear();
            }
        } else if self.barge_probe_sent {
            self.playback_candidate = false;
        }
    }

    pub fn resolve_barge_verdict(&mut self, interrupt: bool) {
        if interrupt {
            self.playback_active = false;
            self.playback_ended_at = Some((self.clock)());
            self.playback_candidate = false;
            return;
        }
        self.playback_active = true;
        self.playback_ended_at = None;
        self.reset_segment();
        self.pre_speech_frames.clear();
    }

    pub fn reset(&mut self) {
        self.pcm_buffer.clear();
        self.pre_speech_frames.clear();
        self.reset_segment();
        self.playback_active = false;
        self.playback_ended_at = None;
    }

    fn push_pre_frame(&mut self, frame: Vec<u8>) {
        if self.pre_speech_frames.len() == PRE_SPEECH_PAD_FRAMES {
            self.pre_speech_frames.pop_front();
        }
        self.pre_speech_frames.push_back(frame);
    }

    fn reset_segment(&mut self) {
        self.carry_audio.clear();
        self.speech_active = false;
        self.playback_candidate = false;
        self.barge_probe_sent = false;
        self.held_audio.clear();
        self.voiced_ms = 0;
        self.silence_ms = 0;
        self.barge_candidate_ms = 0;
    }

    fn flush_audio(pending_audio: &mut Vec<u8>, events: &mut Vec<TurnDetectorEvent>) {
        if !pending_audio.is_empty() {
            events.push(TurnDetectorEvent {
                kind: TurnEventType::Audio,
                audio: Some(std::mem::take(pending_audio)),
            });
        }
    }

    fn emit(kind: TurnEventType, pending_audio: &mut Vec<u8>, events: &mut Vec<TurnDetectorEvent>) {
        Self::flush_audio(pending_audio, events);
        events.push(TurnDetectorEvent { kind, audio: None });
    }

    fn start_segment(
        &mut self,
        frame: &[u8],
        events: &mut Vec<TurnDetectorEvent>,
        pending_audio: &mut Vec<u8>,
    ) {
        self.speech_active = true;
        self.playback_candidate = self.playback_active;
        self.barge_probe_sent = false;
        self.held_audio.clear();
        self.voiced_ms = 0;
        self.silence_ms = 0;
        self.barge_candidate_ms = 0;
        let prefix: Vec<u8> = self
            .pre_speech_frames
            .iter()
            .flat_map(|f| f.iter().copied())
            .collect();
        events.push(TurnDetectorEvent {
            kind: TurnEventType::SpeechStart,
            audio: None,
        });
        if self.playback_candidate {
            self.held_audio.extend_from_slice(&prefix);
            self.held_audio.extend_from_slice(frame);
        } else {
            pending_audio.extend_from_slice(&prefix);
            pending_audio.extend_from_slice(frame);
        }
        self.push_pre_frame(frame.to_vec());
    }

    fn advance_segment(
        &mut self,
        frame: &[u8],
        probability: f32,
        pending_audio: &mut Vec<u8>,
        events: &mut Vec<TurnDetectorEvent>,
    ) {
        if probability < NEGATIVE_SPEECH_THRESHOLD {
            self.silence_ms += FRAME_MS;
        } else {
            self.silence_ms = 0;
            self.voiced_ms += FRAME_MS;
        }

        if self.playback_candidate && !self.barge_probe_sent {
            self.held_audio.extend_from_slice(frame);
            self.accumulate_barge_probability(probability, pending_audio, events);
        } else {
            pending_audio.extend_from_slice(frame);
        }

        self.push_pre_frame(frame.to_vec());
        if self.silence_ms < self.redemption_ms {
            return;
        }

        if self.playback_candidate && !self.barge_probe_sent {
            if self.voiced_ms < MIN_SPEECH_MS {
                Self::emit(TurnEventType::Misfire, pending_audio, events);
            }
        } else if self.voiced_ms < MIN_SPEECH_MS {
            Self::emit(TurnEventType::Misfire, pending_audio, events);
        } else {
            Self::emit(TurnEventType::SpeechEnd, pending_audio, events);
        }
        self.reset_segment();
    }

    fn accumulate_barge_probability(
        &mut self,
        probability: f32,
        pending_audio: &mut Vec<u8>,
        events: &mut Vec<TurnDetectorEvent>,
    ) {
        if !self.playback_candidate || self.barge_probe_sent {
            return;
        }
        if probability >= BARGE_PROB_THRESHOLD {
            self.barge_candidate_ms += FRAME_MS;
        }
        if self.barge_candidate_ms < BARGE_MIN_MS {
            return;
        }
        Self::emit(TurnEventType::BargeProbe, pending_audio, events);
        self.barge_probe_sent = true;
        pending_audio.extend_from_slice(&self.held_audio);
        self.held_audio.clear();
    }

    async fn get_probability(&self, frame: &[u8]) -> Result<f32> {
        let probability = self.vad.speech_probability(frame, SAMPLE_RATE).await?;
        Ok(probability.clamp(0.0, 1.0))
    }

    /// Consume arbitrary PCM and return turn events for complete 32 ms frames.
    pub async fn feed(&mut self, pcm: &[u8]) -> Result<Vec<TurnDetectorEvent>> {
        self.pcm_buffer.extend_from_slice(pcm);
        let frame_count = self.pcm_buffer.len() / FRAME_BYTES;
        if frame_count == 0 {
            return Ok(Vec::new());
        }

        let complete_len = frame_count * FRAME_BYTES;
        let complete: Vec<u8> = self.pcm_buffer.drain(..complete_len).collect();
        let mut events = Vec::new();
        let mut pending_audio = Vec::new();

        if !self.carry_audio.is_empty() {
            let carry = std::mem::take(&mut self.carry_audio);
            pending_audio.extend_from_slice(&carry);
        }

        for index in 0..frame_count {
            let frame = &complete[index * FRAME_BYTES..(index + 1) * FRAME_BYTES];
            let now = (self.clock)();
            let in_echo_tail = match self.playback_ended_at {
                Some(ended) => {
                    now - ended < ECHO_TAIL_MS as f64 / 1000.0
                        && !(self.speech_active
                            && (self.barge_probe_sent || !self.playback_candidate))
                }
                None => false,
            };
            if in_echo_tail {
                self.pre_speech_frames.clear();
                if self.speech_active && self.playback_candidate && !self.barge_probe_sent {
                    self.reset_segment();
                }
                continue;
            }

            let probability = self.get_probability(frame).await?;
            if !self.speech_active {
                if probability >= POSITIVE_SPEECH_THRESHOLD {
                    self.start_segment(frame, &mut events, &mut pending_audio);
                    if probability >= NEGATIVE_SPEECH_THRESHOLD {
                        self.voiced_ms += FRAME_MS;
                    }
                    self.accumulate_barge_probability(probability, &mut pending_audio, &mut events);
                } else {
                    self.push_pre_frame(frame.to_vec());
                }
                continue;
            }

            self.advance_segment(frame, probability, &mut pending_audio, &mut events);
        }

        Self::flush_audio(&mut pending_audio, &mut events);
        Ok(events)
    }
}

/// Session sink for `drive_session`, matching v1 `VoiceSession` methods used
/// by the detector dispatch.
#[allow(async_fn_in_trait)]
pub trait TurnSession {
    async fn handle_audio_chunk(&mut self, audio: &[u8]) -> Result<()>;
    async fn handle_speech_end(&mut self, from_person: Option<&str>) -> Result<()>;
    async fn handle_discard_audio(&mut self) -> Result<()>;
    async fn handle_barge_probe(&mut self) -> Result<()>;
}

/// Forward detector events to a session (v1 `drive_session`).
pub async fn drive_session<S: TurnSession>(
    events: impl IntoIterator<Item = TurnDetectorEvent>,
    session: &mut S,
    from_person: Option<&str>,
    on_speech_end: Option<&dyn Fn()>,
) -> Result<()> {
    for event in events {
        match event.kind {
            TurnEventType::Audio => {
                session
                    .handle_audio_chunk(event.audio.as_deref().unwrap_or(&[]))
                    .await?;
            }
            TurnEventType::SpeechEnd => {
                if let Some(callback) = on_speech_end {
                    callback();
                } else if from_person.is_none() {
                    session.handle_speech_end(None).await?;
                } else {
                    session.handle_speech_end(from_person).await?;
                }
            }
            TurnEventType::Misfire => {
                session.handle_discard_audio().await?;
            }
            TurnEventType::BargeProbe => {
                session.handle_barge_probe().await?;
            }
            TurnEventType::SpeechStart => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct ConstantVad(f32);

    impl Vad for ConstantVad {
        async fn speech_probability(&self, frame: &[u8], sample_rate: u32) -> Result<f32> {
            assert_eq!(sample_rate, SAMPLE_RATE);
            assert_eq!(frame.len(), FRAME_BYTES);
            Ok(self.0)
        }
    }

    #[test]
    fn event_type_serializes_snake_case() {
        let cases = [
            (TurnEventType::SpeechStart, "speech_start"),
            (TurnEventType::Audio, "audio"),
            (TurnEventType::SpeechEnd, "speech_end"),
            (TurnEventType::Misfire, "misfire"),
            (TurnEventType::BargeProbe, "barge_probe"),
        ];
        for (kind, name) in cases {
            assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{name}\""));
            assert_eq!(
                serde_json::from_str::<TurnEventType>(&format!("\"{name}\"")).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn new_reset_builder_and_playback_state() {
        let detector = TurnDetector::new(ConstantVad(0.0));
        assert_eq!(detector.redemption_ms, REDEMPTION_MS);
        assert!(!detector.is_playback_active());
        assert_eq!(detector.playback_ended_at, None);
        let mut detector = detector.with_redemption_ms(250);
        assert_eq!(detector.redemption_ms, 250);
        detector.set_playback_active(true);
        assert!(detector.is_playback_active());
        assert_eq!(detector.playback_ended_at, None);
        detector.resolve_barge_verdict(false);
        assert!(detector.is_playback_active());
        detector.resolve_barge_verdict(true);
        assert!(!detector.is_playback_active());
        assert!(detector.playback_ended_at.is_some());
        detector.pcm_buffer.extend_from_slice(&[1, 2]);
        detector.push_pre_frame(vec![3; FRAME_BYTES]);
        detector.reset();
        assert!(detector.pcm_buffer.is_empty());
        assert!(detector.pre_speech_frames.is_empty());
        assert!(!detector.is_playback_active());
        assert_eq!(detector.playback_ended_at, None);
    }

    struct Recorder {
        calls: Vec<String>,
    }

    impl TurnSession for Recorder {
        async fn handle_audio_chunk(&mut self, audio: &[u8]) -> Result<()> {
            self.calls
                .push(format!("audio:{}", String::from_utf8_lossy(audio)));
            Ok(())
        }

        async fn handle_speech_end(&mut self, from_person: Option<&str>) -> Result<()> {
            self.calls.push(format!("end:{from_person:?}"));
            Ok(())
        }

        async fn handle_discard_audio(&mut self) -> Result<()> {
            self.calls.push("discard".to_string());
            Ok(())
        }

        async fn handle_barge_probe(&mut self) -> Result<()> {
            self.calls.push("probe".to_string());
            Ok(())
        }
    }

    #[tokio::test]
    async fn drive_session_dispatches_events_and_uses_speech_end_callback() {
        use TurnEventType::*;
        let events = vec![
            TurnDetectorEvent {
                kind: SpeechStart,
                audio: None,
            },
            TurnDetectorEvent {
                kind: Audio,
                audio: Some(b"abc".to_vec()),
            },
            TurnDetectorEvent {
                kind: Audio,
                audio: None,
            },
            TurnDetectorEvent {
                kind: BargeProbe,
                audio: None,
            },
            TurnDetectorEvent {
                kind: Misfire,
                audio: None,
            },
            TurnDetectorEvent {
                kind: SpeechEnd,
                audio: None,
            },
        ];
        let mut session = Recorder { calls: Vec::new() };
        drive_session(events.clone(), &mut session, Some("alice"), None)
            .await
            .unwrap();
        assert_eq!(
            session.calls,
            vec![
                "audio:abc",
                "audio:",
                "probe",
                "discard",
                "end:Some(\"alice\")"
            ]
        );

        let mut session = Recorder { calls: Vec::new() };
        drive_session(events.clone(), &mut session, None, None)
            .await
            .unwrap();
        assert_eq!(
            session.calls,
            vec!["audio:abc", "audio:", "probe", "discard", "end:None"]
        );

        let callback_calls = Cell::new(0);
        let callback = || callback_calls.set(callback_calls.get() + 1);
        let mut session = Recorder { calls: Vec::new() };
        drive_session(events, &mut session, Some("bob"), Some(&callback))
            .await
            .unwrap();
        assert_eq!(
            session.calls,
            vec!["audio:abc", "audio:", "probe", "discard"]
        );
        assert_eq!(callback_calls.get(), 1);
    }
}
