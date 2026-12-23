//! Slack Socket Mode client (v1 `server/gateways/slack_socket.py` + slack_bolt).
//!
//! Connects with an app-level token via `apps.connections.open`, acknowledges
//! every envelope by `envelope_id` before handling it, dispatches events to
//! SL1's `handle_event` and interactive payloads to `slack::interactive`,
//! reconnects with backoff (immediately on `disconnect` refresh requests), and
//! shuts down cleanly through a watch channel.

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::rt::comms::interaction_store::InteractionRouter;

use super::client::slack_base_url;
use super::inbound::{AppIdentity, SlackInboundState, handle_event};

const DEFAULT_RECONNECT_INITIAL: Duration = Duration::from_millis(500);
const DEFAULT_RECONNECT_MAX: Duration = Duration::from_secs(30);

/// A Socket Mode connection for one Slack app (shared or per-Anima).
#[derive(Clone)]
pub struct SocketModeClient {
    state: SlackInboundState,
    app: AppIdentity,
    app_token: String,
    base_url: String,
    reconnect_initial: Duration,
    reconnect_max: Duration,
}

impl SocketModeClient {
    /// Create a client for one app. `app.token` should be the bot token used
    /// for Web API calls; `app_token` is the app-level Socket Mode token.
    pub fn new(state: SlackInboundState, app: AppIdentity, app_token: impl Into<String>) -> Self {
        let base_url = slack_base_url(&state);
        Self {
            state,
            app,
            app_token: app_token.into(),
            base_url,
            reconnect_initial: DEFAULT_RECONNECT_INITIAL,
            reconnect_max: DEFAULT_RECONNECT_MAX,
        }
    }

