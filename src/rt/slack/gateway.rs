//! Slack Socket Mode gateway manager (v1 `server/gateways/slack_socket.py`).
//!
//! Owns the shared app connection plus per-Anima connections discovered from
//! `SLACK_BOT_TOKEN__<anima>` credentials. `start`, `reload`, `stop`,
//! `health_check` and `is_connected` mirror the v1 result shapes.

use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::rt::comms::external as ext;
use crate::rt::config::{Config, load_config};

use super::client::SlackClient;
use super::inbound::{AppIdentity, SlackInboundState};
use super::socket::SocketModeClient;

const SHARED_NAME: &str = "__shared__";

struct HandlerEntry {
    bot_token: String,
    bot_user_id: String,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Manager API used by the server: `start()`, `reload()`, `stop()`,
/// `health_check()` and `is_connected()`.
pub struct SlackGatewayManager {
    state: SlackInboundState,
    env: BTreeMap<String, String>,
    handlers: Mutex<IndexMap<String, HandlerEntry>>,
    reconnect_initial: Duration,
    reconnect_max: Duration,
    connect_timeout: Duration,
}

impl SlackGatewayManager {
    /// Create a manager reading the current process environment.
    pub fn new(state: SlackInboundState) -> Self {
        Self::with_env(state, std::env::vars().collect())
    }

    /// Create a manager with an explicit environment snapshot (tests).
    pub fn with_env(state: SlackInboundState, env: BTreeMap<String, String>) -> Self {
        Self {
            state,
            env,
            handlers: Mutex::new(IndexMap::new()),
            reconnect_initial: Duration::from_millis(200),
            reconnect_max: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(10),
        }
    }

    pub fn with_reconnect(mut self, initial: Duration, max: Duration) -> Self {
        self.reconnect_initial = initial;
        self.reconnect_max = max;
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn state(&self) -> &SlackInboundState {
        &self.state
    }

    fn locked_handlers(&self) -> std::sync::MutexGuard<'_, IndexMap<String, HandlerEntry>> {
        self.handlers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// v1 `load_config().enclave.enabled` (server/app.py:535); an unreadable config
    /// already fails `start` before this check, so no gateway starts (fail closed).
    fn enclave_enabled(config: &Config) -> bool {
        config.enclave.enabled
    }

    fn spawn_client(
        &self,
        app: AppIdentity,
        bot_token: String,
        bot_user_id: String,
        app_token: String,
    ) -> (HandlerEntry, oneshot::Receiver<()>) {
        let client = SocketModeClient::new(self.state.clone(), app, app_token)
            .with_reconnect(self.reconnect_initial, self.reconnect_max);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = client.run_with_ready(shutdown_rx, Some(ready_tx)).await;
        });
        (
            HandlerEntry {
                bot_token,
                bot_user_id,
                shutdown,
                task,
            },
            ready_rx,
        )
    }

    async fn wait_ready(
        &self,
        entry: HandlerEntry,
        ready: oneshot::Receiver<()>,
    ) -> Option<HandlerEntry> {
        match tokio::time::timeout(self.connect_timeout, ready).await {
            Ok(Ok(())) => Some(entry),
            _ => {
                entry.task.abort();
                None
            }
        }
    }

    async fn auth_test_uid(&self, token: &str) -> String {
        SlackClient::new(&self.state, token).auth_test().await
    }

