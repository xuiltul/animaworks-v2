//! MCP tool surface resolution, ported from v1 `core/tooling/policy/surface.py`
//! and the MCP server gates in `core/mcp/server.py:118-460`.
use crate::rt::assets::MCP_TOOLS;
use crate::rt::config;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

/// Ordered MCP tool names, matching v1 `surface.py:20-47`.
pub const MCP_TOOL_NAMES: &[&str] = &[
    "write_memory_file",
    "send_message",
    "attach_file",
    "call_human",
    "delegate_task",
    "submit_tasks",
    "update_task",
    "list_tasks",
    "heartbeat_done",
    "review_initiative",
    "grant_workspace_access",
    "create_anima",
    "update_goal",
];

// `goal:` is left out: a goal's own turns and the human's messages share one session, and a
// different tool list would throw its prompt cache away at every switch.
const SUBMIT_TASKS_ALLOWED_TRIGGERS: &[&str] =
    &["background", "submit_tasks", "heartbeat", "cron", "inbox"];
const SUBMIT_TASKS_ALLOWED_PREFIXES: &[&str] = &["background:", "submit_tasks:", "cron:", "inbox:"];

#[derive(Debug, Clone)]
pub struct ToolSurfaceContext {
    pub has_subordinates: bool,
    pub has_newstaff_skill: bool,
    pub include_notification_tools: bool,
    pub force_submit_tasks: bool,
    pub is_top_level: bool,
    pub continuous_mode_enabled: bool,
}

impl Default for ToolSurfaceContext {
    fn default() -> Self {
        Self {
            has_subordinates: false,
            has_newstaff_skill: false,
            include_notification_tools: false,
            force_submit_tasks: false,
            is_top_level: false,
            continuous_mode_enabled: false,
        }
    }
}

pub fn is_full_tool_trigger(trigger: Option<&str>) -> bool {
    trigger.unwrap_or("").trim().is_empty()
}

pub fn submit_tasks_enabled_for_trigger(trigger: Option<&str>) -> bool {
    let normalized = trigger.unwrap_or("").trim();
    SUBMIT_TASKS_ALLOWED_TRIGGERS.contains(&normalized)
        || SUBMIT_TASKS_ALLOWED_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
}

pub fn heartbeat_done_enabled_for_trigger(trigger: Option<&str>) -> bool {
    let normalized = trigger.unwrap_or("").trim();
    normalized == "heartbeat" || normalized.starts_with("heartbeat:")
}

pub fn chat_attachments_enabled_for_trigger(trigger: Option<&str>) -> bool {
    let normalized = trigger.unwrap_or("").trim();
    normalized.starts_with("message:") || normalized.starts_with("goal:")
}

/// Port of v1 `resolve_tool_surface(ctx, trigger, "S")`.
pub fn resolve_mcp_tool_surface(ctx: &ToolSurfaceContext, trigger: &str) -> Vec<&'static str> {
    let normalized = trigger.trim();
    let mut names: HashSet<&'static str> = MCP_TOOL_NAMES.iter().copied().collect();
    if !ctx.include_notification_tools {
        names.remove("call_human");
    }
    if !ctx.has_subordinates {
        names.remove("delegate_task");
        names.remove("review_initiative");
    }
    if !heartbeat_done_enabled_for_trigger(Some(normalized)) {
        names.remove("heartbeat_done");
    }
    if !ctx.has_newstaff_skill {
        names.remove("create_anima");
    }
    if !(ctx.force_submit_tasks || submit_tasks_enabled_for_trigger(Some(normalized))) {
        names.remove("submit_tasks");
    }
    if !chat_attachments_enabled_for_trigger(Some(normalized)) {
        names.remove("attach_file");
    }
    let goal_trigger = normalized.starts_with("goal:") || normalized.starts_with("message:");
    if !(ctx.is_top_level && ctx.continuous_mode_enabled && goal_trigger) {
        names.remove("update_goal");
    }
    MCP_TOOL_NAMES
        .iter()
        .copied()
        .filter(|name| names.contains(name))
        .collect()
}

/// `resolve_tool_surface` for arbitrary v1 modes, accepting only the MCP mode
/// subset used by this server (`S`).
pub fn resolve_tool_surface(
    ctx: &ToolSurfaceContext,
    trigger: &str,
    mode: &str,
) -> Result<Vec<&'static str>> {
    match mode.trim().to_ascii_uppercase().as_str() {
        "S" => Ok(resolve_mcp_tool_surface(ctx, trigger)),
        other => anyhow::bail!("Unsupported execution mode for tool surface: {other:?}"),
    }
}

