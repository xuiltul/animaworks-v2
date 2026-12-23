//! C1b: auth settings routes (`server/routes/config_routes.py` 247-380).
use super::*;
use crate::rt::comms::external::{ExternalEndpoints, get_credential};
use crate::rt::config::{Config, CredentialConfig, load_config, update_config_at};
use crate::rt::engine::Mode;
use crate::rt::internal_api::validation;
use crate::rt::runtime::fallback::cli_path_for_mode_with_env;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Server environment and injectable collaborators for the C1b routes.
pub(crate) type DiscordFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Discord REST transport used by `GET /api/discord/channels` (injectable in tests).
pub(crate) trait DiscordTransport: Send + Sync {
    fn get_guild_channels<'a>(
        &'a self,
        token: &'a str,
        guild_id: &'a str,
    ) -> DiscordFuture<'a, Result<Vec<Value>, String>>;
    fn close(&self);
}

/// v1 `app.state.supervisor` + `app.state.stream_registry` for `/api/system/reload`.
pub(crate) trait SystemReloadBackend: Send + Sync {
    fn names(&self) -> Vec<String>;
    fn add_name(&self, name: &str);
    fn remove_name(&self, name: &str);
    fn busy_state<'a>(&'a self, name: &'a str) -> DiscordFuture<'a, Value>;
    fn start_anima<'a>(&'a self, name: &'a str) -> DiscordFuture<'a, Result<(), String>>;
    fn stop_anima<'a>(&'a self, name: &'a str) -> DiscordFuture<'a, Result<(), String>>;
    fn restart_anima<'a>(&'a self, name: &'a str) -> DiscordFuture<'a, Result<(), String>>;
    fn reconcile<'a>(&'a self) -> DiscordFuture<'a, Result<Value, String>>;
}

/// v1 `app.state.reload_manager`.
pub(crate) trait ReloadManager: Send + Sync {
    fn reload_all<'a>(&'a self) -> DiscordFuture<'a, Value>;
    fn reload_slack<'a>(&'a self) -> DiscordFuture<'a, Value>;
    fn reload_credentials<'a>(&'a self) -> DiscordFuture<'a, Value>;
}

/// A gateway manager with v1 `async def reload()` (Discord/GitHub gateways).
pub(crate) trait SyncReloader: Send + Sync {
    fn reload(&self) -> Result<(), String>;
}

#[derive(Clone, Default)]
pub(crate) struct ReloadHooks {
    pub(crate) manager: Option<Arc<dyn ReloadManager>>,
    pub(crate) system: Option<Arc<dyn SystemReloadBackend>>,
    pub(crate) discord_gateway: Option<Arc<dyn SyncReloader>>,
    pub(crate) github_gateway: Option<Arc<dyn SyncReloader>>,
}

struct HttpDiscordTransport {
    base: String,
}

impl DiscordTransport for HttpDiscordTransport {
    fn get_guild_channels<'a>(
        &'a self,
        token: &'a str,
        guild_id: &'a str,
    ) -> DiscordFuture<'a, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let url = format!(
                "{}/api/v10/guilds/{guild_id}/channels",
                self.base.trim_end_matches('/')
            );
            // v1 `DiscordClient` uses `httpx.Client(timeout=_DEFAULT_TIMEOUT)` (30 s).
            let response = reqwest::Client::new()
                .get(&url)
                .header("Authorization", format!("Bot {token}"))
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        format!("Request timeout: {e}")
                    } else {
                        format!("Connection failed: {e}")
                    }
                })?;
            let status = response.status().as_u16();
            let body = response.text().await.map_err(|e| e.to_string())?;
            if !(200..300).contains(&status) {
                let message = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| body.clone());
                return Err(format!("Discord API error {status}: {message}"));
            }
            let parsed: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
            Ok(parsed.as_array().cloned().unwrap_or_default())
        })
    }

    fn close(&self) {}
}

#[derive(Clone, Default)]
pub(crate) struct C1bState {
    env: Arc<Mutex<BTreeMap<String, String>>>,
    discord: Arc<Mutex<Option<Arc<dyn DiscordTransport>>>>,
    reload: Arc<Mutex<ReloadHooks>>,
}

