//! Port of v1 `core/phone/speech.py` (phone speech rendering), the relevant
//! parts of `core/voice/speech_text.py` (display/spoken preparation),
//! `core/voice/voice_config.py` (per-anima voice), `core/voice/tts_irodori.py`
//! and `core/voice/audio_codec.py` (PCM16 -> 8 kHz μ-law WAV).
use serde_json::Value;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use crate::rt::config::VoiceConfig;
use crate::rt::paths;
use regex::Regex;

pub const TWILIO_SAMPLE_RATE: u32 = 8_000;
pub const IRODORI_HTTP_TIMEOUT_SEC: f64 = 60.0;
pub const STATIC_AUDIO_CACHE_LIMIT: usize = 128;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TtsConfig {
    pub provider: String,
    pub voice_id: String,
    pub speed: f64,
    pub pitch: f64,
    pub extra: Value,
}

/// v1 `load_per_anima_voice`: read `{animas_dir}/{name}/status.json` and fall
/// back to global voice defaults on missing/invalid data.
pub fn load_per_anima_voice(
    animas_dir: &Path,
    name: &str,
    voice_config: &VoiceConfig,
) -> TtsConfig {
    let fallback = || TtsConfig {
        provider: voice_config.default_tts_provider.clone(),
        voice_id: String::new(),
        speed: 1.0,
        pitch: 0.0,
        extra: Value::Object(Default::default()),
    };
    let status_path = animas_dir.join(name).join("status.json");
    if !status_path.is_file() {
        return fallback();
    }
    let Ok(text) = std::fs::read_to_string(&status_path) else {
        return fallback();
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return fallback();
    };
    let voice = data.get("voice").and_then(Value::as_object);
    let get_str = |key: &str, default: &str| -> String {
        voice
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .unwrap_or(default)
            .to_string()
    };
    let speed = voice
        .and_then(|v| v.get("speed"))
        .map(json_to_f64)
        .unwrap_or(1.0);
    let pitch = voice
        .and_then(|v| v.get("pitch"))
        .map(json_to_f64)
        .unwrap_or(0.0);
    let extra = voice
        .and_then(|v| v.get("extra"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));
    TtsConfig {
        provider: get_str("tts_provider", &voice_config.default_tts_provider),
        voice_id: get_str("voice_id", ""),
        speed,
        pitch,
        extra,
    }
}