/// v1 `_has_subordinates_for_anima` (`core/mcp/server.py:236-282`): reads raw
/// `config.json` and checks whether another anima lists this anima as supervisor.
pub fn has_subordinates_for_anima(data_dir: &Path, anima_name: &str) -> bool {
    let raw = match fs::read_to_string(data_dir.join("config.json")) {
        Ok(text) => text,
        Err(_) => return false,
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => return false,
    };
    let Some(animas) = value.get("animas").and_then(Value::as_object) else {
        return false;
    };
    animas.iter().any(|(other_name, other_cfg)| {
        other_name != anima_name
            && other_cfg
                .as_object()
                .and_then(|cfg| cfg.get("supervisor"))
                .and_then(Value::as_str)
                == Some(anima_name)
    })
}

/// v1 `has_newstaff_skill` (`core/anima/skills_check.py:12-15`).
pub fn has_newstaff_skill(anima_dir: &Path) -> bool {
    let skills = anima_dir.join("skills");
    skills.join("newstaff").join("SKILL.md").is_file() || skills.join("newstaff.md").is_file()
}

fn resolve_supervisor_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw, "なし" | "(なし)" | "（なし）" | "-" | "---") {
        return None;
    }
    let paren =
        regex::Regex::new(r"[（(]([A-Za-z_][A-Za-z0-9_]*)[）)]").expect("valid supervisor regex");
    if let Some(caps) = paren.captures(raw) {
        return caps.get(1).map(|m| m.as_str().to_ascii_lowercase());
    }
    let ascii = regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").expect("valid ascii regex");
    if ascii.is_match(raw) {
        return Some(raw.to_ascii_lowercase());
    }
    None
}

/// v1 `read_anima_supervisor` (`core/config/anima_registry.py:56-110`).
pub fn read_anima_supervisor(anima_dir: &Path) -> Option<String> {
    let status_path = anima_dir.join("status.json");
    if status_path.is_file()
        && let Ok(text) = fs::read_to_string(&status_path)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(raw) = value.get("supervisor").and_then(Value::as_str)
        && !raw.is_empty()
        && let Some(resolved) = resolve_supervisor_name(raw)
    {
        return Some(resolved);
    }
    let identity_path = anima_dir.join("IDENTITY.md");
    if identity_path.is_file()
        && let Ok(content) = fs::read_to_string(&identity_path)
    {
        let re = regex::Regex::new(r"\|\s*上司\s*\|\s*(.+?)\s*\|").expect("valid identity regex");
        if let Some(caps) = re.captures(&content)
            && let Some(raw) = caps.get(1)
            && let Some(resolved) = resolve_supervisor_name(raw.as_str())
        {
            return Some(resolved);
        }
    }
    None
}

/// v1 `_has_notification_channels_for_anima` (`core/mcp/server.py:404-423`).
pub fn has_notification_channels_for_anima(data_dir: &Path, anima_dir: &Path) -> bool {
    let config = match config::load_config(Some(data_dir)) {
        Ok(config) => config,
        Err(_) => return false,
    };
    let hn = &config.human_notification;
    if hn.channels.iter().any(|channel| channel.enabled) {
        return true;
    }
    hn.web_ui && !anima_dir.as_os_str().is_empty() && read_anima_supervisor(anima_dir).is_none()
}

/// v1 `_trigger_scoped_tools_enabled` (`core/mcp/server.py:63-74`).
pub fn trigger_scoped_tools_enabled(data_dir: &Path) -> bool {
    config::load_config(Some(data_dir))
        .map(|config| config.mcp.trigger_scoped_tools)
        .unwrap_or(true)
}