impl C1bState {
    pub(crate) fn from_env(env: BTreeMap<String, String>) -> Self {
        Self {
            env: Arc::new(Mutex::new(env)),
            discord: Arc::new(Mutex::new(None)),
            reload: Arc::new(Mutex::new(ReloadHooks::default())),
        }
    }

    pub(crate) fn set_reload_hooks(&self, hooks: ReloadHooks) {
        *self.reload.lock().unwrap_or_else(|e| e.into_inner()) = hooks;
    }

    fn reload_hooks(&self) -> ReloadHooks {
        self.reload
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_env(&self, env: BTreeMap<String, String>) {
        *self.env.lock().unwrap_or_else(|e| e.into_inner()) = env;
    }

    pub(crate) fn env(&self) -> BTreeMap<String, String> {
        self.env.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[cfg(test)]
    pub(crate) fn set_discord_transport(&self, transport: Option<Arc<dyn DiscordTransport>>) {
        *self.discord.lock().unwrap_or_else(|e| e.into_inner()) = transport;
    }

    fn discord_transport(&self, env: &BTreeMap<String, String>) -> Arc<dyn DiscordTransport> {
        let injected = self
            .discord
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        injected.unwrap_or_else(|| {
            Arc::new(HttpDiscordTransport {
                base: ExternalEndpoints::from_env(env).discord_base,
            })
        })
    }
}

fn detail(code: StatusCode, text: impl Into<String>) -> Response {
    (code, Json(json!({"detail": text.into()}))).into_response()
}

fn unhandled() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Internal Server Error",
    )
        .into_response()
}

fn bool_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn env_nonempty_in(env: &BTreeMap<String, String>, name: &str) -> Option<String> {
    env.get(name).filter(|v| !v.is_empty()).cloned()
}

