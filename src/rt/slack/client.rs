//! Async Slack Web API client for SL1, with injectable base URL.

use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value, json};
use std::path::Path;

use crate::rt::comms::external as ext;
use crate::rt::config::{Config, load_config};

use super::inbound::SlackInboundState;

const DEFAULT_SLACK_BASE_URL: &str = "https://slack.com";

pub(crate) fn resolve_shared_bot_token(state: &SlackInboundState, config: &Config) -> String {
    ext::resolve_slack_shared_token(state.data_dir(), config).unwrap_or_default()
}

pub(crate) fn resolve_per_anima_bot_token(state: &SlackInboundState, anima_name: &str) -> String {
    ext::resolve_slack_per_anima_token(state.data_dir(), anima_name).unwrap_or_default()
}

/// Resolve the configured base URL: state override, then environment, then Slack.
pub(crate) fn slack_base_url(state: &SlackInboundState) -> String {
    let raw = state
        .slack_base_url()
        .map(str::to_string)
        .or_else(|| {
            std::env::var("ANIMAWORKS_SLACK_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| DEFAULT_SLACK_BASE_URL.to_string());
    raw.trim().trim_end_matches('/').to_string()
}

/// Token resolution used by SL2 for auth.test/discovery.
pub fn shared_bot_token(data_dir: &Path) -> String {
    let config = load_config(Some(data_dir)).unwrap_or_default();
    ext::resolve_slack_shared_token(data_dir, &config).unwrap_or_default()
}

/// Token resolution used by SL2 for per-Anima app discovery.
pub fn per_anima_bot_token(data_dir: &Path, anima_name: &str) -> String {
    ext::resolve_slack_per_anima_token(data_dir, anima_name).unwrap_or_default()
}

#[derive(Clone)]
pub struct SlackClient {
    state: SlackInboundState,
    token: String,
    base_url: String,
}

impl SlackClient {
    pub fn new(state: &SlackInboundState, token: &str) -> Self {
        Self {
            state: state.clone(),
            token: token.to_string(),
            base_url: slack_base_url(state),
        }
    }

    async fn call(&self, method: &str, params: Map<String, Value>) -> Result<Value> {
        let url = format!("{}/api/{method}", self.base_url);
        let response = reqwest::Client::new()
            .post(&url)
            .bearer_auth(&self.token)
            .json(&Value::Object(params))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("read {url}"))?;
        if !status.is_success() {
            return Err(anyhow!("Slack API {method} HTTP {status}: {body}"));
        }
        let value: Value =
            serde_json::from_str(&body).with_context(|| format!("parse Slack API {method}"))?;
        Ok(value)
    }

    fn ensure_ok(method: &str, response: &Value) -> Result<()> {
        if response.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(anyhow!(
                "Slack {method} error: {}",
                response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            ));
        }
        Ok(())
    }

    /// Full `auth.test` response (raises when Slack returns `ok: false`).
    pub(crate) async fn auth_test_response(&self) -> Result<Value> {
        let response = self.call("auth.test", Map::new()).await?;
        Self::ensure_ok("auth.test", &response)?;
        Ok(response)
    }

    pub async fn chat_post_message(&self, channel: &str, text: &str) -> Result<Value> {
        let mut params = Map::new();
        params.insert("channel".into(), json!(channel));
        params.insert("text".into(), json!(text));
        let response = self.call("chat.postMessage", params).await?;
        Self::ensure_ok("chat.postMessage", &response)?;
        Ok(response)
    }

    pub async fn chat_update(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: Value,
    ) -> Result<Value> {
        let mut params = Map::new();
        params.insert("channel".into(), json!(channel));
        params.insert("ts".into(), json!(ts));
        params.insert("text".into(), json!(text));
        params.insert("blocks".into(), blocks);
        let response = self.call("chat.update", params).await?;
        Self::ensure_ok("chat.update", &response)?;
        Ok(response)
    }

    pub async fn chat_post_ephemeral(
        &self,
        channel: &str,
        user: &str,
        text: &str,
    ) -> Result<Value> {
        let mut params = Map::new();
        params.insert("channel".into(), json!(channel));
        params.insert("user".into(), json!(user));
        params.insert("text".into(), json!(text));
        let response = self.call("chat.postEphemeral", params).await?;
        Self::ensure_ok("chat.postEphemeral", &response)?;
        Ok(response)
    }

    pub async fn views_open(&self, trigger_id: &str, view: Value) -> Result<Value> {
        let mut params = Map::new();
        params.insert("trigger_id".into(), json!(trigger_id));
        params.insert("view".into(), view);
        let response = self.call("views.open", params).await?;
        Self::ensure_ok("views.open", &response)?;
        Ok(response)
    }

    /// v1 `SlackClient.auth_test`: returns the bot `user_id` or `""`.
    pub async fn auth_test(&self) -> String {
        let response = match self.call("auth.test", Map::new()).await {
            Ok(value) => value,
            Err(_) => return String::new(),
        };
        if response.get("ok").and_then(Value::as_bool) == Some(false) {
            return String::new();
        }
        response
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    /// v1 `SlackClient.thread_replies` with cursor pagination.
    /// SL1 plan specifies `limit=10` on `conversations.replies`.
    pub async fn thread_replies(&self, channel_id: &str, ts: &str) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = Map::new();
            params.insert("channel".into(), json!(channel_id));
            params.insert("ts".into(), json!(ts));
            params.insert("limit".into(), json!(10));
            if let Some(cursor_value) = cursor.as_deref() {
                params.insert("cursor".into(), json!(cursor_value));
            }
            let response = self.call("conversations.replies", params).await?;
            if response.get("ok").and_then(Value::as_bool) == Some(false) {
                return Err(anyhow!(
                    "Slack conversations.replies error: {}",
                    response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                ));
            }
            if let Some(messages) = response.get("messages").and_then(Value::as_array) {
                all.extend(messages.iter().cloned());
            }
            let next_cursor = response
                .get("response_metadata")
                .and_then(|m| m.get("next_cursor"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if next_cursor.is_empty() {
                break;
            }
            cursor = Some(next_cursor.to_string());
        }
        Ok(all)
    }

    /// v1 `_resolve_channel_name` conversations.info lookup. Errors return `None`.
    pub async fn channel_name(&self, channel_id: &str) -> Option<String> {
        let mut params = Map::new();
        params.insert("channel".into(), json!(channel_id));
        let response = self.call("conversations.info", params).await.ok()?;
        if response.get("ok").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let name = response
            .get("channel")
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        Some(name.to_string())
    }

    /// v1 `SlackClient.resolve_user_name`; any API error falls back to the uid.
    pub async fn resolve_user_name(&self, user_id: &str) -> String {
        let mut params = Map::new();
        params.insert("user".into(), json!(user_id));
        let response = match self.call("users.info", params).await {
            Ok(value) => value,
            Err(_) => return user_id.to_string(),
        };
        if response.get("ok").and_then(Value::as_bool) == Some(false) {
            return user_id.to_string();
        }
        let user = response.get("user").cloned().unwrap_or_else(|| json!({}));
        let display = user
            .get("profile")
            .and_then(|p| p.get("display_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !display.is_empty() {
            return display.to_string();
        }
        let real_name = user.get("real_name").and_then(Value::as_str).unwrap_or("");
        if !real_name.is_empty() {
            return real_name.to_string();
        }
        user.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}
