//! ElevenLabs whole-utterance STT. Port of v1 `core/voice/stt_elevenlabs.py`.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use uuid::Uuid;

use super::stream::Transcript;
use crate::rt::voice::tts::ProviderContext;

pub const API_URL: &str = "https://api.elevenlabs.io/v1/speech-to-text";
pub const DEFAULT_MODEL: &str = "scribe_v3";
pub const API_KEY_ENV: &str = "ELEVENLABS_API_KEY";
pub const SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevenLabsSttError(pub String);

impl fmt::Display for ElevenLabsSttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for ElevenLabsSttError {}

type Result<T> = std::result::Result<T, ElevenLabsSttError>;

fn key_not_configured() -> ElevenLabsSttError {
    ElevenLabsSttError(format!("ElevenLabs API key not configured ({API_KEY_ENV})"))
}

/// v1 `_default_api_key` (`get_credential("elevenlabs", "elevenlabs", env_var=...)`): the same
/// config -> vault -> shared credentials -> env cascade the ElevenLabs TTS uses, read from the
/// caller's DATA dir and env copy.
fn context_api_key(context: &ProviderContext) -> std::result::Result<String, String> {
    crate::rt::voice::elevenlabs::credential_api_key(context, API_KEY_ENV)
        .ok_or_else(|| "not configured".to_string())
}

/// Wrap raw mono PCM16 in a WAV container, byte-identical to Python `wave`.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn iso639_3_to_1(code: &str) -> &str {
    match code {
        "jpn" => "ja",
        "eng" => "en",
        "kor" => "ko",
        "zho" | "cmn" => "zh",
        other => other,
    }
}

/// Python-ish truthiness/`str(...)` for JSON scalar values returned by the API.
fn py_truthy_str(value: Option<&Value>) -> Option<String> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => (!s.is_empty()).then(|| s.clone()),
        Some(Value::Bool(true)) => Some("True".to_string()),
        Some(Value::Bool(false)) => None,
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                None
            } else {
                Some(n.to_string())
            }
        }
        Some(other) => Some(other.to_string()),
    }
}

type ApiKeyResolver = Box<dyn Fn() -> std::result::Result<String, String> + Send + Sync>;

pub struct ElevenLabsStt {
    model_id: String,
    language: String,
    keyterms: Vec<String>,
    timeout: f64,
    api_url: String,
    api_key_resolver: ApiKeyResolver,
}

