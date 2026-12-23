//! External delivery ported from v1 `core/messaging/outbound.py:147-408`.
//!
//! The MCP handlers are synchronous and execute on their own thread, so HTTP requests use a
//! small current-thread Tokio runtime around the async `reqwest` client already in the tree.
//! Endpoints are overridable through `ANIMAWORKS_*_BASE_URL` so golden tests never touch the
//! network; production defaults match the public Slack/Chatwork/Discord APIs.
use crate::rt::comms::recipients::ResolvedRecipient;
use crate::rt::config::{Config, load_config};
use crate::rt::state::serialize_json_compact;
use crate::rt::vault::{vault_get, vault_list};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;

const DEFAULT_SLACK_BASE: &str = "https://slack.com";
const DEFAULT_CHATWORK_BASE: &str = "https://api.chatwork.com";
const DEFAULT_DISCORD_BASE: &str = "https://discord.com";
const SLACK_POST_URL: &str = "https://slack.com/api/chat.postMessage";

pub(crate) type ExtResult<T> = Result<T, String>;

#[derive(Debug, Clone)]
pub struct ExternalEndpoints {
    pub slack_base: String,
    pub chatwork_base: String,
    pub discord_base: String,
}

impl ExternalEndpoints {
    pub fn from_env(env: &BTreeMap<String, String>) -> Self {
        Self {
            slack_base: endpoint_base(env, "ANIMAWORKS_SLACK_BASE_URL", DEFAULT_SLACK_BASE),
            chatwork_base: endpoint_base(
                env,
                "ANIMAWORKS_CHATWORK_BASE_URL",
                DEFAULT_CHATWORK_BASE,
            ),
            discord_base: endpoint_base(env, "ANIMAWORKS_DISCORD_BASE_URL", DEFAULT_DISCORD_BASE),
        }
    }

    pub fn slack_post_url(&self) -> String {
        endpoint_url(&self.slack_base, "/api/chat.postMessage")
    }

    pub fn chatwork_room_url(&self, room_id: &str) -> String {
        endpoint_url(
            &self.chatwork_base,
            &format!("/v2/rooms/{room_id}/messages"),
        )
    }

    pub fn discord_dm_url(&self) -> String {
        endpoint_url(&self.discord_base, "/api/v10/users/@me/channels")
    }

    pub fn discord_messages_url(&self, channel_id: &str) -> String {
        endpoint_url(
            &self.discord_base,
            &format!("/api/v10/channels/{channel_id}/messages"),
        )
    }
}

pub(crate) fn env_value(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    if let Some(value) = env.get(key)
        && !value.is_empty()
    {
        return Some(value.clone());
    }
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub(crate) fn endpoint_base(env: &BTreeMap<String, String>, key: &str, default: &str) -> String {
    env_value(env, key)
        .unwrap_or_else(|| default.to_string())
        .trim()
        .trim_end_matches('/')
        .to_string()
}

pub(crate) fn endpoint_url(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub body: String,
}

pub(crate) fn block_on<F: Future>(future: F) -> ExtResult<F::Output> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(runtime.block_on(future))
}

pub(crate) fn http_post_json(
    url: &str,
    headers: &[(&str, &str)],
    payload: &Value,
) -> ExtResult<HttpResponse> {
    let mut request = reqwest::Client::new().post(url).json(payload);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = block_on(async {
        request
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))
    })??;
    let status = response.status().as_u16();
    let body = block_on(async {
        response
            .text()
            .await
            .map_err(|e| format!("Reading HTTP response failed: {e}"))
    })??;
    Ok(HttpResponse { status, body })
}

fn http_post_form(url: &str, headers: &[(&str, &str)], body: &str) -> ExtResult<HttpResponse> {
    let mut request = reqwest::Client::new().post(url).form(&[("body", body)]);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = block_on(async {
        request
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))
    })??;
    let status = response.status().as_u16();
    let text = block_on(async {
        response
            .text()
            .await
            .map_err(|e| format!("Reading HTTP response failed: {e}"))
    })??;
    Ok(HttpResponse { status, body: text })
}

// ── Credential cascade (v1 `core/credentials.py`) ───────────────────────────

pub(crate) fn config_credential(
    config: &Config,
    credential_name: &str,
    key_name: &str,
) -> Option<String> {
    let cred = config.credentials.get(credential_name)?;
    let value = if key_name == "api_key" {
        cred.api_key.as_str()
    } else {
        cred.keys.get(key_name).map(String::as_str)?
    };
    (!value.is_empty()).then(|| value.to_string())
}

