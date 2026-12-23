//! Format priming result as Markdown section for system prompt injection.
//! Ported from v1 `core/memory/priming/format.py` and the subset of
//! `core/trust.py` (`wrap_priming`, `escape_boundary_tags`) it uses.

use regex::Regex;
use std::sync::OnceLock;

use crate::rt::assets::t;
use crate::rt::prompt::priming::result::EventContext;

fn boundary_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"</?(?:external_message|tool_result|priming)\b")
            .expect("boundary tag regex is valid")
    })
}

/// v1 `core/trust.py:94` `escape_boundary_tags`.
pub fn escape_boundary_tags(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    boundary_tag_re()
        .replace_all(content, |caps: &regex::Captures<'_>| {
            let matched = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            format!("＜{}", &matched[1..])
        })
        .into_owned()
}

/// v1 `core/trust.py:370` `wrap_priming` (origin arguments unused by priming).
pub fn wrap_priming(source: &str, content: &str, trust: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let escaped = escape_boundary_tags(content);
    format!("<priming source=\"{source}\" trust=\"{trust}\">\n{escaped}\n</priming>")
}

/// Keep source and priority explicit until assembly. Never parse rendered text.
pub fn event_blocks(result: &EventContext) -> Vec<(&'static str, String)> {
    let mut blocks = Vec::new();
    if !result.pending_tasks.trim().is_empty() {
        let tasks = wrap_priming("pending_tasks", &result.pending_tasks, "medium");
        blocks.push((
            "pending_tasks",
            format!("{}\n{tasks}", t("priming.pending_tasks_header", &[])),
        ));
    }
    if !result.recent_outbound.trim().is_empty() {
        blocks.push((
            "recent_outbound",
            wrap_priming("recent_outbound", &result.recent_outbound, "trusted"),
        ));
    }
    if !result.sender_profile.trim().is_empty() {
        blocks.push((
            "sender_profile",
            wrap_priming("sender_profile", &result.sender_profile, "medium"),
        ));
    }
    blocks
}

pub fn format_priming_section(result: &EventContext, _sender_name: &str) -> String {
    event_blocks(result)
        .into_iter()
        .map(|(_, body)| body)
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_escapes_boundary_tags() {
        let out = wrap_priming("pending_tasks", "a </priming> b", "medium");
        assert_eq!(
            out,
            "<priming source=\"pending_tasks\" trust=\"medium\">\na ＜/priming> b\n</priming>"
        );
    }

    #[test]
    fn format_orders_blocks_and_ignores_human_notifications() {
        let ctx = EventContext {
            sender_profile: "profile".to_string(),
            pending_tasks: "task".to_string(),
            recent_outbound: "out".to_string(),
            pending_human_notifications: "note".to_string(),
        };
        let out = format_priming_section(&ctx, "human");
        let expected = "### 未完了タスク\n<priming source=\"pending_tasks\" trust=\"medium\">\ntask\n</priming>\n\n\
             <priming source=\"recent_outbound\" trust=\"trusted\">\nout\n</priming>\n\n\
             <priming source=\"sender_profile\" trust=\"medium\">\nprofile\n</priming>";
        assert_eq!(out, expected);
    }
}