/// v1 `load_per_anima_voice_front`: read per-anima front model settings,
/// falling back to the global voice config defaults.
pub fn load_per_anima_voice_front(
    animas_dir: &Path,
    name: &str,
    voice_config: &VoiceConfig,
) -> (Option<String>, Option<String>) {
    let mut front_model = voice_config
        .front_model
        .clone()
        .filter(|value| !value.is_empty());
    let mut front_api_base = voice_config
        .front_api_base
        .clone()
        .filter(|value| !value.is_empty());
    let status_path = animas_dir.join(name).join("status.json");
    if !status_path.is_file() {
        return (front_model, front_api_base);
    }
    let Ok(text) = std::fs::read_to_string(&status_path) else {
        return (front_model, front_api_base);
    };
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return (front_model, front_api_base);
    };
    let voice = data.get("voice").and_then(Value::as_object);
    if let Some(value) = voice
        .and_then(|v| v.get("front_model"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        front_model = Some(value.to_string());
    }
    if let Some(value) = voice
        .and_then(|v| v.get("front_api_base"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        front_api_base = Some(value.to_string());
    }
    (front_model, front_api_base)
}

fn json_to_f64(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechText {
    pub display: String,
    pub spoken: String,
}

fn emotion_style_for(provider: Option<&str>) -> &'static str {
    match provider.unwrap_or("").trim().to_lowercase().as_str() {
        "irodori" => "emoji",
        "gemini" => "audio_tags",
        _ => "none",
    }
}

pub const IRODORI_STYLE_EMOJI: &[&str] = &[
    "⏩",
    "⏱️",
    "⏸️",
    "🌬️",
    "🍭",
    "🎛️",
    "🎭",
    "🎵",
    "🐢",
    "🐱",
    "👂",
    "👃",
    "👅",
    "👌",
    "👏",
    "💋",
    "💥",
    "💦",
    "💪",
    "📄",
    "📞",
    "📢",
    "📣",
    "📖",
    "😆",
    "😊",
    "😌",
    "😎",
    "😏",
    "😒",
    "😖",
    "😟",
    "😠",
    "😪",
    "😭",
    "😮",
    "😮‍💨",
    "😰",
    "😱",
    "😲",
    "😴",
    "🙄",
    "🙏",
    "🤐",
    "🤔",
    "🤢",
    "🤧",
    "🤭",
    "🥤",
    "🥱",
    "🥴",
    "🥵",
    "🥹",
    "🥺",
    "🫣",
    "🫶",
];

struct SanitizeRegexes {
    html_comment: Regex,
    html_comment_open: Regex,
    code_block: Regex,
    heading: Regex,
    bold: Regex,
    italic: Regex,
    inline_code: Regex,
    link: Regex,
    list_bullet: Regex,
    list_numbered: Regex,
    table_pipe: Regex,
    hr: Regex,
    emoji: Regex,
    style_emoji: Regex,
    ruby: Regex,
    reversed_ruby: Regex,
    markdown_url: Regex,
    url: Regex,
    line_spaces: Regex,
    multi_newline: Regex,
    year: Regex,
}

impl SanitizeRegexes {
    fn new() -> Self {
        let emoji = Regex::new(
            "(?:\
            [\\u{1f1e0}-\\u{1f1ff}]|\
            [\\u{1f300}-\\u{1f5ff}]|\
            [\\u{1f600}-\\u{1f64f}]|\
            [\\u{1f680}-\\u{1f6ff}]|\
            [\\u{1f700}-\\u{1f77f}]|\
            [\\u{1f780}-\\u{1f7ff}]|\
            [\\u{1f800}-\\u{1f8ff}]|\
            [\\u{1f900}-\\u{1f9ff}]|\
            [\\u{1fa00}-\\u{1fa6f}]|\
            [\\u{1fa70}-\\u{1faff}]|\
            [\\u{2702}-\\u{27b0}]|\
            [\\u{2600}-\\u{26ff}]|\
            [\\u{231a}-\\u{231b}]|\
            [\\u{23e9}-\\u{23f3}]|\
            [\\u{23f8}-\\u{23fa}]|\
            [\\u{25aa}-\\u{25ab}]|\
            [\\u{25b6}\\u{25c0}]|\
            [\\u{25fb}-\\u{25fe}]|\
            [\\u{2b05}-\\u{2b07}]|\
            [\\u{2b1b}-\\u{2b1c}]|\
            [\\u{2b50}\\u{2b55}]|\
            [\\u{2934}-\\u{2935}]|\
            [\\u{3030}\\u{303d}]|\
            [\\u{3297}\\u{3299}]|\
            [\\u{00a9}\\u{00ae}\\u{2122}\\u{2139}\\u{2194}-\\u{2199}]|\
            [\\u{21a9}-\\u{21aa}]|\
            \\u{fe0f}|\\u{200d}|\\u{20e3})+\
            ",
        )
        .unwrap();
        let mut style = IRODORI_STYLE_EMOJI.to_vec();
        style.sort_by_key(|e| std::cmp::Reverse(e.chars().count()));
        let style_pattern = style
            .iter()
            .map(|e| regex::escape(e))
            .collect::<Vec<_>>()
            .join("|");
        let ruby = Regex::new(
            r"([A-Za-z][A-Za-z0-9&+#./\-]*(?: [A-Za-z][A-Za-z0-9&+#./\-]*)*)[（(]([ァ-ヶーぁ-ん・ ]+)[）)]",
        )
        .unwrap();
        let reversed_ruby = Regex::new(
            r"([ァ-ヶー・]{2,})[（(]([A-Za-z][A-Za-z0-9&+#./\-]*(?: [A-Za-z][A-Za-z0-9&+#./\-]*)*)[）)]",
        )
        .unwrap();
        Self {
            html_comment: Regex::new(r"(?s)<!--.*?-->").unwrap(),
            html_comment_open: Regex::new(r"(?s)<!--.*$").unwrap(),
            code_block: Regex::new(r"(?s)```.*?```").unwrap(),
            heading: Regex::new(r"(?m)^#{1,6}\s+").unwrap(),
            bold: Regex::new(r"\*\*(.+?)\*\*").unwrap(),
            italic: Regex::new(r"\*([^*\n]+?)\*").unwrap(),
            inline_code: Regex::new(r"`([^`]+)`").unwrap(),
            link: Regex::new(r"\[([^\]]+)\]\([^)]+\)").unwrap(),
            list_bullet: Regex::new(r"(?m)^[\s]*[-*+]\s+").unwrap(),
            list_numbered: Regex::new(r"(?m)^[\s]*\d+\.\s+").unwrap(),
            table_pipe: Regex::new(r"\|").unwrap(),
            hr: Regex::new(r"(?m)^-{3,}$").unwrap(),
            emoji,
            style_emoji: Regex::new(&style_pattern).unwrap(),
            ruby,
            reversed_ruby,
            markdown_url: Regex::new(r"(?i)\[([^\]]+)\]\((?:https?://|www\.)[^)]*\)").unwrap(),
            url: Regex::new(r"(?i)(?:https?://|www\.)\S+").unwrap(),
            line_spaces: Regex::new(r"[ \t]*\n[ \t]*").unwrap(),
            multi_newline: Regex::new(r"\n{2,}").unwrap(),
            year: Regex::new(r"([0-9〇一二三四五六七八九]{4})年").unwrap(),
        }
    }
}

static REGEXES: LazyLock<SanitizeRegexes> = LazyLock::new(SanitizeRegexes::new);

pub fn sanitize_for_tts(text: &str, keep_emoji: bool) -> String {
    let r = &*REGEXES;
    let mut out = r.html_comment.replace_all(text, "").into_owned();
    out = r.html_comment_open.replace_all(&out, "").into_owned();
    out = r.code_block.replace_all(&out, "").into_owned();
    out = r.heading.replace_all(&out, "").into_owned();
    out = r.bold.replace_all(&out, "$1").into_owned();
    out = r.italic.replace_all(&out, "$1").into_owned();
    out = r.inline_code.replace_all(&out, "$1").into_owned();
    out = r.link.replace_all(&out, "$1").into_owned();
    out = r.list_bullet.replace_all(&out, "").into_owned();
    out = r.list_numbered.replace_all(&out, "").into_owned();
    out = r.table_pipe.replace_all(&out, "").into_owned();
    out = r.hr.replace_all(&out, "").into_owned();
    if keep_emoji {
        out = r
            .emoji
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                r.style_emoji
                    .find_iter(caps.get(0).map(|m| m.as_str()).unwrap_or(""))
                    .map(|m| m.as_str())
                    .collect::<String>()
            })
            .into_owned();
    } else {
        out = r.emoji.replace_all(&out, "").into_owned();
    }
    out.trim().to_string()
}