    /// Start the manager if config enables Socket Mode (and enclave is off).
    pub async fn start(&self) -> Result<()> {
        if self.is_connected() {
            return Ok(());
        }
        let config = load_config(Some(self.state.data_dir()))?;
        let slack = &config.external_messaging.slack;
        if Self::enclave_enabled(&config) || !slack.enabled || slack.mode != "socket" {
            return Ok(());
        }

        let mut pending = Vec::new();
        let discovered = ext::discover_slack_per_anima_bots(self.state.data_dir(), &self.env);
        for name in discovered {
            let Some(bot_token) = ext::resolve_slack_per_anima_credential_with_env(
                self.state.data_dir(),
                "SLACK_BOT_TOKEN",
                &name,
                &self.env,
            ) else {
                continue;
            };
            let Some(app_token) = ext::resolve_slack_per_anima_credential_with_env(
                self.state.data_dir(),
                "SLACK_APP_TOKEN",
                &name,
                &self.env,
            ) else {
                continue;
            };
            let uid = self.auth_test_uid(&bot_token).await;
            self.state.register_bot_user(&name, &uid);
            let app = AppIdentity {
                name: name.clone(),
                app_id: String::new(),
                bot_user_id: uid.clone(),
                token: bot_token.clone(),
            };
            let (entry, ready) = self.spawn_client(app, bot_token, uid, app_token);
            pending.push((name, entry, ready));
        }

        let shared_bot =
            ext::resolve_slack_shared_token_with_env(self.state.data_dir(), &config, &self.env);
        let shared_app =
            ext::resolve_slack_app_token_with_env(self.state.data_dir(), &config, &self.env);
        if let (Some(bot_token), Some(app_token)) = (shared_bot, shared_app) {
            let uid = self.auth_test_uid(&bot_token).await;
            self.state.register_bot_user(SHARED_NAME, &uid);
            let app = AppIdentity {
                name: SHARED_NAME.to_string(),
                app_id: String::new(),
                bot_user_id: uid.clone(),
                token: bot_token.clone(),
            };
            let (entry, ready) = self.spawn_client(app, bot_token, uid, app_token);
            pending.push((SHARED_NAME.to_string(), entry, ready));
        }

        if pending.is_empty() {
            return Err(anyhow!(
                "Slack Socket Mode has no active handlers (missing bot/app credentials)"
            ));
        }

        let mut connected: Vec<(String, HandlerEntry)> = Vec::new();
        let mut pending = pending.into_iter();
        while let Some((name, entry, ready)) = pending.next() {
            if let Some(entry) = self.wait_ready(entry, ready).await {
                connected.push((name, entry));
            } else {
                self.state.remove_bot_user(&name);
                for (name, entry) in connected {
                    self.state.remove_bot_user(&name);
                    let _ = entry.shutdown.send(true);
                    entry.task.abort();
                }
                for (name, entry, _ready) in pending {
                    self.state.remove_bot_user(&name);
                    let _ = entry.shutdown.send(true);
                    entry.task.abort();
                }
                return Err(anyhow!("Slack Socket Mode connection failed"));
            }
        }

        let mut handlers = self.locked_handlers();
        for (name, entry) in connected {
            handlers.insert(name, entry);
        }
        Ok(())
    }

    async fn add_per_anima_handler(&self, name: &str, config: &Config) -> bool {
        let Some(bot_token) = ext::resolve_slack_per_anima_credential_with_env(
            self.state.data_dir(),
            "SLACK_BOT_TOKEN",
            name,
            &self.env,
        ) else {
            return false;
        };
        let Some(app_token) = ext::resolve_slack_per_anima_credential_with_env(
            self.state.data_dir(),
            "SLACK_APP_TOKEN",
            name,
            &self.env,
        ) else {
            return false;
        };
        let _ = config;
        let uid = self.auth_test_uid(&bot_token).await;
        self.state.register_bot_user(name, &uid);
        let app = AppIdentity {
            name: name.to_string(),
            app_id: String::new(),
            bot_user_id: uid.clone(),
            token: bot_token.clone(),
        };
        let (entry, ready) = self.spawn_client(app, bot_token, uid, app_token);
        let Some(entry) = self.wait_ready(entry, ready).await else {
            self.state.remove_bot_user(name);
            return false;
        };
        let mut handlers = self.locked_handlers();
        if handlers.contains_key(name) {
            drop(handlers);
            let entry = entry;
            let _ = entry.shutdown.send(true);
            entry.task.abort();
            return true;
        }
        handlers.insert(name.to_string(), entry);
        true
    }

