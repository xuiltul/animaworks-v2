//! Interactive request / internal-server helpers for `call_human`
//! (v1 `core/notification/interactive.py`, `reply_routing.py`, `channels/web.py`).
use crate::rt::internal_auth::{ENV, HEADER};
use crate::rt::state::{format_iso, parse_iso_aware};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, FixedOffset, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

const DEFAULT_SERVER_URL: &str = "http://localhost:18500";
const MAX_AGE_DAYS: f64 = 7.0;

#[derive(Debug, Clone)]
pub(crate) struct ServerConfig {
    pub base_url: String,
    pub token: Option<String>,
}

impl ServerConfig {
    pub(crate) fn from_ctx(data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        let base = env_value(env, "ANIMAWORKS_SERVER_URL")
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
        let mut token = env_value(env, ENV).map(|v| v.trim().to_string());
        if token.as_deref().is_none_or(str::is_empty) {
            token = fs::read_to_string(data_dir.join("run").join("internal_api.auth"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
        Self {
            base_url: base,
            token,
        }
    }
}

fn env_value(env: &BTreeMap<String, String>, key: &str) -> Option<String> {
    if let Some(value) = env.get(key)
        && !value.is_empty()
    {
        return Some(value.clone());
    }
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

#[derive(Debug, Clone)]
pub(crate) struct ServerResponse {
    pub status: u16,
    pub body: String,
}

pub(crate) fn post_server_json(
    server: &ServerConfig,
    path: &str,
    payload: &Value,
    timeout_secs: f64,
) -> Result<ServerResponse, String> {
    let url = format!(
        "{}/{}",
        server.base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = server.token.as_deref()
        && !token.is_empty()
        && let Ok(value) = reqwest::header::HeaderValue::from_str(token)
        && let Ok(name) = reqwest::header::HeaderName::from_bytes(HEADER.as_bytes())
    {
        headers.insert(name, value);
    }
    let client = reqwest::Client::new();
    let (status, body) = run_async(async {
        let response = client
            .post(&url)
            .headers(headers)
            .json(payload)
            .timeout(Duration::from_secs_f64(timeout_secs.max(0.001)))
            .send()
            .await?;
        let status = response.status().as_u16();
        let body = response.text().await?;
        Ok::<(u16, String), reqwest::Error>((status, body))
    })?
    .map_err(|err| error_class(&err))?;
    Ok(ServerResponse { status, body })
}

fn error_class(err: &reqwest::Error) -> String {
    if err.is_timeout() {
        "ReadTimeout".to_string()
    } else if err.is_connect() {
        "ConnectError".to_string()
    } else {
        "RequestError".to_string()
    }
}

fn run_async<F: std::future::Future>(future: F) -> Result<F::Output, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "RequestError".to_string())?;
    Ok(runtime.block_on(future))
}

/// Python `httpx.HTTPStatusError` string representation for a status/url.
pub(crate) fn httpx_status_error(status: u16, url: &str) -> String {
    let kind = if status >= 500 { "Server" } else { "Client" };
    let reason = reason_phrase(status);
    format!(
        "{kind} error '{status} {reason}' for url '{url}'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{status}"
    )
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

pub(crate) fn response_json(response: &ServerResponse) -> Option<Value> {
    serde_json::from_str(&response.body).ok()
}

pub(crate) fn utc_iso(now: DateTime<FixedOffset>) -> String {
    let utc = now
        .with_timezone(&Utc)
        .with_timezone(&FixedOffset::east_opt(0).expect("utc"));
    format_iso(&utc)
}

#[derive(Debug, Clone)]
pub struct InteractionRequest {
    pub callback_id: String,
    pub anima_name: String,
    pub category: String,
    pub options: Vec<String>,
    pub allowed_users: Value,
    pub metadata: Value,
    pub created_at: String,
    pub approval_token: String,
    pub message_ts: Map<String, Value>,
}

impl InteractionRequest {
    pub fn from_value(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let callback_id = obj.get("callback_id")?.as_str()?.to_string();
        let anima_name = obj.get("anima_name")?.as_str()?.to_string();
        let category = obj.get("category")?.as_str()?.to_string();
        let options = obj
            .get("options")?
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        let allowed_users = obj
            .get("allowed_users")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        let metadata = obj
            .get("metadata")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        let created_at = obj.get("created_at").and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            _ => None,
        })?;
        let approval_token = obj.get("approval_token")?.as_str()?.to_string();
        let message_ts = obj
            .get("message_ts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Some(Self {
            callback_id,
            anima_name,
            category,
            options,
            allowed_users,
            metadata,
            created_at,
            approval_token,
            message_ts,
        })
    }

    pub fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "callback_id".into(),
            Value::String(self.callback_id.clone()),
        );
        obj.insert("anima_name".into(), Value::String(self.anima_name.clone()));
        obj.insert("category".into(), Value::String(self.category.clone()));
        obj.insert(
            "options".into(),
            Value::Array(self.options.iter().cloned().map(Value::String).collect()),
        );
        obj.insert("allowed_users".into(), self.allowed_users.clone());
        obj.insert("metadata".into(), self.metadata.clone());
        obj.insert("created_at".into(), Value::String(self.created_at.clone()));
        obj.insert(
            "approval_token".into(),
            Value::String(self.approval_token.clone()),
        );
        obj.insert("message_ts".into(), Value::Object(self.message_ts.clone()));
        Value::Object(obj)
    }
}