/// Run a CLI probe with the server env snapshot only (never the process env).
fn run_probe(
    exe: &Path,
    args: &[&str],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Option<(bool, String)> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    cmd.env_clear();
    for (key, value) in env {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().ok()?;
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                return Some((output.status.success(), text));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn claude_available(env: &BTreeMap<String, String>) -> bool {
    let Some(exe) = cli_path_for_mode_with_env(Mode::S, &|name| env_nonempty_in(env, name)) else {
        return false;
    };
    run_probe(&exe, &["--version"], env, Duration::from_secs(10)).is_some_and(|(ok, _)| ok)
}

fn codex_executable(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let exe = cli_path_for_mode_with_env(Mode::C, &|name| env_nonempty_in(env, name))?;
    run_probe(&exe, &["--help"], env, Duration::from_secs(5))
        .is_some_and(|(ok, _)| ok)
        .then_some(exe)
}

fn codex_auth_path(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let home = env
        .get("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env.get("USERPROFILE").filter(|v| !v.is_empty()))?;
    Some(PathBuf::from(home).join(".codex").join("auth.json"))
}

fn codex_auth_file_valid(env: &BTreeMap<String, String>) -> bool {
    let Some(path) = codex_auth_path(env) else {
        return false;
    };
    if !path.is_file() {
        return false;
    }
    match std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    {
        Some(value) => bool_truthy(&value),
        None => false,
    }
}

fn codex_login_available(exe: Option<&Path>, env: &BTreeMap<String, String>) -> bool {
    if codex_auth_file_valid(env) {
        return true;
    }
    let Some(exe) = exe else {
        return false;
    };
    run_probe(exe, &["login", "status"], env, Duration::from_secs(10))
        .is_some_and(|(ok, text)| ok && text.contains("Logged in"))
}

fn load_or_config(root: &Path) -> Option<Config> {
    load_config(Some(root)).ok()
}

/// Run [`serialize_auth`] off the async workers: it waits on CLI probes for up to 25 s.
async fn serialize_auth_blocking(
    root: PathBuf,
    env: BTreeMap<String, String>,
    provider: &'static str,
) -> Option<Value> {
    tokio::task::spawn_blocking(move || serialize_auth(&root, &env, provider))
        .await
        .ok()
        .flatten()
}

fn serialize_auth(root: &Path, env: &BTreeMap<String, String>, provider: &str) -> Option<Value> {
    let config = load_or_config(root)?;
    let credential = config.credentials.get(provider);
    let auth_mode = credential
        .map(|c| c.r#type.as_str())
        .filter(|t| !t.is_empty())
        .unwrap_or("api_key")
        .to_string();
    let config_present = config.credentials.contains_key(provider);
    let config_api_key_configured = credential.is_some_and(|c| !c.api_key.is_empty());
    let env_key = if provider == "openai" {
        "OPENAI_API_KEY"
    } else {
        "ANTHROPIC_API_KEY"
    };
    let env_api_key_configured = env.get(env_key).is_some_and(|value| !value.is_empty());
    let mut out = Map::new();
    out.insert("auth_mode".into(), Value::String(auth_mode.clone()));
    out.insert("config_present".into(), Value::Bool(config_present));
    out.insert(
        "config_api_key_configured".into(),
        Value::Bool(config_api_key_configured),
    );
    out.insert(
        "env_api_key_configured".into(),
        Value::Bool(env_api_key_configured),
    );
    if provider == "openai" {
        let exe = codex_executable(env);
        let codex_cli_available = exe.is_some();
        let codex_login_available = codex_login_available(exe.as_deref(), env);
        out.insert(
            "codex_cli_available".into(),
            Value::Bool(codex_cli_available),
        );
        out.insert(
            "codex_login_available".into(),
            Value::Bool(codex_login_available),
        );
        let configured = if auth_mode == "codex_login" {
            codex_login_available
        } else if auth_mode == "api_key" {
            config_api_key_configured || env_api_key_configured
        } else {
            false
        };
        out.insert("configured".into(), Value::Bool(configured));
    } else {
        let claude_code_available = claude_available(env);
        out.insert(
            "claude_code_available".into(),
            Value::Bool(claude_code_available),
        );
        let configured = if auth_mode == "claude_code_login" {
            claude_code_available
        } else if auth_mode == "api_key" {
            config_api_key_configured || env_api_key_configured
        } else {
            false
        };
        out.insert("configured".into(), Value::Bool(configured));
    }
    Some(Value::Object(out))
}

fn provider_config(provider: &str) -> &'static str {
    if provider == "openai" {
        "openai"
    } else {
        "anthropic"
    }
}

pub(crate) async fn get_anthropic_auth(State(a): State<Shared>) -> Response {
    let env = a.c1b.env();
    match serialize_auth_blocking(a.root.clone(), env, "anthropic").await {
        Some(value) => Json(value).into_response(),
        None => unhandled(),
    }
}

pub(crate) async fn get_openai_auth(State(a): State<Shared>) -> Response {
    let env = a.c1b.env();
    match serialize_auth_blocking(a.root.clone(), env, "openai").await {
        Some(value) => Json(value).into_response(),
        None => unhandled(),
    }
}

async fn update_auth(State(a): State<Shared>, req: Request, provider: &'static str) -> Response {
    let map = match validation::parse_model_request(req, validation::validate_auth_update_request)
        .await
    {
        Ok(map) => map,
        Err(err) => return err.into_response(),
    };
    let env = a.c1b.env();
    let raw_mode = map
        .get("auth_mode")
        .and_then(Value::as_str)
        .unwrap_or("api_key");
    let auth_mode = raw_mode.trim();
    let raw_key = map.get("api_key").and_then(Value::as_str).unwrap_or("");
    let api_key = raw_key.trim();

    if provider == "anthropic" {
        if auth_mode != "api_key" && auth_mode != "claude_code_login" {
            return detail(
                StatusCode::BAD_REQUEST,
                "Invalid auth mode. Must be 'api_key' or 'claude_code_login'.",
            );
        }
        if auth_mode == "claude_code_login" && !claude_available(&env) {
            return detail(StatusCode::BAD_REQUEST, "Claude Code CLI is not installed.");
        }
        if auth_mode == "api_key" && api_key.is_empty() {
            return detail(
                StatusCode::BAD_REQUEST,
                "API key is required for api_key mode.",
            );
        }
    } else {
        if auth_mode != "api_key" && auth_mode != "codex_login" {
            return detail(
                StatusCode::BAD_REQUEST,
                crate::rt::assets::t("config.openai_auth_invalid_mode", &[]),
            );
        }
        if auth_mode == "codex_login" {
            let exe = codex_executable(&env);
            if exe.is_none() {
                return detail(
                    StatusCode::BAD_REQUEST,
                    crate::rt::assets::t("config.codex_cli_not_installed", &[]),
                );
            }
            if !codex_login_available(exe.as_deref(), &env) {
                return detail(
                    StatusCode::BAD_REQUEST,
                    crate::rt::assets::t("config.codex_login_not_available", &[]),
                );
            }
        }
        if auth_mode == "api_key" && api_key.is_empty() {
            return detail(
                StatusCode::BAD_REQUEST,
                crate::rt::assets::t("config.openai_api_key_required", &[]),
            );
        }
    }

    let provider_owned = provider_config(provider).to_string();
    let auth_mode_owned = auth_mode.to_string();
    let api_key_owned = api_key.to_string();
    let root = a.root.clone();
    let written = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let path = crate::rt::config::config_path(Some(&root));
        update_config_at(&path, |config| {
            let current = config
                .credentials
                .get(&provider_owned)
                .cloned()
                .unwrap_or_default();
            let codex = auth_mode_owned == "codex_login";
            let claude = auth_mode_owned == "claude_code_login";
            let credential = CredentialConfig {
                r#type: if codex {
                    "codex_login".to_string()
                } else if claude {
                    "claude_code_login".to_string()
                } else {
                    "api_key".to_string()
                },
                api_key: if codex || claude {
                    String::new()
                } else {
                    api_key_owned.clone()
                },
                base_url: current.base_url,
                keys: current.keys,
            };
            config
                .credentials
                .insert(provider_owned.clone(), credential);
            if provider_owned == "anthropic" && claude {
                config.anima_defaults.mode_s_auth = Some("max".to_string());
            }
            Ok(())
        })?;
        Ok(())
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return unhandled(),
        Err(_) => return unhandled(),
    }
    match serialize_auth_blocking(a.root.clone(), env, provider).await {
        Some(value) => Json(value).into_response(),
        None => unhandled(),
    }
}

pub(crate) async fn put_anthropic_auth(State(a): State<Shared>, req: Request) -> Response {
    update_auth(State(a), req, "anthropic").await
}

pub(crate) async fn put_openai_auth(State(a): State<Shared>, req: Request) -> Response {
    update_auth(State(a), req, "openai").await
}

pub(crate) async fn get_discord_channel_members(State(a): State<Shared>) -> Response {
    let Some(config) = load_or_config(&a.root) else {
        return unhandled();
    };
    Json(json!(config.external_messaging.discord.channel_members)).into_response()
}

pub(crate) async fn put_discord_channel_members(
    State(a): State<Shared>,
    AxumPath(channel_id): AxumPath<String>,
    req: Request,
) -> Response {
    if crate::web::has_encoded_slash(&[&channel_id]) {
        return crate::web::route_not_found().into_response();
    }
    let bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => return unhandled(),
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return unhandled(),
    };
    let Some(body_map) = body.as_object() else {
        return unhandled();
    };
    let members_value = body_map.get("members");
    let Some(members_list) = members_value.and_then(Value::as_array) else {
        return detail(
            StatusCode::BAD_REQUEST,
            "members must be a list of anima names",
        );
    };
    let mut members = Vec::with_capacity(members_list.len());
    for member in members_list {
        let Some(text) = member.as_str() else {
            return detail(
                StatusCode::BAD_REQUEST,
                "each member must be a non-empty string",
            );
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return detail(
                StatusCode::BAD_REQUEST,
                "each member must be a non-empty string",
            );
        }
        members.push(trimmed.to_string());
    }
    let root = a.root.clone();
    let channel_id_owned = channel_id.clone();
    let members_owned = members.clone();
    let written = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let path = crate::rt::config::config_path(Some(&root));
        update_config_at(&path, |config| {
            let unknown: Vec<&str> = members_owned
                .iter()
                .filter(|member| !config.animas.contains_key(member.as_str()))
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                anyhow::bail!("unknown anima(s): {}", unknown.join(", "));
            }
            let channel_members = &mut config.external_messaging.discord.channel_members;
            if members_owned.is_empty() {
                channel_members.shift_remove(&channel_id_owned);
            } else {
                channel_members.insert(channel_id_owned.clone(), members_owned.clone());
            }
            Ok(())
        })?;
        Ok(())
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let text = err.to_string();
            if let Some(msg) = text.strip_prefix("unknown anima(s): ") {
                return detail(StatusCode::BAD_REQUEST, format!("unknown anima(s): {msg}"));
            }
            return unhandled();
        }
        Err(_) => return unhandled(),
    }
    Json(json!({"channel_id": channel_id, "members": members})).into_response()
}

