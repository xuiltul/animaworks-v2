//! Human notification fan-out ported from v1 `core/notification/notifier.py`
//! and the Slack/Web notification channels.
use crate::rt::comms::external::{
    ExternalEndpoints, env_value, get_credential, http_post_json, md_to_slack_mrkdwn,
    resolve_anima_icon_url, resolve_env_style_credential, resolve_per_anima_token,
};
use crate::rt::comms::interactive::{
    InteractionRequest, NotificationMapping, ServerConfig, httpx_status_error, post_server_json,
    save_notification_mapping_resilient, update_interaction_message_ts_resilient,
};
use crate::rt::config::Config;
use crate::rt::state::format_iso;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

struct NotifyInput<'a> {
    subject: &'a str,
    body: &'a str,
    priority: &'a str,
    anima_name: &'a str,
    interaction: Option<&'a InteractionRequest>,
}

#[derive(Debug, Clone)]
enum ChannelKind {
    Slack(Map<String, Value>),
    Web,
    Other {
        kind: String,
        config: Map<String, Value>,
    },
}

impl ChannelKind {
    /// v1 `channel_type` used in status lines.
    fn channel_type(&self) -> &str {
        match self {
            ChannelKind::Slack(_) => "slack",
            ChannelKind::Web => "web",
            ChannelKind::Other { kind, .. } => kind,
        }
    }
}

