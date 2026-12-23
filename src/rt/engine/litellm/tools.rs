//! Tool surface, MCP merge and tool execution for the LiteLLM engine.
//! Ports `core/tooling/policy/surface.py`, `_litellm_tools.py:79-405` and the
//! Mode A builder schema ordering from `core/tooling/policy/schemas/builder.py`.
use super::builtin::{self, TodoState, ToolContext};
use super::config::{Config, ModelConfig};
use super::mcp_client::{McpCallResult, McpClient, McpTool};
use super::messages::{ParsedToolCall, invalid_arguments_content, wrap_tool_result};
use crate::rt::engine::run_env::RuntimeEnvContext;
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

/// Ordered Mode A builder candidate names, matching `surface.py:78-112`.
pub const BUILDER_TOOL_NAMES: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "WebSearch",
    "WebFetch",
    "read_memory_file",
    "write_memory_file",
    "send_message",
    "report_procedure_outcome",
    "report_knowledge_outcome",
    "grant_workspace_access",
    "attach_file",
    "call_human",
    "ping_subordinate",
    "delegate_task",
    "submit_tasks",
    "update_task",
    "list_tasks",
    "heartbeat_done",
    "review_initiative",
    "todo_write",
    "create_skill",
    "trust_skill",
    "curate_skills",
    "archive_skill",
    "restore_skill",
    "block_skill",
    "unblock_skill",
    "delete_skill",
    "set_skill_lifecycle",
];

pub const LOCAL_BUILTIN_NAMES: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "WebSearch",
    "WebFetch",
    "todo_write",
];

const COMPACT_TOOL_NAMES: &[&str] = &[
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "read_memory_file",
    "write_memory_file",
    "send_message",
];

const SKILL_MANAGEMENT_TOOL_NAMES: &[&str] = &[
    "curate_skills",
    "archive_skill",
    "restore_skill",
    "block_skill",
    "unblock_skill",
    "delete_skill",
    "set_skill_lifecycle",
    "promote_procedure_to_skill",
];

const WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "write_memory_file",
    "Write",
    "Edit",
];

#[derive(Debug, Clone, Default)]
pub struct SurfaceContext {
    pub has_subordinates: bool,
    pub include_notification_tools: bool,
    pub compact: bool,
}

pub fn is_local_builtin(name: &str) -> bool {
    LOCAL_BUILTIN_NAMES.contains(&name)
}

fn is_trust_trigger(trigger: &str) -> bool {
    let normalized = trigger.trim();
    normalized.starts_with("message:")
        || matches!(normalized, "" | "manual" | "chat" | "greet:user")
}

fn submit_tasks_enabled(trigger: &str) -> bool {
    let normalized = trigger.trim();
    matches!(
        normalized,
        "background" | "submit_tasks" | "heartbeat" | "cron" | "inbox"
    ) || ["background:", "submit_tasks:", "cron:", "inbox:"]
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
}

fn heartbeat_done_enabled(trigger: &str) -> bool {
    let normalized = trigger.trim();
    normalized == "heartbeat" || normalized.starts_with("heartbeat:")
}

fn attachments_enabled(trigger: &str) -> bool {
    trigger.trim().starts_with("message:")
}

/// Evaluate Mode A builder gates matching `resolve_tool_surface(..., "A")`.
pub fn builder_visible_names(context: &SurfaceContext, trigger: &str) -> Vec<String> {
    let normalized = trigger.trim();
    let mut names: HashSet<&str> = BUILDER_TOOL_NAMES.iter().copied().collect();
    if !context.include_notification_tools {
        names.remove("call_human");
    }
    if !context.has_subordinates {
        names.remove("delegate_task");
        names.remove("ping_subordinate");
        names.remove("review_initiative");
    }
    if !heartbeat_done_enabled(normalized) {
        names.remove("heartbeat_done");
    }
    if !is_trust_trigger(normalized) {
        names.remove("trust_skill");
    }
    if !normalized.is_empty() {
        for skill in SKILL_MANAGEMENT_TOOL_NAMES {
            names.remove(skill);
        }
    }
    if !submit_tasks_enabled(normalized) {
        names.remove("submit_tasks");
    }
    if !attachments_enabled(normalized) {
        names.remove("attach_file");
    }
    if context.compact {
        let compact: HashSet<&str> = COMPACT_TOOL_NAMES.iter().copied().collect();
        names.retain(|n| compact.contains(n));
    }
    BUILDER_TOOL_NAMES
        .iter()
        .filter(|n| names.contains(**n))
        .map(|n| (*n).to_string())
        .collect()
}