pub fn resolve_ruby(text: &str) -> String {
    let r = &*REGEXES;
    let reversed = r.reversed_ruby.replace_all(text, "$1");
    r.ruby.replace_all(&reversed, "$2").into_owned()
}

pub fn strip_ruby(text: &str) -> String {
    let r = &*REGEXES;
    let reversed = r.reversed_ruby.replace_all(text, "$1");
    r.ruby.replace_all(&reversed, "$1").into_owned()
}

/// Load `{data_dir}/voice_yomi.tsv` pairs, longest source first.
pub fn load_yomi_at(data_dir: &Path) -> Vec<(String, String)> {
    let path = data_dir.join("voice_yomi.tsv");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') || !line.contains('\t') {
            continue;
        }
        let (src, dst) = line.split_once('\t').unwrap_or((line, ""));
        let src = src.trim();
        if !src.is_empty() {
            pairs.push((src.to_string(), dst.trim().to_string()));
        }
    }
    pairs.sort_by_key(|(src, _)| std::cmp::Reverse(src.chars().count()));
    pairs
}

pub fn load_yomi() -> Vec<(String, String)> {
    load_yomi_at(&paths::data_dir())
}

const ONES: [&str; 10] = [
    "",
    "いち",
    "に",
    "さん",
    "よん",
    "ご",
    "ろく",
    "なな",
    "はち",
    "きゅう",
];
const HUND: [&str; 10] = [
    "",
    "ひゃく",
    "にひゃく",
    "さんびゃく",
    "よんひゃく",
    "ごひゃく",
    "ろっぴゃく",
    "ななひゃく",
    "はっぴゃく",
    "きゅうひゃく",
];
const THOU: [&str; 10] = [
    "",
    "せん",
    "にせん",
    "さんぜん",
    "よんせん",
    "ごせん",
    "ろくせん",
    "ななせん",
    "はっせん",
    "きゅうせん",
];

