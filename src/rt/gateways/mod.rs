//! Gateway HTTP routes compatible with v1 `server/routes/webhooks.py`.
//!
//! G1 ports the GitHub webhook endpoint and the Zoom routes' non-configured
//! behavior. The Zoom RTMS client/manager itself is G2.
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ring::hmac;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::rt::assets::t;
use crate::rt::config::load_config;
use crate::rt::vault::vault_get;

pub mod chatwork;
pub mod github;
pub mod slack_events;

use github::{GitHubWebhookManager, STATE_FILENAME};

/// Minimal state adapter so the gateway router can be exercised with a test
/// root as well as the server's `Shared` (`Arc<App>`) state.
pub trait GatewayState: Clone + Send + Sync + 'static {
    fn data_dir(&self) -> PathBuf;

    /// The server's environment copy. Tests and the preview server use an empty map; the
    /// runtime server passes the env read once at startup.
    fn env(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// The v1 project directory: v1 reads `GITHUB_WEBHOOK_SECRET` from its repository `.env`
    /// (`server/routes/webhooks.py` 44). None in tests and the preview.
    fn v1_dir(&self) -> Option<PathBuf> {
        None
    }

    fn slack_events_state(&self) -> slack_events::SlackEventsState {
        slack_events::SlackEventsState::new(self.data_dir()).with_env(self.env())
    }

    fn chatwork_state(&self) -> chatwork::ChatworkState {
        chatwork::ChatworkState::new(self.data_dir()).with_env(self.env())
    }

    /// The server's one GitHub webhook manager (v1 `app.state.github_gateway_manager`), so the
    /// debounce state is shared across requests. `None` builds one per request (tests).
    fn github_manager(&self) -> Option<GitHubWebhookManager> {
        None
    }
}

impl GatewayState for crate::Shared {
    fn data_dir(&self) -> PathBuf {
        self.root.clone()
    }
}

#[derive(Clone)]
struct GatewayContext {
    data_dir: PathBuf,
    github: Option<GitHubWebhookManager>,
    env: BTreeMap<String, String>,
    v1_dir: Option<PathBuf>,
}

/// Build the `/api/webhooks/*` routes. The returned router has its state
/// applied, matching the other routers merged into the private API router.
pub fn router<S: GatewayState>(state: S) -> Router {
    let context = GatewayContext {
        data_dir: state.data_dir(),
        github: state.github_manager(),
        env: state.env(),
        v1_dir: state.v1_dir(),
    };
    let slack = slack_events::router_with_state(state.slack_events_state());
    let chatwork = chatwork::router_with_state(state.chatwork_state());
    Router::new()
        .route("/api/webhooks/github", post(github_webhook))
        .route(
            "/api/webhooks/zoom/oauth-callback",
            get(zoom_oauth_callback),
        )
        .route("/api/webhooks/zoom", post(zoom_webhook))
        .with_state(context)
        .merge(slack)
        .merge(chatwork)
}

fn json_error(status: StatusCode, detail: &str) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

fn ok_json() -> Response {
    Json(json!({"ok": true})).into_response()
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

fn hmac_sha256_hex(secret: &str, data: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, data);
    let mut out = String::with_capacity(tag.as_ref().len() * 2);
    for byte in tag.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

fn verify_github_signature(body: &[u8], signature: &str, secret: &str) -> bool {
    let expected = format!("sha256={}", hmac_sha256_hex(secret, body));
    constant_time_eq(expected.as_bytes(), signature.as_bytes())
}

fn verify_zoom_signature(
    body: &[u8],
    timestamp: &str,
    signature: &str,
    secret_token: &str,
) -> bool {
    let Ok(parsed_timestamp) = timestamp.trim().parse::<i64>() else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    if (now - parsed_timestamp as f64).abs() > 300.0 {
        return false;
    }
    let Ok(body_text) = std::str::from_utf8(body) else {
        return false;
    };
    let message = format!("v0:{timestamp}:{body_text}");
    let expected = format!("v0={}", hmac_sha256_hex(secret_token, message.as_bytes()));
    constant_time_eq(expected.as_bytes(), signature.as_bytes())
}

/// Parse a single key from a dotenv file (v1 uses python-dotenv for the
/// repository `.env` fallback in `_github_webhook_secret`).
fn dotenv_value(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() != key {
            continue;
        }
        let mut value = value.trim();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = &value[1..value.len() - 1];
        }
        return Some(value.to_string());
    }
    None
}