/// v1 `BaseExecutor._has_subordinates` (`base.py:732-741`): any anima entry
/// whose supervisor is this anima (including entries for itself).
pub fn has_subordinates(config: &Config, anima_name: &str) -> bool {
    config
        .animas
        .values()
        .any(|entry| entry.supervisor.as_deref() == Some(anima_name))
}

/// Mode A `call_human` gate: top-level anima with at least one notifier channel.
/// Ports `agent_core.py:217-245` + `HumanNotifier.from_config` behavior.
pub fn notification_tools_enabled(config: &Config, anima_name: &str) -> bool {
    if let Some(entry) = config.animas.get(anima_name)
        && entry.supervisor.is_some()
    {
        return false;
    }
    let hn = &config.human_notification;
    let mut included: Vec<&str> = Vec::new();
    if hn.enabled {
        for channel in &hn.channels {
            if channel.enabled && !channel.r#type.is_empty() {
                included.push(channel.r#type.as_str());
            }
        }
    }
    if hn.web_ui && !included.contains(&"web") {
        included.push("web");
    }
    !included.is_empty()
}

pub fn anima_name_from_dir(anima_dir: &Path) -> String {
    anima_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn context_for_run(config: &Config, anima_dir: &Path, context_window: i64) -> SurfaceContext {
    let name = anima_name_from_dir(anima_dir);
    SurfaceContext {
        has_subordinates: has_subordinates(config, &name),
        include_notification_tools: notification_tools_enabled(config, &name),
        compact: context_window <= 8192,
    }
}

static CANONICAL_TOOLS: LazyLock<Vec<Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("builder_tools.json"))
        .expect("embedded builder_tools.json is valid JSON")
});

static CANONICAL_BY_NAME: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for tool in CANONICAL_TOOLS.iter() {
        if let Some(name) = tool.get("name").and_then(Value::as_str) {
            map.insert(name.to_string(), tool.clone());
        }
    }
    map
});

pub fn canonical_tool(name: &str) -> Option<&'static Value> {
    CANONICAL_BY_NAME.get(name)
}

/// Convert a canonical flat schema (`{name, description, parameters}`) to the
/// OpenAI/LiteLLM function wrapper.
pub fn to_litellm_schema(canonical: &Value) -> Value {
    let name = canonical.get("name").and_then(Value::as_str).unwrap_or("");
    let description = canonical
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parameters = canonical
        .get("parameters")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    })
}

/// Convert an MCP tool listing into the OpenAI/LiteLLM function wrapper.
pub fn mcp_to_litellm_schema(tool: &McpTool) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.input_schema,
        }
    })
}

#[derive(Debug, Clone)]
pub struct ToolCatalog {
    pub tools: Vec<Value>,
    pub names: Vec<String>,
    pub mcp_available: bool,
    pub mcp_tool_names: HashSet<String>,
}

impl ToolCatalog {
    pub fn len(&self) -> usize {
        self.tools.len()
    }
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
    pub fn tool_names(&self) -> Vec<String> {
        self.names.clone()
    }
}