fn year_kana(n: u32) -> String {
    let tens = (n / 10) % 10;
    let mut out = String::new();
    out.push_str(THOU[(n / 1000 % 10) as usize]);
    out.push_str(HUND[(n / 100 % 10) as usize]);
    if tens == 1 {
        out.push_str("じゅう");
    } else if tens != 0 {
        out.push_str(ONES[tens as usize]);
        out.push_str("じゅう");
    }
    out.push_str(ONES[(n % 10) as usize]);
    out.push_str("ねん");
    out
}

fn kanji_digit(c: char) -> Option<char> {
    match c {
        '〇' => Some('0'),
        '一' => Some('1'),
        '二' => Some('2'),
        '三' => Some('3'),
        '四' => Some('4'),
        '五' => Some('5'),
        '六' => Some('6'),
        '七' => Some('7'),
        '八' => Some('8'),
        '九' => Some('9'),
        '0'..='9' => Some(c),
        _ => None,
    }
}

pub fn read_years(text: &str, data_dir: Option<&Path>) -> String {
    let r = &*REGEXES;
    let mut out = String::new();
    let mut last = 0;
    for caps in r.year.captures_iter(text) {
        let m = caps.get(0).unwrap();
        out.push_str(&text[last..m.start()]);
        let raw = caps.get(1).unwrap().as_str();
        let digits: String = raw.chars().map(|c| kanji_digit(c).unwrap_or(c)).collect();
        if digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(n) = digits.parse::<u32>() {
                out.push_str(&year_kana(n));
            } else {
                out.push_str(m.as_str());
            }
        } else {
            out.push_str(m.as_str());
        }
        last = m.end();
    }
    out.push_str(&text[last..]);
    let _ = data_dir;
    // Kanji numeral dot -> てん (lookbehind/lookahead equivalent, manual scan).
    let chars: Vec<char> = out.chars().collect();
    let mut result = String::with_capacity(out.len());
    for (i, c) in chars.iter().enumerate() {
        if *c == '・'
            && i > 0
            && i + 1 < chars.len()
            && matches!(
                chars[i - 1],
                '〇' | '一'
                    | '二'
                    | '三'
                    | '四'
                    | '五'
                    | '六'
                    | '七'
                    | '八'
                    | '九'
                    | '十'
                    | '百'
                    | '千'
            )
            && matches!(
                chars[i + 1],
                '〇' | '一' | '二' | '三' | '四' | '五' | '六' | '七' | '八' | '九'
            )
        {
            result.push_str("てん");
        } else {
            result.push(*c);
        }
    }
    result
}

pub fn apply_reading_rules_at(text: &str, data_dir: &Path) -> String {
    let mut out = resolve_ruby(text);
    for (src, dst) in load_yomi_at(data_dir) {
        out = out.replace(&src, &dst);
    }
    read_years(&out, Some(data_dir))
}

pub fn apply_reading_rules(text: &str) -> String {
    apply_reading_rules_at(text, &paths::data_dir())
}

fn replace_urls(text: &str, placeholder: &str) -> String {
    let r = &*REGEXES;
    let md = r
        .markdown_url
        .replace_all(text, |caps: &regex::Captures<'_>| {
            format!(
                "{}、{}",
                caps.get(1).map(|m| m.as_str()).unwrap_or(""),
                placeholder
            )
        });
    r.url.replace_all(&md, placeholder).into_owned()
}

fn truncate(text: &str, max_chars: Option<usize>) -> String {
    match max_chars {
        Some(max) if text.chars().count() > max => {
            let prefix: String = text.chars().take(max.saturating_sub(1)).collect();
            format!("{}…", prefix.trim_end())
        }
        _ => text.to_string(),
    }
}

pub fn prepare_speech_at(
    text: &str,
    provider: Option<&str>,
    link_placeholder: Option<&str>,
    max_chars: Option<usize>,
    data_dir: Option<&Path>,
) -> Result<SpeechText, String> {
    if let Some(max) = max_chars
        && max < 1
    {
        return Err("max_chars must be positive".to_string());
    }
    let mut source = text.to_string();
    if let Some(placeholder) = link_placeholder {
        source = replace_urls(&source, placeholder);
    }
    let keep_emoji = emotion_style_for(provider) == "emoji";
    let mut clean = sanitize_for_tts(&source, keep_emoji);
    if link_placeholder.is_some() {
        let r = &*REGEXES;
        clean = r.line_spaces.replace_all(&clean, "\n").into_owned();
        clean = r.multi_newline.replace_all(&clean, "\n").into_owned();
        clean = clean.trim().to_string();
    }
    clean = truncate(&clean, max_chars);
    let display = strip_ruby(&clean);
    let spoken = if keep_emoji {
        match data_dir {
            Some(d) => apply_reading_rules_at(&clean, d),
            None => apply_reading_rules(&clean),
        }
    } else {
        resolve_ruby(&clean)
    };
    Ok(SpeechText { display, spoken })
}

