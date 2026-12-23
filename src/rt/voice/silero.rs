//! Silero TTS API provider.
//! Port of v1 `core/voice/tts_silero.py`.

use std::time::Duration;

use serde_json::Value;

use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
    httpx_status_error,
};
use crate::rt::config::VoiceConfig;

const DEFAULT_BASE_URL: &str = "http://localhost:8000";
const HTTP_TIMEOUT: u64 = 60;

#[derive(Debug, Clone)]
pub struct SileroTts {
    base_url: String,
}

impl SileroTts {
    pub fn with_context(voice_config: &VoiceConfig, _context: ProviderContext) -> Self {
        let base = if voice_config.silero.base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            voice_config.silero.base_url.as_str()
        };
        Self {
            base_url: base.trim_end_matches('/').to_string(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }
}

impl TtsProvider for SileroTts {
    fn synthesize<'a>(&'a self, text: &'a str, config: &'a TtsConfig) -> TtsChunkStream<'a> {
        Box::pin(async_stream::stream! {
            match self.synthesize_full(text, config).await {
                Ok(audio) => yield Ok(audio),
                Err(err) => yield Err(err),
            }
        })
    }

    fn synthesize_full<'a>(
        &'a self,
        text: &'a str,
        config: &'a TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>> {
        Box::pin(async move {
            let raw_voice = if config.voice_id.is_empty() {
                "xenia"
            } else {
                config.voice_id.as_str()
            };
            let voice_id = raw_voice.trim();
            let client = reqwest::Client::new();
            let url = format!("{}/process", self.base_url);
            let response = client
                .post(&url)
                .header("Accept", "*/*")
                .form(&[("VOICE", voice_id), ("INPUT_TEXT", text)])
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
                .map_err(|err| TtsError(format!("Silero TTS synthesis failed: {err}")))?;
            if !response.status().is_success() {
                return Err(TtsError(format!(
                    "Silero TTS synthesis failed: {}",
                    httpx_status_error(&response)
                )));
            }
            let content = response
                .bytes()
                .await
                .map_err(|err| TtsError(format!("Silero TTS synthesis failed: {err}")))?;
            if content.is_empty() {
                return Err(TtsError("Silero TTS: empty audio response".to_string()));
            }
            Ok(content.to_vec())
        })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async move {
            let fallback = vec![VoiceInfo {
                id: "xenia".to_string(),
                name: "xenia".to_string(),
            }];
            let client = reqwest::Client::new();
            let url = format!("{}/voices", self.base_url);
            let response = match client
                .get(&url)
                .header("Accept", "*/*")
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
            {
                Ok(response) => response,
                Err(_) => return fallback,
            };
            if !response.status().is_success() {
                return fallback;
            }
            let text = match response.text().await {
                Ok(text) => text,
                Err(_) => return fallback,
            };
            let voices: Vec<Value> = match serde_json::from_str::<Value>(&text) {
                Ok(Value::Array(items)) => items,
                Ok(Value::Object(object)) => object
                    .get("voices")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                _ => text
                    .split('\n')
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(|line| Value::String(line.to_string()))
                    .collect(),
            };
            let mut result = Vec::new();
            for voice in voices {
                match voice {
                    Value::String(id) => result.push(VoiceInfo {
                        id: id.clone(),
                        name: id,
                    }),
                    Value::Object(object) => {
                        let vid = match object.get("id") {
                            Some(value) => value_to_string(value),
                            None => match object.get("name") {
                                Some(value) => value_to_string(value),
                                None => Value::Object(object.clone()).to_string(),
                            },
                        };
                        result.push(VoiceInfo {
                            id: vid.clone(),
                            name: vid,
                        });
                    }
                    _ => {}
                }
            }
            if result.is_empty() { fallback } else { result }
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let url = format!("{}/voices", self.base_url);
            match client
                .get(&url)
                .header("Accept", "*/*")
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                Ok(response) => response.status().as_u16() == 200,
                Err(_) => false,
            }
        })
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}