/// Merge MCP-listed AnimaWorks tools into the builder surface.
///
/// If MCP is unavailable or lists no tools the full builder surface is kept
/// (fail-open); otherwise local built-ins plus supervisor/trust tools remain,
/// while other canonical names are only exposed when the MCP server lists them.
pub fn build_tool_catalog(
    context: &SurfaceContext,
    trigger: &str,
    mcp_tools: &[McpTool],
) -> ToolCatalog {
    let visible = builder_visible_names(context, trigger);
    let mcp_by_name: HashMap<String, &McpTool> = mcp_tools
        .iter()
        .map(|tool| (tool.name.clone(), tool))
        .collect();
    let use_merge = !mcp_tools.is_empty();
    let mut tools = Vec::new();
    let mut names = Vec::new();
    for name in visible {
        let schema = if use_merge {
            let is_local = is_local_builtin(&name);
            let is_anchor = matches!(name.as_str(), "trust_skill" | "ping_subordinate");
            if !is_local && !is_anchor && !mcp_by_name.contains_key(&name) {
                continue;
            }
            if let Some(tool) = mcp_by_name.get(&name) {
                mcp_to_litellm_schema(tool)
            } else if let Some(canonical) = canonical_tool(&name) {
                to_litellm_schema(canonical)
            } else {
                continue;
            }
        } else if let Some(canonical) = canonical_tool(&name) {
            to_litellm_schema(canonical)
        } else {
            continue;
        };
        tools.push(schema);
        names.push(name);
    }
    ToolCatalog {
        tools,
        names,
        mcp_available: use_merge,
        mcp_tool_names: mcp_by_name.keys().cloned().collect(),
    }
}

pub fn builder_tool_catalog_without_mcp(context: &SurfaceContext, trigger: &str) -> ToolCatalog {
    build_tool_catalog(context, trigger, &[])
}

#[derive(Debug, Clone)]
pub struct ExecutedCall {
    pub id: String,
    pub name: String,
    pub output: String,
    pub is_error: bool,
}

impl ExecutedCall {
    pub fn content(&self) -> String {
        wrap_tool_result(&self.name, &self.output)
    }
}

pub struct ToolRuntime<'a> {
    pub anima_dir: &'a Path,
    pub data_dir: &'a Path,
    pub cwd: &'a Path,
    pub config: &'a Config,
    pub model_config: &'a ModelConfig,
    pub context_window: i64,
    pub trigger: &'a str,
    pub todo: TodoState,
    pub mcp: Option<&'a mut McpClient>,
    pub runtime_env: RuntimeEnvContext,
    pub request_env: Vec<(String, String)>,
}

impl<'a> ToolRuntime<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        anima_dir: &'a Path,
        data_dir: &'a Path,
        cwd: &'a Path,
        config: &'a Config,
        model_config: &'a ModelConfig,
        context_window: i64,
        trigger: &'a str,
        mcp: Option<&'a mut McpClient>,
    ) -> Self {
        Self {
            anima_dir,
            data_dir,
            cwd,
            config,
            model_config,
            context_window,
            trigger,
            todo: TodoState::default(),
            mcp,
            runtime_env: RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        }
    }

    pub fn set_runtime_env(&mut self, runtime_env: RuntimeEnvContext) {
        self.runtime_env = runtime_env;
    }

    pub fn set_request_env(&mut self, request_env: Vec<(String, String)>) {
        self.request_env = request_env;
    }

    async fn execute_local(&mut self, name: &str, args: &Value) -> Result<String> {
        let mut ctx = ToolContext {
            anima_dir: self.anima_dir,
            data_dir: self.data_dir,
            cwd: self.cwd,
            config: self.config,
            model_config: self.model_config,
            context_window: self.context_window,
            trigger: self.trigger,
            todo: std::mem::take(&mut self.todo),
            runtime_env: self.runtime_env.clone(),
            request_env: self.request_env.clone(),
        };
        let result = builtin::execute(&mut ctx, name, args).await;
        self.todo = std::mem::take(&mut ctx.todo);
        result
    }

    async fn execute_mcp(&mut self, name: &str, args: &Value) -> (String, bool) {
        let Some(client) = self.mcp.as_deref_mut() else {
            return (
                error_output(
                    "ToolNotFound",
                    &format!("Tool '{name}' is not exposed in this execution mode"),
                    None,
                    "",
                ),
                true,
            );
        };
        match client.call_tool(name, args).await {
            Ok(McpCallResult { text, is_error }) => {
                let failed = is_error || output_is_error(&text);
                (text, failed)
            }
            Err(err) => (error_output("MCPError", &err.to_string(), None, ""), true),
        }
    }
}

