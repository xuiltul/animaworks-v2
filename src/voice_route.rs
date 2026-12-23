//! Private, owner-pinned speech routes. No tool execution or credentials from the browser.
#![allow(dead_code)] // VO3b: old native voice consumer removed in VO3a-1
use crate::{data, external, native};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub front: Option<Azure>,
    pub speech: Option<Speech>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Azure {
    endpoint: String,
    deployment: String,
    version: String,
    credential: [String; 3],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Speech {
    model: String,
    voice_id: String,
    credential: [String; 3],
}
pub fn load(state: &Path, dir: &Path, name: &str) -> Result<Option<Route>> {
    ensure!(data::valid(name), "invalid name");
    let path = state.join(format!("voice-route-{name}.json"));
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        x => {
            x?;
        }
    }
    let r: Route = serde_json::from_slice(&native::private(&path, 16384)?)?;
    ensure!(
        r.front.is_some() || r.speech.is_some(),
        "empty speech route"
    );
    let status: Value = serde_json::from_str(&data::read(dir, "status.json")?)?;
    let v = &status["voice"];
    if let Some(f) = &r.front {
        ensure!(
            v["front_model"] == format!("azure/{}", f.deployment)
                && (v["front_api_base"].is_null() || v["front_api_base"] == ""),
            "front model changed"
        );
        f.url()?;
    }
    if let Some(s) = &r.speech {
        ensure!(
            v["tts_provider"] == "gemini"
                && v["voice_id"] == s.voice_id
                && data::valid(&s.voice_id)
                && model_id(&s.model),
            "voice changed"
        );
    }
    Ok(Some(r))
}
fn model_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x))
}
fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()?)
}
async fn response(req: reqwest::RequestBuilder) -> Result<Vec<u8>> {
    let mut r = req.send().await?;
    ensure!(r.status().is_success(), "speech provider rejected request");
    let mut out = vec![];
    while let Some(b) = r.chunk().await? {
        ensure!(
            out.len() + b.len() <= 12 * 1024 * 1024,
            "response too large"
        );
        out.extend_from_slice(&b);
    }
    Ok(out)
}
impl Azure {
    fn url(&self) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.endpoint)?;
        ensure!(
            url.scheme() == "https"
                && url
                    .host_str()
                    .is_some_and(|h| h.ends_with(".openai.azure.com"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && model_id(&self.deployment)
                && data::valid(&self.version),
            "invalid front route"
        );
        url.set_path(&format!(
            "/openai/deployments/{}/chat/completions",
            self.deployment
        ));
        url.query_pairs_mut()
            .append_pair("api-version", &self.version);
        Ok(url)
    }
    fn request(&self, text: &str) -> Value {
        json!({"model":self.deployment,"messages":[{"role":"system","content":"会議の音声応答です。呼びかけに短く自然な発話で答えてください。外部操作はできません。"},{"role":"user","content":text}],"stream":false})
    }
    pub async fn reply(&self, text: &str) -> Result<String> {
        let url = self.url()?;
        let key = external::credential(&self.credential).await?;
        self.exchange(url, key, text).await
    }
    async fn exchange(&self, url: reqwest::Url, key: String, text: &str) -> Result<String> {
        let bytes = response(
            client()?
                .post(url)
                .header("api-key", key)
                .json(&self.request(text)),
        )
        .await?;
        parse_reply(&bytes)
    }
}
fn parse_reply(bytes: &[u8]) -> Result<String> {
    let v: Value = serde_json::from_slice(bytes)?;
    let choice = &v["choices"][0];
    ensure!(
        choice["finish_reason"] == "stop"
            && choice["message"]["tool_calls"].is_null()
            && choice["message"]["function_call"].is_null(),
        "incomplete reply"
    );
    Ok(choice["message"]["content"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 16000)
        .context("missing reply")?
        .to_owned())
}