/// Build the runtime surface context from the process environment and DATA.
pub fn surface_context_from_env(
    env: &BTreeMap<String, String>,
    data_dir: &Path,
    anima_dir: &Path,
    anima_name: &str,
) -> ToolSurfaceContext {
    let force_submit_tasks = env
        .get("ANIMAWORKS_ENABLE_SUBMIT_TASKS")
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    ToolSurfaceContext {
        has_subordinates: has_subordinates_for_anima(data_dir, anima_name),
        has_newstaff_skill: has_newstaff_skill(anima_dir),
        include_notification_tools: has_notification_channels_for_anima(data_dir, anima_dir),
        force_submit_tasks,
        is_top_level: crate::rt::goals::is_top_level(data_dir, anima_name),
        // Only the goal's own conversation reports on it; other chats keep their tool list.
        continuous_mode_enabled: crate::rt::goals::continuous_mode_config(data_dir).enabled
            && (env
                .get("ANIMAWORKS_TRIGGER")
                .is_some_and(|t| t.trim().starts_with("goal:"))
                || env
                    .get("ANIMAWORKS_THREAD_ID")
                    .is_some_and(|t| crate::rt::goals::goal_id_from_thread(t.trim()).is_some())),
    }
}

/// v1 `_build_mcp_tools` exposed name set: widest MCP profile plus
/// `attach_file`, intersected with `ANIMAWORKS_MCP_TOOLS` when set.
pub fn exposed_names_for_env(env: &BTreeMap<String, String>) -> HashSet<String> {
    let widest = ToolSurfaceContext {
        has_subordinates: true,
        has_newstaff_skill: true,
        include_notification_tools: true,
        force_submit_tasks: false,
        is_top_level: true,
        continuous_mode_enabled: true,
    };
    let mut exposed: HashSet<String> = resolve_mcp_tool_surface(&widest, "heartbeat")
        .into_iter()
        .map(String::from)
        .collect();
    if MCP_TOOL_NAMES.contains(&"attach_file") {
        exposed.insert("attach_file".to_string());
    }
    if MCP_TOOL_NAMES.contains(&"update_goal") {
        exposed.insert("update_goal".to_string());
    }
    if let Some(configured) = env.get("ANIMAWORKS_MCP_TOOLS") {
        let requested: HashSet<String> = configured
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(String::from)
            .collect();
        exposed.retain(|name| requested.contains(name));
    }
    exposed
}

/// v1 `_current_mcp_tool_names` (`core/mcp/server.py:447-453`).
pub fn current_mcp_tool_names(
    env: &BTreeMap<String, String>,
    data_dir: &Path,
    anima_dir: &Path,
    anima_name: &str,
    trigger: &str,
    exposed: &HashSet<String>,
) -> HashSet<String> {
    let ctx = surface_context_from_env(env, data_dir, anima_dir, anima_name);
    resolve_mcp_tool_surface(&ctx, trigger)
        .into_iter()
        .filter(|name| exposed.contains(*name))
        .map(String::from)
        .collect()
}

fn relax_integer_types(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for prop in props.values_mut() {
            if let Some(obj) = prop.as_object_mut()
                && obj.get("type").and_then(Value::as_str) == Some("integer")
            {
                obj.insert("type".to_string(), json!(["integer", "string"]));
            }
        }
    }
    schema
}

