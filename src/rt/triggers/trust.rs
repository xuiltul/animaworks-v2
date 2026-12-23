//! Port of v1 `core/trust.py` boundary tagging and provenance trust.

use crate::rt::prompt_inputs::config::Config;
use regex::Regex;
use std::path::Path;
use std::sync::OnceLock;

pub const ORIGIN_SYSTEM: &str = "system";
pub const ORIGIN_HUMAN: &str = "human";
pub const ORIGIN_ANIMA: &str = "anima";
pub const ORIGIN_EXTERNAL_PLATFORM: &str = "external_platform";
pub const ORIGIN_EXTERNAL_WEB: &str = "external_web";
pub const ORIGIN_CONSOLIDATION: &str = "consolidation";
pub const ORIGIN_UNKNOWN: &str = "unknown";
pub const ORIGIN_MIXED: &str = "mixed";
pub const MAX_ORIGIN_CHAIN_LENGTH: usize = 10;

fn origin_trust(origin: &str) -> &'static str {
    match origin {
        ORIGIN_SYSTEM | ORIGIN_ANIMA => "trusted",
        ORIGIN_HUMAN | ORIGIN_CONSOLIDATION => "medium",
        _ => "untrusted",
    }
}

fn trust_rank(trust: &str) -> i32 {
    match trust {
        "trusted" => 2,
        "medium" => 1,
        _ => 0,
    }
}

/// Resolve trust from origin and optional provenance chain (minimum trust).
pub fn resolve_trust(origin: Option<&str>, origin_chain: Option<&[String]>) -> String {
    if origin.is_none() && origin_chain.is_none() {
        return "untrusted".to_string();
    }
    let base = origin_trust(origin.unwrap_or(ORIGIN_UNKNOWN));
    let Some(chain) = origin_chain else {
        return base.to_string();
    };
    if chain.is_empty() {
        return base.to_string();
    }
    let mut all: Vec<&str> = chain
        .iter()
        .take(MAX_ORIGIN_CHAIN_LENGTH)
        .map(|s| s.as_str())
        .collect();
    all.push(origin.unwrap_or(ORIGIN_UNKNOWN));
    let min_rank = all
        .iter()
        .map(|o| trust_rank(origin_trust(o)))
        .min()
        .unwrap_or(0);
    match min_rank {
        2 => "trusted",
        1 => "medium",
        _ => "untrusted",
    }
    .to_string()
}

fn boundary_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)</?(?:external_message|tool_result|priming)\b")
            .expect("static boundary regex")
    })
}

/// Neutralize boundary tag-like names by replacing their leading `<` with
/// fullwidth `＜` (U+FF1C).
pub fn escape_boundary_tags(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    boundary_re()
        .replace_all(content, |caps: &regex::Captures<'_>| {
            format!("＜{}", &caps[0][1..])
        })
        .into_owned()
}

/// True when `sender_id` is a registered human platform ID in config.
pub fn is_registered_human_sender(data_dir: &Path, source: &str, sender_id: Option<&str>) -> bool {
    let Some(sender_id) = sender_id else {
        return false;
    };
    if sender_id.is_empty() {
        return false;
    }
    let cfg = Config::load(data_dir);
    let sid = sender_id.trim();
    if sid.is_empty() {
        return false;
    }
    if source == "slack" {
        for approver in cfg.default_approver_ids() {
            if approver.trim() == sid {
                return true;
            }
        }
    }
    for (slack_id, discord_id) in cfg.user_aliases() {
        if source == "slack" && slack_id.trim() == sid {
            return true;
        }
        if source == "discord" && discord_id.trim() == sid {
            return true;
        }
    }
    false
}

/// Wrap an inbox message in `<external_message ...>` boundary tags.
pub fn wrap_inbox_message(
    data_dir: &Path,
    content: &str,
    source: &str,
    origin: &str,
    sender: Option<&str>,
) -> String {
    if content.is_empty() {
        return String::new();
    }
    let effective_origin = if is_registered_human_sender(data_dir, source, sender) {
        ORIGIN_HUMAN
    } else {
        origin
    };
    let trust = resolve_trust(Some(effective_origin), None);
    let safe_sender = sender.unwrap_or("").replace('"', "");
    let mut attrs = format!("source=\"{source}\" trust=\"{trust}\"");
    if !safe_sender.is_empty() {
        attrs.push_str(&format!(" sender=\"{safe_sender}\""));
    }
    attrs.push_str(&format!(" origin=\"{effective_origin}\""));
    let escaped = escape_boundary_tags(content);
    format!("<external_message {attrs}>\n{escaped}\n</external_message>")
}