/// Port of v1 `_github_webhook_secret` (`server/routes/webhooks.py` 39-46): the
/// `GITHUB_WEBHOOK_SECRET` env value (stripped, if non-empty), else the value in the v1
/// repository `.env` (stripped, if present and non-empty before stripping), else None. v1 does
/// not consult the credential cascade here.
fn github_webhook_secret(env: &BTreeMap<String, String>, v1_dir: Option<&Path>) -> Option<String> {
    if let Some(value) = env.get("GITHUB_WEBHOOK_SECRET") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let value = dotenv_value(&v1_dir?.join(".env"), "GITHUB_WEBHOOK_SECRET")?;
    if value.is_empty() {
        return None;
    }
    Some(value.trim().to_string())
}

/// v1 `_zoom_gateway_status(request)` for the runtime server (`server/routes/system.py`
/// 272-280; `server/gateways/zoom_gateway.py` `start`, `_load_runtime_config`, `health_check`).
/// v1 builds the manager at every startup and reads the Zoom credentials then
/// (`get_credential("zoom", "zoom", env_var=...)`, key `api_key`); with
/// `external_messaging.zoom.enabled` false (or an unreadable config) it never starts, so
/// `health_check` answers `disabled`. The Rust server has no RTMS client yet (G2): an enabled
/// config answers `missing`, where v1 would answer `running`.
pub(crate) fn zoom_gateway_status(data_dir: &Path, env: &BTreeMap<String, String>) -> Value {
    let enabled = load_config(Some(data_dir))
        .map(|config| config.external_messaging.zoom.enabled)
        .unwrap_or(false);
    if enabled {
        return json!({"status": "missing", "active_meetings": 0});
    }
    let configured = ["ZOOM_CLIENT_ID", "ZOOM_CLIENT_SECRET"]
        .into_iter()
        .all(|var| get_credential(data_dir, env, "zoom", "api_key", var).is_some());
    json!({
        "status": "disabled",
        "credentials_configured": configured,
        "active_meetings": 0,
        "meetings": [],
        "last_webhook_at": null,
    })
}

/// v1 `get_credential("zoom", "zoom_webhook", env_var="ZOOM_SECRET_TOKEN")`; the env stage
/// reads the server's env copy.
fn zoom_secret_token(data_dir: &Path, env: &BTreeMap<String, String>) -> Option<String> {
    get_credential_with_env(
        data_dir,
        "zoom",
        "zoom_webhook",
        "ZOOM_SECRET_TOKEN",
        || {
            env.get("ZOOM_SECRET_TOKEN")
                .filter(|value| !value.is_empty())
                .cloned()
        },
    )
}

/// Port of v1 `core/credentials.py:get_credential` cascade:
/// config.json -> vault shared -> shared/credentials.json -> abconfig -> env.
/// `_ABCONFIG_KEY_MAP` has no GitHub/Zoom keys, so stage 4 is a no-op for
/// these callers. The env stage reads the server's env copy (`GatewayState::env`), the
/// values v1's `os.environ` holds in the server process.
fn get_credential(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    credential_name: &str,
    key_name: &str,
    env_var: &str,
) -> Option<String> {
    get_credential_with_env(data_dir, credential_name, key_name, env_var, || {
        env.get(env_var).filter(|value| !value.is_empty()).cloned()
    })
}