pub(crate) enum InteractionCreateError {
    ValueError(String),
    OSError(String),
}

pub(crate) struct InteractionCreateInput<'a> {
    pub anima_name: &'a str,
    pub category: &'a str,
    pub options: &'a [String],
    pub allowed_users: Option<&'a Value>,
    pub callback_id: &'a str,
}

pub(crate) fn create_interaction_resilient(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    now: DateTime<FixedOffset>,
    input: &InteractionCreateInput<'_>,
) -> Result<InteractionRequest, InteractionCreateError> {
    let server = ServerConfig::from_ctx(data_dir, env);
    let allowed_value = match input.allowed_users {
        Some(value) => value.clone(),
        None => Value::Null,
    };
    let payload = json!({
        "anima_name": input.anima_name,
        "category": input.category,
        "options": input.options,
        "allowed_users": allowed_value,
        "callback_id": input.callback_id,
    });
    if let Ok(response) =
        post_server_json(&server, "/api/internal/interaction/create", &payload, 10.0)
    {
        if response.status == 409 {
            let detail = response_json(&response)
                .and_then(|v| v.get("detail").cloned())
                .map(|v| match v {
                    Value::String(s) => s,
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "callback_id already in use".to_string());
            return Err(InteractionCreateError::ValueError(detail));
        }
        if (200..300).contains(&response.status)
            && let Some(value) = response_json(&response)
            && let Some(request) = value
                .get("request")
                .and_then(InteractionRequest::from_value)
        {
            return Ok(request);
        }
    }
    create_interaction_local(data_dir, now, input)
}

fn create_interaction_local(
    data_dir: &Path,
    now: DateTime<FixedOffset>,
    input: &InteractionCreateInput<'_>,
) -> Result<InteractionRequest, InteractionCreateError> {
    let path = data_dir.join("run").join("interaction_map.json");
    let mut data = read_interaction_map(&path);
    let entries = data
        .entry("entries".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entries.is_object() {
        *entries = Value::Object(Map::new());
    }
    let entries_obj = entries.as_object_mut().expect("object");
    let explicit = input.callback_id.trim();
    let cid = if explicit.is_empty() {
        let mut candidate = token_urlsafe_16();
        while entries_obj.contains_key(&candidate) {
            candidate = token_urlsafe_16();
        }
        candidate
    } else {
        if entries_obj.contains_key(explicit) {
            return Err(InteractionCreateError::ValueError(format!(
                "callback_id already in use: '{explicit}'"
            )));
        }
        explicit.to_string()
    };
    let approval_token = compute_approval_token(data_dir, &cid);
    let created_at = utc_iso(now).replace("+00:00", "Z");
    let request = InteractionRequest {
        callback_id: cid.clone(),
        anima_name: input.anima_name.to_string(),
        category: input.category.to_string(),
        options: input.options.to_vec(),
        allowed_users: input
            .allowed_users
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new())),
        metadata: Value::Object(Map::new()),
        created_at,
        approval_token,
        message_ts: Map::new(),
    };
    let mut entry = Map::new();
    entry.insert("resolved".into(), Value::Bool(false));
    entry.insert("request".into(), request.to_value());
    entry.insert("result".into(), Value::Null);
    entries_obj.insert(cid, Value::Object(entry));
    let top = Value::Object(data);
    let encoded = serde_json::to_string_pretty(&top).unwrap_or_else(|_| "{}".to_string());
    let write_result = super::interaction_store::write_map_text(&path, &encoded);
    if let Err(err) = write_result {
        return Err(InteractionCreateError::OSError(err.to_string()));
    }
    Ok(request)
}