pub fn prepare_speech(
    text: &str,
    provider: Option<&str>,
    link_placeholder: Option<&str>,
    max_chars: Option<usize>,
) -> Result<SpeechText, String> {
    prepare_speech_at(text, provider, link_placeholder, max_chars, None)
}

// ── Telephone audio codec (core/voice/audio_codec.py) ─────────────

pub fn mulaw_to_pcm16(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 2);
    for &encoded in data {
        let value = i32::from(encoded) ^ 0xFF;
        let sign = value & 0x80;
        let exponent = (value >> 4) & 0x07;
        let mantissa = value & 0x0F;
        let mut magnitude = ((mantissa << 3) + 0x84) << exponent;
        magnitude -= 0x84;
        let sample = if sign != 0 { -magnitude } else { magnitude } as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

pub fn pcm16_to_mulaw(data: &[u8]) -> Result<Vec<u8>, String> {
    if !data.len().is_multiple_of(2) {
        return Err("PCM16 data must contain complete samples".to_string());
    }
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let thresholds: [i32; 7] = [0xFF, 0x1FF, 0x3FF, 0x7FF, 0xFFF, 0x1FFF, 0x3FFF];
    let mut out = Vec::with_capacity(data.len() / 2);
    for chunk in data.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as i32;
        let sign = if sample < 0 { 0x80 } else { 0 };
        let magnitude = sample.abs().min(32_635) + 0x84;
        let mut exponent = 0i32;
        while exponent < thresholds.len() as i32 && thresholds[exponent as usize] < magnitude {
            exponent += 1;
        }
        let mantissa = (magnitude >> (exponent + 3)) & 0x0F;
        let encoded = !(sign | (exponent << 4) | mantissa) & 0xFF;
        out.push(encoded as u8);
    }
    Ok(out)
}

fn round_even(v: f64) -> f64 {
    v.round_ties_even()
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

pub fn resample_pcm16_at(
    data: &[u8],
    source_rate: u32,
    target_rate: u32,
) -> Result<Vec<u8>, String> {
    if source_rate == 0 || target_rate == 0 {
        return Err("sample rates must be positive".to_string());
    }
    if !data.len().is_multiple_of(2) {
        return Err("PCM16 data must contain complete samples".to_string());
    }
    let samples: Vec<f64> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]) as f64)
        .collect();
    if samples.is_empty() || source_rate == target_rate {
        return Ok(data.to_vec());
    }
    let target_count =
        round_even(samples.len() as f64 * target_rate as f64 / source_rate as f64) as usize;
    if target_count == 0 {
        return Ok(Vec::new());
    }
    let source_samples = if source_rate > target_rate {
        let half_width: usize = 31;
        let offsets: Vec<f64> = (-(half_width as i32)..=(half_width as i32))
            .map(f64::from)
            .collect();
        let cutoff = target_rate as f64 / (2.0 * source_rate as f64);
        let n = offsets.len() as f64;
        let mut kernel: Vec<f64> = offsets
            .iter()
            .enumerate()
            .map(|(i, &o)| {
                2.0 * cutoff
                    * sinc(2.0 * cutoff * o)
                    * (0.54 - 0.46 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1.0)).cos())
            })
            .collect();
        let sum: f64 = kernel.iter().sum();
        for k in &mut kernel {
            *k /= sum;
        }
        let mut padded = Vec::with_capacity(samples.len() + 2 * half_width);
        padded.extend(std::iter::repeat_n(samples[0], half_width));
        padded.extend_from_slice(&samples);
        padded.extend(std::iter::repeat_n(*samples.last().unwrap(), half_width));
        let mut convolved = Vec::with_capacity(samples.len());
        for i in 0..samples.len() {
            let mut acc = 0.0;
            for (j, &k) in kernel.iter().enumerate() {
                acc += padded[i + j] * k;
            }
            convolved.push(acc);
        }
        convolved
    } else {
        samples
    };
    let mut out = Vec::with_capacity(target_count * 2);
    for idx in 0..target_count {
        let pos = (idx as f64 * (source_rate as f64 / target_rate as f64))
            .min(source_samples.len() as f64 - 1.0);
        let low = pos.floor() as usize;
        let high = (low + 1).min(source_samples.len() - 1);
        let frac = pos - low as f64;
        let value = if low == high {
            source_samples[low]
        } else {
            source_samples[low] + frac * (source_samples[high] - source_samples[low])
        };
        let sample = round_even(value).clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(out)
}