    async fn remove_per_anima_handler(&self, name: &str) -> Result<()> {
        let entry = self.locked_handlers().shift_remove(name);
        self.state.remove_bot_user(name);
        if let Some(entry) = entry {
            let HandlerEntry {
                shutdown, mut task, ..
            } = entry;
            let _ = shutdown.send(true);
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        Ok(())
    }

    /// v1 `reload`: add newly discovered per-Anima handlers, remove deleted ones.
    pub async fn reload(&self) -> Result<Value> {
        let config = load_config(Some(self.state.data_dir()))?;
        let slack = &config.external_messaging.slack;
        if !slack.enabled || slack.mode != "socket" {
            if self.is_connected() {
                self.stop().await;
            }
            return Ok(json!({"status": "disabled"}));
        }

        let current: BTreeSet<String> = {
            let handlers = self.locked_handlers();
            handlers
                .keys()
                .filter(|name| name.as_str() != SHARED_NAME)
                .cloned()
                .collect()
        };
        let desired: BTreeSet<String> =
            ext::discover_slack_per_anima_bots(self.state.data_dir(), &self.env)
                .into_iter()
                .collect();
        let to_add: BTreeSet<String> = desired.difference(&current).cloned().collect();
        let to_remove: BTreeSet<String> = current.difference(&desired).cloned().collect();

        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        for name in to_add {
            if self.add_per_anima_handler(&name, &config).await {
                added.push(Value::String(name));
            }
        }
        for name in to_remove {
            match self.remove_per_anima_handler(&name).await {
                Ok(()) => removed.push(Value::String(name)),
                Err(error) => errors.push(json!({"name": name, "error": error.to_string()})),
            }
        }
        let active_handlers = self.locked_handlers().len();
        let mut result = Map::new();
        result.insert("status".into(), Value::String("ok".into()));
        result.insert("added".into(), Value::Array(added));
        result.insert("removed".into(), Value::Array(removed));
        result.insert("active_handlers".into(), json!(active_handlers));
        if !errors.is_empty() {
            result.insert("errors".into(), Value::Array(errors));
        }
        Ok(Value::Object(result))
    }

    /// v1 `stop`: disconnect all handlers and clear bot registrations.
    pub async fn stop(&self) {
        let entries: Vec<(String, HandlerEntry)> = {
            let mut handlers = self.locked_handlers();
            handlers.drain(..).collect()
        };
        for (name, entry) in entries {
            self.state.remove_bot_user(&name);
            let HandlerEntry {
                shutdown, mut task, ..
            } = entry;
            let _ = shutdown.send(true);
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
    }

    /// v1 `health_check`: `auth.test` (10 s timeout) for each active app.
    pub async fn health_check(&self) -> Map<String, Value> {
        let snapshot: Vec<(String, String, String)> = {
            let handlers = self.locked_handlers();
            handlers
                .iter()
                .map(|(name, entry)| {
                    (
                        name.clone(),
                        entry.bot_token.clone(),
                        entry.bot_user_id.clone(),
                    )
                })
                .collect()
        };
        let mut snapshot = snapshot;
        snapshot.sort_by(|a, b| {
            (a.0 == SHARED_NAME, a.0.as_str()).cmp(&(b.0 == SHARED_NAME, b.0.as_str()))
        });
        let mut results = Map::new();
        for (name, bot_token, bot_user_id) in snapshot {
            let client = SlackClient::new(&self.state, &bot_token);
            let response =
                tokio::time::timeout(Duration::from_secs(10), client.auth_test_response()).await;
            let value = match response {
                Ok(Ok(response)) => {
                    let team = response
                        .get("team")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut map = Map::new();
                    map.insert("ok".into(), Value::Bool(true));
                    map.insert("bot_user_id".into(), Value::String(bot_user_id));
                    map.insert("team".into(), Value::String(team));
                    Value::Object(map)
                }
                Ok(Err(error)) => {
                    let mut map = Map::new();
                    map.insert("ok".into(), Value::Bool(false));
                    map.insert("error".into(), Value::String(error.to_string()));
                    Value::Object(map)
                }
                Err(_) => {
                    let mut map = Map::new();
                    map.insert("ok".into(), Value::Bool(false));
                    map.insert("error".into(), Value::String("auth.test timed out".into()));
                    Value::Object(map)
                }
            };
            results.insert(name, value);
        }
        results
    }

    /// v1 `is_connected`: true when at least one handler is active.
    pub fn is_connected(&self) -> bool {
        !self.locked_handlers().is_empty()
    }

    /// Active handler names in insertion order (diagnostics/tests).
    pub fn handler_names(&self) -> Vec<String> {
        self.locked_handlers().keys().cloned().collect()
    }
}