pub(crate) fn shared_credentials_value(data_dir: &Path, key: &str) -> Option<String> {
    let file = data_dir.join("shared").join("credentials.json");
    let text = std::fs::read_to_string(file).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let Value::Object(map) = serde_json::from_str::<Value>(&text).ok()? else {
        return None;
    };
    match map.get(key) {
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

/// v1 `resolve_env_style_credential`: vault shared -> shared/credentials.json -> environment.
pub(crate) fn resolve_env_style_credential(
    data_dir: &Path,
    key: &str,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    if let Ok(Some(value)) = vault_get(data_dir, "shared", key)
        && !value.is_empty()
    {
        return Some(value);
    }
    if let Some(value) = shared_credentials_value(data_dir, key) {
        return Some(value);
    }
    env_value(env, key)
}

/// v1 `get_credential`: config -> vault shared -> shared/credentials.json -> env.
pub(crate) fn get_credential(
    data_dir: &Path,
    config: &Config,
    credential_name: &str,
    tool_name: &str,
    key_name: &str,
    env_var: &str,
    env: &BTreeMap<String, String>,
) -> ExtResult<String> {
    if let Some(value) = config_credential(config, credential_name, key_name) {
        return Ok(value);
    }
    if let Some(value) = resolve_env_style_credential(data_dir, env_var, env) {
        return Ok(value);
    }
    Err(format!(
        "Tool '{tool_name}' requires credential '{credential_name}'. \
         Set it in: config.json credentials.{credential_name}.{key_name} or vault.json \
         or environment variable {env_var}"
    ))
}

pub(crate) fn resolve_per_anima_token(
    service: &str,
    anima_name: &str,
    data_dir: &Path,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let name = Path::new(anima_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if name.is_empty() {
        return None;
    }
    let prefix = match service {
        "slack" => "SLACK_BOT_TOKEN",
        "discord" => "DISCORD_BOT_TOKEN",
        "chatwork" => "CHATWORK_API_TOKEN",
        _ => return None,
    };
    resolve_env_style_credential(data_dir, &format!("{prefix}__{name}"), env)
}

/// SL1 Slack inbound token helpers reusing the v1 cascade.
pub(crate) fn resolve_slack_shared_token(data_dir: &Path, config: &Config) -> Option<String> {
    get_credential(
        data_dir,
        config,
        "slack",
        "slack_webhook",
        "api_key",
        "SLACK_BOT_TOKEN",
        &BTreeMap::new(),
    )
    .ok()
}

pub(crate) fn resolve_slack_per_anima_token(data_dir: &Path, anima_name: &str) -> Option<String> {
    resolve_per_anima_token("slack", anima_name, data_dir, &BTreeMap::new())
}

fn resolve_env_style_credential_exact(
    data_dir: &Path,
    key: &str,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    if let Ok(Some(value)) = vault_get(data_dir, "shared", key)
        && !value.is_empty()
    {
        return Some(value);
    }
    if let Some(value) = shared_credentials_value(data_dir, key) {
        return Some(value);
    }
    env.get(key).filter(|value| !value.is_empty()).cloned()
}

fn resolve_slack_credential_with_env(
    data_dir: &Path,
    config: &Config,
    credential_name: &str,
    env_var: &str,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(value) = config_credential(config, credential_name, "api_key") {
        return Some(value);
    }
    resolve_env_style_credential_exact(data_dir, env_var, env)
}

/// SL2 gateway shared bot token with an explicit environment snapshot.
pub(crate) fn resolve_slack_shared_token_with_env(
    data_dir: &Path,
    config: &Config,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    resolve_slack_credential_with_env(data_dir, config, "slack", "SLACK_BOT_TOKEN", env)
}

/// SL2 gateway shared app-level token (`slack_app` / `SLACK_APP_TOKEN`).
pub(crate) fn resolve_slack_app_token_with_env(
    data_dir: &Path,
    config: &Config,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    resolve_slack_credential_with_env(data_dir, config, "slack_app", "SLACK_APP_TOKEN", env)
}

/// `SLACK_APP_TOKEN` from the standard cascade (no explicit env snapshot).
pub(crate) fn resolve_slack_app_token(data_dir: &Path, config: &Config) -> Option<String> {
    get_credential(
        data_dir,
        config,
        "slack_app",
        "slack_socket",
        "api_key",
        "SLACK_APP_TOKEN",
        &BTreeMap::new(),
    )
    .ok()
}

/// Per-Anima credential installed under `{base_key}__{anima}` (vault, shared
/// credentials, then explicitly supplied environment snapshot).
pub(crate) fn resolve_slack_per_anima_credential_with_env(
    data_dir: &Path,
    base_key: &str,
    anima_name: &str,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let name = Path::new(anima_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if name.is_empty() {
        return None;
    }
    resolve_env_style_credential_exact(data_dir, &format!("{base_key}__{name}"), env)
}

/// v1 `_discover_per_anima_bots`: sorted unique suffixes of
/// `SLACK_BOT_TOKEN__*` in vault shared, shared/credentials.json and env.
pub(crate) fn discover_slack_per_anima_bots(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
) -> Vec<String> {
    let prefix = "SLACK_BOT_TOKEN__";
    let mut found: BTreeSet<String> = BTreeSet::new();
    for key in vault_list(data_dir, "shared").unwrap_or_default() {
        if let Some(suffix) = key.strip_prefix(prefix) {
            found.insert(suffix.to_string());
        }
    }
    let cred_file = data_dir.join("shared").join("credentials.json");
    if let Ok(text) = std::fs::read_to_string(&cred_file)
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text)
    {
        for key in map.keys() {
            if let Some(suffix) = key.strip_prefix(prefix) {
                found.insert(suffix.to_string());
            }
        }
    }
    for (key, value) in env {
        if let Some(suffix) = key.strip_prefix(prefix)
            && !value.is_empty()
        {
            found.insert(suffix.to_lowercase());
        }
    }
    found.into_iter().collect()
}

// ── Dispatch ────────────────────────────────────────────────────────────────

pub fn send_external(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    resolved: &ResolvedRecipient,
    content: &str,
    sender_name: &str,
    anima_name: &str,
) -> String {
    let channels_to_try = build_channel_order(resolved);
    if channels_to_try.is_empty() {
        return json_spaced(json!({
            "status": "error",
            "error_type": "NoChannelConfigured",
            "message": format!(
                "No external messaging channel configured for '{}'. \
                 Set up slack, chatwork, or discord in config.json external_messaging.",
                resolved.name
            ),
        }));
    }

    let endpoints = ExternalEndpoints::from_env(env);
    let config = match load_config(data_dir.join("config.json")) {
        Ok(c) => c,
        Err(e) => {
            return json_spaced(json!({
                "status": "error",
                "error_type": "DeliveryFailed",
                "message": format!(
                    "Message delivery failed to '{}'. Last error: config: {}",
                    resolved.name, e
                ),
            }));
        }
    };

    let send_ctx = SendCtx {
        endpoints: &endpoints,
        data_dir,
        config: &config,
        env,
    };
    let mut last_error = String::new();
    for channel in channels_to_try {
        let result = match channel.as_str() {
            "slack" => send_via_slack(
                &send_ctx,
                &resolved.slack_user_id,
                content,
                sender_name,
                anima_name,
            ),
            "chatwork" => send_via_chatwork(
                &send_ctx,
                &resolved.chatwork_room_id,
                content,
                sender_name,
                anima_name,
            ),
            "discord" => send_via_discord(
                &send_ctx,
                &resolved.discord_user_id,
                content,
                sender_name,
                anima_name,
            ),
            other => Err(format!("Unknown channel: {other}")),
        };
        match result {
            Ok(value) => return value,
            Err(error) => last_error = format!("{channel}: {error}"),
        }
    }

    json_spaced(json!({
        "status": "error",
        "error_type": "DeliveryFailed",
        "message": format!(
            "Message delivery failed to '{}'. Last error: {last_error}",
            resolved.name
        ),
    }))
}

pub fn build_channel_order(resolved: &ResolvedRecipient) -> Vec<String> {
    let mut channels = Vec::new();
    if !resolved.channel.is_empty() {
        channels.push(resolved.channel.clone());
    }
    if !resolved.slack_user_id.is_empty() && !channels.iter().any(|c| c == "slack") {
        channels.push("slack".to_string());
    }
    if !resolved.chatwork_room_id.is_empty() && !channels.iter().any(|c| c == "chatwork") {
        channels.push("chatwork".to_string());
    }
    if !resolved.discord_user_id.is_empty() && !channels.iter().any(|c| c == "discord") {
        channels.push("discord".to_string());
    }
    channels
}

fn json_spaced(value: Value) -> String {
    serialize_json_compact(&value)
}

struct SendCtx<'a> {
    endpoints: &'a ExternalEndpoints,
    data_dir: &'a Path,
    config: &'a Config,
    env: &'a BTreeMap<String, String>,
}

// ── Slack ───────────────────────────────────────────────────────────────────

fn send_via_slack(
    ctx: &SendCtx<'_>,
    user_id: &str,
    content: &str,
    sender_name: &str,
    anima_name: &str,
) -> ExtResult<String> {
    let data_dir = ctx.data_dir;
    let config = ctx.config;
    let env = ctx.env;
    let per_anima_token = resolve_per_anima_token("slack", anima_name, data_dir, env);
    let prefix = if !sender_name.is_empty() && per_anima_token.is_none() {
        format!("[{sender_name}] ")
    } else {
        String::new()
    };
    let text = md_to_slack_mrkdwn(&format!("{prefix}{content}"));
    let username = if !anima_name.is_empty() {
        anima_name
    } else {
        sender_name
    };
    let icon_url = resolve_outbound_icon(data_dir, config, env, anima_name);
    let token = match per_anima_token {
        Some(token) => token,
        None => get_credential(
            data_dir,
            config,
            "slack",
            "slack",
            "api_key",
            "SLACK_BOT_TOKEN",
            env,
        )?,
    };

    let mut payload = Map::new();
    payload.insert("channel".into(), Value::String(user_id.to_string()));
    payload.insert("text".into(), Value::String(text));
    if !username.is_empty() {
        payload.insert("username".into(), Value::String(username.to_string()));
    }
    if !icon_url.is_empty() {
        payload.insert("icon_url".into(), Value::String(icon_url));
    }

    let authorization = format!("Bearer {token}");
    let response = http_post_json(
        &ctx.endpoints.slack_post_url(),
        &[("Authorization", authorization.as_str())],
        &Value::Object(payload),
    )?;
    let data = slack_response_data(&response.body);
    let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if response.status != 200 || !ok {
        return Err(format!(
            "The request to the Slack API failed. (url: {SLACK_POST_URL})\n\
             The server responded with: {}",
            py_repr(&data)
        ));
    }

    Ok(json_spaced(json!({
        "status": "sent",
        "channel": "slack",
        "recipient": user_id,
        "message": format!("Message sent via Slack DM to {user_id}"),
    })))
}

fn slack_response_data(body: &str) -> Value {
    if body.is_empty() {
        return json!({"ok": false, "error": "empty response"});
    }
    serde_json::from_str::<Value>(body).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": format!("Failed to decode Slack API response: The response body is not JSON: {body}"),
        })
    })
}