impl Speech {
    pub async fn audio(&self, text: &str) -> Result<Vec<u8>> {
        let key = external::credential(&self.credential).await?;
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse",
            self.model
        );
        self.exchange(reqwest::Url::parse(&url)?, key, text).await
    }
    async fn exchange(&self, url: reqwest::Url, key: String, text: &str) -> Result<Vec<u8>> {
        let payload = json!({"contents":[{"role":"user","parts":[{"text":text}]}],"generationConfig":{"responseModalities":["AUDIO"],"speechConfig":{"voiceConfig":{"voice":self.voice_id}}}});
        let data = response(
            client()?
                .post(url)
                .header("x-goog-api-key", key)
                .json(&payload),
        )
        .await?;
        parse_audio(&data)
    }
}
fn parse_audio(data: &[u8]) -> Result<Vec<u8>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut pcm = vec![];
    let mut sample_rate = None;
    let mut ended = false;
    for event in std::str::from_utf8(data)?
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
    {
        let event = event.trim();
        if event == "[DONE]" {
            ended = true;
            continue;
        }
        let v: Value = serde_json::from_str(event)?;
        ensure!(v.get("error").is_none(), "audio provider error");
        let c = &v["candidates"][0];
        for p in c["content"]["parts"].as_array().into_iter().flatten() {
            let Some(a) = p.get("inlineData").or_else(|| p.get("inline_data")) else {
                continue;
            };
            ensure!(!ended, "data after finish");
            let mime = a
                .get("mimeType")
                .or_else(|| a.get("mime_type"))
                .and_then(Value::as_str)
                .context("mime")?;
            let mut bytes = STANDARD.decode(a["data"].as_str().context("no audio")?)?;
            let hz = if bytes.starts_with(b"RIFF") {
                ensure!(
                    bytes.len() >= 44
                        && bytes[8..16] == *b"WAVEfmt "
                        && bytes[20..24] == [1, 0, 1, 0]
                        && bytes[34..40] == *b"\x10\x00data"
                        && u32::from_le_bytes(bytes[40..44].try_into()?) as usize
                            == bytes.len() - 44,
                    "unsupported wav"
                );
                let rate = u32::from_le_bytes(bytes[24..28].try_into()?);
                bytes.drain(..44);
                rate
            } else {
                ensure!(
                    matches!(
                        mime.split(';').next(),
                        Some("audio/L16" | "audio/l16" | "audio/pcm")
                    ),
                    "unsupported audio format"
                );
                mime.split(';')
                    .find_map(|p| p.trim().strip_prefix("rate="))
                    .unwrap_or("24000")
                    .parse()?
            };
            ensure!(
                (8000..=48000).contains(&hz) && sample_rate.is_none_or(|r| r == hz),
                "invalid audio rate"
            );
            sample_rate = Some(hz);
            pcm.extend(bytes);
        }
        if let Some(reason) = c["finishReason"].as_str() {
            ensure!(reason == "STOP", "incomplete audio");
            ended = true;
        }
    }
    ensure!(
        ended && !pcm.is_empty() && pcm.len().is_multiple_of(2),
        "missing or truncated audio"
    );
    Ok(crate::voice::wav_at(
        &pcm,
        sample_rate.context("audio rate")?,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn front_is_pinned_and_cannot_request_tools() -> Result<()> {
        let mut front = Azure {
            endpoint: "https://example.openai.azure.com".into(),
            deployment: "example-1".into(),
            version: "2025-04-01-preview".into(),
            credential: Default::default(),
        };
        assert_eq!(
            front.url()?.path(),
            "/openai/deployments/example-1/chat/completions"
        );
        assert!(front.request("test").get("tools").is_none());
        for bad in [
            "https://example.openai.azure.com.invalid",
            "https://example.openai.azure.com:444",
            "http://example.openai.azure.com",
        ] {
            front.endpoint = bad.into();
            assert!(front.url().is_err());
        }
        let mut data = json!({"choices":[{"finish_reason":"stop","message":{"content":"hello"}}]});
        assert_eq!(parse_reply(&serde_json::to_vec(&data)?)?, "hello");
        data["choices"][0]["message"]["tool_calls"] = json!([{}]);
        assert!(parse_reply(&serde_json::to_vec(&data)?).is_err());
        Ok(())
    }
    #[test]
    fn audio_preserves_rate_and_rejects_partial_streams() -> Result<()> {
        let frame = json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/L16;rate=24000","data":"AQI="}}]}}]});
        let end = json!({"candidates":[{"finishReason":"STOP"}]});
        let stream = format!("data: {frame}\n\ndata: {frame}\n\ndata: {end}\n\n");
        let wav = parse_audio(stream.as_bytes())?;
        assert_eq!(&wav[44..], &[1, 2, 1, 2]);
        assert_eq!(&wav[24..28], &24000u32.to_le_bytes());
        assert!(parse_audio(format!("data: {frame}\n").as_bytes()).is_err());
        assert!(parse_audio(stream.replacen("24000", "16000", 1).as_bytes()).is_err());
        assert!(parse_audio(stream.replace("STOP", "SAFETY").as_bytes()).is_err());
        Ok(())
    }
    #[tokio::test]
    async fn pinned_profile_and_provider_exchange() -> Result<()> {
        use axum::{Json, Router, http::HeaderMap, routing::post};
        use std::{fs, os::unix::fs::PermissionsExt};
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let profile = root.join("status.json");
        let config = root.join("voice-route-test.json");
        let voice = json!({"voice":{"front_model":"azure/small","tts_provider":"gemini","voice_id":"neutral"}});
        let route = json!({"front":{"endpoint":"https://example.openai.azure.com","deployment":"small","version":"example","credential":["v","i","f"]},"speech":{"model":"example","voice_id":"neutral","credential":["v","j","f"]}});
        fs::write(&config, route.to_string())?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        fs::write(&profile, voice.to_string())?;
        let settings = load(root, root, "test")?.unwrap();
        fs::write(&profile, "{}")?;
        assert!(load(root, root, "test").is_err());
        fs::write(&profile, voice.to_string())?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644))?;
        assert!(load(root, root, "test").is_err());
        let app=Router::new().route("/front",post(|h:HeaderMap,Json(body):Json<Value>|async move{
 assert_eq!(h["api-key"],"first");assert!(!h.contains_key("x-goog-api-key"));
 assert_eq!(body["messages"][1]["content"],"test");
 assert!(body.get("tools").is_none());
 Json(json!({"choices":[{"finish_reason":"stop","message":{"content":"hello"}}]}))
 })).route("/speech",post(|h:HeaderMap,Json(body):Json<Value>|async move{
 assert_eq!(h["x-goog-api-key"],"second");assert!(!h.contains_key("api-key"));
 assert_eq!(body["contents"][0]["parts"][0]["text"],"hello");
 assert_eq!(body["generationConfig"]["speechConfig"]["voiceConfig"]["voice"],"neutral");
 let event=json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"audio/L16;rate=24000","data":"AQI="}}]},"finishReason":"STOP"}]});
 format!("data: {event}\n\n")
 }));
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = reqwest::Url::parse(&format!("http://{}", sock.local_addr()?))?;
        let task = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let reply = settings
            .front
            .unwrap()
            .exchange(base.join("front")?, "first".into(), "test")
            .await?;
        let audio = settings
            .speech
            .unwrap()
            .exchange(base.join("speech")?, "second".into(), &reply)
            .await?;
        assert_eq!(&audio[44..], &[1, 2]);
        task.abort();
        Ok(())
    }
}