pub(crate) async fn get_discord_channels(State(a): State<Shared>) -> Response {
    let Some(config) = load_or_config(&a.root) else {
        return unhandled();
    };
    let discord_cfg = &config.external_messaging.discord;
    if discord_cfg.guild_id.is_empty() {
        return Json(json!({"channels": [], "error": "guild_id not configured"})).into_response();
    }
    let env = a.c1b.env();
    let token = match get_credential(
        &a.root,
        &config,
        "discord",
        "discord",
        "api_key",
        "DISCORD_BOT_TOKEN",
        &env,
    ) {
        Ok(token) => token,
        Err(error) => {
            return Json(json!({"channels": [], "error": error})).into_response();
        }
    };
    let transport = a.c1b.discord_transport(&env);
    let result = transport
        .get_guild_channels(&token, &discord_cfg.guild_id)
        .await;
    transport.close();
    let raw_channels = match result {
        Ok(channels) => channels,
        Err(error) => {
            return Json(json!({"channels": [], "error": error})).into_response();
        }
    };
    let mut channels = Vec::new();
    for channel in raw_channels {
        let Some(map) = channel.as_object() else {
            continue;
        };
        let Some(channel_type) = map.get("type") else {
            continue;
        };
        if channel_type.as_i64() != Some(0) {
            continue;
        }
        let Some(id_value) = map.get("id") else {
            continue;
        };
        let ch_id = match id_value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let name = map
            .get("name")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let parent_raw = map.get("parent_id");
        let parent_id = match parent_raw {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) if s.is_empty() => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(other) => other.to_string(),
        };
        let members: Vec<Value> = discord_cfg
            .channel_members
            .get(&ch_id)
            .map(|list| list.iter().cloned().map(Value::String).collect())
            .unwrap_or_default();
        let board = discord_cfg
            .board_mapping
            .get(&ch_id)
            .cloned()
            .map(Value::String)
            .unwrap_or_else(|| Value::String(String::new()));
        let mut out = Map::new();
        out.insert("id".into(), Value::String(ch_id));
        out.insert("name".into(), name);
        out.insert("parent_id".into(), Value::String(parent_id));
        out.insert("members".into(), Value::Array(members));
        out.insert("board".into(), board);
        channels.push(Value::Object(out));
    }
    Json(json!({"channels": channels})).into_response()
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(true)) => "True".to_string(),
        Some(Value::Bool(false)) => "False".to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Disk-derived busy state used by `/api/system/reload` (v1 `_busy_state` with the Rust
/// sidecar/bootstrap equivalents). `streaming` is inferred from a conversation lane.
fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_object()
        .cloned()
}

