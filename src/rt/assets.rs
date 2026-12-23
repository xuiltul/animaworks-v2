//! v1-compatible prompt assets: Markdown templates (ja, resolved with the v1
//! locale fallback ja -> en -> _shared), i18n strings and MCP tool schemas,
//! exported from AnimaWorks v1 f927229a3 so the runtime needs no Python.
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

static PROMPTS: &[(&str, &str)] = &[
    (
        "behavior_rules",
        include_str!("../../assets/v1/prompts/behavior_rules.md"),
    ),
    (
        "builder/emotion_instruction",
        include_str!("../../assets/v1/prompts/builder/emotion_instruction.md"),
    ),
    (
        "builder/fallbacks",
        include_str!("../../assets/v1/prompts/builder/fallbacks.md"),
    ),
    (
        "builder/heartbeat_tool_instruction",
        include_str!("../../assets/v1/prompts/builder/heartbeat_tool_instruction.md"),
    ),
    (
        "builder/human_notification",
        include_str!("../../assets/v1/prompts/builder/human_notification.md"),
    ),
    (
        "builder/org_context_toplevel",
        include_str!("../../assets/v1/prompts/builder/org_context_toplevel.md"),
    ),
    (
        "builder/repo_work_rules",
        include_str!("../../assets/v1/prompts/builder/repo_work_rules.md"),
    ),
    (
        "builder/resolution_registry",
        include_str!("../../assets/v1/prompts/builder/resolution_registry.md"),
    ),
    (
        "builder/sections",
        include_str!("../../assets/v1/prompts/builder/sections.md"),
    ),
    (
        "builder/task_in_progress",
        include_str!("../../assets/v1/prompts/builder/task_in_progress.md"),
    ),
    (
        "character_design_guide",
        include_str!("../../assets/v1/prompts/character_design_guide.md"),
    ),
    (
        "chat_message",
        include_str!("../../assets/v1/prompts/chat_message.md"),
    ),
    (
        "chat_message_with_history",
        include_str!("../../assets/v1/prompts/chat_message_with_history.md"),
    ),
    (
        "communication_rules",
        include_str!("../../assets/v1/prompts/communication_rules.md"),
    ),
    (
        "cron_task",
        include_str!("../../assets/v1/prompts/cron_task.md"),
    ),
    (
        "environment",
        include_str!("../../assets/v1/prompts/environment.md"),
    ),
    (
        "face_types",
        include_str!("../../assets/v1/prompts/face_types.md"),
    ),
    (
        "first_meeting",
        include_str!("../../assets/v1/prompts/first_meeting.md"),
    ),
    (
        "fragments/asset_synthesis_system",
        include_str!("../../assets/v1/prompts/fragments/asset_synthesis_system.md"),
    ),
    (
        "fragments/asset_synthesis_system_realistic",
        include_str!("../../assets/v1/prompts/fragments/asset_synthesis_system_realistic.md"),
    ),
    (
        "fragments/bg_task_notification",
        include_str!("../../assets/v1/prompts/fragments/bg_task_notification.md"),
    ),
    (
        "fragments/command_output",
        include_str!("../../assets/v1/prompts/fragments/command_output.md"),
    ),
    (
        "fragments/cron_rejected_notice",
        include_str!("../../assets/v1/prompts/fragments/cron_rejected_notice.md"),
    ),
    (
        "fragments/heartbeat_steps_full",
        include_str!("../../assets/v1/prompts/fragments/heartbeat_steps_full.md"),
    ),
    (
        "fragments/heartbeat_steps_lean",
        include_str!("../../assets/v1/prompts/fragments/heartbeat_steps_lean.md"),
    ),
    (
        "fragments/recovery_note_header",
        include_str!("../../assets/v1/prompts/fragments/recovery_note_header.md"),
    ),
    (
        "fragments/stale_task_scoreboard",
        include_str!("../../assets/v1/prompts/fragments/stale_task_scoreboard.md"),
    ),
    ("greet", include_str!("../../assets/v1/prompts/greet.md")),
    (
        "heartbeat",
        include_str!("../../assets/v1/prompts/heartbeat.md"),
    ),
    (
        "heartbeat_default_checklist",
        include_str!("../../assets/v1/prompts/heartbeat_default_checklist.md"),
    ),
    (
        "hub/setup_avatar",
        include_str!("../../assets/v1/prompts/hub/setup_avatar.md"),
    ),
    (
        "hub/setup_check",
        include_str!("../../assets/v1/prompts/hub/setup_check.md"),
    ),
    (
        "hub/setup_common",
        include_str!("../../assets/v1/prompts/hub/setup_common.md"),
    ),
    (
        "hub/setup_connector",
        include_str!("../../assets/v1/prompts/hub/setup_connector.md"),
    ),
    (
        "hub/setup_poll",
        include_str!("../../assets/v1/prompts/hub/setup_poll.md"),
    ),
    (
        "hub/setup_poll_routine",
        include_str!("../../assets/v1/prompts/hub/setup_poll_routine.md"),
    ),
    (
        "hub/setup_prompt",
        include_str!("../../assets/v1/prompts/hub/setup_prompt.md"),
    ),
    (
        "hub/setup_webhook",
        include_str!("../../assets/v1/prompts/hub/setup_webhook.md"),
    ),
    (
        "hub/setup_webhook_routine",
        include_str!("../../assets/v1/prompts/hub/setup_webhook_routine.md"),
    ),
    (
        "inbox_message",
        include_str!("../../assets/v1/prompts/inbox_message.md"),
    ),
    (
        "memory_guide",
        include_str!("../../assets/v1/prompts/memory_guide.md"),
    ),
    (
        "memory/conversation_compression",
        include_str!("../../assets/v1/prompts/memory/conversation_compression.md"),
    ),
    (
        "memory/session_summary",
        include_str!("../../assets/v1/prompts/memory/session_summary.md"),
    ),
    (
        "messaging",
        include_str!("../../assets/v1/prompts/messaging.md"),
    ),
    (
        "messaging_s",
        include_str!("../../assets/v1/prompts/messaging_s.md"),
    ),
    (
        "org_context",
        include_str!("../../assets/v1/prompts/org_context.md"),
    ),
    (
        "task_complete_notify",
        include_str!("../../assets/v1/prompts/task_complete_notify.md"),
    ),
    (
        "task_exec",
        include_str!("../../assets/v1/prompts/task_exec.md"),
    ),
    (
        "tool_descriptions/archive_memory_file",
        include_str!("../../assets/v1/prompts/tool_descriptions/archive_memory_file.md"),
    ),
    (
        "tool_descriptions/Bash",
        include_str!("../../assets/v1/prompts/tool_descriptions/Bash.md"),
    ),
    (
        "tool_descriptions/call_human",
        include_str!("../../assets/v1/prompts/tool_descriptions/call_human.md"),
    ),
    (
        "tool_descriptions/create_anima",
        include_str!("../../assets/v1/prompts/tool_descriptions/create_anima.md"),
    ),
    (
        "tool_descriptions/delegate_task",
        include_str!("../../assets/v1/prompts/tool_descriptions/delegate_task.md"),
    ),
    (
        "tool_descriptions/Edit",
        include_str!("../../assets/v1/prompts/tool_descriptions/Edit.md"),
    ),
    (
        "tool_descriptions/Glob",
        include_str!("../../assets/v1/prompts/tool_descriptions/Glob.md"),
    ),
    (
        "tool_descriptions/Grep",
        include_str!("../../assets/v1/prompts/tool_descriptions/Grep.md"),
    ),
    (
        "tool_descriptions/list_tasks",
        include_str!("../../assets/v1/prompts/tool_descriptions/list_tasks.md"),
    ),
    (
        "tool_descriptions/post_channel",
        include_str!("../../assets/v1/prompts/tool_descriptions/post_channel.md"),
    ),
    (
        "tool_descriptions/Read",
        include_str!("../../assets/v1/prompts/tool_descriptions/Read.md"),
    ),
    (
        "tool_descriptions/read_channel",
        include_str!("../../assets/v1/prompts/tool_descriptions/read_channel.md"),
    ),
    (
        "tool_descriptions/read_dm_history",
        include_str!("../../assets/v1/prompts/tool_descriptions/read_dm_history.md"),
    ),
    (
        "tool_descriptions/read_memory_file",
        include_str!("../../assets/v1/prompts/tool_descriptions/read_memory_file.md"),
    ),
    (
        "tool_descriptions/report_knowledge_outcome",
        include_str!("../../assets/v1/prompts/tool_descriptions/report_knowledge_outcome.md"),
    ),
    (
        "tool_descriptions/report_procedure_outcome",
        include_str!("../../assets/v1/prompts/tool_descriptions/report_procedure_outcome.md"),
    ),
    (
        "tool_descriptions/send_message",
        include_str!("../../assets/v1/prompts/tool_descriptions/send_message.md"),
    ),
    (
        "tool_descriptions/submit_tasks",
        include_str!("../../assets/v1/prompts/tool_descriptions/submit_tasks.md"),
    ),
    (
        "tool_descriptions/update_task",
        include_str!("../../assets/v1/prompts/tool_descriptions/update_task.md"),
    ),
    (
        "tool_descriptions/WebFetch",
        include_str!("../../assets/v1/prompts/tool_descriptions/WebFetch.md"),
    ),
    (
        "tool_descriptions/WebSearch",
        include_str!("../../assets/v1/prompts/tool_descriptions/WebSearch.md"),
    ),
    (
        "tool_descriptions/Write",
        include_str!("../../assets/v1/prompts/tool_descriptions/Write.md"),
    ),
    (
        "tool_descriptions/write_memory_file",
        include_str!("../../assets/v1/prompts/tool_descriptions/write_memory_file.md"),
    ),
    (
        "tool_guides/non_s",
        include_str!("../../assets/v1/prompts/tool_guides/non_s.md"),
    ),
    (
        "tool_guides/s_builtin",
        include_str!("../../assets/v1/prompts/tool_guides/s_builtin.md"),
    ),
    (
        "tool_guides/s_mcp",
        include_str!("../../assets/v1/prompts/tool_guides/s_mcp.md"),
    ),
    (
        "unread_messages",
        include_str!("../../assets/v1/prompts/unread_messages.md"),
    ),
];
static I18N_JSON: &str = include_str!("../../assets/v1/i18n_ja.json");
static MCP_TOOLS_JSON: &str = include_str!("../../assets/v1/mcp_tools.json");