fn get_credential_with_env(
    data_dir: &Path,
    credential_name: &str,
    key_name: &str,
    env_var: &str,
    env_value: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let config = load_config(Some(data_dir)).ok()?;
    if let Some(cred) = config.credentials.get(credential_name) {
        let value = if key_name == "api_key" {
            Some(cred.api_key.as_str())
        } else {
            cred.keys.get(key_name).map(String::as_str)
        };
        if let Some(value) = value
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    if let Ok(Some(value)) = vault_get(data_dir, "shared", env_var)
        && !value.is_empty()
    {
        return Some(value);
    }
    let credentials_file = data_dir.join("shared").join("credentials.json");
    if let Ok(text) = std::fs::read_to_string(&credentials_file)
        && !text.trim().is_empty()
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text)
        && let Some(Value::String(value)) = map.get(env_var)
        && !value.is_empty()
    {
        return Some(value.clone());
    }
    env_value()
}

async fn github_webhook(
    State(context): State<GatewayContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(secret) = github_webhook_secret(&context.env, context.v1_dir.as_deref()) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "GitHub webhook not configured",
        );
    };
    let signature = header_value(&headers, "X-Hub-Signature-256");
    if !verify_github_signature(&body, signature, &secret) {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid signature");
    }
    let data: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON"),
    };
    if !data.is_object() {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON");
    }
    let event = header_value(&headers, "X-GitHub-Event");
    if event == "ping" {
        return ok_json();
    }
    if let Some(manager) = &context.github {
        manager.dispatch_event(event, data);
    } else if let Ok(config) = load_config(Some(context.data_dir.as_path())) {
        let shared_dir = context.data_dir.join("shared");
        let state_file = shared_dir.join(STATE_FILENAME);
        let manager = GitHubWebhookManager::new(config.github_webhook, shared_dir, state_file);
        manager.dispatch_event(event, data);
    }
    ok_json()
}

async fn zoom_oauth_callback() -> Html<String> {
    let title = t("zoom.oauth_complete_title", &[]);
    let body = t("zoom.oauth_complete_body", &[]);
    Html(format!(
        "<!doctype html><html lang='ja'><meta charset='utf-8'>\
         <title>AnimaWorks</title>\
         <body style='font-family:sans-serif;text-align:center;margin-top:20vh'>\
         <h2>{title}</h2><p>{body}</p></body></html>"
    ))
}

async fn zoom_webhook(
    State(context): State<GatewayContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON"),
    };
    let data_obj = match data.as_object() {
        Some(map) => map,
        None => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
        }
    };
    let event = data_obj_string(data_obj, "event");
    let payload = nested_payload(data_obj.get("payload"));

    let Some(secret_token) = zoom_secret_token(&context.data_dir, &context.env) else {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "Zoom not configured");
    };
    let signature = header_value(&headers, "x-zm-signature");
    let timestamp = header_value(&headers, "x-zm-request-timestamp");
    if !verify_zoom_signature(&body, timestamp, signature, &secret_token) {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid signature");
    }
    if event == "endpoint.url_validation" {
        let plain_token = match payload.get("plainToken") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => py_str_value(other),
            None => String::new(),
        };
        let encrypted_token = hmac_sha256_hex(&secret_token, plain_token.as_bytes());
        return Json(json!({
            "plainToken": plain_token,
            "encryptedToken": encrypted_token
        }))
        .into_response();
    }
    // G2: Zoom RTMS manager (`meeting.rtms_started` / `meeting.rtms_stopped`)
    // is not ported in G1; with no manager v1 returns `{"ok": true}`.
    ok_json()
}

fn data_obj_string(data: &Map<String, Value>, key: &str) -> String {
    match data.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(other) if !other.is_null() => py_str_value(other),
        _ => String::new(),
    }
}

fn nested_payload(value: Option<&Value>) -> &Map<String, Value> {
    static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    match value {
        Some(Value::Object(map)) if !map.is_empty() => map,
        _ => &EMPTY,
    }
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests;