pub(crate) fn busy_state_from_disk(data_dir: &Path, name: &str) -> Value {
    let dir = crate::rt::paths::animas_dir_in(data_dir).join(name);
    let bootstrapping = crate::api::bootstrap_status(&dir)
        .get("state")
        .and_then(Value::as_str)
        == Some("running");
    let mut reasons: Vec<Value> = Vec::new();
    if bootstrapping {
        reasons.push(Value::String("bootstrapping".into()));
    }
    let mut streaming = false;
    let mut status = String::new();
    let mut active_label = String::new();
    let sidecar = read_json_object(
        &data_dir
            .join("run/animas")
            .join(format!("{name}.busy.json")),
    );
    if let Some(map) = sidecar {
        let is_busy = !matches!(map.get("is_busy"), Some(Value::Bool(false)));
        if is_busy {
            if let Some(Value::Array(lanes)) = map.get("lanes") {
                streaming = lanes.iter().any(|lane| {
                    lane.as_str()
                        .is_some_and(|text| text.starts_with("conversation:"))
                });
            }
            let raw_status = py_str_or_empty(map.get("status"));
            status = if raw_status.is_empty() {
                "busy".to_string()
            } else {
                raw_status
            };
            active_label = py_str_or_empty(map.get("active_label"));
        }
    }
    if streaming {
        reasons.push(Value::String("streaming".into()));
    }
    if !status.is_empty() {
        if status != "idle" {
            reasons.push(Value::String(format!("status:{status}")));
        }
    } else if !active_label.is_empty() {
        reasons.push(Value::String("task_running".into()));
    }
    json!({
        "streaming": streaming,
        "status": status,
        "active_label": active_label,
        "reasons": reasons,
    })
}

