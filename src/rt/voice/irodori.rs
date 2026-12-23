//! Irodori-TTS provider, delegating HTTP work to `rt::phone::speech`.
//! Port of v1 `core/voice/tts_irodori.py`.

use std::time::Duration;

use super::tts::{
    ProviderContext, TtsChunkStream, TtsConfig, TtsError, TtsFuture, TtsProvider, VoiceInfo,
};
use crate::rt::config::VoiceConfig;
use crate::rt::phone::speech::synthesize_irodori_at;

const DEFAULT_BASE_URL: &str = "http://localhost:7861";

#[derive(Debug, Clone)]
pub struct IrodoriTts {
    base_url: String,
}

impl IrodoriTts {
    pub fn with_context(voice_config: &VoiceConfig, _context: ProviderContext) -> Self {
        let base = if voice_config.irodori.base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            voice_config.irodori.base_url.as_str()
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

impl TtsProvider for IrodoriTts {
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
        Box::pin(async move { synthesize_irodori_at(&self.base_url, text, config).await })
    }

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>> {
        Box::pin(async move {
            vec![VoiceInfo {
                id: "default".to_string(),
                name: "default".to_string(),
            }]
        })
    }

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool> {
        Box::pin(async move {
            let client = reqwest::Client::new();
            let url = format!("{}/health", self.base_url);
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