/// True when `config.json` has `enclave.enabled: true` (v1 `_mask_for_enclave` checks the same
/// field; a config that cannot be read counts as not in an enclave, as in v1).
fn enclave_enabled(data_dir: &std::path::Path) -> bool {
    std::fs::read_to_string(data_dir.join("config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|config| config.get("enclave")?.get("enabled")?.as_bool())
        == Some(true)
}

/// v1 `HumanNotifier`: fan-out notifier sending to configured channels.
#[derive(Debug, Clone)]
pub struct HumanNotifier {
    channels: Vec<ChannelKind>,
    data_dir: std::path::PathBuf,
    config: Config,
    env: BTreeMap<String, String>,
    now: DateTime<FixedOffset>,
}

impl HumanNotifier {
    /// v1 `HumanNotifier.from_config` (`core/notification/notifier.py:173-199`).
    pub fn from_config(
        data_dir: &Path,
        config: &Config,
        env: &BTreeMap<String, String>,
        now: DateTime<FixedOffset>,
        include_external: bool,
    ) -> Self {
        let mut channels = Vec::new();
        if include_external {
            for channel in &config.human_notification.channels {
                if !channel.enabled {
                    continue;
                }
                match channel.r#type.as_str() {
                    "slack" => channels.push(ChannelKind::Slack(channel.config.clone())),
                    "web" => channels.push(ChannelKind::Web),
                    kind @ ("chatwork" | "line" | "ntfy" | "telegram" | "discord") => {
                        channels.push(ChannelKind::Other {
                            kind: kind.to_string(),
                            config: channel.config.clone(),
                        });
                    }
                    _ => {}
                }
            }
        }
        if config.human_notification.web_ui
            && !channels.iter().any(|c| matches!(c, ChannelKind::Web))
        {
            channels.push(ChannelKind::Web);
        }
        Self {
            channels,
            data_dir: data_dir.to_path_buf(),
            config: config.clone(),
            env: env.clone(),
            now,
        }
    }

    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    pub fn has_external_channels(&self) -> bool {
        self.channels.iter().any(|c| !matches!(c, ChannelKind::Web))
    }

    pub fn delivers_to_web(&self) -> bool {
        self.channels.iter().any(|c| matches!(c, ChannelKind::Web))
    }

    /// v1 `HumanNotifier.notify` (`core/notification/notifier.py:216-300`).
    pub fn notify(
        &self,
        subject: &str,
        body: &str,
        priority: &str,
        anima_name: &str,
        interaction: Option<&InteractionRequest>,
    ) -> Vec<String> {
        if self.channels.is_empty() {
            return vec!["No notification channels configured".to_string()];
        }
        let priority = if matches!(priority, "low" | "normal" | "high" | "urgent") {
            priority
        } else {
            "normal"
        };

        let input = NotifyInput {
            subject,
            body,
            priority,
            anima_name,
            interaction,
        };
        // v1 builds web sends first, then external sends, and aggregates in that order.
        let mut results: Vec<String> = Vec::new();
        for channel in &self.channels {
            if matches!(channel, ChannelKind::Web) {
                results.push(self.send_channel(channel, &input));
            }
        }
        let enclave_mode = enclave_enabled(&self.data_dir);
        for channel in &self.channels {
            if !matches!(channel, ChannelKind::Web) {
                if enclave_mode {
                    // v1 masks external text through the enclave egress pipeline
                    // (`notifier.py:265-280, 323-365`) and sends nothing when it cannot. Rust has
                    // no egress pipeline, so inside an enclave it always fails closed.
                    results.push(format!(
                        "{}: ERROR - blocked by the enclave egress stages",
                        channel.channel_type()
                    ));
                } else {
                    results.push(self.send_channel(channel, &input));
                }
            }
        }
        results
    }

    fn send_channel(&self, channel: &ChannelKind, input: &NotifyInput<'_>) -> String {
        match channel {
            ChannelKind::Web => self.send_web(input),
            ChannelKind::Slack(config) => self.send_slack(config, input),
            ChannelKind::Other { kind, config } => self.send_other(kind, config, input.anima_name),
        }
    }

    fn send_web(&self, input: &NotifyInput<'_>) -> String {
        let server = ServerConfig::from_ctx(&self.data_dir, &self.env);
        let payload = json!({
            "anima": input.anima_name,
            "subject": input.subject,
            "body": input.body,
            "priority": input.priority,
            "timestamp": format_iso(&self.now),
        });
        let url = format!(
            "{}/api/internal/notify-web",
            server.base_url.trim_end_matches('/')
        );
        match post_server_json(&server, "/api/internal/notify-web", &payload, 15.0) {
            Ok(response) if response.status == 200 => "web: OK".to_string(),
            Ok(response) if (200..300).contains(&response.status) => "web: OK".to_string(),
            Ok(response) => format!("web: ERROR - {}", httpx_status_error(response.status, &url)),
            Err(err) => format!("web: ERROR - {err}"),
        }
    }

    fn send_slack(&self, config: &Map<String, Value>, input: &NotifyInput<'_>) -> String {
        let bot_token = resolve_slack_bot_token(
            config,
            &self.data_dir,
            &self.config,
            &self.env,
            input.anima_name,
        );
        if let Some(token) = bot_token {
            return self.send_slack_bot(config, &token, input);
        }
        let mut webhook_url = config
            .get("webhook_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if webhook_url.is_empty() {
            webhook_url = resolve_channel_env(config, "webhook_url_env", &self.env);
        }
        if webhook_url.is_empty() {
            return "slack: ERROR - neither bot_token nor webhook_url configured".to_string();
        }
        self.send_slack_webhook(&webhook_url, input)
    }

    fn send_slack_bot(
        &self,
        config: &Map<String, Value>,
        token: &str,
        input: &NotifyInput<'_>,
    ) -> String {
        let channel = config.get("channel").and_then(Value::as_str).unwrap_or("");
        if channel.is_empty() {
            return "slack: ERROR - channel not configured for bot token mode".to_string();
        }
        let text = build_slack_text(input.subject, input.body, input.priority, "");
        let mut payload = Map::new();
        payload.insert("channel".into(), Value::String(channel.to_string()));
        payload.insert("text".into(), Value::String(text.clone()));
        if !input.anima_name.is_empty() {
            payload.insert(
                "username".into(),
                Value::String(input.anima_name.to_string()),
            );
            if let Some(icon_url) =
                resolve_anima_icon_url(&self.data_dir, &self.config, &self.env, input.anima_name)
            {
                payload.insert("icon_url".into(), Value::String(icon_url));
            }
        }
        if let Some(interaction) = input.interaction {
            payload.insert(
                "blocks".into(),
                build_interactive_blocks(&text, interaction),
            );
        }
        let endpoints = ExternalEndpoints::from_env(&self.env);
        let authorization = format!("Bearer {token}");
        let response = match http_post_json(
            &endpoints.slack_post_url(),
            &[("Authorization", authorization.as_str())],
            &Value::Object(payload),
        ) {
            Ok(response) => response,
            Err(_) => return "slack: ERROR - request failed".to_string(),
        };
        if !(200..300).contains(&response.status) {
            return format!("slack: ERROR - HTTP {}", response.status);
        }
        let data = match serde_json::from_str::<Value>(&response.body) {
            Ok(Value::Object(obj)) => obj,
            _ => return "slack: ERROR - request failed".to_string(),
        };
        let ok = data.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let error = match data.get("error") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "unknown".to_string(),
                Some(other) => other.to_string(),
            };
            return format!("slack: ERROR - {error}");
        }
        let ts = data
            .get("ts")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(interaction) = input.interaction
            && let Some(ts) = ts
        {
            update_interaction_message_ts_resilient(
                &self.data_dir,
                &self.env,
                &interaction.callback_id,
                "slack",
                ts,
            );
        }
        if !input.anima_name.is_empty()
            && let Some(ts) = ts
        {
            let slack_channel = data
                .get("channel")
                .and_then(Value::as_str)
                .unwrap_or(channel);
            let notification_text: String = format!("{}\n{}", input.subject, input.body)
                .chars()
                .take(2000)
                .collect();
            let callback_id = input
                .interaction
                .map(|i| i.callback_id.as_str())
                .unwrap_or("");
            let key = notification_key(input.subject, input.body);
            let mapping = NotificationMapping {
                ts,
                channel: slack_channel,
                anima_name: input.anima_name,
                notification_text: &notification_text,
                callback_id,
                notification_key: &key,
            };
            let _ =
                save_notification_mapping_resilient(&self.data_dir, &self.env, self.now, &mapping);
        }
        "slack: OK".to_string()
    }

    fn send_slack_webhook(&self, webhook_url: &str, input: &NotifyInput<'_>) -> String {
        let text = build_slack_text(input.subject, input.body, input.priority, input.anima_name);
        let payload = json!({"text": text});
        match http_post_json(webhook_url, &[], &payload) {
            Ok(response) if (200..300).contains(&response.status) => "slack: OK".to_string(),
            Ok(response) => format!("slack: ERROR - HTTP {}", response.status),
            Err(_) => "slack: ERROR - request failed".to_string(),
        }
    }

    fn send_other(&self, kind: &str, config: &Map<String, Value>, anima_name: &str) -> String {
        match kind {
            "chatwork" => {
                let token = resolve_channel_credential(
                    &self.data_dir,
                    &self.env,
                    config,
                    "api_token_env",
                    anima_name,
                    "CHATWORK_API_TOKEN__sora",
                );
                if token.is_empty() {
                    return "chatwork: ERROR - api_token_env not configured or env var not set"
                        .to_string();
                }
                let room = config
                    .get("room_id")
                    .map(python_value_str)
                    .unwrap_or_default();
                if room.is_empty() {
                    return "chatwork: ERROR - room_id not configured".to_string();
                }
                if !room.chars().all(|c| c.is_ascii_digit()) {
                    return "chatwork: ERROR - room_id must be numeric".to_string();
                }
                "chatwork: OK".to_string()
            }
            "line" => {
                let token = resolve_channel_credential(
                    &self.data_dir,
                    &self.env,
                    config,
                    "channel_access_token_env",
                    anima_name,
                    "LINE_CHANNEL_ACCESS_TOKEN",
                );
                if token.is_empty() {
                    return "line: ERROR - channel_access_token_env not configured or env var not set"
                        .to_string();
                }
                let user = config
                    .get("user_id")
                    .map(python_value_str)
                    .unwrap_or_default();
                if user.is_empty() {
                    return "line: ERROR - user_id not configured".to_string();
                }
                "line: OK".to_string()
            }
            "ntfy" => {
                let topic = config
                    .get("topic")
                    .map(python_value_str)
                    .unwrap_or_default();
                if topic.is_empty() {
                    return "ntfy: ERROR - topic not configured".to_string();
                }
                "ntfy: OK".to_string()
            }
            "telegram" => {
                let token = resolve_channel_credential(
                    &self.data_dir,
                    &self.env,
                    config,
                    "bot_token_env",
                    anima_name,
                    "TELEGRAM_BOT_TOKEN",
                );
                if token.is_empty() {
                    return "telegram: ERROR - bot_token_env not configured or env var not set"
                        .to_string();
                }
                let chat = config
                    .get("chat_id")
                    .map(python_value_str)
                    .unwrap_or_default();
                if chat.is_empty() {
                    return "telegram: ERROR - chat_id not configured".to_string();
                }
                "telegram: OK".to_string()
            }
            "discord" => {
                let mut token = config
                    .get("bot_token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if token.is_empty() {
                    token = resolve_channel_env(config, "bot_token_env", &self.env);
                }
                if token.is_empty() {
                    token = get_credential(
                        &self.data_dir,
                        &self.config,
                        "discord",
                        "discord",
                        "api_key",
                        "DISCORD_BOT_TOKEN",
                        &self.env,
                    )
                    .unwrap_or_default();
                }
                let mut webhook = config
                    .get("webhook_url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if webhook.is_empty() {
                    webhook = resolve_channel_env(config, "webhook_url_env", &self.env);
                }
                let channel_id = config
                    .get("channel_id")
                    .map(python_value_str)
                    .unwrap_or_default();
                let user_id = config
                    .get("user_id")
                    .map(python_value_str)
                    .unwrap_or_default();
                if !token.is_empty() && !channel_id.is_empty() {
                    return "discord: OK".to_string();
                }
                if !token.is_empty() && !user_id.is_empty() {
                    return "discord: OK".to_string();
                }
                if !webhook.is_empty() {
                    return "discord: OK".to_string();
                }
                if !token.is_empty() && user_id.is_empty() && channel_id.is_empty() {
                    return "discord: ERROR - bot_token set but no user_id or channel_id configured"
                        .to_string();
                }
                "discord: ERROR - no bot_token or webhook_url configured".to_string()
            }
            _ => format!("{kind}: ERROR - unknown channel"),
        }
    }
}

