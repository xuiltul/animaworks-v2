//! Port of v1 `core/phone/urgent.py`: best-effort authenticated call to the
//! root server's `/api/internal/phone/alert` endpoint.
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::rt::internal_auth::{ENV, HEADER};
use crate::rt::paths;

const SERVER_URL_ENV: &str = "ANIMAWORKS_SERVER_URL";
const DEFAULT_SERVER_URL: &str = "http://localhost:18500";

fn resolve_base_url(base_url: Option<&str>) -> String {
    let configured = base_url
        .map(str::to_string)
        .or_else(|| std::env::var(SERVER_URL_ENV).ok())
        .unwrap_or_default();
    if !configured.trim().is_empty() {
        configured.trim().trim_end_matches('/').to_string()
    } else {
        DEFAULT_SERVER_URL.to_string()
    }
}

fn resolve_token_at(token: Option<&str>, data_dir: &Path) -> Option<String> {
    if let Some(token) = token {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(env_token) = std::env::var(ENV) {
        let trimmed = env_token.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let path = data_dir.join("run").join("internal_api.auth");
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn value_to_python_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Core request with an explicit base URL and optional token/data dir.
pub async fn request_phone_alert_at(
    base_url: &str,
    token: Option<&str>,
    data_dir: &Path,
    subject: &str,
    body: &str,
    anima_name: &str,
) -> String {
    let base = resolve_base_url(Some(base_url));
    let url = format!("{base}/api/internal/phone/alert");
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = resolve_token_at(token, data_dir)
        && let Ok(value) = reqwest::header::HeaderValue::from_str(&token)
        && let Ok(name) = reqwest::header::HeaderName::from_bytes(HEADER.as_bytes())
    {
        headers.insert(name, value);
    }
    let client = reqwest::Client::new();
    let response = match client
        .post(&url)
        .headers(headers)
        .json(&json!({
            "anima": anima_name,
            "subject": subject,
            "body": body,
        }))
        .timeout(Duration::from_secs_f64(10.0))
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            let name = if err.is_timeout() {
                "ReadTimeout"
            } else if err.is_connect() {
                "ConnectError"
            } else {
                "RequestError"
            };
            return format!("phone: ERROR - {name}");
        }
    };
    if !response.status().is_success() {
        return "phone: ERROR - HTTPStatusError".to_string();
    }
    let payload: Value = match response.json().await {
        Ok(payload) => payload,
        Err(_) => return "phone: ERROR - JSONDecodeError".to_string(),
    };
    let Value::Object(map) = payload else {
        return "phone: ERROR - invalid server response".to_string();
    };
    match map.get("status").and_then(Value::as_str) {
        Some("calling") => "phone: calling".to_string(),
        Some("skipped") => {
            let reason_raw = map
                .get("reason")
                .filter(|v| !v.is_null())
                .map(value_to_python_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "not configured".to_string());
            let reason = reason_raw.replace('\n', " ");
            let truncated: String = reason.chars().take(200).collect();
            format!("phone: skipped ({truncated})")
        }
        _ => "phone: ERROR - unexpected server response".to_string(),
    }
}

/// v1 `request_phone_alert`: never raises, returns a one-line `phone:` status.
pub async fn request_phone_alert(subject: &str, body: &str, anima_name: &str) -> String {
    let data_dir = paths::data_dir();
    let base = resolve_base_url(None);
    request_phone_alert_at(&base, None, &data_dir, subject, body, anima_name).await
}