/// Python `repr()` for JSON response data used by Slack SDK error messages.
fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_repr_string(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_string(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_repr_string(text: &str) -> String {
    if !text.contains('\'') {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        return format!("'{escaped}'");
    }
    if !text.contains('"') {
        let escaped = text
            .replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        return format!("\"{escaped}\"");
    }
    let escaped = text
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("'{escaped}'")
}

// ── Chatwork ────────────────────────────────────────────────────────────────

fn send_via_chatwork(
    ctx: &SendCtx<'_>,
    room_id: &str,
    content: &str,
    sender_name: &str,
    anima_name: &str,
) -> ExtResult<String> {
    let data_dir = ctx.data_dir;
    let env = ctx.env;
    let prefix = if !sender_name.is_empty() {
        format!("[{sender_name}] ")
    } else {
        String::new()
    };
    let body = md_to_chatwork(&format!("{prefix}{content}"));

    let identity_name = Path::new(anima_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let token = resolve_env_style_credential(
        data_dir,
        &format!("CHATWORK_API_TOKEN__{identity_name}"),
        env,
    )
    .ok_or_else(|| {
        format!(
            "This anima has no assigned Chatwork account. Register \
             CHATWORK_API_TOKEN__{identity_name} in the vault or configure delegation \
             in chatwork_tool.grants."
        )
    })?;

    let len = body.chars().count();
    if len > 10_000 {
        return Err(format!("Message exceeds 10,000 characters ({len} chars)"));
    }

    let response = http_post_form(
        &ctx.endpoints.chatwork_room_url(room_id),
        &[
            ("X-ChatWorkToken", token.as_str()),
            ("Accept", "application/json"),
        ],
        &body,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Chatwork API request failed with HTTP {}: {}",
            response.status, response.body
        ));
    }

    Ok(json_spaced(json!({
        "status": "sent",
        "channel": "chatwork",
        "recipient": room_id,
        "message": format!("Message sent via Chatwork to room {room_id}"),
    })))
}

// ── Discord ─────────────────────────────────────────────────────────────────

fn send_via_discord(
    ctx: &SendCtx<'_>,
    user_id: &str,
    content: &str,
    sender_name: &str,
    anima_name: &str,
) -> ExtResult<String> {
    let data_dir = ctx.data_dir;
    let config = ctx.config;
    let env = ctx.env;
    let token = get_credential(
        data_dir,
        config,
        "discord",
        "discord",
        "api_key",
        "DISCORD_BOT_TOKEN",
        env,
    )?;
    let authorization = format!("Bot {token}");

    let dm_response = http_post_json(
        &ctx.endpoints.discord_dm_url(),
        &[("Authorization", authorization.as_str())],
        &json!({"recipient_id": user_id}),
    )?;
    if !(200..300).contains(&dm_response.status) {
        return Err(discord_api_error(&dm_response));
    }
    let dm_data: Value = if dm_response.body.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&dm_response.body).unwrap_or_else(|_| json!({}))
    };
    let dm = dm_data.as_object().cloned().unwrap_or_default();
    let dm_channel_id = dm
        .get("id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        })
        .unwrap_or_default();
    if dm_channel_id.is_empty() {
        return Err(format!(
            "Failed to open DM channel with Discord user {user_id}"
        ));
    }

    let prefix = if !sender_name.is_empty() && anima_name.is_empty() {
        format!("[{sender_name}] ")
    } else {
        String::new()
    };
    let text = md_to_discord(&format!("{prefix}{content}"));

    let message_response = http_post_json(
        &ctx.endpoints.discord_messages_url(&dm_channel_id),
        &[("Authorization", authorization.as_str())],
        &json!({"content": text}),
    )?;
    if !(200..300).contains(&message_response.status) {
        return Err(discord_api_error(&message_response));
    }

    Ok(json_spaced(json!({
        "status": "sent",
        "channel": "discord",
        "recipient": user_id,
        "message": format!("Message sent via Discord DM to {user_id}"),
    })))
}