/// v1 `POST /api/system/reload` (`server/routes/system.py` 389-536).
pub(crate) async fn system_reload(State(a): State<Shared>) -> Response {
    let hooks = a.c1b.reload_hooks();
    let Some(system) = hooks.system else {
        return unhandled();
    };
    let current_names: std::collections::BTreeSet<String> = system.names().into_iter().collect();
    let mut busy_snapshot = BTreeMap::new();
    for name in &current_names {
        busy_snapshot.insert(name.clone(), system.busy_state(name).await);
    }

    let animas_dir = crate::rt::paths::animas_dir_in(&a.root);
    let mut on_disk = std::collections::BTreeSet::new();
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(read) = std::fs::read_dir(&animas_dir) {
        for entry in read.flatten() {
            let dir = entry.path();
            if !dir.is_dir() || !dir.join("IDENTITY.md").exists() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            entries.push((name, dir));
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    let mut added: Vec<Value> = Vec::new();
    let mut refreshed: Vec<Value> = Vec::new();
    let mut skipped_busy: Vec<Value> = Vec::new();
    let mut removed: Vec<Value> = Vec::new();

    for (name, dir) in entries {
        on_disk.insert(name.clone());
        if !crate::rt::paths::anima_enabled(&dir) {
            continue;
        }
        if !current_names.contains(&name) {
            if system.names().iter().any(|known| known == &name) {
                continue;
            }
            if let Err(text) = system.start_anima(&name).await {
                return detail(StatusCode::INTERNAL_SERVER_ERROR, text);
            }
            system.add_name(&name);
            added.push(Value::String(name));
            continue;
        }
        let busy = busy_snapshot
            .get(&name)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let reasons = busy
            .get("reasons")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !reasons.is_empty() {
            skipped_busy.push(json!({
                "name": name,
                "reasons": reasons,
                "status": busy.get("status").cloned().unwrap_or_else(|| Value::String(String::new())),
                "active_label": busy.get("active_label").cloned().unwrap_or_else(|| Value::String(String::new())),
            }));
            continue;
        }
        if let Err(text) = system.restart_anima(&name).await {
            return detail(StatusCode::INTERNAL_SERVER_ERROR, text);
        }
        refreshed.push(Value::String(name));
    }

    for name in &current_names {
        if !on_disk.contains(name) {
            if let Err(text) = system.stop_anima(name).await {
                return detail(StatusCode::INTERNAL_SERVER_ERROR, text);
            }
            system.remove_name(name);
            removed.push(Value::String(name.clone()));
        }
    }
    let total = system.names().len();
    Json(json!({
        "added": added,
        "refreshed": refreshed,
        "skipped_busy": skipped_busy,
        "removed": removed,
        "total": total,
    }))
    .into_response()
}

/// v1 `POST /api/system/hot-reload/slack` (`server/routes/system.py` 1113-1126).
pub(crate) async fn hot_reload_slack(State(a): State<Shared>) -> Response {
    let Some(manager) = a.c1b.reload_hooks().manager else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Reload manager not initialized"})),
        )
            .into_response();
    };
    Json(manager.reload_slack().await).into_response()
}

/// v1 `POST /api/system/hot-reload/credentials` (`server/routes/system.py` 1127-1133).
pub(crate) async fn hot_reload_credentials(State(a): State<Shared>) -> Response {
    let Some(manager) = a.c1b.reload_hooks().manager else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Reload manager not initialized"})),
        )
            .into_response();
    };
    Json(manager.reload_credentials().await).into_response()
}

