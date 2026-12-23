//! Gemini TTS provider — Gemini API `streamGenerateContent` (SSE streaming).
//! Port of v1 `core/voice/tts_gemini.py`.

use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
};
use crate::rt::config::VoiceConfig;
use crate::rt::vault::vault_get;

pub const API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_MODEL: &str = "gemini-3.8-flash-tts";
pub const DEFAULT_SAMPLE_RATE: u32 = 24000;
const HTTP_TIMEOUT: u64 = 60;

/// Wrap mono 16-bit little-endian PCM in a WAV container.
pub fn pcm_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.wrapping_add(data_len)).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Parse mono 16-bit PCM and sample rate from a WAV byte buffer.
pub(super) fn wav_pcm_and_rate(raw: &[u8]) -> Option<(Vec<u8>, u32)> {
    if raw.len() < 12 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return None;
    }
    let mut sample_rate = None;
    let mut data: Option<&[u8]> = None;
    let mut offset = 12;
    while offset + 8 <= raw.len() {
        let id = &raw[offset..offset + 4];
        let size = u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().ok()?) as usize;
        let body_start = offset + 8;
        let body_end = body_start
            .checked_add(size)
            .filter(|end| *end <= raw.len())?;
        if id == b"fmt " && size >= 16 {
            let body = &raw[body_start..body_end];
            sample_rate = Some(u32::from_le_bytes(body[4..8].try_into().ok()?));
        } else if id == b"data" {
            data = Some(&raw[body_start..body_end]);
        }
        offset = body_end + (size % 2);
    }
    Some((data?.to_vec(), sample_rate?))
}