fn read_interaction_map(path: &Path) -> Map<String, Value> {
    let Some(text) = super::interaction_store::read_map_text(path) else {
        return Map::new();
    };
    if text.trim().is_empty() {
        return Map::new();
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(obj)) => obj,
        _ => Map::new(),
    }
}

pub(crate) fn token_urlsafe_16() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = fs::File::open("/dev/urandom")
        && file.read_exact(&mut bytes).is_ok()
    {
        return URL_SAFE_NO_PAD.encode(bytes);
    }
    let seed = format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        std::thread::current().name().unwrap_or("")
    );
    let digest = Sha256::digest(seed.as_bytes());
    URL_SAFE_NO_PAD.encode(&digest[..16])
}

pub(crate) fn compute_approval_token(data_dir: &Path, callback_id: &str) -> String {
    let mut key = Vec::new();
    if let Ok(text) = fs::read_to_string(data_dir.join("auth.json"))
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
        && let Some(secret) = obj.get("secret_key").and_then(Value::as_str)
    {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            key = trimmed.as_bytes().to_vec();
        }
    }
    if key.is_empty() {
        let resolved = fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        key = Sha256::digest(resolved.to_string_lossy().as_bytes()).to_vec();
    }
    let mut normalized = key;
    if normalized.len() > 64 {
        normalized = Sha256::digest(&normalized).to_vec();
    }
    normalized.resize(64, 0);
    let mut ipad = vec![0x36u8; 64];
    let mut opad = vec![0x5cu8; 64];
    for (i, byte) in normalized.iter().enumerate() {
        ipad[i] ^= *byte;
        opad[i] ^= *byte;
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(callback_id.as_bytes());
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_digest);
    outer
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

pub(crate) fn update_interaction_message_ts_resilient(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    callback_id: &str,
    platform: &str,
    ts: &str,
) {
    let server = ServerConfig::from_ctx(data_dir, env);
    let payload = json!({
        "callback_id": callback_id,
        "platform": platform,
        "ts": ts,
    });
    if let Ok(response) = post_server_json(
        &server,
        "/api/internal/interaction/message-ts",
        &payload,
        10.0,
    ) && (200..300).contains(&response.status)
    {
        return;
    }
    update_interaction_message_ts_local(data_dir, callback_id, platform, ts);
}