fn python_ensure_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if (ch as u32) <= 0x7f {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// v1 `atomic_write_json(..., indent=2, ensure_ascii=True, trailing_newline=False, mode=0o600)`.
fn write_v1_json_file(path: &Path, value: &Value) -> Result<(), String> {
    let text = crate::rt::state::serialize_json(value, Some(2), false);
    crate::rt::state::atomic_write_text(path, &python_ensure_ascii(&text), Some(0o600), false)
        .map_err(|err| format!("{err:#}"))
}

/// v1 `DiscordWebhookManager.rewrite_anima_reference`: retarget live thread map entries.
fn rewrite_thread_map(data_dir: &Path, source: &str, target: &str) -> usize {
    let path = data_dir.join("run/discord_thread_map.json");
    let mut map = Map::new();
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(Value::Object(loaded)) = serde_json::from_str::<Value>(&text)
    {
        let cutoff = chrono::Utc::now().timestamp() as f64 - 7.0 * 86400.0;
        for (key, value) in loaded {
            let Some(entry) = value.as_object() else {
                continue;
            };
            let ts = entry.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            if ts > cutoff {
                map.insert(key, value);
            }
        }
    }
    let mut changed = 0usize;
    for value in map.values_mut() {
        let Some(entry) = value.as_object_mut() else {
            continue;
        };
        if entry.get("anima").and_then(Value::as_str) == Some(source) {
            entry.insert("anima".into(), Value::String(target.to_string()));
            changed += 1;
        }
    }
    if changed > 0 {
        let _ = write_v1_json_file(&path, &Value::Object(map));
    }
    changed
}

/// v1 `supervisor._save_bootstrap_retries()` removal after a merge.
fn remove_bootstrap_retry(data_dir: &Path, source: &str) -> bool {
    let path = data_dir.join("animas/.bootstrap_retries.json");
    let mut map = Map::new();
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(Value::Object(loaded)) = serde_json::from_str::<Value>(&text)
    {
        map = loaded;
    }
    if map.shift_remove(source).is_none() {
        return false;
    }
    let _ = write_v1_json_file(&path, &Value::Object(map));
    true
}

/// v1 `POST /api/system/rewrite-runtime-refs` (`server/routes/system.py` 1135-1192).
pub(crate) async fn rewrite_runtime_refs(
    State(a): State<Shared>,
    body: axum::body::Bytes,
) -> Response {
    let invalid_body = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid JSON body"})),
        )
            .into_response()
    };
    let invalid_source = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid source/target"})),
        )
            .into_response()
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return invalid_body();
    };
    let Some(map) = payload.as_object() else {
        return invalid_source();
    };
    let Some(source) = map.get("source").and_then(Value::as_str) else {
        return invalid_source();
    };
    let Some(target) = map.get("target").and_then(Value::as_str) else {
        return invalid_source();
    };
    if source == target
        || crate::config_write::validate_anima_name(source).is_some()
        || crate::config_write::validate_anima_name(target).is_some()
    {
        return invalid_source();
    }
    let hooks = a.c1b.reload_hooks();
    let updated = rewrite_thread_map(&a.root, source, target);
    let bootstrap_removed = if hooks.system.is_some() {
        remove_bootstrap_retry(&a.root, source)
    } else {
        false
    };
    let mut discord_gateway_reloaded = false;
    if let Some(gateway) = &hooks.discord_gateway {
        let _ = gateway.reload();
        discord_gateway_reloaded = true;
    }
    let mut github_gateway_reloaded = false;
    if let Some(gateway) = &hooks.github_gateway {
        let _ = gateway.reload();
        github_gateway_reloaded = true;
    }
    let mut config_reloaded = false;
    if let Some(manager) = &hooks.manager {
        let result = manager.reload_all().await;
        config_reloaded = result
            .as_object()
            .map(|entries| {
                !entries.values().any(|item| {
                    item.as_object()
                        .and_then(|obj| obj.get("status"))
                        .and_then(Value::as_str)
                        == Some("error")
                })
            })
            .unwrap_or(true);
    }
    let result = json!({
        "discord_mappings_updated": updated,
        "bootstrap_retry_removed": bootstrap_removed,
        "discord_gateway_reloaded": discord_gateway_reloaded,
        "github_gateway_reloaded": github_gateway_reloaded,
        "config_reloaded": config_reloaded,
    });
    let status = if config_reloaded {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(result)).into_response()
}

