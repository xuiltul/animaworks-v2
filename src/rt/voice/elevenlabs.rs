//! ElevenLabs TTS provider — REST API streaming.
//! Port of v1 `core/voice/tts_elevenlabs.py`.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};

use super::gemini::pcm_to_wav;
use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
    httpx_status_error,
};
use crate::rt::config::VoiceConfig;

const BASE_URL: &str = "https://api.elevenlabs.io/v1";
const DEFAULT_API_KEY_ENV: &str = "ELEVENLABS_API_KEY";
const DEFAULT_MODEL_ID: &str = "eleven_v4_turbo";
const HTTP_TIMEOUT: u64 = 60;
const OUTPUT_FORMAT: &str = "pcm_24000";
const SAMPLE_RATE: u32 = 24000;
const FIRST_SEGMENT_SECONDS: f64 = 0.5;
const SEGMENT_SECONDS: f64 = 1.0;

/// The key from config / vault / env, the same lookup as the ElevenLabs STT.
pub fn credential_api_key(context: &ProviderContext, env_var: &str) -> Option<String> {
    let config = crate::rt::config::load_config(Some(context.data_dir.as_path())).ok()?;
    crate::rt::comms::external::get_credential(
        &context.data_dir,
        &config,
        "elevenlabs",
        "elevenlabs",
        "api_key",
        env_var,
        &context.env,
    )
    .ok()
    .filter(|value| !value.is_empty())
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

#[derive(Debug, Clone)]
pub struct ElevenLabsTts {
    api_key_env: String,
    default_model_id: String,
    base_url: String,
    context: ProviderContext,
}

impl ElevenLabsTts {
    pub fn with_context(voice_config: &VoiceConfig, context: ProviderContext) -> Self {
        let api_key_env = if voice_config.elevenlabs.api_key_env.is_empty() {
            DEFAULT_API_KEY_ENV.to_string()
        } else {
            voice_config.elevenlabs.api_key_env.clone()
        };
        let default_model_id = if voice_config.elevenlabs.model_id.is_empty() {
            DEFAULT_MODEL_ID.to_string()
        } else {
            voice_config.elevenlabs.model_id.clone()
        };
        Self {
            api_key_env,
            default_model_id,
            base_url: BASE_URL.to_string(),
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
        credential_api_key(&self.context, &self.api_key_env)
    }

    async fn resolve_voice_id(&self, config: &TtsConfig) -> String {
        let vid = config.voice_id.trim();
        if !vid.is_empty() {
            return vid.to_string();
        }
        let voices = self.list_voices().await;
        voices
            .first()
            .map(|voice| voice.id.clone())
            .unwrap_or_default()
    }

    fn model_id(&self, config: &TtsConfig) -> String {
        if let Some(extra) = config.extra.as_object()
            && let Some(model) = extra.get("model_id").filter(|value| is_truthy(value))
        {
            return python_str(model);
        }
        self.default_model_id.clone()
    }
}

impl TtsProvider for ElevenLabsTts {
    fn synthesize<'a>(&'a self, text: &'a str, config: &'a TtsConfig) -> TtsChunkStream<'a> {
        Box::pin(async_stream::stream! {
            let Some(api_key) = self.get_api_key() else {
                yield Err(TtsError(format!(
                    "ElevenLabs: API key not configured (env: {})",
                    self.api_key_env
                )));
                return;
            };
            let voice_id = self.resolve_voice_id(config).await;
            let model_id = self.model_id(config);
            let url = format!(
                "{}/text-to-speech/{}/stream",
                self.base_url, voice_id
            );
            let client = reqwest::Client::new();
            let response = match client
                .post(&url)
                .header("Accept", "*/*")
                .header("Content-Type", "application/json")
                .header("xi-api-key", api_key)
                .query(&[("output_format", OUTPUT_FORMAT)])
                .json(&json!({"text": text, "model_id": model_id}))
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
            {
                Ok(response) => response,
                Err(err) => {
                    yield Err(TtsError(format!("ElevenLabs synthesis failed: {err}")));
                    return;
                }
            };
            if !response.status().is_success() {
                yield Err(TtsError(format!(
                    "ElevenLabs synthesis failed: {}",
                    httpx_status_error(&response)
                )));
                return;
            }
            let mut stream = response.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            let mut segment_bytes = (SAMPLE_RATE as f64 * 2.0 * FIRST_SEGMENT_SECONDS) as usize;
            let mut sent = false;
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        yield Err(TtsError(format!("ElevenLabs synthesis failed: {err}")));
                        return;
                    }
                };
                buf.extend_from_slice(&chunk);
                if buf.len() >= segment_bytes {
                    // pieces can split a sample: keep the odd byte for the next segment
                    let whole = buf.len() - buf.len() % 2;
                    yield Ok(pcm_to_wav(&buf[..whole], SAMPLE_RATE));
                    buf.drain(..whole);
                    sent = true;
                    segment_bytes = (SAMPLE_RATE as f64 * 2.0 * SEGMENT_SECONDS) as usize;
                }
            }
            let whole = buf.len() - buf.len() % 2;
            if whole > 0 {
                yield Ok(pcm_to_wav(&buf[..whole], SAMPLE_RATE));
                sent = true;
            }
            if !sent {
                yield Err(TtsError("ElevenLabs: empty response from TTS".to_string()));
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
            let mut stream = self.synthesize(text, config);
            while let Some(item) = stream.next().await {
                let segment = item?;
                let (frames, _) = super::gemini::wav_pcm_and_rate(&segment)
                    .ok_or_else(|| TtsError("ElevenLabs: invalid WAV segment".to_string()))?;
                pcm.extend(frames);
            }
            Ok(pcm_to_wav(&pcm, SAMPLE_RATE))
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
                .header("xi-api-key", api_key)
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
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
                let id = voice.get("voice_id").and_then(Value::as_str).unwrap_or("");
                let name = voice.get("name").and_then(Value::as_str).unwrap_or("");
                result.push(VoiceInfo {
                    id: id.to_string(),
                    name: name.to_string(),
                });
            }
            result
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            if self.get_api_key().is_none() {
                return false;
            }
            !self.list_voices().await.is_empty()
        })
    }

    fn supported_formats(&self) -> Vec<String> {
        vec!["wav".to_string()]
    }
}
