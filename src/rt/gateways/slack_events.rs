//! Slack Events API HTTP webhook (`POST /api/webhooks/slack/events`).
//!
//! Mirrors v1 `server/routes/webhooks.py:slack_events`: URL verification
//! returns the challenge before signature/config checks; message events are
//! then dispatched through the SL1 `handle_event` surface with the same app
//! identity rules as v1.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::rt::config::load_config;
use crate::rt::slack::client::{SlackClient, per_anima_bot_token, shared_bot_token};
use crate::rt::slack::inbound::{AppIdentity, SlackInboundState, handle_event};
use crate::rt::vault::vault_get;

use super::{GatewayState, constant_time_eq, get_credential, header_value, hmac_sha256_hex};

/// Runtime state for the Slack webhook route.
#[derive(Clone)]
pub struct SlackEventsState {
    inbound: SlackInboundState,
    now_secs: Arc<dyn Fn() -> f64 + Send + Sync>,
    env: Arc<BTreeMap<String, String>>,
}

impl SlackEventsState {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self::from_inbound(SlackInboundState::new(data_dir))
    }

    pub fn from_inbound(inbound: SlackInboundState) -> Self {
        Self {
            inbound,
            now_secs: Arc::new(unix_now_secs),
            env: Arc::new(BTreeMap::new()),
        }
    }

    /// The server's env copy, for the credential lookup's last stage.
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = Arc::new(env);
        self
    }

    pub fn with_now_secs<F>(mut self, now_secs: F) -> Self
    where
        F: Fn() -> f64 + Send + Sync + 'static,
    {
        self.now_secs = Arc::new(now_secs);
        self
    }

    pub fn inbound(&self) -> &SlackInboundState {
        &self.inbound
    }

    pub fn data_dir(&self) -> &Path {
        self.inbound.data_dir()
    }
}

/// Build the Slack events webhook route with its own state applied.
pub fn router<S: GatewayState>(state: S) -> Router {
    router_with_state(SlackEventsState::new(state.data_dir()))
}

pub fn router_with_state(state: SlackEventsState) -> Router {
    Router::new()
        .route("/api/webhooks/slack/events", post(slack_events))
        .with_state(state)
}

fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "Internal server error"})),
    )
        .into_response()
}

fn per_anima_signing_secret(data_dir: &Path, anima_name: &str) -> Option<String> {
    let key = format!("SLACK_SIGNING_SECRET__{anima_name}");
    if let Ok(Some(value)) = vault_get(data_dir, "shared", &key)
        && !value.is_empty()
    {
        return Some(value);
    }
    let credentials_file = data_dir.join("shared").join("credentials.json");
    if let Ok(text) = std::fs::read_to_string(&credentials_file)
        && !text.trim().is_empty()
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text)
        && let Some(Value::String(value)) = map.get(&key)
        && !value.is_empty()
    {
        return Some(value.clone());
    }
    None
}

fn verify_slack_signature(
    body: &[u8],
    timestamp: &str,
    signature: &str,
    secret: &str,
    now_secs: f64,
) -> bool {
    let Ok(parsed_timestamp) = timestamp.trim().parse::<i64>() else {
        return false;
    };
    if (now_secs - parsed_timestamp as f64).abs() > 300.0 {
        return false;
    }
    let Ok(body_text) = std::str::from_utf8(body) else {
        return false;
    };
    let message = format!("v0:{timestamp}:{body_text}");
    let expected = format!("v0={}", hmac_sha256_hex(secret, message.as_bytes()));
    constant_time_eq(expected.as_bytes(), signature.as_bytes())
}

async fn slack_events(
    State(state): State<SlackEventsState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return internal_error(),
    };
    let Some(data_obj) = data.as_object() else {
        return internal_error();
    };
    if data_obj.get("type").and_then(Value::as_str) == Some("url_verification") {
        let challenge = data_obj
            .get("challenge")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        return Json(json!({"challenge": challenge})).into_response();
    }

    let signature = header_value(&headers, "X-Slack-Signature");
    let timestamp = header_value(&headers, "X-Slack-Request-Timestamp");
    let config = match load_config(Some(state.data_dir())) {
        Ok(config) => config,
        Err(_) => return internal_error(),
    };
    let slack_config = &config.external_messaging.slack;
    let api_app_id = data_obj
        .get("api_app_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let anima_from_app = if api_app_id.is_empty() {
        None
    } else {
        slack_config
            .app_id_mapping
            .get(api_app_id)
            .filter(|name| !name.is_empty())
            .cloned()
    };

    let signing_secret = if let Some(anima_name) = anima_from_app.as_deref() {
        per_anima_signing_secret(state.data_dir(), anima_name).or_else(|| {
            get_credential(
                state.data_dir(),
                &state.env,
                "slack_signing",
                "slack_webhook",
                "SLACK_SIGNING_SECRET",
            )
        })
    } else {
        get_credential(
            state.data_dir(),
            &state.env,
            "slack_signing",
            "slack_webhook",
            "SLACK_SIGNING_SECRET",
        )
    };
    let Some(signing_secret) = signing_secret else {
        return super::json_error(StatusCode::BAD_REQUEST, "Invalid signature");
    };
    if !verify_slack_signature(
        &body,
        timestamp,
        signature,
        &signing_secret,
        (state.now_secs)(),
    ) {
        return super::json_error(StatusCode::BAD_REQUEST, "Invalid signature");
    }

    if !slack_config.enabled {
        return super::ok_json();
    }

    let event_value = match data_obj.get("event") {
        None => None,
        Some(value @ Value::Object(_)) => Some(value),
        Some(_) => return internal_error(),
    };
    let should_dispatch = event_value
        .and_then(Value::as_object)
        .map(|event| {
            event.get("type").and_then(Value::as_str) == Some("message")
                && !event.contains_key("subtype")
        })
        .unwrap_or(false);
    if should_dispatch {
        let cache_key = anima_from_app
            .clone()
            .unwrap_or_else(|| "__shared__".to_string());
        let token = if let Some(anima_name) = anima_from_app.as_deref() {
            let per_anima = per_anima_bot_token(state.data_dir(), anima_name);
            if per_anima.is_empty() {
                shared_bot_token(state.data_dir())
            } else {
                per_anima
            }
        } else {
            shared_bot_token(state.data_dir())
        };
        let mut bot_user_id = state
            .inbound
            .bot_user_ids()
            .get(&cache_key)
            .cloned()
            .unwrap_or_default();
        if bot_user_id.is_empty() && !api_app_id.is_empty() {
            let client = SlackClient::new(&state.inbound, &token);
            let resolved = client.auth_test().await;
            if !resolved.is_empty() {
                bot_user_id = resolved.clone();
                state.inbound.register_bot_user(cache_key.clone(), resolved);
            }
        }
        let app = AppIdentity {
            name: cache_key,
            app_id: api_app_id.to_string(),
            bot_user_id,
            token,
        };
        let event = event_value.expect("dispatch requires event object");
        if handle_event(&state.inbound, &app, event).await.is_err() {
            return internal_error();
        }
    }
    super::ok_json()
}