fn discord_api_error(response: &HttpResponse) -> String {
    let data: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let message = data
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(&response.body)
        .to_string();
    let code = data.get("code").and_then(Value::as_i64);
    match code {
        Some(code) => format!(
            "Discord API error {}: {message} (code {code})",
            response.status
        ),
        None => format!("Discord API error {}: {message}", response.status),
    }
}

pub fn md_to_discord(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2000 {
        return text.to_string();
    }
    let mut out: String = chars[..1997].iter().collect();
    out.push_str("...");
    out
}

// ── Icon resolution (v1 `core/integrations/_anima_icon_url.py`) ─────────────

fn resolve_outbound_icon(
    data_dir: &Path,
    config: &Config,
    env: &BTreeMap<String, String>,
    anima_name: &str,
) -> String {
    if anima_name.is_empty() {
        return String::new();
    }
    resolve_anima_icon_url(data_dir, config, env, anima_name).unwrap_or_default()
}

fn server_url(env: &BTreeMap<String, String>) -> String {
    env_value(env, "ANIMAWORKS_SERVER_URL")
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .unwrap_or_default()
}

fn percent_encode_path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn format_icon_template(template: &str, name: &str) -> Option<String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return None;
    }
    let formatted = trimmed.replace("{name}", name);
    if formatted.contains('{') || formatted.contains('}') {
        return None;
    }
    Some(formatted)
}