    /// Override the Slack base URL (normally `ANIMAWORKS_SLACK_BASE_URL`).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim().trim_end_matches('/').to_string();
        self
    }

    /// Configure reconnect backoff bounds.
    pub fn with_reconnect(mut self, initial: Duration, max: Duration) -> Self {
        self.reconnect_initial = initial;
        self.reconnect_max = max.max(initial);
        self
    }

    pub fn app(&self) -> &AppIdentity {
        &self.app
    }

    /// Request a fresh WebSocket URL from `apps.connections.open`.
    pub async fn connections_open_url(&self) -> Result<String> {
        let url = format!("{}/api/apps.connections.open", self.base_url);
        let response = reqwest::Client::new()
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .bearer_auth(&self.app_token)
            .body("")
            .send()
            .await
            .with_context(|| format!("Slack apps.connections.open request failed: {url}"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!(
                "apps.connections.open HTTP {status}: {}",
                text.trim()
            ));
        }
        let value: Value = serde_json::from_str(&text)
            .with_context(|| format!("invalid apps.connections.open response: {text}"))?;
        if value.get("ok").and_then(Value::as_bool) == Some(false) {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            return Err(anyhow!("apps.connections.open failed: {error}"));
        }
        value
            .get("url")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow!("apps.connections.open response has no url"))
    }

    /// Run until the watch channel sends `true` (or is dropped).
    pub async fn run(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.run_with_ready(shutdown, None).await
    }

    /// Like [`run`], optionally signalling once the first WebSocket is open.
    pub async fn run_with_ready(
        &self,
        mut shutdown: watch::Receiver<bool>,
        mut ready: Option<oneshot::Sender<()>>,
    ) -> Result<()> {
        let mut attempt: u32 = 0;
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let url = tokio::select! {
                _ = shutdown.changed() => return Ok(()),
                res = self.connections_open_url() => match res {
                    Ok(url) => url,
                    Err(_) => {
                        if wait_for_shutdown(&mut shutdown, self.backoff(attempt)).await {
                            return Ok(());
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                }
            };
            let ws = tokio::select! {
                _ = shutdown.changed() => return Ok(()),
                res = connect_async(url.as_str()) => match res {
                    Ok((ws, _)) => ws,
                    Err(_) => {
                        if wait_for_shutdown(&mut shutdown, self.backoff(attempt)).await {
                            return Ok(());
                        }
                        attempt = attempt.saturating_add(1);
                        continue;
                    }
                }
            };
            let mut ws = ws;
            attempt = 0;
            if let Some(sender) = ready.take() {
                let _ = sender.send(());
            }

            let outcome = self.run_connected(&mut ws, &mut shutdown).await;
            if *shutdown.borrow() {
                let _ = ws.close(None).await;
                return Ok(());
            }
            match outcome {
                ConnectedOutcome::Shutdown => {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                ConnectedOutcome::RefreshRequested => {
                    // Reconnect early without waiting for the next backoff.
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                ConnectedOutcome::Closed => {
                    if wait_for_shutdown(&mut shutdown, self.backoff(attempt)).await {
                        return Ok(());
                    }
                    attempt = attempt.saturating_add(1);
                }
            }
        }
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.min(16);
        let millis = self
            .reconnect_initial
            .as_millis()
            .saturating_mul(1u128 << shift);
        let capped = millis.min(self.reconnect_max.as_millis());
        Duration::from_millis(capped as u64)
    }

    async fn run_connected(
        &self,
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        shutdown: &mut watch::Receiver<bool>,
    ) -> ConnectedOutcome {
        loop {
            let message = tokio::select! {
                biased;
                _ = shutdown.changed() => return ConnectedOutcome::Shutdown,
                message = ws.next() => message,
            };
            let Some(message) = message else {
                return ConnectedOutcome::Closed;
            };
            let message = match message {
                Ok(message) => message,
                Err(_) => return ConnectedOutcome::Closed,
            };
            match message {
                Message::Text(text) => match self.handle_envelope_text(ws, text.as_str()).await {
                    Ok(EnvelopeAction::Continue) => {}
                    Ok(EnvelopeAction::RefreshRequested) => {
                        return ConnectedOutcome::RefreshRequested;
                    }
                    Ok(EnvelopeAction::Closed) => return ConnectedOutcome::Closed,
                    Err(_) => return ConnectedOutcome::Closed,
                },
                Message::Ping(payload) => {
                    if ws.send(Message::Pong(payload)).await.is_err() {
                        return ConnectedOutcome::Closed;
                    }
                }
                Message::Close(_) => return ConnectedOutcome::Closed,
                _ => {}
            }
        }
    }

    async fn handle_envelope_text(
        &self,
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        text: &str,
    ) -> Result<EnvelopeAction> {
        let envelope: Value = serde_json::from_str(text)?;
        let envelope_type = envelope
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let envelope_id = envelope
            .get("envelope_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);

        // Ack before handling, matching slack_bolt's AsyncSocketModeHandler.
        if let Some(envelope_id) = envelope_id {
            let ack = serde_json::json!({"envelope_id": envelope_id});
            ws.send(Message::Text(ack.to_string().into()))
                .await
                .map_err(|error| anyhow!("socket ack failed: {error}"))?;
        }

        match envelope_type.as_str() {
            "hello" => Ok(EnvelopeAction::Continue),
            "events_api" => {
                let event_payload = normalized_events_payload(&envelope);
                let _ = handle_event(&self.state, &self.app, &event_payload).await;
                Ok(EnvelopeAction::Continue)
            }
            "interactive" => {
                let payload = match envelope.get("payload") {
                    Some(Value::String(raw)) => serde_json::from_str(raw).unwrap_or(Value::Null),
                    Some(value) => value.clone(),
                    None => Value::Null,
                };
                if !payload.is_null() {
                    let router = InteractionRouter::from_state(&self.state);
                    let _ = super::interactive::handle_interactive_payload(
                        &self.state,
                        &router,
                        &self.app.token,
                        &payload,
                    )
                    .await;
                }
                Ok(EnvelopeAction::Continue)
            }
            "disconnect" => {
                let reason = envelope
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if reason == "refresh_requested" {
                    Ok(EnvelopeAction::RefreshRequested)
                } else {
                    Ok(EnvelopeAction::Closed)
                }
            }
            _ => Ok(EnvelopeAction::Continue),
        }
    }
}

/// Slack's real `events_api` envelope nests the event callback body under
/// `payload`, while `handle_event` also accepts the simplified top-level form.
fn normalized_events_payload(envelope: &Value) -> Value {
    let inner = match envelope.get("payload") {
        Some(Value::Object(map)) => Some(Value::Object(map.clone())),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
        _ => None,
    };
    if let Some(mut inner) = inner {
        if let Some(map) = inner.as_object_mut() {
            map.insert("type".into(), Value::String("events_api".into()));
        }
        return inner;
    }
    envelope.clone()
}

enum ConnectedOutcome {
    Shutdown,
    RefreshRequested,
    Closed,
}

enum EnvelopeAction {
    Continue,
    RefreshRequested,
    Closed,
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    if delay.is_zero() {
        return *shutdown.borrow();
    }
    tokio::select! {
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
    }
}