fn update_interaction_message_ts_local(
    data_dir: &Path,
    callback_id: &str,
    platform: &str,
    ts: &str,
) {
    let path = data_dir.join("run").join("interaction_map.json");
    let mut data = read_interaction_map(&path);
    let Some(entries) = data.get_mut("entries").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(entry) = entries.get_mut(callback_id).and_then(Value::as_object_mut) else {
        return;
    };
    let Some(request) = entry.get_mut("request").and_then(Value::as_object_mut) else {
        return;
    };
    let message_ts = request
        .entry("message_ts".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !message_ts.is_object() {
        *message_ts = Value::Object(Map::new());
    }
    if let Some(map) = message_ts.as_object_mut() {
        map.insert(platform.to_string(), Value::String(ts.to_string()));
    }
    if let Ok(encoded) = serde_json::to_string_pretty(&Value::Object(data)) {
        let _ = super::interaction_store::write_map_text(&path, &encoded);
    }
}

pub(crate) struct NotificationMapping<'a> {
    pub ts: &'a str,
    pub channel: &'a str,
    pub anima_name: &'a str,
    pub notification_text: &'a str,
    pub callback_id: &'a str,
    pub notification_key: &'a str,
}

pub(crate) fn save_notification_mapping_resilient(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    now: DateTime<FixedOffset>,
    mapping: &NotificationMapping<'_>,
) -> bool {
    if save_notification_mapping_local(data_dir, now, mapping) {
        return true;
    }
    let server = ServerConfig::from_ctx(data_dir, env);
    let text: String = mapping.notification_text.chars().take(2000).collect();
    let payload = json!({
        "ts": mapping.ts,
        "channel": mapping.channel,
        "anima_name": mapping.anima_name,
        "notification_text": text,
        "callback_id": mapping.callback_id,
        "notification_key": mapping.notification_key,
    });
    match post_server_json(
        &server,
        "/api/internal/notification-mapping",
        &payload,
        10.0,
    ) {
        Ok(response) if (200..300).contains(&response.status) => response_json(&response)
            .and_then(|v| v.get("ok").and_then(Value::as_bool))
            .unwrap_or(false),
        _ => false,
    }
}

pub(crate) fn save_notification_mapping_local(
    data_dir: &Path,
    now: DateTime<FixedOffset>,
    mapping: &NotificationMapping<'_>,
) -> bool {
    let path = data_dir.join("run").join("notification_map.json");
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let raw = fs::read_to_string(&path).unwrap_or_default();
        let mut data = if raw.trim().is_empty() {
            Map::new()
        } else {
            match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(obj)) => obj,
                _ => Map::new(),
            }
        };
        let mut entry = Map::new();
        entry.insert(
            "anima".into(),
            Value::String(mapping.anima_name.to_string()),
        );
        entry.insert("channel".into(), Value::String(mapping.channel.to_string()));
        entry.insert("created_at".into(), Value::String(utc_iso(now)));
        if !mapping.notification_text.is_empty() {
            entry.insert(
                "notification_text".into(),
                Value::String(mapping.notification_text.chars().take(2000).collect()),
            );
        }
        if !mapping.callback_id.is_empty() {
            entry.insert(
                "callback_id".into(),
                Value::String(mapping.callback_id.to_string()),
            );
        }
        if !mapping.notification_key.is_empty() {
            entry.insert(
                "notification_key".into(),
                Value::String(mapping.notification_key.to_string()),
            );
        }
        data.insert(mapping.ts.to_string(), Value::Object(entry));
        prune_old_entries(&mut data, now);
        let encoded =
            serde_json::to_string_pretty(&Value::Object(data)).unwrap_or_else(|_| "{}".to_string());
        fs::write(&path, encoded)?;
        Ok(())
    })();
    result.is_ok()
}

