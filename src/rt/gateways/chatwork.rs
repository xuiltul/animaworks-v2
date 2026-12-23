//! Chatwork HTTP webhook (`POST /api/webhooks/chatwork`).
//!
//! Mirrors v1 `server/routes/webhooks.py:chatwork_webhook`: the HMAC-SHA256
//! signature is checked before JSON parsing, disabled/unknown events return
//! `{"ok": true}`, and `message_created` bodies are redacted before delivery.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, FixedOffset};
use ring::hmac;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::rt::activity::Clock;
use crate::rt::config::load_config;
use crate::rt::messenger::{ExternalReceive, Messenger};
use crate::rt::state::now_local;

use super::{GatewayState, constant_time_eq, get_credential, header_value};

/// Runtime state for the Chatwork webhook route.
#[derive(Clone)]
pub struct ChatworkState {
    data_dir: PathBuf,
    clock: Clock,
    env: Arc<BTreeMap<String, String>>,
}

impl ChatworkState {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            clock: Arc::new(now_local),
            env: Arc::new(BTreeMap::new()),
        }
    }

    /// The server's env copy, for the credential lookup's last stage.
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = Arc::new(env);
        self
    }

    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    pub fn with_clock_arc(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

/// Build the Chatwork webhook route with its own state applied.
pub fn router<S: GatewayState>(state: S) -> Router {
    router_with_state(ChatworkState::new(state.data_dir()))
}

pub fn router_with_state(state: ChatworkState) -> Router {
    Router::new()
        .route("/api/webhooks/chatwork", post(chatwork_webhook))
        .with_state(state)
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "Internal server error"})),
    )
        .into_response()
}

fn verify_chatwork_signature(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    body: &[u8],
    signature: &str,
) -> bool {
    let Some(token) = get_credential(
        data_dir,
        env,
        "chatwork_webhook",
        "chatwork_webhook",
        "CHATWORK_WEBHOOK_TOKEN",
    ) else {
        return false;
    };
    let Ok(secret_key) = STANDARD.decode(token.as_bytes()) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, &secret_key);
    let tag = hmac::sign(&key, body);
    let expected = STANDARD.encode(tag.as_ref());
    constant_time_eq(expected.as_bytes(), signature.as_bytes())
}

fn redact_body(text: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(パスワード[^a-z0-9]{0,15})[a-z]{4}[0-9]{5}")
            .expect("chatwork password regex")
    });
    re.replace_all(text, "${1}********").into_owned()
}

fn py_str(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::Null) => "None".to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn object_or_empty(value: Option<&Value>) -> Option<&Map<String, Value>> {
    static EMPTY: OnceLock<Map<String, Value>> = OnceLock::new();
    match value {
        None => Some(EMPTY.get_or_init(Map::new)),
        Some(Value::Object(map)) => Some(map),
        Some(_) => None,
    }
}

async fn chatwork_webhook(
    State(state): State<ChatworkState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = header_value(&headers, "X-ChatWorkWebhookSignature");
    if !verify_chatwork_signature(&state.data_dir, &state.env, &body, signature) {
        return super::json_error(StatusCode::BAD_REQUEST, "Invalid signature");
    }
    let data: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return internal_error(),
    };
    let Some(data_obj) = data.as_object() else {
        return internal_error();
    };
    let config = match load_config(Some(state.data_dir.as_path())) {
        Ok(config) => config,
        Err(_) => return internal_error(),
    };
    let cw_config = &config.external_messaging.chatwork;
    if !cw_config.enabled {
        return super::ok_json();
    }
    if data_obj.get("webhook_event_type").and_then(Value::as_str) != Some("message_created") {
        return super::ok_json();
    }
    let Some(webhook_event) = object_or_empty(data_obj.get("webhook_event")) else {
        return internal_error();
    };
    let room_id = py_str(webhook_event.get("room_id"));
    let Some(anima_name) = cw_config
        .anima_mapping
        .get(&room_id)
        .filter(|name| !name.is_empty())
        .cloned()
    else {
        return super::ok_json();
    };
    let body_text = match webhook_event.get("body") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => redact_body(text),
        Some(_) => return internal_error(),
    };
    let Some(account) = object_or_empty(webhook_event.get("account")) else {
        return internal_error();
    };
    let account_id = py_str(account.get("account_id"));
    let message_id = py_str(webhook_event.get("message_id"));
    let messenger = match Messenger::with_clock_arc(
        state.data_dir.join("shared"),
        anima_name,
        state.clock.clone(),
    ) {
        Ok(messenger) => messenger,
        Err(_) => return internal_error(),
    };
    if messenger
        .receive_external(ExternalReceive {
            content: &body_text,
            source: "chatwork",
            source_message_id: &message_id,
            external_user_id: &account_id,
            external_channel_id: &room_id,
            external_thread_ts: "",
            intent: "",
        })
        .is_err()
    {
        return internal_error();
    }
    super::ok_json()
}

#[cfg(test)]
mod env_copy_tests {
    use super::*;

    #[test]
    fn webhook_token_comes_from_the_server_env_copy() {
        let dir = tempfile::tempdir().unwrap();
        let token = STANDARD.encode(b"soak-chatwork-secret");
        let body = br#"{"webhook_event_type":"mention_to_me"}"#;
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"soak-chatwork-secret");
        let signature = STANDARD.encode(hmac::sign(&key, body).as_ref());
        let env = BTreeMap::from([("CHATWORK_WEBHOOK_TOKEN".to_string(), token)]);
        assert!(verify_chatwork_signature(
            dir.path(),
            &env,
            body,
            &signature
        ));
        assert!(!verify_chatwork_signature(
            dir.path(),
            &BTreeMap::new(),
            body,
            &signature
        ));
        assert!(!verify_chatwork_signature(dir.path(), &env, body, "AAAA"));
    }
}