/// Production v1 `ReloadManager`: config → credentials → slack → zoom → animas.
pub(crate) struct ProductionReloadManager {
    data_dir: PathBuf,
    slack: Option<Arc<crate::rt::slack::gateway::SlackGatewayManager>>,
    zoom: Option<Arc<dyn SyncReloader>>,
    system: Option<Arc<dyn SystemReloadBackend>>,
    lock: tokio::sync::Mutex<()>,
}

impl ProductionReloadManager {
    pub(crate) fn new(
        data_dir: PathBuf,
        slack: Option<Arc<crate::rt::slack::gateway::SlackGatewayManager>>,
        zoom: Option<Arc<dyn SyncReloader>>,
        system: Option<Arc<dyn SystemReloadBackend>>,
    ) -> Self {
        Self {
            data_dir,
            slack,
            zoom,
            system,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    async fn reload_config_inner(&self) -> Value {
        crate::rt::config::invalidate_cache();
        let dir = self.data_dir.clone();
        match tokio::task::spawn_blocking(move || {
            crate::rt::config::load_config(Some(dir.as_path()))
        })
        .await
        {
            Ok(Ok(config)) => json!({"status": "ok", "animas_count": config.animas.len()}),
            Ok(Err(err)) => json!({"status": "error", "error": err.to_string()}),
            Err(err) => json!({"status": "error", "error": err.to_string()}),
        }
    }

    async fn reload_credentials_inner(&self) -> Value {
        crate::rt::config::invalidate_cache();
        json!({"status": "ok"})
    }

    async fn reload_slack_inner(&self) -> Value {
        let Some(slack) = &self.slack else {
            return json!({"status": "skipped", "reason": "no_manager"});
        };
        match slack.reload().await {
            Ok(value) => value,
            Err(err) => json!({"status": "error", "error": err.to_string()}),
        }
    }

    async fn reload_zoom_inner(&self) -> Value {
        let Some(zoom) = &self.zoom else {
            return json!({"status": "skipped", "reason": "no_manager"});
        };
        match zoom.reload() {
            Ok(()) => json!({"status": "ok"}),
            Err(err) => json!({"status": "error", "error": err}),
        }
    }

    async fn reload_animas_inner(&self) -> Value {
        let Some(system) = &self.system else {
            return json!({"status": "skipped", "reason": "no_supervisor"});
        };
        match system.reconcile().await {
            Ok(value) => value,
            Err(err) => json!({"status": "error", "error": err}),
        }
    }
}

impl ReloadManager for ProductionReloadManager {
    fn reload_all<'a>(&'a self) -> DiscordFuture<'a, Value> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let config = self.reload_config_inner().await;
            let credentials = self.reload_credentials_inner().await;
            let slack = self.reload_slack_inner().await;
            let zoom = self.reload_zoom_inner().await;
            let animas = self.reload_animas_inner().await;
            json!({
                "config": config,
                "credentials": credentials,
                "slack": slack,
                "zoom": zoom,
                "animas": animas,
            })
        })
    }

    fn reload_slack<'a>(&'a self) -> DiscordFuture<'a, Value> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            self.reload_slack_inner().await
        })
    }

    fn reload_credentials<'a>(&'a self) -> DiscordFuture<'a, Value> {
        Box::pin(async move {
            let _guard = self.lock.lock().await;
            let credentials = self.reload_credentials_inner().await;
            let slack = self.reload_slack_inner().await;
            let zoom = self.reload_zoom_inner().await;
            let mut out = Map::new();
            out.insert(
                "status".into(),
                credentials.get("status").cloned().unwrap_or(Value::Null),
            );
            if let Some(error) = credentials.get("error") {
                out.insert("error".into(), error.clone());
            }
            out.insert("slack".into(), slack);
            out.insert("zoom".into(), zoom);
            Value::Object(out)
        })
    }
}

/// Wrapper that adapts `GitHubWebhookManager.reload()` to `SyncReloader`.
pub(crate) struct GitHubReloader {
    manager: crate::rt::gateways::github::GitHubWebhookManager,
}

impl GitHubReloader {
    pub(crate) fn new(manager: crate::rt::gateways::github::GitHubWebhookManager) -> Self {
        Self { manager }
    }
}

impl SyncReloader for GitHubReloader {
    fn reload(&self) -> Result<(), String> {
        self.manager.reload().map_err(|err| format!("{err:#}"))
    }
}