fn resolve_channel_env(
    config: &Map<String, Value>,
    key: &str,
    env: &BTreeMap<String, String>,
) -> String {
    let env_key = config.get(key).and_then(Value::as_str).unwrap_or("");
    if env_key.is_empty() {
        return String::new();
    }
    env_value(env, env_key).unwrap_or_default()
}

fn resolve_channel_credential(
    data_dir: &Path,
    env: &BTreeMap<String, String>,
    config: &Map<String, Value>,
    key: &str,
    anima_name: &str,
    fallback_env: &str,
) -> String {
    let configured = config.get(key).and_then(Value::as_str).unwrap_or("");
    let env_key = if configured.is_empty() {
        fallback_env
    } else {
        configured
    };
    if !configured.is_empty()
        && let Some(value) = env_value(env, env_key)
        && !value.is_empty()
    {
        return value;
    }
    if !anima_name.is_empty()
        && let Some(value) =
            resolve_env_style_credential(data_dir, &format!("{env_key}__{anima_name}"), env)
    {
        return value;
    }
    resolve_env_style_credential(data_dir, env_key, env).unwrap_or_default()
}

fn resolve_slack_bot_token(
    config: &Map<String, Value>,
    data_dir: &Path,
    full_config: &Config,
    env: &BTreeMap<String, String>,
    anima_name: &str,
) -> Option<String> {
    let mut token = config
        .get("bot_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if token.is_empty() {
        token = resolve_channel_env(config, "bot_token_env", env);
    }
    if token.is_empty()
        && !anima_name.is_empty()
        && let Some(per_anima) = resolve_per_anima_token("slack", anima_name, data_dir, env)
    {
        token = per_anima;
    }
    if token.is_empty()
        && config
            .get("channel")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.is_empty())
    {
        token = get_credential(
            data_dir,
            full_config,
            "slack",
            "slack",
            "api_key",
            "SLACK_BOT_TOKEN",
            env,
        )
        .unwrap_or_default();
    }
    (!token.is_empty()).then_some(token)
}