pub fn resample_pcm16(data: &[u8], source_rate: u32, target_rate: u32) -> Result<Vec<u8>, String> {
    resample_pcm16_at(data, source_rate, target_rate)
}

pub fn upsample_8k_to_16k(data: &[u8]) -> Result<Vec<u8>, String> {
    resample_pcm16(data, TWILIO_SAMPLE_RATE, 16_000)
}

pub fn downsample_16k_to_8k(data: &[u8]) -> Result<Vec<u8>, String> {
    resample_pcm16(data, 16_000, TWILIO_SAMPLE_RATE)
}

/// Minimal RIFF/WAVE parser matching Python `wave` for PCM input.
fn wav_pcm16(data: &[u8]) -> Result<(Vec<u8>, u32), String> {
    let parse_err = || "Twilio Media Streams requires PCM WAV audio".to_string();
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(parse_err());
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // tag, channels, rate, bits
    let mut raw: Option<&[u8]> = None;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let end = pos.checked_add(size).ok_or_else(parse_err)?;
        if end > data.len() {
            return Err(parse_err());
        }
        let chunk = &data[pos..end];
        if id == b"fmt " {
            if chunk.len() < 16 {
                return Err(parse_err());
            }
            let tag = u16::from_le_bytes(chunk[0..2].try_into().unwrap());
            let channels = u16::from_le_bytes(chunk[2..4].try_into().unwrap());
            let rate = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes(chunk[14..16].try_into().unwrap());
            fmt = Some((tag, channels, rate, bits));
        } else if id == b"data" {
            raw = Some(chunk);
        }
        pos = end + (size % 2);
    }
    let (tag, channels, sample_rate, bits) = fmt.ok_or_else(parse_err)?;
    if tag != 1 {
        return Err(parse_err());
    }
    let raw = raw.ok_or_else(parse_err)?;
    let sample_width = bits / 8;
    if channels < 1 || sample_rate < 1 {
        return Err("WAV audio has invalid channel or sample-rate metadata".to_string());
    }
    let samples: Vec<i32> = match sample_width {
        1 => raw.iter().map(|&b| (i32::from(b) - 128) << 8).collect(),
        2 => {
            if raw.len() % 2 != 0 {
                return Err(parse_err());
            }
            raw.chunks_exact(2)
                .map(|c| i32::from(i16::from_le_bytes([c[0], c[1]])))
                .collect()
        }
        3 => {
            if raw.len() % 3 != 0 {
                return Err("WAV audio contains an incomplete 24-bit sample".to_string());
            }
            raw.chunks_exact(3)
                .map(|c| {
                    let values = i32::from(c[0]) | (i32::from(c[1]) << 8) | (i32::from(c[2]) << 16);
                    ((values ^ 0x800000) - 0x800000) >> 8
                })
                .collect()
        }
        4 => {
            if raw.len() % 4 != 0 {
                return Err(parse_err());
            }
            raw.chunks_exact(4)
                .map(|c| (i64::from(i32::from_le_bytes(c.try_into().unwrap())) >> 16) as i32)
                .collect()
        }
        w => return Err(format!("Unsupported WAV sample width: {w}")),
    };
    let channels = channels as usize;
    if channels == 0 || !samples.len().is_multiple_of(channels) {
        return Err("WAV audio contains an incomplete multi-channel frame".to_string());
    }
    let mono: Vec<i32> = if channels > 1 {
        samples
            .chunks_exact(channels)
            .map(|frame| {
                let sum: i64 = frame.iter().map(|&s| i64::from(s)).sum();
                round_even(sum as f64 / channels as f64) as i32
            })
            .collect()
    } else {
        samples
    };
    let mut pcm = Vec::with_capacity(mono.len() * 2);
    for s in mono {
        let s = s.clamp(-32768, 32767) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    Ok((pcm, sample_rate))
}