impl ElevenLabsStt {
    /// `context` is the server's DATA dir and env copy (`ProviderContext`), as for the TTS.
    pub fn new(context: ProviderContext) -> Self {
        Self {
            model_id: DEFAULT_MODEL.to_string(),
            language: "ja".to_string(),
            keyterms: Vec::new(),
            timeout: 30.0,
            api_url: API_URL.to_string(),
            api_key_resolver: Box::new(move || context_api_key(&context)),
        }
    }

    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = model_id.into();
        self
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    pub fn with_keyterms<I, S>(mut self, keyterms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.keyterms = keyterms
            .into_iter()
            .map(|s| s.as_ref().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self
    }

    pub fn with_timeout(mut self, timeout: f64) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_api_url(mut self, api_url: impl Into<String>) -> Self {
        self.api_url = api_url.into();
        self
    }

    pub fn with_api_key_resolver<F>(mut self, resolver: F) -> Self
    where
        F: Fn() -> std::result::Result<String, String> + Send + Sync + 'static,
    {
        self.api_key_resolver = Box::new(resolver);
        self
    }

    fn api_key(&self) -> Result<String> {
        let key = match (self.api_key_resolver)() {
            Ok(key) => key,
            Err(_) => return Err(key_not_configured()),
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(key_not_configured());
        }
        Ok(key.to_string())
    }

    fn fields(&self, diarize: bool) -> Vec<(String, String)> {
        let mut fields = vec![
            ("model_id".to_string(), self.model_id.clone()),
            ("language_code".to_string(), self.language.clone()),
            ("tag_audio_events".to_string(), "false".to_string()),
            (
                "diarize".to_string(),
                if diarize { "true" } else { "false" }.to_string(),
            ),
        ];
        if diarize {
            fields.push(("timestamps_granularity".to_string(), "word".to_string()));
        }
        if self.model_id.starts_with("scribe_v3") {
            fields.push(("numbers_format".to_string(), "digits".to_string()));
            fields.push(("secondary_language_codes".to_string(), "en".to_string()));
            for term in &self.keyterms {
                fields.push(("keyterms".to_string(), term.clone()));
            }
        }
        fields
    }

    fn multipart_body(wav: &[u8], fields: &[(String, String)]) -> (String, Vec<u8>) {
        let boundary = Uuid::new_v4().simple().to_string();
        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"utterance.wav\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
        body.extend_from_slice(wav);
        body.extend_from_slice(b"\r\n");
        for (name, value) in fields {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        (boundary, body)
    }

    async fn post(&self, audio_data: &[u8], diarize: bool) -> Result<Value> {
        let key = self.api_key()?;
        let wav = pcm16_to_wav(audio_data, SAMPLE_RATE);
        let fields = self.fields(diarize);
        let (boundary, body) = Self::multipart_body(&wav, &fields);
        let timeout_secs = if diarize {
            self.timeout.max(120.0)
        } else {
            self.timeout
        };
        let mut builder = reqwest::Client::new()
            .post(&self.api_url)
            .header("xi-api-key", key)
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
        if timeout_secs.is_finite() && timeout_secs > 0.0 {
            builder = builder.timeout(Duration::from_secs_f64(timeout_secs));
        }
        let response = builder
            .send()
            .await
            .map_err(|e| ElevenLabsSttError(format!("ElevenLabs STT request failed: {e}")))?;
        let status = response.status().as_u16();
        let text = response
            .text()
            .await
            .map_err(|e| ElevenLabsSttError(format!("ElevenLabs STT response failed: {e}")))?;
        if status >= 400 {
            let snippet: String = text.chars().take(200).collect();
            return Err(ElevenLabsSttError(format!(
                "ElevenLabs STT HTTP {status}: {snippet}"
            )));
        }
        serde_json::from_str(&text)
            .map_err(|e| ElevenLabsSttError(format!("ElevenLabs STT response parse failed: {e}")))
    }

    fn parse_transcribe(&self, data: &Value) -> Transcript {
        let text = py_truthy_str(data.get("text"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let language_raw = py_truthy_str(data.get("language_code")).unwrap_or_else(|| {
            if !self.language.is_empty() {
                self.language.clone()
            } else {
                "ja".to_string()
            }
        });
        let language = iso639_3_to_1(&language_raw).to_string();
        Transcript {
            raw_text: text,
            language: Some(language),
            duration: None,
            segments: Vec::new(),
        }
    }

    /// Transcribe one utterance (16 kHz mono PCM16).
    pub async fn transcribe_buffer(&self, audio_data: &[u8]) -> Result<Transcript> {
        let data = self.post(audio_data, false).await?;
        Ok(self.parse_transcribe(&data))
    }

    /// Diarized transcription returning the API's JSON (`words`, speakers...).
    pub async fn diarize_async(&self, audio_data: &[u8]) -> Result<Value> {
        self.post(audio_data, true).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// No config, vault or env: the key lookup reads nothing real.
    fn empty_context() -> ProviderContext {
        ProviderContext::new(
            "/nonexistent/animaworks-stt-test-data",
            std::collections::BTreeMap::new(),
        )
    }

    #[test]
    fn defaults_builders_keyterms_and_api_key_errors() {
        let stt = ElevenLabsStt::new(empty_context());
        assert_eq!(stt.model_id, DEFAULT_MODEL);
        assert_eq!(stt.language, "ja");
        assert!(stt.keyterms.is_empty());
        assert_eq!(stt.timeout, 30.0);
        assert_eq!(stt.api_url, API_URL);

        // No config, vault or env key: v1's "not configured" error, not a lookup of real DATA.
        assert!(
            stt.api_key()
                .unwrap_err()
                .to_string()
                .contains("not configured")
        );

        let configured = ElevenLabsStt::new(empty_context())
            .with_model_id("scribe_v2")
            .with_language("en")
            .with_keyterms([" Anima ", "   ", "声", ""])
            .with_timeout(12.5)
            .with_api_url("http://127.0.0.1:1")
            .with_api_key_resolver(|| Ok("  key  ".to_string()));
        assert_eq!(configured.model_id, "scribe_v2");
        assert_eq!(configured.language, "en");
        assert_eq!(configured.keyterms, vec!["Anima", "声"]);
        assert_eq!(configured.timeout, 12.5);
        assert_eq!(configured.api_url, "http://127.0.0.1:1");
        assert_eq!(configured.api_key().unwrap(), "key");

        let expected_error =
            ElevenLabsSttError(format!("ElevenLabs API key not configured ({API_KEY_ENV})"));
        let resolver_error = ElevenLabsStt::new(empty_context())
            .with_api_key_resolver(|| Err("boom".to_string()))
            .api_key()
            .unwrap_err();
        assert_eq!(resolver_error, expected_error);
        assert_eq!(resolver_error.to_string(), expected_error.0);
        let blank_key = ElevenLabsStt::new(empty_context())
            .with_api_key_resolver(|| Ok("   ".to_string()))
            .api_key()
            .unwrap_err();
        assert_eq!(blank_key, expected_error);
        assert_eq!(
            format!("{resolver_error:?}"),
            "ElevenLabsSttError(\"ElevenLabs API key not configured (ELEVENLABS_API_KEY)\")"
        );
    }

    #[tokio::test]
    async fn public_calls_report_missing_api_key_before_network() {
        let stt = ElevenLabsStt::new(empty_context()).with_api_key_resolver(|| Ok(String::new()));
        let transcribe_error = stt.transcribe_buffer(&[]).await.unwrap_err();
        assert!(transcribe_error.to_string().contains("not configured"));
        let diarize_error = stt.diarize_async(&[]).await.unwrap_err();
        assert!(diarize_error.to_string().contains("not configured"));
    }

    #[test]
    fn pcm16_to_wav_header_matches_wave_and_handles_odd_sizes() {
        let pcm = [1u8, 2, 3];
        let wav = pcm16_to_wav(&pcm, 8_000);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 3);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 8_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 3);
        assert_eq!(&wav[44..], &pcm);
        assert_eq!(pcm16_to_wav(&[], 16_000).len(), 44);
    }

    #[test]
    fn parse_transcribe_maps_iso639_and_falls_back_to_configured_language() {
        let stt = ElevenLabsStt::new(empty_context());
        for (code, expected) in [
            ("jpn", "ja"),
            ("eng", "en"),
            ("kor", "ko"),
            ("zho", "zh"),
            ("cmn", "zh"),
            ("fra", "fra"),
        ] {
            assert_eq!(iso639_3_to_1(code), expected);
        }
        let parsed = stt.parse_transcribe(&json!({
            "text": "  hi  ",
            "language_code": "eng",
        }));
        assert_eq!(parsed.raw_text, "hi");
        assert_eq!(parsed.language.as_deref(), Some("en"));
        assert!(parsed.duration.is_none());
        assert!(parsed.segments.is_empty());

        let fallback = stt
            .with_language("ko")
            .parse_transcribe(&json!({"text": "x"}));
        assert_eq!(fallback.language.as_deref(), Some("ko"));
        let ja = ElevenLabsStt::new(empty_context())
            .with_language("")
            .parse_transcribe(&json!({"text": null, "language_code": false}));
        assert_eq!(ja.raw_text, "");
        assert_eq!(ja.language.as_deref(), Some("ja"));
        assert_eq!(py_truthy_str(Some(&json!(true))), Some("True".to_string()));
        assert_eq!(py_truthy_str(Some(&json!(0))), None);
        assert_eq!(py_truthy_str(Some(&json!(""))), None);
        assert_eq!(py_truthy_str(None), None);
    }
}
