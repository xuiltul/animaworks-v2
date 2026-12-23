//! VOICEVOX Engine HTTP API provider.
//! Port of v1 `core/voice/tts_voicevox.py`.

use std::time::Duration;

use serde_json::{Value, json};

use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
    httpx_status_error,
};
use crate::rt::config::VoiceConfig;

const DEFAULT_BASE_URL: &str = "http://localhost:50021";
const HTTP_TIMEOUT: u64 = 30;

#[derive(Debug, Clone)]
pub struct VoicevoxTts {
    base_url: String,
}

impl VoicevoxTts {
    pub fn with_context(voice_config: &VoiceConfig, _context: ProviderContext) -> Self {
        let base = if voice_config.voicevox.base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            voice_config.voicevox.base_url.as_str()
        };
        Self {
            base_url: base.trim_end_matches('/').to_string(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn resolve_speaker_id(config: &TtsConfig) -> i64 {
        let vid = config.voice_id.trim();
        if let Ok(id) = vid.parse::<i64>() {
            return id;
        }
        0
    }
}

impl TtsProvider for VoicevoxTts {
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
            let speaker = Self::resolve_speaker_id(config);
            let speaker_text = speaker.to_string();
            let client = reqwest::Client::new();
            let query_url = format!("{}/audio_query", self.base_url);
            let response = client
                .post(&query_url)
                .header("Accept", "*/*")
                .query(&[("text", text), ("speaker", speaker_text.as_str())])
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
                .map_err(|err| TtsError(format!("VOICEVOX synthesis failed: {err}")))?;
            if !response.status().is_success() {
                return Err(TtsError(format!(
                    "VOICEVOX synthesis failed: {}",
                    httpx_status_error(&response)
                )));
            }
            let mut audio_query: Value = response
                .json()
                .await
                .map_err(|err| TtsError(format!("VOICEVOX synthesis failed: {err}")))?;
            if config.speed != 1.0
                && let Some(obj) = audio_query.as_object_mut()
            {
                obj.entry("speedScale").or_insert_with(|| json!(1.0));
                obj.insert("speedScale".to_string(), json!(config.speed));
            }
            let synthesis_url = format!("{}/synthesis", self.base_url);
            let response = client
                .post(&synthesis_url)
                .header("Accept", "*/*")
                .header("Content-Type", "application/json")
                .query(&[("speaker", speaker_text.as_str())])
                .json(&audio_query)
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
                .map_err(|err| TtsError(format!("VOICEVOX synthesis failed: {err}")))?;
            if !response.status().is_success() {
                return Err(TtsError(format!(
                    "VOICEVOX synthesis failed: {}",
                    httpx_status_error(&response)
                )));
            }
            let content = response
                .bytes()
                .await
                .map_err(|err| TtsError(format!("VOICEVOX synthesis failed: {err}")))?;
            if content.is_empty() {
                return Err(TtsError("VOICEVOX: empty audio response".to_string()));
            }
            Ok(content.to_vec())
        })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let url = format!("{}/speakers", self.base_url);
            let response = match client
                .get(&url)
                .header("Accept", "*/*")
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
            let mut result = Vec::new();
            if let Some(speakers) = data.as_array() {
                for speaker in speakers {
                    let speaker_name = speaker.get("name").and_then(Value::as_str).unwrap_or("");
                    if let Some(styles) = speaker.get("styles").and_then(Value::as_array) {
                        for style in styles {
                            let id = match style.get("id") {
                                Some(Value::String(text)) => text.clone(),
                                Some(Value::Number(number)) => number.to_string(),
                                Some(Value::Bool(flag)) => flag.to_string(),
                                _ => String::new(),
                            };
                            let style_name =
                                style.get("name").and_then(Value::as_str).unwrap_or("");
                            result.push(VoiceInfo {
                                id,
                                name: format!("{speaker_name} / {style_name}"),
                            });
                        }
                    }
                }
            }
            result
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let url = format!("{}/version", self.base_url);
            match client
                .get(&url)
                .header("Accept", "*/*")
                .timeout(Duration::from_secs(5))
                .send()
                .await
            {
                Ok(response) => response.status().as_u16() == 200,
                Err(_) => false,
            }
        })
    }
}