fn prune_old_entries(data: &mut Map<String, Value>, now: DateTime<FixedOffset>) {
    let now_utc = now.with_timezone(&Utc);
    let stale: Vec<String> = data
        .iter()
        .filter_map(|(ts, entry)| {
            let created = entry
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_iso_aware);
            let stale = match created {
                Some(created) => {
                    let delta = now_utc.signed_duration_since(created.with_timezone(&Utc));
                    delta.num_microseconds().unwrap_or(i64::MAX) as f64 / 1_000_000.0 / 86400.0
                        > MAX_AGE_DAYS
                }
                None => true,
            };
            stale.then(|| ts.clone())
        })
        .collect();
    for ts in stale {
        data.remove(&ts);
    }
}

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::config::load_config;
use crate::rt::messenger::{ExternalReceive, Messenger};
use crate::rt::slack::human::{
    HumanRecord, find_notified_for_notification, record_human, resolve_approval_person,
    resolve_slack_person,
};
use crate::rt::slack::inbound::SlackInboundState;

/// Input for v1 `deliver_notification_reply` (core/notification/reply_routing.py).
pub(crate) struct NotificationReplyInput<'a> {
    pub target: &'a str,
    pub text: &'a str,
    pub shared_dir: &'a Path,
    pub data_dir: &'a Path,
    pub actor: &'a str,
    pub source: &'a str,
    pub source_message_id: &'a str,
    pub external_user_id: &'a str,
    pub external_channel_id: &'a str,
    pub external_thread_ts: &'a str,
    pub thread_context: &'a str,
    pub notification_id: &'a str,
    pub callback_id: &'a str,
    pub notification_key: &'a str,
}

fn resolve_discord_person(
    config: &crate::rt::config::Config,
    external_user_id: &str,
) -> Option<String> {
    if external_user_id.is_empty() {
        return None;
    }
    config
        .external_messaging
        .user_aliases
        .iter()
        .find_map(|(name, alias)| {
            let id = alias.discord_user_id.trim();
            (!id.is_empty() && id == external_user_id).then(|| name.clone())
        })
}

fn deliver_notification_reply_blocking(input: NotificationReplyInput<'_>, clock: Clock) -> bool {
    let reply: String = input.text.trim().chars().take(4000).collect();
    if input.target.is_empty() || reply.is_empty() {
        return false;
    }
    let shared_dir = input.shared_dir;
    let messenger = match Messenger::with_clock_arc(shared_dir, input.target, clock.clone()) {
        Ok(messenger) => messenger,
        Err(_) => return false,
    };
    let content = format!("{}{}", input.thread_context, reply);
    let external_thread_ts = if input.external_thread_ts.is_empty() {
        input.notification_id
    } else {
        input.external_thread_ts
    };
    let message = match messenger.receive_external(ExternalReceive {
        content: &content,
        source: input.source,
        source_message_id: input.source_message_id,
        external_user_id: input.external_user_id,
        external_channel_id: input.external_channel_id,
        external_thread_ts,
        intent: "question",
    }) {
        Ok(message) => message,
        Err(_) => return false,
    };

    if let Some(message) = message.as_ref() {
        let config = load_config(Some(input.data_dir)).unwrap_or_default();
        let state = SlackInboundState::new(input.data_dir).with_clock_arc(clock.clone());
        let (person, human_via) = match input.source {
            "slack" => (
                resolve_slack_person(&config, input.external_user_id),
                "slack_thread",
            ),
            "discord" => (
                resolve_discord_person(&config, input.external_user_id),
                "notification_reply",
            ),
            _ => (
                resolve_approval_person(&state, input.actor, Some(input.target)),
                "notification_reply",
            ),
        };
        if let Some(person) = person {
            let about = find_notified_for_notification(
                &state,
                &config,
                input.notification_key,
                input.callback_id,
            );
            let reference = if message.id.is_empty() {
                None
            } else {
                Some(message.id.as_str())
            };
            let _ = record_human(
                &state,
                &config,
                HumanRecord {
                    person: &person,
                    anima: input.target,
                    text: &reply,
                    via: human_via,
                    about: about.as_deref(),
                    reference,
                },
            );
        }
    }

    let anima_dir = input.data_dir.join("animas").join(input.target);
    let logger = ActivityLogger::with_clock_arc(&anima_dir, clock);
    let mut meta = Map::new();
    if !input.external_thread_ts.is_empty() {
        meta.insert(
            "thread_ts".into(),
            Value::String(input.external_thread_ts.to_string()),
        );
    }
    if !input.notification_id.is_empty() {
        meta.insert(
            "notification_id".into(),
            Value::String(input.notification_id.to_string()),
        );
    }
    if !input.callback_id.is_empty() {
        meta.insert(
            "callback_id".into(),
            Value::String(input.callback_id.to_string()),
        );
    }
    let from_person = if !input.actor.is_empty() {
        input.actor.to_string()
    } else if !input.external_user_id.is_empty() {
        input.external_user_id.to_string()
    } else {
        "human".to_string()
    };
    let _ = logger.log(
        "human_reply",
        ActivityFields {
            content: reply,
            from_person,
            via: input.source.to_string(),
            ctx: Some("chat".into()),
            meta,
            safe: true,
            ..ActivityFields::default()
        },
    );
    true
}

