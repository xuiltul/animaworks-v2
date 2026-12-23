//! Style-BERT-VITS2 / AivisSpeech FastAPI provider.
//! Port of v1 `core/voice/tts_sbv2.py`.

use std::time::Duration;

use serde_json::Value;

use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
    httpx_status_error,
};
use crate::rt::config::VoiceConfig;

const DEFAULT_BASE_URL: &str = "http://localhost:5000";
const HTTP_TIMEOUT: u64 = 60;

#[derive(Debug, Clone)]
pub struct StyleBertVits2Tts {
    base_url: String,
}

impl StyleBertVits2Tts {
    pub fn with_context(voice_config: &VoiceConfig, _context: ProviderContext) -> Self {
        let base = if voice_config.style_bert_vits2.base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            voice_config.style_bert_vits2.base_url.as_str()
        };
        Self {
            base_url: base.trim_end_matches('/').to_string(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn parse_voice_id(config: &TtsConfig) -> (i64, i64, String) {
        let vid = config.voice_id.trim();
        if vid.contains(':') {
            let parts: Vec<&str> = vid.splitn(3, ':').collect();
            if let Ok(model_id) = parts[0].parse::<i64>() {
                let speaker_id = if parts.len() > 1 {
                    parts[1].parse::<i64>().unwrap_or(0)
                } else {
                    0
                };
                let style = if parts.len() > 2 {
                    parts[2].to_string()
                } else {
                    String::new()
                };
                return (model_id, speaker_id, style);
            }
        }
        (0, 0, String::new())
    }
}

impl TtsProvider for StyleBertVits2Tts {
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
            let (model_id, speaker_id, style) = Self::parse_voice_id(config);
            let client = reqwest::Client::new();
            let url = format!("{}/voice", self.base_url);
            let response = client
                .get(&url)
                .header("Accept", "*/*")
                .query(&[
                    ("text", text),
                    ("model_id", model_id.to_string().as_str()),
                    ("speaker_id", speaker_id.to_string().as_str()),
                    ("style", style.as_str()),
                ])
                .timeout(Duration::from_secs(HTTP_TIMEOUT))
                .send()
                .await
                .map_err(|err| TtsError(format!("Style-BERT-VITS2 synthesis failed: {err}")))?;
            if !response.status().is_success() {
                return Err(TtsError(format!(
                    "Style-BERT-VITS2 synthesis failed: {}",
                    httpx_status_error(&response)
                )));
            }
            let content = response
                .bytes()
                .await
                .map_err(|err| TtsError(format!("Style-BERT-VITS2 synthesis failed: {err}")))?;
            if content.is_empty() {
                return Err(TtsError(
                    "Style-BERT-VITS2: empty audio response".to_string(),
                ));
            }
            Ok(content.to_vec())
        })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async move {
            let fallback = vec![VoiceInfo {
                id: "0:0".to_string(),
                name: "default".to_string(),
            }];
            let client = reqwest::Client::new();
            let url = format!("{}/models/info", self.base_url);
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
            let data: Value = match response.json().await {
                Ok(data) => data,
                Err(_) => return fallback,
            };
            let mut result = Vec::new();
            match &data {
                Value::Array(models) => {
                    for (index, model) in models.iter().enumerate() {
                        let name = model
                            .get("name")
                            .or_else(|| model.get("id"))
                            .map(value_to_string)
                            .unwrap_or_else(|| index.to_string());
                        result.push(VoiceInfo {
                            id: format!("{index}:0"),
                            name,
                        });
                    }
                }
                Value::Object(object) => {
                    let models = object
                        .get("models")
                        .or_else(|| object.get("models_info"))
                        .and_then(Value::as_array);
                    if let Some(models) = models {
                        for (index, model) in models.iter().enumerate() {
                            let name = if model.is_object() {
                                model
                                    .get("name")
                                    .or_else(|| model.get("id"))
                                    .map(value_to_string)
                                    .unwrap_or_else(|| index.to_string())
                            } else {
                                index.to_string()
                            };
                            result.push(VoiceInfo {
                                id: format!("{index}:0"),
                                name,
                            });
                        }
                    }
                }
                _ => {}
            }
            if result.is_empty() { fallback } else { result }
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let url = format!("{}/models/info", self.base_url);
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

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}