pub(crate) fn resolve_anima_icon_url(
    data_dir: &Path,
    config: &Config,
    env: &BTreeMap<String, String>,
    anima_name: &str,
) -> Option<String> {
    // 1. Per-anima status.json icon_url (http(s) only).
    let status_path = data_dir.join("animas").join(anima_name).join("status.json");
    if let Ok(text) = std::fs::read_to_string(&status_path)
        && let Ok(Value::Object(status)) = serde_json::from_str::<Value>(&text)
        && let Some(Value::String(icon)) = status.get("icon_url")
    {
        let icon = icon.trim();
        if icon.starts_with("http://") || icon.starts_with("https://") {
            return Some(icon.to_string());
        }
    }

    // 2. Environment template.
    if let Some(template) = env_value(env, "ICON_URL_TEMPLATE")
        && let Some(url) = format_icon_template(&template, anima_name)
    {
        return Some(url);
    }

    // 3. Top-level config template (stored in Config.extra by serde flatten).
    if let Some(Value::String(template)) = config.extra.get("icon_url_template")
        && let Some(url) = format_icon_template(template, anima_name)
    {
        return Some(url);
    }

    // 4. Notification channel config templates.
    for channel in &config.human_notification.channels {
        if !channel.enabled || channel.r#type != "slack" {
            continue;
        }
        for key in ["icon_path_template", "icon_url_template"] {
            let Some(Value::String(template)) = channel.config.get(key) else {
                continue;
            };
            let trimmed = template.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                if let Some(url) = format_icon_template(trimmed, anima_name) {
                    return Some(url);
                }
            } else {
                let base = server_url(env);
                if base.is_empty() {
                    continue;
                }
                let encoded = percent_encode_path_segment(anima_name);
                if let Some(path) = format_icon_template(trimmed, &encoded) {
                    let path = if path.starts_with('/') {
                        path
                    } else {
                        format!("/{path}")
                    };
                    return Some(format!("{base}{path}"));
                }
            }
        }
    }

    // 5. Existing asset under animas/{name}/assets.
    let style = config
        .extra
        .get("image_gen")
        .and_then(Value::as_object)
        .and_then(|m| m.get("image_style"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let candidates: [&str; 4] = if style == "realistic" {
        [
            "icon_realistic.png",
            "icon.png",
            "avatar_bustup_realistic.png",
            "avatar_bustup.png",
        ]
    } else {
        [
            "icon.png",
            "icon_realistic.png",
            "avatar_bustup.png",
            "avatar_bustup_realistic.png",
        ]
    };
    let base = server_url(env);
    for filename in candidates {
        let asset = data_dir
            .join("animas")
            .join(anima_name)
            .join("assets")
            .join(filename);
        if asset.is_file() && !base.is_empty() {
            return Some(format!(
                "{base}/api/animas/{}/assets/{filename}",
                percent_encode_path_segment(anima_name)
            ));
        }
    }
    None
}

// ── Markdown conversions ────────────────────────────────────────────────────

const SLACK_PH_PREFIX: &str = "\u{0}PH";
const SLACK_PH_SUFFIX: &str = "\u{0}";

fn restore_placeholders(mut text: String, placeholders: &[String]) -> String {
    for (index, value) in placeholders.iter().enumerate() {
        let token = format!("{SLACK_PH_PREFIX}{index}{SLACK_PH_SUFFIX}");
        text = text.replace(&token, value);
    }
    text
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid markdown regex")
}

pub fn md_to_slack_mrkdwn(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut placeholders: Vec<String> = Vec::new();
    let save = |placeholders: &mut Vec<String>, value: String| -> String {
        placeholders.push(value);
        format!(
            "{SLACK_PH_PREFIX}{}{SLACK_PH_SUFFIX}",
            placeholders.len() - 1
        )
    };

    // Protect fenced code blocks and inline code.
    let text = regex(r"(?s)```.*?```").replace_all(text, |caps: &regex::Captures| {
        save(&mut placeholders, caps[0].to_string())
    });
    let text = regex(r"`[^`]+`").replace_all(&text, |caps: &regex::Captures| {
        save(&mut placeholders, caps[0].to_string())
    });

    // Images and links.
    let text = regex(r"!\[([^\]]*)\]\(([^)]+)\)").replace_all(&text, "<$2>");
    let text = regex(r"\[([^\]]+)\]\(([^)]+)\)").replace_all(&text, "<$2|$1>");

    // Headers, protected from italic conversion.
    let text = regex(r"(?m)^#{1,6}[ \t]+(.+)$").replace_all(&text, |caps: &regex::Captures| {
        save(&mut placeholders, format!("*{}*", &caps[1]))
    });

    // Bold+italic and bold, protected from italic conversion.
    let text = regex(r"\*{3}(.+?)\*{3}").replace_all(&text, |caps: &regex::Captures| {
        save(&mut placeholders, format!("*_{}_*", &caps[1]))
    });
    let text = regex(r"\*{2}(.+?)\*{2}").replace_all(&text, |caps: &regex::Captures| {
        save(&mut placeholders, format!("*{}*", &caps[1]))
    });

    // Italic.
    let text = replace_single_star_italic(&text, true);

    // Strikethrough.
    let text = regex(r"~~(.+?)~~").replace_all(&text, "~$1~");

    // Bullet lists.
    let text = regex(r"(?m)^([ \t]*)[-*][ \t]+").replace_all(&text, "$1• ");

    // Horizontal rules.
    let text = regex(r"(?m)^[-*_]{3,}[ \t]*$").replace_all(&text, "───────────────");

    restore_placeholders(text.into_owned(), &placeholders)
}

/// Apply the v1 italic conversion `(?<![*])\*(?![* ])(.+?)(?<![* ])\*(?![*])`.
/// Rust's `regex` has no look-around, so the scan implements the same boundaries directly.
fn replace_single_star_italic(text: &str, wrap_with_underscore: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' {
            let prev_is_star = i > 0 && chars[i - 1] == '*';
            let next_is_star = i + 1 < chars.len() && chars[i + 1] == '*';
            let next_is_space = i + 1 < chars.len() && chars[i + 1] == ' ';
            if !prev_is_star && !next_is_star && !next_is_space {
                let mut closing = None;
                let mut j = i + 1;
                while j < chars.len() {
                    if chars[j] == '*' {
                        let prev = chars[j - 1];
                        let next = j + 1 < chars.len() && chars[j + 1] == '*';
                        if prev != '*' && prev != ' ' && !next {
                            closing = Some(j);
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some(j) = closing {
                    let content: String = chars[i + 1..j].iter().collect();
                    if wrap_with_underscore {
                        out.push('_');
                        out.push_str(&content);
                        out.push('_');
                    } else {
                        out.push_str(&content);
                    }
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn md_to_chatwork(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let text = text.replace('\u{0}', "");
    let mut placeholders: Vec<String> = Vec::new();

    let patterns = [
        r"(?s)\[info\].*?\[/info\]",
        r"(?s)\[code\].*?\[/code\]",
        r"(?s)\[qt\].*?\[/qt\]",
        r"(?s)\[url[^\]]*\].*?\[/url\]",
        r"\[hr\]",
        r"\[To:\d+\]",
        r"\[rp[^\]]*\]",
        r"\[picon:\d+\]",
        r"\[pname:\d+\]",
        r"\[piconname:\d+\]",
        r"\[toall\]",
    ];
    let mut text_owned = text;
    for pattern in patterns {
        text_owned = regex(pattern)
            .replace_all(&text_owned, |caps: &regex::Captures| {
                placeholders.push(caps[0].to_string());
                format!(
                    "{SLACK_PH_PREFIX}{}{SLACK_PH_SUFFIX}",
                    placeholders.len() - 1
                )
            })
            .into_owned();
    }

    // Fenced code blocks -> [code]...[/code].
    let text_owned = regex(r"(?s)```.*?```")
        .replace_all(&text_owned, |caps: &regex::Captures| {
            let full = &caps[0];
            let lines: Vec<&str> = full.split('\n').collect();
            let content = if lines.len() >= 2 {
                let start =
                    if lines.len() >= 3 && regex(r"^[a-zA-Z0-9+#-]+$").is_match(lines[1].trim()) {
                        2
                    } else {
                        1
                    };
                lines[start..lines.len() - 1].join("\n")
            } else {
                full.replace("```", "").trim().to_string()
            };
            placeholders.push(format!("[code]{content}[/code]"));
            format!(
                "{SLACK_PH_PREFIX}{}{SLACK_PH_SUFFIX}",
                placeholders.len() - 1
            )
        })
        .into_owned();

    // Inline code.
    let text_owned = regex(r"`[^`]+`")
        .replace_all(&text_owned, |caps: &regex::Captures| {
            placeholders.push(caps[0].to_string());
            format!(
                "{SLACK_PH_PREFIX}{}{SLACK_PH_SUFFIX}",
                placeholders.len() - 1
            )
        })
        .into_owned();

    let text_owned = regex(r"!\[([^\]]*)\]\(([^)]+)\)")
        .replace_all(&text_owned, "$2")
        .into_owned();
    let text_owned = regex(r"\[([^\]]+)\]\(([^)]+)\)")
        .replace_all(&text_owned, "$1 ( $2 )")
        .into_owned();
    let text_owned = regex(r"(?m)^#{1,6}[ \t]+(.+)$")
        .replace_all(&text_owned, "[info][title]$1[/title][/info]")
        .into_owned();
    let text_owned = regex(r"\*{3}(.+?)\*{3}")
        .replace_all(&text_owned, "$1")
        .into_owned();
    let text_owned = regex(r"\*{2}(.+?)\*{2}")
        .replace_all(&text_owned, "$1")
        .into_owned();
    let text_owned = replace_single_star_italic(&text_owned, false);
    let text_owned = regex(r"~~(.+?)~~")
        .replace_all(&text_owned, "$1")
        .into_owned();
    let text_owned = regex(r"(?m)^[-*_]{3,}[ \t]*$")
        .replace_all(&text_owned, "[hr]")
        .into_owned();

    // Blockquotes.
    let lines: Vec<&str> = text_owned.split('\n').collect();
    let mut out_lines: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().starts_with("> ") {
            let mut quote_lines: Vec<String> = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with("> ") {
                let stripped = regex(r"^>\s*").replace(lines[i].trim(), "");
                quote_lines.push(stripped.into_owned());
                i += 1;
            }
            out_lines.push(format!("[qt]{}[/qt]", quote_lines.join("\n")));
            continue;
        }
        out_lines.push(line.to_string());
        i += 1;
    }
    let text_owned = out_lines.join("\n");

    // Markdown tables -> bullet list.
    let lines: Vec<&str> = text_owned.split('\n').collect();
    let mut out_lines: Vec<String> = Vec::new();
    let table_row = regex(r"^\|.+\|$");
    let separator = regex(r"^\|[-| \t:]+\|$");
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if table_row.is_match(trimmed) {
            let header_line = line;
            let header_parts: Vec<&str> = header_line.split('|').collect();
            let header_cells: Vec<String> = if header_parts.len() >= 2 {
                header_parts[1..header_parts.len() - 1]
                    .iter()
                    .map(|c| c.trim().to_string())
                    .collect()
            } else {
                Vec::new()
            };
            if header_cells.is_empty() {
                out_lines.push(header_line.to_string());
                i += 1;
                continue;
            }
            if i + 1 >= lines.len() || !separator.is_match(lines[i + 1].trim()) {
                out_lines.push(header_line.to_string());
                i += 1;
                continue;
            }
            i += 2;
            let mut has_data = false;
            while i < lines.len() && table_row.is_match(lines[i].trim()) {
                let row_line = lines[i];
                if separator.is_match(row_line.trim()) {
                    i += 1;
                    continue;
                }
                let row_parts: Vec<&str> = row_line.split('|').collect();
                let cells: Vec<String> = if row_parts.len() >= 2 {
                    row_parts[1..row_parts.len() - 1]
                        .iter()
                        .map(|c| c.trim().to_string())
                        .collect()
                } else {
                    Vec::new()
                };
                if !cells.is_empty() {
                    let mut parts: Vec<String> = Vec::new();
                    for (h, v) in header_cells.iter().zip(cells.iter()) {
                        parts.push(format!("{h}: {v}"));
                    }
                    out_lines.push(format!("• {}", parts.join(" | ")));
                    has_data = true;
                }
                i += 1;
            }
            if !has_data {
                out_lines.push(header_line.to_string());
            }
            continue;
        }
        out_lines.push(line.to_string());
        i += 1;
    }
    let text_owned = out_lines.join("\n");

    restore_placeholders(text_owned, &placeholders)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_markdown_matches_v1_examples() {
        assert_eq!(md_to_slack_mrkdwn("**bold**"), "*bold*");
        assert_eq!(md_to_slack_mrkdwn("***both***"), "*_both_*");
        assert_eq!(md_to_slack_mrkdwn("*italic*"), "_italic_");
        assert_eq!(md_to_slack_mrkdwn("# heading"), "*heading*");
        assert_eq!(
            md_to_slack_mrkdwn("[docs](https://example.com)"),
            "<https://example.com|docs>"
        );
        assert_eq!(md_to_slack_mrkdwn("~~gone~~"), "~gone~");
        assert_eq!(md_to_slack_mrkdwn("- item"), "• item");
        assert_eq!(md_to_slack_mrkdwn("`**keep**`"), "`**keep**`");
    }

    #[test]
    fn chatwork_markdown_matches_v1_examples() {
        assert_eq!(md_to_chatwork("**bold**"), "bold");
        assert_eq!(
            md_to_chatwork("[docs](https://example.com)"),
            "docs ( https://example.com )"
        );
        assert_eq!(
            md_to_chatwork("# heading"),
            "[info][title]heading[/title][/info]"
        );
        assert_eq!(md_to_chatwork("---"), "[hr]");
        assert_eq!(
            md_to_chatwork("> quote\n> second"),
            "[qt]quote\nsecond[/qt]"
        );
    }

    #[test]
    fn discord_truncates_at_2000_characters() {
        let long = "あ".repeat(2001);
        let converted = md_to_discord(&long);
        assert_eq!(converted.chars().count(), 2000);
        assert!(converted.ends_with("..."));
    }
}