/// Full `tools/list` entries from embedded v1 schemas, in v1 schema order,
/// filtered to the resolved visible surface.
pub fn list_tools(visible: &HashSet<String>) -> Vec<Value> {
    let mut tools = Vec::new();
    for schema in MCP_TOOLS.iter() {
        let Some(name) = schema.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !visible.contains(name) {
            continue;
        }
        let description = schema
            .get("description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let input_schema = schema
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        tools.push(json!({
            "name": name,
            "description": description,
            "inputSchema": relax_integer_types(&input_schema),
        }));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_rules_match_v1() {
        assert!(is_full_tool_trigger(Some("")));
        assert!(is_full_tool_trigger(Some("  ")));
        assert!(!is_full_tool_trigger(Some("chat")));
        for trigger in [
            "background",
            "submit_tasks",
            "heartbeat",
            "cron",
            "cron:daily",
            "inbox",
            "inbox:boss",
            "background:x",
            "submit_tasks:x",
        ] {
            assert!(submit_tasks_enabled_for_trigger(Some(trigger)), "{trigger}");
        }
        for trigger in ["chat", "message:kaito", "task:t1", ""] {
            assert!(
                !submit_tasks_enabled_for_trigger(Some(trigger)),
                "{trigger}"
            );
        }
        assert!(heartbeat_done_enabled_for_trigger(Some("heartbeat")));
        assert!(heartbeat_done_enabled_for_trigger(Some("heartbeat:1")));
        assert!(!heartbeat_done_enabled_for_trigger(Some("chat")));
        assert!(chat_attachments_enabled_for_trigger(Some("message:kaito")));
        assert!(!chat_attachments_enabled_for_trigger(Some("chat")));
    }

    #[test]
    fn only_the_goal_conversation_gets_update_goal() {
        let dir = tempfile::tempdir().unwrap();
        let anima_dir = dir.path().join("animas/alice");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let shown = |trigger: &str, thread: &str| {
            let env: BTreeMap<String, String> = [
                ("ANIMAWORKS_TRIGGER".to_string(), trigger.to_string()),
                ("ANIMAWORKS_THREAD_ID".to_string(), thread.to_string()),
            ]
            .into();
            let ctx = surface_context_from_env(&env, dir.path(), &anima_dir, "alice");
            resolve_mcp_tool_surface(&ctx, trigger).contains(&"update_goal")
        };
        assert!(shown("goal:g0123456789", "goal-g0123456789"));
        assert!(shown("message:owner", "goal-g0123456789"));
        assert!(!shown("message:owner", "default"));
    }

    #[test]
    fn surface_gates_and_order_match_v1() {
        let ctx = ToolSurfaceContext {
            has_subordinates: true,
            has_newstaff_skill: true,
            include_notification_tools: true,
            force_submit_tasks: false,
            is_top_level: false,
            continuous_mode_enabled: false,
        };
        let chat = resolve_mcp_tool_surface(&ctx, "chat");
        assert_eq!(
            chat,
            vec![
                "write_memory_file",
                "send_message",
                "call_human",
                "delegate_task",
                "update_task",
                "list_tasks",
                "review_initiative",
                "grant_workspace_access",
                "create_anima",
            ]
        );
        let heartbeat = resolve_mcp_tool_surface(&ctx, "heartbeat");
        assert!(heartbeat.contains(&"heartbeat_done"));
        assert!(heartbeat.contains(&"submit_tasks"));
        assert!(!heartbeat.contains(&"attach_file"));
        let message = resolve_mcp_tool_surface(&ctx, "message:kaito");
        assert!(message.contains(&"attach_file"));
        assert!(!message.contains(&"heartbeat_done"));
        assert!(!message.contains(&"submit_tasks"));
        assert_eq!(resolve_mcp_tool_surface(&ctx, "goal:g0123456789"), message);
        let no_sub = resolve_mcp_tool_surface(&ToolSurfaceContext::default(), "chat");
        assert!(!no_sub.contains(&"delegate_task"));
        assert!(!no_sub.contains(&"review_initiative"));
        assert!(!no_sub.contains(&"call_human"));
        assert!(!no_sub.contains(&"create_anima"));
        let forced = ToolSurfaceContext {
            force_submit_tasks: true,
            ..ctx
        };
        assert!(resolve_mcp_tool_surface(&forced, "chat").contains(&"submit_tasks"));
    }

    #[test]
    fn relaxes_only_top_level_integer_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer"},
                "nested": {"type": "object", "properties": {"n": {"type": "integer"}}}
            }
        });
        let out = relax_integer_types(&schema);
        assert_eq!(
            out["properties"]["limit"]["type"],
            json!(["integer", "string"])
        );
        assert_eq!(
            out["properties"]["nested"]["properties"]["n"]["type"],
            json!("integer")
        );
    }

    #[test]
    fn supervisor_resolution_matches_v1_examples() {
        assert_eq!(
            resolve_supervisor_name("そら（sora）").as_deref(),
            Some("sora")
        );
        assert_eq!(resolve_supervisor_name("sakura").as_deref(), Some("sakura"));
        assert_eq!(resolve_supervisor_name("(なし)"), None);
        assert_eq!(resolve_supervisor_name("（なし）"), None);
        assert_eq!(resolve_supervisor_name("---"), None);
        assert_eq!(resolve_supervisor_name("そら"), None);
    }

    #[test]
    fn list_tools_uses_embedded_schemas_and_visible_set() {
        let visible: HashSet<String> = ["list_tasks", "heartbeat_done"]
            .into_iter()
            .map(String::from)
            .collect();
        let tools = list_tools(&visible);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "list_tasks");
        assert_eq!(tools[1]["name"], "heartbeat_done");
        let props = tools[1]["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(
            props["next_wake_minutes"]["type"],
            json!(["integer", "string"])
        );
    }
}