pub fn wav_to_mulaw_wav(data: &[u8]) -> Result<Vec<u8>, String> {
    let (pcm16, sample_rate) = wav_pcm16(data)?;
    let pcm8 = resample_pcm16(&pcm16, sample_rate, TWILIO_SAMPLE_RATE)?;
    let encoded = pcm16_to_mulaw(&pcm8)?;
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&18u32.to_le_bytes());
    body.extend_from_slice(&7u16.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&TWILIO_SAMPLE_RATE.to_le_bytes());
    body.extend_from_slice(&TWILIO_SAMPLE_RATE.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&8u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(b"fact");
    body.extend_from_slice(&4u32.to_le_bytes());
    body.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    body.extend_from_slice(&encoded);
    if encoded.len() % 2 == 1 {
        body.push(0);
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// v1 `audio_codec.split_mulaw_frames` default: 20 ms frames at 8 kHz.
pub const TWILIO_FRAME_MS: u32 = 20;
pub const TWILIO_FRAME_BYTES: usize =
    (TWILIO_SAMPLE_RATE as usize * TWILIO_FRAME_MS as usize) / 1000;

/// Split 8 kHz µ-law bytes into 20 ms frames, padding a short final frame with
/// µ-law digital silence (`0xff`) like v1 `split_mulaw_frames(..., pad_final=True)`.
pub fn split_mulaw_frames(data: &[u8]) -> Vec<Vec<u8>> {
    if data.is_empty() {
        return Vec::new();
    }
    data.chunks(TWILIO_FRAME_BYTES)
        .map(|chunk| {
            let mut frame = chunk.to_vec();
            if frame.len() < TWILIO_FRAME_BYTES {
                frame.resize(TWILIO_FRAME_BYTES, 0xff);
            }
            frame
        })
        .collect()
}

/// Convert PCM WAV audio to Twilio Media Streams 20 ms µ-law frames, matching
/// v1 `audio_codec.wav_to_mulaw_frames`.
pub fn wav_to_mulaw_frames(data: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let (pcm16, sample_rate) = wav_pcm16(data)?;
    let pcm8 = resample_pcm16(&pcm16, sample_rate, TWILIO_SAMPLE_RATE)?;
    let encoded = pcm16_to_mulaw(&pcm8)?;
    Ok(split_mulaw_frames(&encoded))
}

fn to_telephone_audio(audio: Vec<u8>) -> Vec<u8> {
    match wav_to_mulaw_wav(&audio) {
        Ok(converted) => converted,
        Err(_) => audio,
    }
}

type CacheKey = (String, String, String, String);

struct StaticAudioCache {
    entries: Vec<(CacheKey, Vec<u8>)>,
}

impl StaticAudioCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
    fn get(&mut self, key: &CacheKey) -> Option<Vec<u8>> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos);
        let data = entry.1.clone();
        self.entries.push(entry);
        Some(data)
    }
    fn insert(&mut self, key: CacheKey, data: Vec<u8>) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(pos);
        }
        self.entries.push((key, data));
        while self.entries.len() > STATIC_AUDIO_CACHE_LIMIT {
            self.entries.remove(0);
        }
    }
    fn clear(&mut self) {
        self.entries.clear();
    }
}

static STATIC_AUDIO_CACHE: LazyLock<Mutex<StaticAudioCache>> =
    LazyLock::new(|| Mutex::new(StaticAudioCache::new()));