static I18N: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| serde_json::from_str(I18N_JSON).expect("embedded i18n"));
pub static MCP_TOOLS: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(MCP_TOOLS_JSON).expect("embedded schemas"));

/// Raw template text, like v1 `load_prompt_text(name)`. `name` has no `.md`.
pub fn prompt_text(name: &str) -> Option<&'static str> {
    PROMPTS.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

/// v1 `load_prompt(name, **kwargs)`: always formats, so `{{` becomes `{`
/// even without arguments; unknown placeholders stay as `{key}`.
pub fn prompt(name: &str, args: &[(&str, &str)]) -> Option<String> {
    prompt_text(name).map(|t| format_map(t, args))
}

/// v1 `t(key, **kwargs)`: formats only when arguments are given; a missing
/// key returns the key itself.
pub fn t(key: &str, args: &[(&str, &str)]) -> String {
    let text = I18N.get(key).map(String::as_str).unwrap_or(key);
    if args.is_empty() {
        text.to_string()
    } else {
        format_map(text, args)
    }
}

/// Python `str.format_map` with a dict whose `__missing__` returns `{key}`.
/// Supports `{{`/`}}` escapes and plain `{name}` fields; a field with a
/// conversion or format spec (`{name!r}`, `{name:>3}`) is substituted
/// without applying the spec. Unbalanced braces are kept verbatim.
pub fn format_map(template: &str, args: &[(&str, &str)]) -> String {
    let map: BTreeMap<&str, &str> = args.iter().copied().collect();
    let mut out = String::with_capacity(template.len());
    let mut chars = template.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '{' if matches!(chars.peek(), Some((_, '{'))) => {
                chars.next();
                out.push('{');
            }
            '}' if matches!(chars.peek(), Some((_, '}'))) => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let rest = &template[i + 1..];
                match rest.find(['{', '}']) {
                    Some(end) if rest.as_bytes()[end] == b'}' => {
                        let field = &rest[..end];
                        let key = field.split(['!', ':']).next().unwrap_or(field);
                        match map.get(key) {
                            Some(v) => out.push_str(v),
                            None => {
                                out.push('{');
                                out.push_str(key);
                                out.push('}');
                            }
                        }
                        for _ in 0..field.chars().count() + 1 {
                            chars.next();
                        }
                    }
                    _ => out.push('{'),
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_map_matches_python_semantics() {
        assert_eq!(format_map("a {{x}} {y} {z}", &[("y", "1")]), "a {x} 1 {z}");
        assert_eq!(format_map("{n:>3}!", &[("n", "v")]), "v!");
        assert_eq!(t("no.such.key", &[]), "no.such.key");
    }

    #[test]
    fn embedded_assets_load() {
        assert!(prompt_text("behavior_rules").is_some());
        assert!(prompt_text("builder/sections").is_some());
        assert_eq!(MCP_TOOLS.len(), 25);
        assert!(!I18N.is_empty());
    }
}
