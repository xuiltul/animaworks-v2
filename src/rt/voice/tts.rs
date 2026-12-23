//! TTS configuration, provider trait, factory, and shared HTTP helpers.
//!
//! v1 sources: `core/voice/tts_base.py`, `core/voice/tts_factory.py`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};

use crate::rt::config::VoiceConfig;

pub use crate::rt::phone::speech::{TtsConfig, TtsError};

pub type TtsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type TtsChunkStream<'a> = Pin<Box<dyn Stream<Item = Result<Vec<u8>, TtsError>> + Send + 'a>>;

/// Environment and data-dir inputs used by provider credential lookups.
///
/// Callers always pass the DATA dir they serve (production: the server's DATA; tests: a temp
/// dir), never the process default, and an explicit env map.
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub data_dir: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl ProviderContext {
    pub fn new(data_dir: impl Into<PathBuf>, env: BTreeMap<String, String>) -> Self {
        Self {
            data_dir: data_dir.into(),
            env,
        }
    }

    pub fn env_value(&self, key: &str) -> Option<String> {
        self.env.get(key).filter(|value| !value.is_empty()).cloned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInfo {
    pub id: String,
    pub name: String,
}

/// Port of v1 `BaseTTSProvider`.
pub trait TtsProvider: Send + Sync {
    fn prefers_whole_reply(&self) -> bool {
        false
    }

    fn supported_formats(&self) -> Vec<String> {
        vec!["wav".to_string()]
    }

    fn synthesize<'a>(&'a self, text: &'a str, config: &'a TtsConfig) -> TtsChunkStream<'a>;

    fn synthesize_full<'a>(
        &'a self,
        text: &'a str,
        config: &'a TtsConfig,
    ) -> TtsFuture<'a, Result<Vec<u8>, TtsError>>;

    fn list_voices<'a>(&'a self) -> TtsFuture<'a, Vec<VoiceInfo>>;

    fn health_check<'a>(&'a self) -> TtsFuture<'a, bool>;
}

/// Port of v1 `httpx.HTTPStatusError` string formatting (HTTP/1.x response
/// status errors wrap this text in the provider-specific message).
pub(crate) fn httpx_status_error(response: &reqwest::Response) -> String {
    let status = response.status();
    let code = status.as_u16();
    let reason = status.canonical_reason().unwrap_or("");
    let error_type = match code / 100 {
        1 => "Informational response",
        3 => "Redirect response",
        4 => "Client error",
        5 => "Server error",
        _ => "Invalid status code",
    };
    format!(
        "{error_type} '{code} {reason}' for url '{}'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{code}",
        response.url()
    )
}

use super::elevenlabs;
use super::gemini;
use super::irodori;
use super::sbv2;
use super::silero;
use super::voicevox;

/// v1 `create_tts_provider`.
pub fn create_tts_provider_with_context(
    provider_name: &str,
    voice_config: &VoiceConfig,
    context: ProviderContext,
) -> Result<Box<dyn TtsProvider>, TtsError> {
    let provider: Box<dyn TtsProvider> = match provider_name.to_lowercase().as_str() {
        "voicevox" => Box::new(voicevox::VoicevoxTts::with_context(voice_config, context)),
        "style_bert_vits2" => {
            Box::new(sbv2::StyleBertVits2Tts::with_context(voice_config, context))
        }
        "elevenlabs" => Box::new(elevenlabs::ElevenLabsTts::with_context(
            voice_config,
            context,
        )),
        "irodori" => Box::new(irodori::IrodoriTts::with_context(voice_config, context)),
        "gemini" => Box::new(gemini::GeminiTts::with_context(voice_config, context)),
        "silero" => Box::new(silero::SileroTts::with_context(voice_config, context)),
        _ => return Err(TtsError(format!("Unknown TTS provider: {provider_name}"))),
    };
    Ok(provider)
}