pub fn clear_static_audio_cache() {
    STATIC_AUDIO_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TtsError(pub String);
impl std::fmt::Display for TtsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for TtsError {}

/// Irodori TTS HTTP client (`core/voice/tts_irodori.py`).
pub async fn synthesize_irodori(
    voice_config: &VoiceConfig,
    text: &str,
    tts: &TtsConfig,
) -> Result<Vec<u8>, TtsError> {
    synthesize_irodori_at(&voice_config.irodori.base_url, text, tts).await
}

/// Irodori TTS HTTP client against an explicit base URL (injectable for tests).
pub async fn synthesize_irodori_at(
    base_url: &str,
    text: &str,
    tts: &TtsConfig,
) -> Result<Vec<u8>, TtsError> {
    let base = base_url.trim_end_matches('/');
    let voice_id = {
        let trimmed = tts.voice_id.trim();
        if trimmed.is_empty() {
            Value::Null
        } else {
            Value::String(trimmed.to_string())
        }
    };
    let speed = if tts.speed != 0.0 {
        serde_json::json!(tts.speed)
    } else {
        Value::Null
    };
    let payload = serde_json::json!({
        "text": text,
        "voice_id": voice_id,
        "speed": speed,
    });
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/voice"))
        .header("Accept", "*/*")
        .timeout(std::time::Duration::from_secs_f64(IRODORI_HTTP_TIMEOUT_SEC))
        .json(&payload)
        .send()
        .await
        .map_err(|e| TtsError(format!("Irodori-TTS synthesis failed: {e}")))?;
    if !response.status().is_success() {
        return Err(TtsError(format!(
            "Irodori-TTS synthesis failed: {}",
            crate::rt::voice::tts::httpx_status_error(&response)
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| TtsError(format!("Irodori-TTS synthesis failed: {e}")))?;
    if bytes.is_empty() {
        return Err(TtsError("Irodori-TTS: empty audio response".to_string()));
    }
    Ok(bytes.to_vec())
}

/// v1 `get_tts_provider(provider).synthesize_full(...)`. Vault and credential lookups use the
/// caller's `data_dir`, never the process DATA; provider env keys come from the server's env
/// (v1 `os.environ`).
pub async fn synthesize_full(
    data_dir: &Path,
    provider: &str,
    voice_config: &VoiceConfig,
    text: &str,
    tts: &TtsConfig,
) -> Result<Vec<u8>, String> {
    let context = crate::rt::voice::tts::ProviderContext::new(data_dir, std::env::vars().collect());
    let provider =
        crate::rt::voice::tts::create_tts_provider_with_context(provider, voice_config, context)
            .map_err(|e| e.0)?;
    provider.synthesize_full(text, tts).await.map_err(|e| e.0)
}

pub async fn synthesize_speech_at(
    data_dir: &Path,
    anima: &str,
    text: &str,
    voice_config: &VoiceConfig,
    cache_key: Option<&str>,
    max_chars: usize,
    link_placeholder: Option<&str>,
) -> Result<Vec<u8>, String> {
    let animas_dir = paths::animas_dir_in(data_dir);
    let placeholder = link_placeholder
        .map(str::to_string)
        .unwrap_or_else(|| crate::rt::assets::t("phone.link_placeholder", &[]));
    let tts_config = load_per_anima_voice(&animas_dir, anima, voice_config);
    let speech_text = prepare_speech_at(
        text,
        Some(&tts_config.provider),
        Some(&placeholder),
        Some(max_chars),
        Some(data_dir),
    )?;
    if speech_text.spoken.is_empty() {
        return Err("phone speech text is empty".to_string());
    }
    let cache: Option<CacheKey> = cache_key.map(|key| {
        (
            animas_dir.to_string_lossy().into_owned(),
            anima.to_string(),
            key.to_string(),
            format!(
                "{}:{}:{}:{}",
                tts_config.provider,
                tts_config.voice_id,
                max_chars,
                placeholder.escape_debug()
            ),
        )
    });
    if let Some(key) = &cache
        && let Some(cached) = STATIC_AUDIO_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
    {
        return Ok(cached);
    }
    let provider = tts_config.provider.clone();
    let audio = synthesize_full(
        data_dir,
        &provider,
        voice_config,
        &speech_text.spoken,
        &tts_config,
    )
    .await?;
    if audio.is_empty() {
        return Err("TTS returned empty audio".to_string());
    }
    let audio = to_telephone_audio(audio);
    if let Some(key) = cache {
        STATIC_AUDIO_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, audio.clone());
    }
    Ok(audio)
}

pub async fn synthesize_speech(
    anima: &str,
    text: &str,
    animas_dir: Option<&Path>,
    voice_config: &VoiceConfig,
    cache_key: Option<&str>,
    max_chars: usize,
    link_placeholder: Option<&str>,
) -> Result<Vec<u8>, String> {
    let dir = animas_dir
        .map(|p| p.to_path_buf())
        .unwrap_or_else(paths::animas_dir);
    let data_dir = dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(paths::data_dir);
    synthesize_speech_at(
        &data_dir,
        anima,
        text,
        voice_config,
        cache_key,
        max_chars,
        link_placeholder,
    )
    .await
}