/// v1 `deliver_notification_reply`: write an external reply into the target's inbox,
/// best-effort timeline human item and activity log.
pub(crate) async fn deliver_notification_reply(
    input: NotificationReplyInput<'_>,
    clock: Clock,
) -> bool {
    let target = input.target.to_string();
    let text = input.text.to_string();
    let shared_dir = input.shared_dir.to_path_buf();
    let data_dir = input.data_dir.to_path_buf();
    let actor = input.actor.to_string();
    let source = input.source.to_string();
    let source_message_id = input.source_message_id.to_string();
    let external_user_id = input.external_user_id.to_string();
    let external_channel_id = input.external_channel_id.to_string();
    let external_thread_ts = input.external_thread_ts.to_string();
    let thread_context = input.thread_context.to_string();
    let notification_id = input.notification_id.to_string();
    let callback_id = input.callback_id.to_string();
    let notification_key = input.notification_key.to_string();
    tokio::task::spawn_blocking(move || {
        deliver_notification_reply_blocking(
            NotificationReplyInput {
                target: &target,
                text: &text,
                shared_dir: &shared_dir,
                data_dir: &data_dir,
                actor: &actor,
                source: &source,
                source_message_id: &source_message_id,
                external_user_id: &external_user_id,
                external_channel_id: &external_channel_id,
                external_thread_ts: &external_thread_ts,
                thread_context: &thread_context,
                notification_id: &notification_id,
                callback_id: &callback_id,
                notification_key: &notification_key,
            },
            clock,
        )
    })
    .await
    .unwrap_or(false)
}

/// v1 `_resolve_callback_text_reply`: resolve an interactive request when the reply
/// is a 1-based option index.
pub(crate) async fn resolve_callback_text_reply(
    data_dir: &Path,
    callback_id: &str,
    text: &str,
    actor: &str,
    clock: Clock,
) -> bool {
    if callback_id.is_empty() || text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Ok(index) = text.parse::<usize>() else {
        return false;
    };
    if index == 0 {
        return false;
    }
    let data_dir = data_dir.to_path_buf();
    let callback_id = callback_id.to_string();
    let actor = actor.to_string();
    tokio::task::spawn_blocking(move || {
        let state = SlackInboundState::new(&data_dir).with_clock_arc(clock.clone());
        let router = crate::rt::comms::interaction_store::InteractionRouter::with_clock_arc(
            &data_dir, clock,
        );
        let Ok(Some(request)) = router.lookup(&callback_id) else {
            return false;
        };
        let idx = index - 1;
        if idx >= request.options.len() {
            return false;
        }
        let decision = request.options[idx].clone();
        router
            .resolve(
                &state,
                crate::rt::comms::interaction_store::ResolveArgs {
                    callback_id,
                    decision,
                    actor,
                    source: "text_reply".to_string(),
                    comment: String::new(),
                },
            )
            .ok()
            .flatten()
            .is_some()
    })
    .await
    .unwrap_or(false)
}