fn error_output(
    error_type: &str,
    message: &str,
    context: Option<(&str, Value)>,
    suggestion: &str,
) -> String {
    let mut obj = Map::new();
    obj.insert("status".into(), Value::String("error".into()));
    obj.insert("error_type".into(), Value::String(error_type.into()));
    obj.insert("message".into(), Value::String(message.into()));
    if let Some((key, value)) = context {
        let mut ctx = Map::new();
        ctx.insert(key.to_string(), value);
        obj.insert("context".into(), Value::Object(ctx));
    }
    if !suggestion.is_empty() {
        obj.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    Value::Object(obj).to_string()
}

pub fn output_is_error(output: &str) -> bool {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(output.trim()) else {
        return false;
    };
    if obj.get("status").and_then(Value::as_str) == Some("error") {
        return true;
    }
    if obj.get("error_type").is_some_and(|v| !v.is_null()) {
        return true;
    }
    obj.get("error")
        .is_some_and(|v| !v.is_null() && v != &Value::String(String::new()))
}

/// Execute parsed tool calls matching v1 `_process_streaming_tool_calls`:
/// unparseable arguments fail immediately, then parallel-safe calls run
/// concurrently and later same-path write calls run in serial batches.
pub async fn execute_tool_calls(
    runtime: &mut ToolRuntime<'_>,
    calls: &[ParsedToolCall],
) -> Vec<ExecutedCall> {
    let mut invalid = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    for (idx, call) in calls.iter().enumerate() {
        if call.arguments.is_none() {
            let raw = call.raw_arguments.clone().unwrap_or_default();
            let output = invalid_arguments_content(&raw);
            let is_error = output_is_error(&output);
            invalid.push(ExecutedCall {
                id: call.id.clone(),
                name: call.name.clone(),
                output,
                is_error,
            });
        } else {
            pending.push(idx);
        }
    }
    if pending.is_empty() {
        return invalid;
    }
    let (parallel, serial_batches) = partition_tool_calls(calls, &pending);

    // Run local parallel calls concurrently. Non-local calls and todo_write are
    // completed sequentially and fill their original result slots.
    let mut parallel_results: Vec<Option<ExecutedCall>> = vec![None; parallel.len()];
    let mut futures = Vec::new();
    for (slot, &idx) in parallel.iter().enumerate() {
        let call = &calls[idx];
        let args = call.arguments.clone().unwrap_or_else(|| json!({}));
        if is_local_builtin(&call.name) && call.name != "todo_write" {
            let anima_dir = runtime.anima_dir;
            let data_dir = runtime.data_dir;
            let cwd = runtime.cwd;
            let config = runtime.config;
            let model_config = runtime.model_config;
            let context_window = runtime.context_window;
            let trigger = runtime.trigger;
            let runtime_env = runtime.runtime_env.clone();
            let request_env = runtime.request_env.clone();
            let name = call.name.clone();
            futures.push(async move {
                let mut ctx = ToolContext {
                    anima_dir,
                    data_dir,
                    cwd,
                    config,
                    model_config,
                    context_window,
                    trigger,
                    todo: TodoState::default(),
                    runtime_env,
                    request_env,
                };
                let result = builtin::execute(&mut ctx, &name, &args).await;
                (slot, result)
            });
        }
    }
    let joined = futures_util::future::join_all(futures).await;
    for (slot, result) in joined {
        let idx = parallel[slot];
        let call = &calls[idx];
        let (output, is_error) = match result {
            Ok(output) => {
                let failed = output_is_error(&output);
                (output, failed)
            }
            Err(err) => (
                error_output("ExecutionError", &err.to_string(), None, ""),
                true,
            ),
        };
        parallel_results[slot] = Some(ExecutedCall {
            id: call.id.clone(),
            name: call.name.clone(),
            output,
            is_error,
        });
    }
    for (slot, &idx) in parallel.iter().enumerate() {
        if parallel_results[slot].is_some() {
            continue;
        }
        let call = &calls[idx];
        let args = call.arguments.clone().unwrap_or_else(|| json!({}));
        let (output, is_error) = if is_local_builtin(&call.name) {
            match runtime.execute_local(&call.name, &args).await {
                Ok(output) => {
                    let failed = output_is_error(&output);
                    (output, failed)
                }
                Err(err) => (
                    error_output("ExecutionError", &err.to_string(), None, ""),
                    true,
                ),
            }
        } else {
            runtime.execute_mcp(&call.name, &args).await
        };
        parallel_results[slot] = Some(ExecutedCall {
            id: call.id.clone(),
            name: call.name.clone(),
            output,
            is_error,
        });
    }

    let mut out = invalid;
    for entry in parallel_results.into_iter().flatten() {
        out.push(entry);
    }
    for batch in serial_batches {
        for idx in batch {
            let call = &calls[idx];
            let args = call.arguments.clone().unwrap_or_else(|| json!({}));
            let (output, is_error) = if is_local_builtin(&call.name) {
                match runtime.execute_local(&call.name, &args).await {
                    Ok(output) => {
                        let failed = output_is_error(&output);
                        (output, failed)
                    }
                    Err(err) => (
                        error_output("ExecutionError", &err.to_string(), None, ""),
                        true,
                    ),
                }
            } else {
                runtime.execute_mcp(&call.name, &args).await
            };
            out.push(ExecutedCall {
                id: call.id.clone(),
                name: call.name.clone(),
                output,
                is_error,
            });
        }
    }
    out
}

/// Partition pending valid tool calls into parallel-safe indices and serial
/// same-path write batches (`_litellm_tools.py:79-110`).
pub fn partition_tool_calls(
    calls: &[ParsedToolCall],
    pending: &[usize],
) -> (Vec<usize>, Vec<Vec<usize>>) {
    let mut parallel = Vec::new();
    let mut serial_by_path: Vec<(String, Vec<usize>)> = Vec::new();
    for &idx in pending {
        let call = &calls[idx];
        if WRITE_TOOLS.contains(&call.name.as_str()) {
            let args = call.arguments.clone().unwrap_or_else(|| json!({}));
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some((_, batch)) = serial_by_path.iter_mut().find(|(p, _)| *p == path) {
                batch.push(idx);
            } else {
                serial_by_path.push((path, Vec::new()));
                parallel.push(idx);
            }
        } else {
            parallel.push(idx);
        }
    }
    let serial_batches = serial_by_path
        .into_iter()
        .map(|(_, batch)| batch)
        .filter(|batch| !batch.is_empty())
        .collect();
    (parallel, serial_batches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::litellm::config::{AnimaEntry, HumanNotification, NotificationChannel};
    use serde_json::json;
    use tempfile::tempdir;

    fn config_with_notifications(enabled: bool, channels: Vec<NotificationChannel>) -> Config {
        let mut config = Config::default();
        config.human_notification = HumanNotification {
            channels,
            enabled,
            web_ui: true,
        };
        config
    }

    #[test]
    fn builder_surface_gates_follow_trigger_and_context() {
        let base = SurfaceContext::default();
        let names = builder_visible_names(&base, "");
        assert!(names.contains(&"Read".to_string()));
        assert!(!names.contains(&"call_human".to_string()));
        assert!(!names.contains(&"delegate_task".to_string()));
        assert!(!names.contains(&"ping_subordinate".to_string()));
        assert!(names.contains(&"trust_skill".to_string()));
        assert!(!names.contains(&"submit_tasks".to_string()));
        assert!(!names.contains(&"attach_file".to_string()));
        assert!(names.contains(&"create_skill".to_string()));
        assert!(!names.contains(&"heartbeat_done".to_string()));

        let all = SurfaceContext {
            has_subordinates: true,
            include_notification_tools: true,
            compact: false,
        };
        let chat = builder_visible_names(&all, "message:alice");
        assert!(chat.contains(&"call_human".to_string()));
        assert!(chat.contains(&"attach_file".to_string()));
        assert!(chat.contains(&"trust_skill".to_string()));
        assert!(chat.contains(&"create_skill".to_string()));
        assert!(!chat.contains(&"curate_skills".to_string()));
        assert!(!chat.contains(&"submit_tasks".to_string()));
        let heartbeat = builder_visible_names(&all, "heartbeat");
        assert!(heartbeat.contains(&"heartbeat_done".to_string()));
        assert!(heartbeat.contains(&"delegate_task".to_string()));
        assert!(heartbeat.contains(&"submit_tasks".to_string()));
        assert!(!heartbeat.contains(&"trust_skill".to_string()));
        let cron_msg = builder_visible_names(&all, "cron:daily");
        assert!(cron_msg.contains(&"submit_tasks".to_string()));
        assert!(cron_msg.contains(&"create_skill".to_string()));
        let compact = builder_visible_names(
            &SurfaceContext {
                compact: true,
                ..all.clone()
            },
            "message:alice",
        );
        assert_eq!(
            compact,
            vec![
                "Read",
                "Write",
                "Edit",
                "Bash",
                "Grep",
                "Glob",
                "read_memory_file",
                "write_memory_file",
                "send_message"
            ]
        );
    }

    #[test]
    fn notification_gate_and_supervisor_gate() {
        let no_channel = config_with_notifications(false, vec![]);
        assert!(notification_tools_enabled(&no_channel, "alice"));
        let mut web_off = config_with_notifications(false, vec![]);
        web_off.human_notification.web_ui = false;
        assert!(!notification_tools_enabled(&web_off, "alice"));
        let mut channels_disabled = config_with_notifications(
            true,
            vec![NotificationChannel {
                r#type: "slack".into(),
                enabled: false,
                config: Default::default(),
            }],
        );
        channels_disabled.human_notification.web_ui = true;
        assert!(notification_tools_enabled(&channels_disabled, "alice"));
        channels_disabled.human_notification.web_ui = false;
        assert!(!notification_tools_enabled(&channels_disabled, "alice"));
        let mut with_channel = config_with_notifications(
            true,
            vec![NotificationChannel {
                r#type: "slack".into(),
                enabled: true,
                config: Default::default(),
            }],
        );
        with_channel.human_notification.web_ui = false;
        assert!(notification_tools_enabled(&with_channel, "alice"));
        let mut with_web = config_with_notifications(
            true,
            vec![NotificationChannel {
                r#type: "web".into(),
                enabled: true,
                config: Default::default(),
            }],
        );
        with_web.human_notification.web_ui = true;
        assert!(notification_tools_enabled(&with_web, "alice"));

        let mut config = Config::default();
        config.animas.insert(
            "alice".into(),
            AnimaEntry {
                supervisor: Some("boss".into()),
                ..Default::default()
            },
        );
        assert!(!notification_tools_enabled(&config, "alice"));
        config.animas.insert(
            "bob".into(),
            AnimaEntry {
                supervisor: Some("alice".into()),
                ..Default::default()
            },
        );
        assert!(has_subordinates(&config, "alice"));
        assert!(!has_subordinates(&config, "carol"));
        let ctx = context_for_run(&config, Path::new("/tmp/alice"), 128000);
        assert!(ctx.has_subordinates);
        assert!(!ctx.include_notification_tools);
        let ctx = context_for_run(&config, Path::new("/tmp/alice"), 4096);
        assert!(ctx.compact);
    }

    #[test]
    fn canonical_tool_schemas_embed_all_builder_tools_in_order() {
        let tools = super::CANONICAL_TOOLS.clone();
        assert_eq!(tools.len(), BUILDER_TOOL_NAMES.len());
        for (tool, name) in tools.iter().zip(BUILDER_TOOL_NAMES.iter()) {
            assert_eq!(tool["name"], *name);
            assert!(tool.get("parameters").is_some());
            let litellm = to_litellm_schema(tool);
            assert_eq!(litellm["type"], "function");
            assert_eq!(litellm["function"]["name"], *name);
            assert_eq!(litellm["function"]["parameters"], tool["parameters"]);
            assert_eq!(litellm["function"]["description"], tool["description"]);
        }
        assert_eq!(canonical_tool("Read").unwrap()["name"], "Read");
        assert!(canonical_tool("missing").is_none());
    }

    #[test]
    fn catalog_merges_mcp_tools_or_fails_open() {
        let mcp_tools = vec![
            McpTool {
                name: "send_message".into(),
                description: "mcp send".into(),
                input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
            },
            McpTool {
                name: "read_memory_file".into(),
                description: "mcp read".into(),
                input_schema: json!({"type": "object"}),
            },
            McpTool {
                name: "external_tool".into(),
                description: "external".into(),
                input_schema: json!({"type": "object"}),
            },
        ];
        let ctx = SurfaceContext {
            has_subordinates: true,
            include_notification_tools: true,
            compact: false,
        };
        let catalog = build_tool_catalog(&ctx, "message:alice", &mcp_tools);
        assert!(catalog.mcp_available);
        let names = catalog.tool_names();
        assert!(names.contains(&"send_message".to_string()));
        assert!(names.contains(&"read_memory_file".to_string()));
        assert!(names.contains(&"Read".to_string()));
        assert!(names.contains(&"trust_skill".to_string()));
        assert!(names.contains(&"ping_subordinate".to_string()));
        assert!(!names.contains(&"delegate_task".to_string()));
        assert!(!names.contains(&"call_human".to_string()));
        let send = catalog
            .tools
            .iter()
            .find(|t| t["function"]["name"] == "send_message")
            .unwrap();
        assert_eq!(send["function"]["description"], "mcp send");
        let read = catalog
            .tools
            .iter()
            .find(|t| t["function"]["name"] == "Read")
            .unwrap();
        assert_eq!(read["function"]["name"], "Read");
        assert!(!names.contains(&"external_tool".to_string()));

        let fail_open = build_tool_catalog(&SurfaceContext::default(), "", &[]);
        assert!(!fail_open.mcp_available);
        assert!(fail_open.tool_names().contains(&"create_skill".to_string()));
        let direct = builder_tool_catalog_without_mcp(&SurfaceContext::default(), "");
        assert_eq!(direct.len(), fail_open.len());
    }

    #[test]
    fn partition_parallel_and_serial_writes() {
        let calls = vec![
            ParsedToolCall {
                id: "1".into(),
                name: "Write".into(),
                arguments: Some(json!({"path": "/a"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "2".into(),
                name: "Read".into(),
                arguments: Some(json!({"path": "/b"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "3".into(),
                name: "Write".into(),
                arguments: Some(json!({"path": "/a"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "4".into(),
                name: "Edit".into(),
                arguments: Some(json!({"path": "/a"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "5".into(),
                name: "Write".into(),
                arguments: None,
                raw_arguments: Some("bad".into()),
            },
        ];
        let (parallel, serial) = partition_tool_calls(&calls, &[0, 1, 2, 3]);
        assert_eq!(parallel, vec![0, 1]);
        assert_eq!(serial, vec![vec![2, 3]]);
    }

    #[tokio::test]
    async fn execute_invalid_unknown_and_local_tools() {
        let tmp = tempdir().unwrap();
        let config = Config::default();
        let mc = ModelConfig {
            model: "openai/test".into(),
            max_tokens: 8192,
            ..Default::default()
        };
        let mut runtime = ToolRuntime::new(
            tmp.path(),
            tmp.path(),
            tmp.path(),
            &config,
            &mc,
            128000,
            "",
            None,
        );
        let calls = vec![
            ParsedToolCall {
                id: "i".into(),
                name: "Read".into(),
                arguments: None,
                raw_arguments: Some("{bad".into()),
            },
            ParsedToolCall {
                id: "t".into(),
                name: "todo_write".into(),
                arguments: Some(
                    json!({"todos": [{"id": "1", "content": "x", "status": "pending"}]}),
                ),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "m".into(),
                name: "send_message".into(),
                arguments: Some(json!({"text": "hi"})),
                raw_arguments: None,
            },
        ];
        let results = execute_tool_calls(&mut runtime, &calls).await;
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].id, "i");
        assert!(results[0].is_error);
        assert!(results[0].output.contains("InvalidArguments"));
        assert_eq!(results[1].id, "t");
        assert!(!results[1].is_error);
        assert!(results[1].output.contains("\"status\": \"ok\""));
        assert_eq!(results[2].id, "m");
        assert!(results[2].is_error);
        assert!(results[2].output.contains("ToolNotFound"));
        assert!(results[1].content().starts_with("<tool_result "));
        assert!(runtime.todo.items.len() == 1);
    }

    #[tokio::test]
    async fn execute_parallel_local_bash_and_serial_writes() {
        let tmp = tempdir().unwrap();
        let anima_dir = tmp.path().join("alice");
        std::fs::create_dir_all(&anima_dir).unwrap();
        std::fs::write(
            anima_dir.join("permissions.json"),
            r#"{"commands":{"allow_all":true}}"#,
        )
        .unwrap();
        let config = Config::default();
        let mc = ModelConfig {
            model: "openai/test".into(),
            max_tokens: 8192,
            ..Default::default()
        };
        let mut runtime = ToolRuntime::new(
            &anima_dir,
            tmp.path(),
            &anima_dir,
            &config,
            &mc,
            128000,
            "",
            None,
        );
        let calls = vec![
            ParsedToolCall {
                id: "1".into(),
                name: "Write".into(),
                arguments: Some(json!({"path": "a.txt", "content": "first"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "2".into(),
                name: "Write".into(),
                arguments: Some(json!({"path": "a.txt", "content": "second"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "3".into(),
                name: "Bash".into(),
                arguments: Some(json!({"command": "true"})),
                raw_arguments: None,
            },
        ];
        let results = execute_tool_calls(&mut runtime, &calls).await;
        assert_eq!(results.len(), 3);
        let by_id: HashMap<&str, &ExecutedCall> =
            results.iter().map(|r| (r.id.as_str(), r)).collect();
        assert_eq!(
            std::fs::read_to_string(anima_dir.join("a.txt")).unwrap(),
            "second"
        );
        assert!(by_id["1"].output.contains("Written"));
        assert!(!by_id["2"].is_error);
        assert!(!by_id["3"].is_error);
    }

    #[tokio::test]
    async fn execute_mcp_tool_and_error() {
        let tmp = tempdir().unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/rt-engine-litellm/fake_mcp.py");
        let args = vec![script.display().to_string()];
        let mut client = McpClient::start("python3", &args, &[], tmp.path())
            .await
            .expect("start fake MCP");
        let config = Config::default();
        let mc = ModelConfig {
            model: "openai/test".into(),
            max_tokens: 8192,
            ..Default::default()
        };
        let mut runtime = ToolRuntime::new(
            tmp.path(),
            tmp.path(),
            tmp.path(),
            &config,
            &mc,
            128000,
            "",
            Some(&mut client),
        );
        let calls = vec![
            ParsedToolCall {
                id: "s".into(),
                name: "send_message".into(),
                arguments: Some(json!({"text": "hello"})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "e".into(),
                name: "send_message".into(),
                arguments: Some(json!({})),
                raw_arguments: None,
            },
            ParsedToolCall {
                id: "u".into(),
                name: "unknown_tool".into(),
                arguments: Some(json!({})),
                raw_arguments: None,
            },
        ];
        let results = execute_tool_calls(&mut runtime, &calls).await;
        assert_eq!(results.len(), 3);
        assert!(!results[0].is_error);
        assert!(results[0].output.contains("sent:"));
        assert!(results[1].is_error);
        assert!(results[2].is_error);
        super::super::mcp_client::shutdown_client(client)
            .await
            .unwrap();
    }

    #[test]
    fn output_error_detection_and_local_builtins() {
        assert!(output_is_error(r#"{"status":"error","error_type":"X"}"#));
        assert!(output_is_error(r#"{"error_type":"X"}"#));
        assert!(output_is_error(r#"{"error":"bad"}"#));
        assert!(!output_is_error(r#"{"status":"ok"}"#));
        assert!(!output_is_error("plain text"));
        assert!(is_local_builtin("Bash"));
        assert!(!is_local_builtin("send_message"));
    }
}