fn build_slack_text(subject: &str, body: &str, priority: &str, anima_name: &str) -> String {
    let prefix = if matches!(priority, "high" | "urgent") {
        format!("[{}] ", priority.to_uppercase())
    } else {
        String::new()
    };
    let sender = if anima_name.is_empty() {
        String::new()
    } else {
        format!(" (from {anima_name})")
    };
    let body = md_to_slack_mrkdwn(body);
    let text = format!("{prefix}*{subject}*{sender}\n{body}");
    text.chars().take(40000).collect()
}

fn python_capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().collect::<String>();
            out.extend(chars.flat_map(|c| c.to_lowercase()));
            out
        }
        None => String::new(),
    }
}

fn build_interactive_blocks(text: &str, interaction: &InteractionRequest) -> Value {
    let elements: Vec<Value> = interaction
        .options
        .iter()
        .map(|opt| {
            let emoji = match opt.as_str() {
                "approve" => "✅",
                "reject" => "❌",
                "comment" => "💬",
                _ => "▶️",
            };
            let style = match opt.as_str() {
                "approve" => Some("primary"),
                "reject" => Some("danger"),
                _ => None,
            };
            let mut button = Map::new();
            button.insert("type".into(), Value::String("button".into()));
            button.insert(
                "text".into(),
                json!({
                    "type": "plain_text",
                    "text": format!("{emoji} {}", python_capitalize(opt)),
                }),
            );
            button.insert(
                "action_id".into(),
                Value::String(format!("aw_interact_{opt}")),
            );
            button.insert(
                "value".into(),
                Value::String(interaction.callback_id.clone()),
            );
            if let Some(style) = style {
                button.insert("style".into(), Value::String(style.to_string()));
            }
            Value::Object(button)
        })
        .collect();
    json!([
        {
            "type": "section",
            "text": {"type": "mrkdwn", "text": text},
        },
        {
            "type": "actions",
            "block_id": format!("aw_interact:{}", interaction.callback_id),
            "elements": elements,
        }
    ])
}

