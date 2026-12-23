//! WP rt-voice VO3b-1a: speaker labels for a meeting bridge's mixed audio
//! (ElevenLabs diarization), ported from v1 `core/voice/meeting_speakers.py`.

#![allow(dead_code)] // VO3b-1b

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde_json::Value;

pub const SAMPLE_RATE: usize = 16000;
/// Mono PCM16.
pub const BYTES_PER_SECOND: usize = SAMPLE_RATE * 2;
pub const LABEL_PREFIX: &str = "話者";
pub const UNLABELED: &str = "話者未確定";

/// An injected diarization call: ElevenLabs PCM request bytes in, JSON answer (with a `words` list) out.
pub type Diarize =
    Arc<dyn Fn(Vec<u8>) -> BoxFuture<'static, anyhow::Result<serde_json::Value>> + Send + Sync>;

/// One utterance as the bridge heard it, before speakers are known.
#[derive(Debug, Clone)]
pub struct HeardUtterance {
    /// When it started.
    pub at: DateTime<Utc>,
    /// 16 kHz mono PCM16.
    pub pcm: Vec<u8>,
    /// Its own (per-utterance) transcript.
    pub text: String,
}

impl HeardUtterance {
    pub fn seconds(&self) -> f64 {
        self.pcm.len() as f64 / BYTES_PER_SECOND as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeakerLine {
    pub at: DateTime<Utc>,
    pub speaker: String,
    pub text: String,
}

fn label_name(index: usize) -> String {
    if index < 26 {
        format!("{LABEL_PREFIX}{}", char::from(b'A' + index as u8))
    } else {
        format!("{LABEL_PREFIX}{}", index + 1)
    }
}

fn silence(seconds: f64) -> Vec<u8> {
    vec![0u8; (SAMPLE_RATE as f64 * seconds) as usize * 2]
}

fn even(pcm: &[u8]) -> &[u8] {
    &pcm[..pcm.len() - pcm.len() % 2]
}

#[derive(Debug, Clone)]
struct Span {
    start: f64,
    end: f64,
    words: Vec<Value>,
}

impl Span {
    fn new(start: f64, end: f64) -> Self {
        Self {
            start,
            end,
            words: Vec::new(),
        }
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(v)` for the JSON values the meeting code stringifies.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn json_f64(value: &Value) -> Result<f64> {
    match value {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| anyhow!("number cannot be converted to float: {value}")),
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| anyhow!("could not convert string to float: {s}")),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        other => Err(anyhow!("could not convert value to float: {other}")),
    }
}

/// `word.get("type", "word")`: `None` when the key is present but not a string.
fn word_type(word: &Value) -> Option<&str> {
    match word.get("type") {
        None => Some("word"),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    }
}

fn is_word(word: &Value) -> bool {
    word_type(word) == Some("word")
}

/// `str(word.get("speaker_id") or "")`.
fn speaker_id(word: &Value) -> String {
    match word.get("speaker_id") {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct SpeakerOptions {
    pub ref_seconds: f64,
    pub min_ref_seconds: f64,
    pub max_refs: usize,
    pub gap_seconds: f64,
}

impl Default for SpeakerOptions {
    fn default() -> Self {
        Self {
            ref_seconds: 6.0,
            min_ref_seconds: 1.2,
            max_refs: 10,
            gap_seconds: 0.8,
        }
    }
}

/// Keeps speaker labels stable across diarization requests of one meeting.
pub struct MeetingSpeakers {
    diarize: Diarize,
    ref_seconds: f64,
    min_ref_seconds: f64,
    max_refs: usize,
    gap: f64,
    refs: IndexMap<String, Vec<u8>>,
    count: usize,
    /// Goes up whenever the labels or the reference clips change (the meeting saves them then).
    pub version: u64,
}

impl MeetingSpeakers {
    pub fn new(diarize: Diarize) -> Self {
        Self::with_options(diarize, SpeakerOptions::default())
    }

    pub fn with_options(diarize: Diarize, options: SpeakerOptions) -> Self {
        Self {
            diarize,
            ref_seconds: options.ref_seconds,
            min_ref_seconds: options.min_ref_seconds,
            max_refs: options.max_refs,
            gap: options.gap_seconds,
            refs: IndexMap::new(),
            count: 0,
            version: 0,
        }
    }

    /// The known voices, to continue the same labels after a restart.
    pub fn export_state(&self) -> Value {
        use base64::Engine as _;
        let refs: serde_json::Map<String, Value> = self
            .refs
            .iter()
            .map(|(name, pcm)| {
                (
                    name.clone(),
                    Value::String(base64::engine::general_purpose::STANDARD.encode(pcm)),
                )
            })
            .collect();
        serde_json::json!({
            "count": self.count,
            "refs": refs,
        })
    }

    pub fn restore_state(&mut self, state: &Value) {
        use base64::Engine as _;
        let Some(map) = state.as_object() else {
            eprintln!("Meeting speakers: saved voices unreadable: state is not an object");
            return;
        };
        let refs_value = map.get("refs");
        let refs_obj = match refs_value {
            None | Some(Value::Null) => Some(serde_json::Map::new()),
            Some(Value::Object(obj)) if obj.is_empty() => Some(serde_json::Map::new()),
            Some(Value::Object(obj)) => Some(obj.clone()),
            Some(Value::Array(a)) if a.is_empty() => Some(serde_json::Map::new()),
            Some(Value::String(s)) if s.is_empty() => Some(serde_json::Map::new()),
            Some(Value::Bool(false)) => Some(serde_json::Map::new()),
            Some(Value::Number(n)) if n.as_f64() == Some(0.0) => Some(serde_json::Map::new()),
            _ => None,
        };
        let Some(refs_obj) = refs_obj else {
            eprintln!("Meeting speakers: saved voices unreadable: refs is not an object");
            return;
        };
        let mut refs = IndexMap::new();
        for (name, clip) in refs_obj {
            let Some(clip) = clip.as_str() else {
                eprintln!("Meeting speakers: saved voices unreadable: clip is not a string");
                return;
            };
            match base64::engine::general_purpose::STANDARD.decode(clip) {
                Ok(pcm) => {
                    refs.insert(name, pcm);
                }
                Err(e) => {
                    eprintln!("Meeting speakers: saved voices unreadable: {e}");
                    return;
                }
            }
        }
        let count_value = map.get("count");
        let count = match count_value {
            Some(v) if py_truthy(v) => match python_int(v) {
                Some(n) => n,
                None => {
                    eprintln!("Meeting speakers: saved voices unreadable: invalid count");
                    return;
                }
            },
            _ => refs.len() as i64,
        };
        let count = count.max(refs.len() as i64);
        self.refs = refs;
        self.count = count.max(0) as usize;
    }

    pub fn known(&self) -> Vec<String> {
        self.refs.keys().cloned().collect()
    }

    fn new_label(&mut self) -> String {
        let label = label_name(self.count);
        self.count += 1;
        self.version += 1;
        label
    }

    /// Diarize `utterances` (in order) and return their lines with speakers.
    ///
    /// Raises whatever the diarize call raises; the caller keeps the utterances
    /// and tries again later.
    pub async fn label(&mut self, utterances: &[HeardUtterance]) -> Result<Vec<SpeakerLine>> {
        if utterances.is_empty() {
            return Ok(Vec::new());
        }
        let mut audio: Vec<u8> = Vec::new();
        let mut refs: Vec<(Span, String)> = Vec::new();
        for (name, clip) in &self.refs {
            let start = audio.len() as f64 / BYTES_PER_SECOND as f64;
            audio.extend_from_slice(clip);
            refs.push((
                Span::new(start, audio.len() as f64 / BYTES_PER_SECOND as f64),
                name.clone(),
            ));
            audio.extend_from_slice(&silence(self.gap));
        }
        let mut spans: Vec<Span> = Vec::new();
        for utterance in utterances {
            let start = audio.len() as f64 / BYTES_PER_SECOND as f64;
            audio.extend_from_slice(even(&utterance.pcm));
            spans.push(Span::new(
                start,
                audio.len() as f64 / BYTES_PER_SECOND as f64,
            ));
            audio.extend_from_slice(&silence(self.gap));
        }

        let result = (self.diarize)(audio).await?;
        let words = match result.get("words") {
            Some(Value::Array(a)) => a.as_slice(),
            _ => &[],
        };
        for word in words {
            let (Some(start), Some(end)) = (word.get("start"), word.get("end")) else {
                continue;
            };
            if start.is_null() || end.is_null() {
                continue;
            }
            let mid = (json_f64(start)? + json_f64(end)?) / 2.0;
            let gap_half = self.gap / 2.0;
            for span in refs.iter_mut().map(|(s, _)| s).chain(spans.iter_mut()) {
                if span.start <= mid && mid < span.end + gap_half {
                    span.words.push(word.clone());
                    break;
                }
            }
        }

        let mut mapping = self.map_references(&refs);
        let mut lines: Vec<SpeakerLine> = Vec::new();
        let mut runs: IndexMap<String, Vec<(f64, usize, f64, f64)>> = IndexMap::new();
        for (index, (utterance, span)) in utterances.iter().zip(spans.iter()).enumerate() {
            let words: Vec<Value> = span
                .words
                .iter()
                .filter(|w| matches!(word_type(w), Some("word" | "spacing")))
                .cloned()
                .collect();
            if !words.iter().any(is_word) {
                // nothing came back for it: keep the utterance's own transcript
                let text = utterance.text.trim();
                if !text.is_empty() {
                    lines.push(SpeakerLine {
                        at: utterance.at,
                        speaker: UNLABELED.to_string(),
                        text: text.to_string(),
                    });
                }
                continue;
            }
            for (speaker_id, group) in groups(&words) {
                if !mapping.contains_key(&speaker_id) {
                    let label = self.new_label();
                    mapping.insert(speaker_id.clone(), label);
                }
                let name = mapping[&speaker_id].clone();
                let text: String = group
                    .iter()
                    .map(|w| match w.get("text") {
                        Some(v) if py_truthy(v) => py_str(v),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .concat()
                    .trim()
                    .to_string();
                let spoken: Vec<&Value> = group.iter().filter(|w| is_word(w)).collect();
                if text.is_empty() || spoken.is_empty() {
                    continue;
                }
                let first = json_f64(spoken[0].get("start").unwrap_or(&Value::Null))?;
                let last = json_f64(spoken[spoken.len() - 1].get("end").unwrap_or(&Value::Null))?;
                let offset = (first - span.start).max(0.0);
                let at = utterance.at
                    + chrono::Duration::microseconds((offset * 1_000_000.0).round() as i64);
                lines.push(SpeakerLine {
                    at,
                    speaker: name.clone(),
                    text,
                });
                runs.entry(name).or_default().push((
                    last - first,
                    index,
                    first - span.start,
                    last - span.start,
                ));
            }
        }
        self.update_refs(utterances, &runs);
        Ok(lines)
    }

    /// Local speaker id -> known name, by how long each was heard in each reference.
    fn map_references(&self, refs: &[(Span, String)]) -> IndexMap<String, String> {
        let mut votes: Vec<(f64, String, String)> = Vec::new();
        for (span, name) in refs {
            let mut seconds: IndexMap<String, f64> = IndexMap::new();
            for word in &span.words {
                if !is_word(word) || !word.get("speaker_id").map(py_truthy).unwrap_or(false) {
                    continue;
                }
                let sid = speaker_id(word);
                let dur = json_f64(word.get("end").unwrap_or(&Value::Null)).unwrap_or(0.0)
                    - json_f64(word.get("start").unwrap_or(&Value::Null)).unwrap_or(0.0);
                *seconds.entry(sid).or_insert(0.0) += dur;
            }
            votes.extend(
                seconds
                    .into_iter()
                    .map(|(sid, secs)| (secs, sid, name.clone())),
            );
        }
        votes.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        let mut mapping: IndexMap<String, String> = IndexMap::new();
        let mut used: HashSet<String> = HashSet::new();
        for (_secs, sid, name) in votes {
            if mapping.contains_key(&sid) || used.contains(&name) {
                continue;
            }
            mapping.insert(sid, name.clone());
            used.insert(name);
        }
        mapping
    }

    /// Keep (or lengthen) one clean clip of each speaker's voice.
    fn update_refs(
        &mut self,
        utterances: &[HeardUtterance],
        runs: &IndexMap<String, Vec<(f64, usize, f64, f64)>>,
    ) {
        for (name, found) in runs {
            let best = found
                .iter()
                .copied()
                .max_by(|a, b| {
                    a.0.partial_cmp(&b.0)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.1.cmp(&b.1))
                        .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
                        .then_with(|| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal))
                })
                .unwrap();
            let (length, index, start, end) = best;
            if length < self.min_ref_seconds {
                continue;
            }
            let have = self.refs.get(name);
            if let Some(have) = have {
                if have.len() as f64 / BYTES_PER_SECOND as f64 >= length.min(self.ref_seconds) {
                    continue;
                }
            } else if self.refs.len() >= self.max_refs {
                continue;
            }
            let pcm = &utterances[index].pcm;
            let a = ((start - 0.1) * SAMPLE_RATE as f64).trunc() as i64;
            let a = a.max(0) as usize * 2;
            let end2 = end.min(start + self.ref_seconds);
            let b = ((end2 + 0.1) * SAMPLE_RATE as f64).trunc() as i64;
            let b = (b.max(0) as usize * 2).min(pcm.len());
            let threshold = (self.min_ref_seconds * BYTES_PER_SECOND as f64) as usize;
            if b >= a && b - a >= threshold {
                self.refs.insert(name.clone(), pcm[a..b].to_vec());
                self.version += 1;
            }
        }
    }
}

fn python_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).ok()
            } else {
                n.as_f64().map(|f| f.trunc() as i64)
            }
        }
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Consecutive words of one speaker (spacing goes with the word before it).
fn groups(words: &[Value]) -> Vec<(String, Vec<Value>)> {
    let mut out: Vec<(String, Vec<Value>)> = Vec::new();
    for word in words {
        let sid = speaker_id(word);
        if word_type(word) == Some("spacing") || sid.is_empty() {
            if let Some(last) = out.last_mut() {
                last.1.push(word.clone());
            }
            continue;
        }
        if let Some(last) = out.last_mut()
            && last.0 == sid
        {
            last.1.push(word.clone());
            continue;
        }
        out.push((sid, vec![word.clone()]));
    }
    out
}

impl HeardUtterance {
    /// Convenience for tests/golden: build a timestamped utterance from PCM and text.
    pub fn new(at: DateTime<Utc>, pcm: Vec<u8>, text: &str) -> Self {
        Self {
            at,
            pcm,
            text: text.to_string(),
        }
    }
}

impl SpeakerLine {
    pub fn new(at: DateTime<Utc>, speaker: &str, text: &str) -> Self {
        Self {
            at,
            speaker: speaker.to_string(),
            text: text.to_string(),
        }
    }
}

impl std::fmt::Debug for MeetingSpeakers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeetingSpeakers")
            .field("ref_seconds", &self.ref_seconds)
            .field("min_ref_seconds", &self.min_ref_seconds)
            .field("max_refs", &self.max_refs)
            .field("gap", &self.gap)
            .field("refs", &self.refs.keys().collect::<Vec<_>>())
            .field("count", &self.count)
            .field("version", &self.version)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + secs, 0).unwrap()
    }

    fn fake_diarize(answer: Value, seen: Option<Arc<std::sync::Mutex<Vec<Vec<u8>>>>>) -> Diarize {
        Arc::new(move |pcm: Vec<u8>| {
            if let Some(ref seen) = seen {
                seen.lock().unwrap().push(pcm);
            }
            let answer = answer.clone();
            Box::pin(async move { Ok(answer) })
        })
    }

    fn pcm(seconds: f64) -> Vec<u8> {
        vec![1u8; (BYTES_PER_SECOND as f64 * seconds) as usize]
    }

    #[tokio::test]
    async fn labels_references_and_new_speakers() {
        let answer = json!({
            "words": [
                // reference clip (speaker_0 -> 話者A)
                {"type": "word", "text": "hello", "start": 0.0, "end": 0.9, "speaker_id": "speaker_0"},
                // utterance 1: same person (starts at 1.0 clip + 0.8 gap)
                {"type": "word", "text": "こんにちは", "start": 1.9, "end": 2.5, "speaker_id": "speaker_0"},
                {"type": "spacing", "text": " ", "start": 2.5, "end": 2.6, "speaker_id": "speaker_0"},
                {"type": "word", "text": "太郎", "start": 2.6, "end": 3.1, "speaker_id": "speaker_0"},
                // utterance 2: new speaker (starts at 1.0 + 0.8 + 1.0 + 0.8 = 3.6)
                {"type": "word", "text": "新しい", "start": 3.7, "end": 4.2, "speaker_id": "speaker_1"},
            ]
        });
        let mut speakers = MeetingSpeakers::new(fake_diarize(answer, None));
        speakers.restore_state(&json!({
            "count": 1,
            "refs": {"話者A": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pcm(1.0))}
        }));
        assert_eq!(speakers.known(), vec!["話者A"]);
        assert_eq!(speakers.version, 0);
        let utterances = vec![
            HeardUtterance::new(at(0), pcm(1.0), "こんにちは 太郎"),
            HeardUtterance::new(at(1), pcm(1.0), "新しい"),
        ];
        let lines = speakers.label(&utterances).await.unwrap();
        assert_eq!(
            lines,
            vec![
                SpeakerLine::new(
                    at(0) + chrono::Duration::milliseconds(100),
                    "話者A",
                    "こんにちは 太郎"
                ),
                SpeakerLine::new(
                    at(1) + chrono::Duration::milliseconds(100),
                    "話者B",
                    "新しい"
                ),
            ]
        );
        // 話者B's run is 0.5s, under min_ref_seconds (1.2), so no reference clip is kept.
        // Only the new label (話者B) bumped version; 話者A came from the reference mapping.
        assert_eq!(speakers.known(), vec!["話者A"]);
        assert_eq!(speakers.version, 1);
    }

    #[tokio::test]
    async fn unlabeled_text_when_no_words_come_back() {
        let mut speakers = MeetingSpeakers::new(fake_diarize(json!({"words": []}), None));
        let utterances = vec![
            HeardUtterance::new(at(0), pcm(1.0), " 声だけ "),
            HeardUtterance::new(at(1), pcm(1.0), "   "),
        ];
        let lines = speakers.label(&utterances).await.unwrap();
        assert_eq!(lines, vec![SpeakerLine::new(at(0), UNLABELED, "声だけ")]);
        assert_eq!(speakers.known(), Vec::<String>::new());
        assert_eq!(speakers.version, 0);
    }

    #[tokio::test]
    async fn references_vote_by_seconds_and_label_letters_wrap() {
        let speakers = MeetingSpeakers::new(fake_diarize(json!({}), None));
        // _label: index < 26 uses A+index, else index+1 (26 -> 話者27).
        let mut lines = Vec::new();
        let mut s = MeetingSpeakers::new(fake_diarize(json!({}), None));
        for _ in 0..28 {
            lines.push(s.new_label());
        }
        assert_eq!(s.version, 28);
        assert_eq!(lines[0], "話者A");
        assert_eq!(lines[25], "話者Z");
        assert_eq!(lines[26], "話者27");
        assert_eq!(lines[27], "話者28");

        // mapping: two references, longer vote wins; same name not used twice.
        let r = Span {
            start: 0.0,
            end: 1.0,
            words: vec![
                json!({"type": "word", "start": 0.0, "end": 0.4, "speaker_id": "a"}),
                json!({"type": "word", "start": 0.4, "end": 0.9, "speaker_id": "b"}),
            ],
        };
        let r2 = Span {
            start: 1.0,
            end: 2.0,
            words: vec![
                json!({"type": "word", "start": 1.0, "end": 1.3, "speaker_id": "b"}),
                json!({"type": "word", "start": 1.3, "end": 1.9, "speaker_id": "c"}),
            ],
        };
        let mapping = speakers.map_references(&[(r, "話者A".into()), (r2, "話者B".into())]);
        assert_eq!(mapping["b"], "話者A");
        assert_eq!(mapping["c"], "話者B");
        assert!(!mapping.contains_key("a"));
    }

    #[test]
    fn export_and_restore_state_matches_v1_tolerances() {
        let mut speakers = MeetingSpeakers::new(fake_diarize(json!({}), None));
        let clip = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            vec![0x12, 0x34, 0x56, 0x78],
        );
        speakers.restore_state(&json!({"count": 3, "refs": {"話者C": clip}}));
        assert_eq!(speakers.known(), vec!["話者C"]);
        assert_eq!(
            speakers.export_state(),
            json!({"count": 3, "refs": {"話者C": clip}})
        );
        // empty refs but explicit count
        speakers.restore_state(&json!({"count": 5}));
        assert_eq!(speakers.known(), Vec::<String>::new());
        assert_eq!(speakers.export_state(), json!({"count": 5, "refs": {}}));
        // count absent falls back to number of refs
        speakers.restore_state(&json!({"refs": {"話者D": clip, "話者E": clip}}));
        assert_eq!(speakers.export_state()["count"], 2);
        // unreadable state leaves current state alone
        let before = speakers.export_state();
        speakers.restore_state(&json!({"count": "bad", "refs": {"x": clip}}));
        assert_eq!(speakers.export_state(), before);
        speakers.restore_state(&json!({"refs": {"x": "!!!"}}));
        assert_eq!(speakers.export_state(), before);
        // falsy refs are treated as {} (Python `or {}`), resetting to count 0
        speakers.restore_state(&json!({"refs": []}));
        assert_eq!(speakers.export_state(), json!({"count": 0, "refs": {}}));
        let before = speakers.export_state();
        speakers.restore_state(&json!("not-a-dict"));
        assert_eq!(speakers.export_state(), before);
        // count lower than refs is raised to refs length
        speakers.restore_state(&json!({"count": 1, "refs": {"a": clip, "b": clip}}));
        assert_eq!(speakers.export_state()["count"], 2);
    }

    #[test]
    fn groups_attach_spacing_to_previous_word() {
        let words = vec![
            json!({"type": "spacing", "text": " ", "speaker_id": "a"}),
            json!({"type": "word", "text": "one", "speaker_id": "a", "start": 0, "end": 1}),
            json!({"type": "spacing", "text": " ", "speaker_id": "a"}),
            json!({"type": "word", "text": "two", "speaker_id": "b", "start": 1, "end": 2}),
            json!({"type": "word", "text": "no-id"}),
            json!({"type": "word", "text": "three", "speaker_id": "b", "start": 2, "end": 3}),
        ];
        let g = groups(&words);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].0, "a");
        assert_eq!(g[0].1.len(), 2);
        assert_eq!(g[1].0, "b");
        assert_eq!(g[1].1.len(), 3);
    }

    #[test]
    fn update_refs_takes_clean_clips_and_respects_max_refs() {
        let mut speakers = MeetingSpeakers::with_options(
            fake_diarize(json!({}), None),
            SpeakerOptions {
                ref_seconds: 2.0,
                min_ref_seconds: 1.0,
                max_refs: 1,
                gap_seconds: 0.5,
            },
        );
        let utterances = vec![
            HeardUtterance::new(at(0), pcm(2.0), "a"),
            HeardUtterance::new(at(1), pcm(2.0), "b"),
        ];
        let mut runs: IndexMap<String, Vec<(f64, usize, f64, f64)>> = IndexMap::new();
        runs.insert("話者A".into(), vec![(1.5, 0, 0.0, 1.5)]);
        runs.insert("話者B".into(), vec![(1.5, 1, 0.0, 1.5)]);
        speakers.update_refs(&utterances, &runs);
        assert_eq!(speakers.known(), vec!["話者A"]);
        assert_eq!(speakers.version, 1);
        // end=1.5 + 0.1 padding -> 1.6 seconds
        assert_eq!(
            speakers.refs["話者A"].len(),
            (1.6 * BYTES_PER_SECOND as f64) as usize
        );
        // short run does not create a ref
        let mut short = IndexMap::new();
        short.insert("話者C".into(), vec![(0.5, 0, 0.0, 0.5)]);
        speakers.update_refs(&utterances, &short);
        assert_eq!(speakers.known(), vec!["話者A"]);
    }
}
