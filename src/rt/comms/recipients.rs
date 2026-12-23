//! Recipient resolution ported from v1 `core/messaging/outbound.py:47-148`.
use anyhow::{Result, bail};
use std::collections::BTreeSet;

use crate::rt::config::{ExternalMessagingConfig, UserAliasConfig};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedRecipient {
    pub is_internal: bool,
    pub name: String,
    pub channel: String,
    pub slack_user_id: String,
    pub chatwork_room_id: String,
    pub discord_user_id: String,
    pub alias_used: String,
}

fn py_list(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", inner.join(", "))
}

fn is_slack_user_id(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(c) if c == 'U' || c == 'u' => {}
        _ => return false,
    }
    let rest: Vec<char> = chars.collect();
    rest.len() >= 8 && rest.iter().all(|c| c.is_ascii_alphanumeric())
}

pub fn resolve_recipient(
    to: &str,
    known_animas: &BTreeSet<String>,
    config: &ExternalMessagingConfig,
) -> Result<ResolvedRecipient> {
    let raw = to.trim();
    if raw.is_empty() {
        bail!("Recipient name is empty");
    }

    if known_animas.contains(raw) {
        return Ok(ResolvedRecipient {
            is_internal: true,
            name: raw.to_string(),
            ..Default::default()
        });
    }

    let lower = raw.to_lowercase();
    let mut outbound_disabled_alias = "";
    for (alias, alias_cfg) in config.user_aliases.iter() {
        if alias.to_lowercase() == lower {
            if alias_cfg.outbound_dm {
                return resolve_from_alias(alias, alias_cfg, &config.preferred_channel);
            }
            outbound_disabled_alias = alias;
            break;
        }
    }

    if lower.starts_with("slack:") {
        let uid = raw[6..].trim().to_uppercase();
        if !uid.is_empty() {
            return Ok(ResolvedRecipient {
                is_internal: false,
                name: raw.to_string(),
                channel: "slack".into(),
                slack_user_id: uid,
                ..Default::default()
            });
        }
    }

    if lower.starts_with("chatwork:") {
        let room = raw[9..].trim();
        if !room.is_empty() {
            return Ok(ResolvedRecipient {
                is_internal: false,
                name: raw.to_string(),
                channel: "chatwork".into(),
                chatwork_room_id: room.to_string(),
                ..Default::default()
            });
        }
    }

    if lower.starts_with("discord:") {
        let uid = raw[8..].trim();
        if !uid.is_empty() {
            return Ok(ResolvedRecipient {
                is_internal: false,
                name: raw.to_string(),
                channel: "discord".into(),
                discord_user_id: uid.to_string(),
                ..Default::default()
            });
        }
    }

    if is_slack_user_id(raw) {
        return Ok(ResolvedRecipient {
            is_internal: false,
            name: raw.to_string(),
            channel: "slack".into(),
            slack_user_id: raw.to_uppercase(),
            ..Default::default()
        });
    }

    let sorted_known: Vec<String> = known_animas.iter().cloned().collect();
    for anima in &sorted_known {
        if anima.to_lowercase() == lower {
            return Ok(ResolvedRecipient {
                is_internal: true,
                name: anima.clone(),
                ..Default::default()
            });
        }
    }

    if !outbound_disabled_alias.is_empty() {
        bail!(
            "Recipient '{raw}' matches user alias '{outbound_disabled_alias}', \
             but outbound DM is disabled for it (inbound-trust-only alias). \
             Set external_messaging.user_aliases.{outbound_disabled_alias}.outbound_dm \
             to true to allow external DM delivery, or use call_human."
        );
    }

    let alias_names: Vec<String> = config.user_aliases.keys().cloned().collect();
    bail!(
        "Unknown recipient '{raw}'. Known animas: {}. User aliases: {}. \
         Use send_message(to='user') for human contact.",
        py_list(&sorted_known),
        py_list(&alias_names)
    )
}

fn resolve_from_alias(
    alias: &str,
    alias_cfg: &UserAliasConfig,
    preferred_channel: &str,
) -> Result<ResolvedRecipient> {
    let channel = preferred_channel;
    let mk = |ch: &str| -> ResolvedRecipient {
        let mut r = ResolvedRecipient {
            is_internal: false,
            name: alias.to_string(),
            channel: ch.to_string(),
            alias_used: alias.to_string(),
            ..Default::default()
        };
        match ch {
            "slack" => r.slack_user_id = alias_cfg.slack_user_id.clone(),
            "chatwork" => r.chatwork_room_id = alias_cfg.chatwork_room_id.clone(),
            "discord" => r.discord_user_id = alias_cfg.discord_user_id.clone(),
            _ => {}
        }
        r
    };

    if channel == "slack" && !alias_cfg.slack_user_id.is_empty() {
        return Ok(mk("slack"));
    }
    if channel == "chatwork" && !alias_cfg.chatwork_room_id.is_empty() {
        return Ok(mk("chatwork"));
    }
    if channel == "discord" && !alias_cfg.discord_user_id.is_empty() {
        return Ok(mk("discord"));
    }

    if !alias_cfg.slack_user_id.is_empty() {
        return Ok(mk("slack"));
    }
    if !alias_cfg.chatwork_room_id.is_empty() {
        return Ok(mk("chatwork"));
    }
    if !alias_cfg.discord_user_id.is_empty() {
        return Ok(mk("discord"));
    }

    bail!(
        "User alias '{alias}' has no contact info for any channel. \
         Configure discord_user_id, slack_user_id, or chatwork_room_id in \
         external_messaging.user_aliases."
    )
}