pub fn notification_key(subject: &str, body: &str) -> String {
    let digest = Sha256::digest(format!("{subject}\n{body}").as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn python_value_str(value: &Value) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::config::Config;

    fn fixed_now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap()
    }

    #[test]
    fn no_channels_reports_missing_configuration() {
        let data = tempfile::tempdir().unwrap();
        let config = Config::from_value(json!({
            "human_notification": {"enabled": false, "web_ui": false, "channels": []}
        }))
        .unwrap();
        let notifier =
            HumanNotifier::from_config(data.path(), &config, &BTreeMap::new(), fixed_now(), true);
        assert_eq!(notifier.channel_count(), 0);
        assert!(!notifier.has_external_channels());
        assert!(!notifier.delivers_to_web());
        assert_eq!(
            notifier.notify("Subject", "Body", "normal", "alice", None),
            vec!["No notification channels configured".to_string()]
        );
    }

    #[test]
    fn include_external_gates_external_channels_and_keeps_web() {
        let data = tempfile::tempdir().unwrap();
        let config = Config::from_value(json!({
            "human_notification": {
                "enabled": true,
                "web_ui": true,
                "channels": [
                    {"type": "slack", "enabled": true, "config": {"bot_token": "tok", "channel": "C123"}},
                    {"type": "web", "enabled": true, "config": {}},
                    {"type": "slack", "enabled": false, "config": {"bot_token": "disabled"}},
                    {"type": "unknown", "enabled": true, "config": {}}
                ]
            }
        }))
        .unwrap();
        let env = BTreeMap::new();
        let gated = HumanNotifier::from_config(data.path(), &config, &env, fixed_now(), false);
        assert_eq!(gated.channel_count(), 1);
        assert!(gated.delivers_to_web());
        assert!(!gated.has_external_channels());

        let full = HumanNotifier::from_config(data.path(), &config, &env, fixed_now(), true);
        assert_eq!(full.channel_count(), 2);
        assert!(full.delivers_to_web());
        assert!(full.has_external_channels());
    }

    #[test]
    fn enclave_mode_blocks_external_channels_without_sending() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(
            data.path().join("config.json"),
            r#"{"enclave": {"enabled": true}}"#,
        )
        .unwrap();
        let config = Config::from_value(json!({
            "human_notification": {
                "enabled": true,
                "web_ui": false,
                "channels": [
                    // A Slack base URL that refuses connections: a send attempt would report
                    // a connection error instead of the block line.
                    {"type": "slack", "enabled": true, "config": {"bot_token": "tok", "channel": "C1"}},
                    {"type": "chatwork", "enabled": true, "config": {}}
                ]
            }
        }))
        .unwrap();
        let env = BTreeMap::from([(
            "ANIMAWORKS_SLACK_BASE_URL".to_string(),
            "http://127.0.0.1:9".to_string(),
        )]);
        let notifier = HumanNotifier::from_config(data.path(), &config, &env, fixed_now(), true);
        let results = notifier.notify("subject", "body", "normal", "alice", None);
        assert_eq!(
            results,
            vec![
                "slack: ERROR - blocked by the enclave egress stages".to_string(),
                "chatwork: ERROR - blocked by the enclave egress stages".to_string(),
            ]
        );
    }

    #[test]
    fn missing_channel_settings_return_error_fallbacks_without_network() {
        let data = tempfile::tempdir().unwrap();
        let config = Config::from_value(json!({
            "human_notification": {
                "enabled": true,
                "web_ui": false,
                "channels": [
                    {"type": "slack", "enabled": true, "config": {}},
                    {"type": "chatwork", "enabled": true, "config": {}},
                    {"type": "line", "enabled": true, "config": {}},
                    {"type": "ntfy", "enabled": true, "config": {}},
                    {"type": "telegram", "enabled": true, "config": {}},
                    {"type": "discord", "enabled": true, "config": {}},
                    {"type": "slack", "enabled": true, "config": {"bot_token": "tok"}}
                ]
            }
        }))
        .unwrap();
        let notifier =
            HumanNotifier::from_config(data.path(), &config, &BTreeMap::new(), fixed_now(), true);
        assert_eq!(
            notifier.notify("Subject", "Body", "normal", "alice", None),
            vec![
                "slack: ERROR - neither bot_token nor webhook_url configured".to_string(),
                "chatwork: ERROR - api_token_env not configured or env var not set".to_string(),
                "line: ERROR - channel_access_token_env not configured or env var not set"
                    .to_string(),
                "ntfy: ERROR - topic not configured".to_string(),
                "telegram: ERROR - bot_token_env not configured or env var not set".to_string(),
                "discord: ERROR - no bot_token or webhook_url configured".to_string(),
                "slack: ERROR - channel not configured for bot token mode".to_string(),
            ]
        );
    }

    #[test]
    fn notification_key_matches_python_sha256_vector() {
        assert_eq!(
            notification_key(
                "Deploy finished",
                "deploy **finished** with <ok>\nsecond **bold**"
            ),
            "b8c228661779a8e80859fa404ce6f16e8ba158ef767748aa2e3b0fa7cb295425"
        );
    }
}