fn parse_mime_rate(mime: &str) -> Option<u32> {
    let start = mime.find("rate=")? + 5;
    let digits: String = mime[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

/// Decode a base64 audio payload, returning raw PCM and sample rate.
pub fn decode_audio(mime: &str, data: &str) -> Option<(Vec<u8>, u32)> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    if mime.starts_with("audio/wav") || raw.starts_with(b"RIFF") {
        return wav_pcm_and_rate(&raw);
    }
    let rate = parse_mime_rate(mime).unwrap_or(DEFAULT_SAMPLE_RATE);
    Some((raw, rate))
}

/// Extract (pcm, sample_rate) from one SSE `data:` line, if it carries audio.
pub fn parse_sse_audio(line: &str) -> Option<(Vec<u8>, u32)> {
    if !line.starts_with("data:") {
        return None;
    }
    let payload: Value = serde_json::from_str(line[5..].trim()).ok()?;
    let object = payload.as_object()?;
    let mut pcm = Vec::new();
    let mut rate: Option<u32> = None;
    if let Some(candidates) = object.get("candidates").and_then(Value::as_array) {
        for candidate in candidates {
            let Some(candidate) = candidate.as_object() else {
                continue;
            };
            let Some(content) = candidate.get("content").and_then(Value::as_object) else {
                continue;
            };
            let Some(parts) = content.get("parts").and_then(Value::as_array) else {
                continue;
            };
            for part in parts {
                let Some(part) = part.as_object() else {
                    continue;
                };
                let inline = part.get("inlineData").or_else(|| part.get("inline_data"));
                let Some(inline) = inline.and_then(Value::as_object) else {
                    continue;
                };
                let mime = inline
                    .get("mimeType")
                    .or_else(|| inline.get("mime_type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let data = inline
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|data| !data.is_empty());
                if let Some(data) = data
                    && mime.starts_with("audio/")
                    && let Some((chunk, got_rate)) = decode_audio(mime, data)
                {
                    pcm.extend(chunk);
                    rate = Some(got_rate);
                }
            }
        }
    }
    if let Some(rate) = rate {
        return Some((pcm, rate));
    }
    let delta = object.get("delta").and_then(Value::as_object)?;
    let mime = delta.get("mime_type").and_then(Value::as_str).unwrap_or("");
    let data = delta
        .get("data")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())?;
    if !mime.starts_with("audio/") {
        return None;
    }
    decode_audio(mime, data)
}

fn python_bytes_repr(bytes: &[u8]) -> String {
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push('b');
    out.push(quote);
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'\'' if quote == '\'' => out.push_str("\\'"),
            b'"' if quote == '"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push(quote);
    out
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn extract_lines(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buffer.iter().position(|&byte| byte == b'\n') {
        let mut line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
        line_bytes.pop();
        if line_bytes.last() == Some(&b'\r') {
            line_bytes.pop();
        }
        lines.push(String::from_utf8_lossy(&line_bytes).to_string());
    }
    lines
}

#[derive(Debug, Clone)]
pub struct GeminiTts {
    model: String,
    api_key_env: String,
    vault_key: String,
    chunk_seconds: f64,
    base_url: String,
    context: ProviderContext,
}

impl GeminiTts {
    pub fn with_context(voice_config: &VoiceConfig, context: ProviderContext) -> Self {
        let model = if voice_config.gemini.model.is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            voice_config.gemini.model.clone()
        };
        let api_key_env = if voice_config.gemini.api_key_env.is_empty() {
            "GEMINI_API_KEY".to_string()
        } else {
            voice_config.gemini.api_key_env.clone()
        };
        let vault_key = if voice_config.gemini.vault_key.is_empty() {
            "GEMINI_API_KEY".to_string()
        } else {
            voice_config.gemini.vault_key.clone()
        };
        Self {
            model,
            api_key_env,
            vault_key,
            chunk_seconds: voice_config.gemini.chunk_seconds,
            base_url: API_BASE.to_string(),
            context,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    fn get_api_key(&self) -> Option<String> {
        if let Some(key) = self.context.env_value(&self.api_key_env) {
            return Some(key);
        }
        vault_get(&self.context.data_dir, "shared", &self.vault_key)
            .ok()
            .flatten()
            .filter(|key| !key.is_empty())
    }

    fn model_for(&self, config: &TtsConfig) -> String {
        if let Some(extra) = config.extra.as_object()
            && let Some(model) = extra.get("model").filter(|value| is_truthy(value))
        {
            return python_str(model);
        }
        self.model.clone()
    }

    fn body(&self, text: &str, config: &TtsConfig) -> Value {
        let mut part = Map::new();
        part.insert("text".to_string(), json!(text));
        if let Some(extra) = config.extra.as_object()
            && let Some(style) = extra.get("style").filter(|value| is_truthy(value))
        {
            let mut metadata = Map::new();
            metadata.insert("style".to_string(), json!(python_str(style)));
            part.insert("speech_metadata".to_string(), Value::Object(metadata));
        }
        let mut speech_config = Map::new();
        let voice = config.voice_id.trim();
        if !voice.is_empty() {
            let mut voice_config = Map::new();
            voice_config.insert("voice".to_string(), json!(voice));
            speech_config.insert("voiceConfig".to_string(), Value::Object(voice_config));
        }
        let mut generation_config = Map::new();
        generation_config.insert("responseModalities".to_string(), json!(["AUDIO"]));
        if !speech_config.is_empty() {
            generation_config.insert("speechConfig".to_string(), Value::Object(speech_config));
        }
        let mut content = Map::new();
        content.insert("role".to_string(), json!("user"));
        content.insert("parts".to_string(), json!([Value::Object(part)]));
        let mut root = Map::new();
        root.insert("contents".to_string(), json!([Value::Object(content)]));
        root.insert(
            "generationConfig".to_string(),
            Value::Object(generation_config),
        );
        Value::Object(root)
    }
}

impl TtsProvider for GeminiTts {
    fn prefers_whole_reply(&self) -> bool {
        true
    }

    fn synthesize<'a>(&'a self, text: &'a str, config: &'a TtsConfig) -> TtsChunkStream<'a> {
        Box::pin(async_stream::stream! {
            let Some(api_key) = self.get_api_key() else {
                yield Err(TtsError(format!(
                    "Gemini TTS: API key not configured (env/vault: {})",
                    self.api_key_env
                )));
                return;
            };
            let model = self.model_for(config);
            let url = format!("{}/models/{model}:streamGenerateContent?alt=sse", self.base_url);
            let client = reqwest::Client::new();
            let response = match client
                .post(&url)
                .header("Accept", "*/*")
                .header("Content-Type", "application/json")
                .header("x-goog-api-key", api_key)
                .json(&self.body(text, config))
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    yield Err(TtsError(format!("Gemini TTS synthesis failed: {err}")));
                    return;
                }
            };
            let status = response.status();
            if status.as_u16() >= 400 {
                let detail_bytes = match response.bytes().await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        yield Err(TtsError(format!("Gemini TTS synthesis failed: {err}")));
                        return;
                    }
                };
                let detail = &detail_bytes[..detail_bytes.len().min(300)];
                yield Err(TtsError(format!(
                    "Gemini TTS HTTP {}: {}",
                    status.as_u16(),
                    python_bytes_repr(detail)
                )));
                return;
            }
            let mut stream = response.bytes_stream();
            let mut line_buffer: Vec<u8> = Vec::new();
            let mut buf: Vec<u8> = Vec::new();
            let mut rate = DEFAULT_SAMPLE_RATE;
            let mut sent = false;
            let mut done = false;
            loop {
                if !done {
                    match stream.next().await {
                        Some(Ok(chunk)) => line_buffer.extend_from_slice(&chunk),
                        Some(Err(err)) => {
                            yield Err(TtsError(format!("Gemini TTS synthesis failed: {err}")));
                            return;
                        }
                        None => {
                            done = true;
                            if !line_buffer.is_empty() {
                                line_buffer.push(b'\n');
                            }
                        }
                    }
                }
                for line in extract_lines(&mut line_buffer) {
                    if let Some((pcm, got_rate)) = parse_sse_audio(&line) {
                        rate = got_rate;
                        buf.extend(pcm);
                        let threshold = ((rate as f64) * 2.0 * self.chunk_seconds) as usize;
                        if buf.len() >= threshold {
                            yield Ok(pcm_to_wav(&buf, rate));
                            buf.clear();
                            sent = true;
                        }
                    }
                }
                if done {
                    break;
                }
            }
            if !buf.is_empty() {
                yield Ok(pcm_to_wav(&buf, rate));
                sent = true;
            }
            if !sent {
                yield Err(TtsError("Gemini TTS: empty audio response".to_string()));
            }
        })
    }

    fn synthesize_full<'a>(
        &'a self,
        text: &'a str,
        config: &'a TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>> {
        Box::pin(async move {
            let mut pcm = Vec::new();
            let mut rate = DEFAULT_SAMPLE_RATE;
            let mut stream = self.synthesize(text, config);
            while let Some(item) = stream.next().await {
                let segment = item?;
                let (frames, got_rate) = wav_pcm_and_rate(&segment)
                    .ok_or_else(|| TtsError("Gemini TTS: invalid WAV segment".to_string()))?;
                rate = got_rate;
                pcm.extend(frames);
            }
            Ok(pcm_to_wav(&pcm, rate))
        })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async move {
            let Some(api_key) = self.get_api_key() else {
                return Vec::new();
            };
            let client = reqwest::Client::new();
            let url = format!("{}/voices", self.base_url);
            let response = match client
                .get(&url)
                .header("Accept", "*/*")
                .header("x-goog-api-key", api_key)
                .timeout(Duration::from_secs(15))
                .send()
                .await
            {
                Ok(response) => response,
                Err(_) => return Vec::new(),
            };
            if !response.status().is_success() {
                return Vec::new();
            }
            let data: Value = match response.json().await {
                Ok(data) => data,
                Err(_) => return Vec::new(),
            };
            let Some(object) = data.as_object() else {
                return Vec::new();
            };
            let Some(voices) = object.get("voices").and_then(Value::as_array) else {
                return Vec::new();
            };
            let mut result = Vec::new();
            for voice in voices {
                let Some(voice) = voice.as_object() else {
                    continue;
                };
                let id = voice.get("id").and_then(Value::as_str).unwrap_or("");
                let name = voice
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                result.push(VoiceInfo {
                    id: id.to_string(),
                    name: name.to_string(),
                });
            }
            result
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move { self.get_api_key().is_some() })
    }
}
