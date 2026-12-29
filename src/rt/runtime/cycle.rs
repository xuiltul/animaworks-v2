//! One non-streaming anima cycle (v1 `core/agent/cycle.py` `run_cycle`).

use std::sync::Arc;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::Value;

use crate::rt::config::ModelConfig;
use crate::rt::engine::{Event, Failure, McpLaunch, Mode, RunOutcome, RunRequest};
use crate::rt::runtime::fallback::{self, FallbackContext, same_effective_model};
use crate::rt::runtime::prompt_log::{
    Clock, PromptLog, PromptLogContext, PromptLogEnd, PromptLogStart,
};

/// Input for one cycle run.
#[derive(Clone)]
pub struct CycleSpec {
    pub anima_dir: std::path::PathBuf,
    pub data_dir: std::path::PathBuf,
    /// User prompt text (built by the trigger lane).
    pub prompt: String,
    pub trigger: String,
    pub thread_id: String,
    pub prior_messages: Vec<serde_json::Value>,
    /// v1 `images` (`ImageData` list) forwarded to multimodal Mode A/S engines.
    pub images: Vec<serde_json::Value>,
    pub message_intent: String,
    pub model_config_override: Option<ModelConfig>,
    pub idle_timeout: std::time::Duration,
    pub deadline: Option<std::time::Instant>,
    pub interrupt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Injectable wall clock for prompt log/activity/journal/rate guard.
    pub clock: Option<Clock>,
    /// Injectable atomic comparison instant for deterministic tests.
    pub fixed_now: Option<DateTime<FixedOffset>>,
    /// Extra environment for the engine child, after the per-request ids. The supervisor puts
    /// the anima's own `ANIMAWORKS_INTERNAL_AUTH` here (v1's server sets it on each runner
    /// process), so tools calling the internal API authenticate as that anima.
    pub extra_env: Vec<(String, String)>,
}

/// Result of one cycle (v1 `CycleResult`).
#[derive(Debug, Clone)]
pub struct CycleResult {
    pub trigger: String,
    pub action: String,
    pub stop_kind: String,
    pub reason: String,
    pub thinking_text: String,
    pub session_type: String,
    pub thread_id: String,
    pub request_id: String,
    pub tool_session_id: String,
    pub duration_ms: i64,
    pub timestamp: String,
    pub context_usage_ratio: f64,
    pub context_window: i64,
    pub context_threshold: f64,
    pub total_turns: i64,
    pub truncated: bool,
    pub tool_call_records: Vec<serde_json::Value>,
    pub fallback_safe: bool,
    pub images: Vec<serde_json::Value>,
    pub cron_skill_rejections: Vec<serde_json::Value>,
    pub cron_skill_warnings: Vec<serde_json::Value>,
    pub summary: String,
    pub error_category: Option<String>,
    pub usage: Option<serde_json::Value>,
    /// Engine session id (not part of v1's serialized `CycleResult`).
    pub session_id: Option<String>,
}

/// v1's pydantic defaults: `stop_kind` is `"normal"` unless a path sets another kind
/// (`core/schemas.py`), so results built from the default (hard timeout) carry it too.
impl Default for CycleResult {
    fn default() -> Self {
        Self {
            trigger: String::new(),
            action: String::new(),
            stop_kind: "normal".to_string(),
            reason: String::new(),
            thinking_text: String::new(),
            session_type: String::new(),
            thread_id: "default".to_string(),
            request_id: String::new(),
            tool_session_id: String::new(),
            duration_ms: 0,
            timestamp: String::new(),
            context_usage_ratio: 0.0,
            context_window: 0,
            context_threshold: 0.0,
            total_turns: 0,
            truncated: false,
            tool_call_records: Vec::new(),
            fallback_safe: true,
            images: Vec::new(),
            cron_skill_rejections: Vec::new(),
            cron_skill_warnings: Vec::new(),
            summary: String::new(),
            error_category: None,
            usage: None,
            session_id: None,
        }
    }
}

impl CycleResult {
    /// v1 `CycleResult.model_dump(mode="json")` key order.
    pub fn to_value(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        map.insert("trigger".into(), serde_json::json!(self.trigger));
        map.insert("action".into(), serde_json::json!(self.action));
        map.insert("stop_kind".into(), serde_json::json!(self.stop_kind));
        map.insert("summary".into(), serde_json::json!(self.summary));
        map.insert("reason".into(), serde_json::json!(self.reason));
        map.insert(
            "thinking_text".into(),
            serde_json::json!(self.thinking_text),
        );
        map.insert("session_type".into(), serde_json::json!(self.session_type));
        map.insert("thread_id".into(), serde_json::json!(self.thread_id));
        map.insert("request_id".into(), serde_json::json!(self.request_id));
        map.insert(
            "tool_session_id".into(),
            serde_json::json!(self.tool_session_id),
        );
        map.insert("duration_ms".into(), serde_json::json!(self.duration_ms));
        map.insert("timestamp".into(), serde_json::json!(self.timestamp));
        map.insert(
            "context_usage_ratio".into(),
            serde_json::json!(self.context_usage_ratio),
        );
        map.insert(
            "context_window".into(),
            serde_json::json!(self.context_window),
        );
        map.insert(
            "context_threshold".into(),
            serde_json::json!(self.context_threshold),
        );
        map.insert("total_turns".into(), serde_json::json!(self.total_turns));
        map.insert("truncated".into(), serde_json::json!(self.truncated));
        map.insert(
            "tool_call_records".into(),
            serde_json::Value::Array(self.tool_call_records.clone()),
        );
        map.insert(
            "fallback_safe".into(),
            serde_json::json!(self.fallback_safe),
        );
        map.insert(
            "images".into(),
            serde_json::Value::Array(self.images.clone()),
        );
        map.insert(
            "cron_skill_rejections".into(),
            serde_json::Value::Array(self.cron_skill_rejections.clone()),
        );
        map.insert(
            "cron_skill_warnings".into(),
            serde_json::Value::Array(self.cron_skill_warnings.clone()),
        );
        map.insert(
            "error_category".into(),
            match &self.error_category {
                Some(value) => serde_json::json!(value),
                None => serde_json::Value::Null,
            },
        );
        map.insert(
            "usage".into(),
            match &self.usage {
                Some(value) => value.clone(),
                None => serde_json::Value::Null,
            },
        );
        serde_json::Value::Object(map)
    }
}

// v1 references below are `/Users/user/dev/animaworks/core/agent/cycle.py` line ranges unless
// another file is named. Functions marked CY4c are neutral stubs (no panic) until the CY4c
// session ports the token budget, token usage logging and chat session handling.

/// v1 `_PreparedCyclePrompt` (48-57): what `prepare_cycle_prompt` hands to the engine run.
pub(crate) struct PreparedCyclePrompt {
    pub prompt: String,
    pub system_prompt: String,
    pub uses_chat_session: bool,
    pub session_type: String,
    /// Lowercase execution mode letter (v1 `_resolve_execution_mode`).
    pub mode: String,
    pub context_window: i64,
    pub tracker: crate::rt::engine::litellm::context::ContextTracker,
    /// Runtime session ids shared by the prompt log entries and the engine run (v1
    /// `RuntimeSessionContext`).
    pub prompt_log: crate::rt::runtime::prompt_log::PromptLogContext,
    pub shortterm: crate::rt::engine::litellm::shortterm::ShortTermMemory,
    /// Pending short-term text injected into the initial system prompt (v1
    /// `prompt_context.shortterm_text`); retries/fallback reuse it.
    pub shortterm_text: String,
}

/// CY4b. v1 `_merge_stream_usage` (69-76): add a chunk's token counts into the accumulator.
pub(crate) fn merge_stream_usage(
    acc: &mut std::collections::BTreeMap<String, i64>,
    chunk: Option<&serde_json::Value>,
) {
    let Some(Value::Object(usage)) = chunk else {
        return;
    };
    if usage.is_empty() {
        return;
    }
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
    ] {
        let value = usage.get(key).and_then(Value::as_i64).unwrap_or(0);
        *acc.entry(key.to_string()).or_insert(0) += value;
    }
}

/// CY4b. v1 `_resolve_error_category` (77-98).
pub(crate) fn resolve_error_category(reason: &str, message: &str) -> Option<String> {
    if !reason.is_empty() {
        return Some(reason.to_string());
    }
    if message.is_empty() {
        return None;
    }
    let (classified, _hint) = fallback::classify_llm_error_message(message);
    Some(classified.value().to_string())
}

/// v1 `CycleMixin._cycle_fallback_channel` (237-240):
/// `(trigger or "cycle").split(":", 1)[0] or "cycle"`.
pub(crate) fn cycle_fallback_channel(trigger: &str) -> String {
    let base = if trigger.is_empty() { "cycle" } else { trigger };
    match base.split(':').next() {
        Some(head) if !head.is_empty() => head.to_string(),
        _ => "cycle".to_string(),
    }
}

/// v1 `AgentCore._extract_sender` (core/agent/agent_core.py 209-213).
fn extract_sender(trigger: &str) -> String {
    crate::rt::prompt::build::extract_sender("", trigger)
}

/// v1 `load_all_tool_schemas` for the integration modules that publish schemas.
/// Core MCP tools are not in `TOOL_MODULES` and contribute no prompt-log schemas.
fn external_tool_schemas(tool_registry: &[String]) -> Vec<Value> {
    let t = |key: &str| crate::rt::assets::t(key, &[]);
    let mut schemas = Vec::new();
    for tool in tool_registry {
        match tool.as_str() {
            "discord" => {
                schemas.push(serde_json::json!({
                    "name": "discord_channel_post",
                    "description": "Post a message to a Discord text channel. The message appears with your Anima identity (name + avatar). Returns the message ID for future reference.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "channel_id": {"type": "string", "description": "Discord channel ID"},
                            "text": {"type": "string", "description": "Message text (Markdown supported, max 2000 chars)"}
                        },
                        "required": ["channel_id", "text"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "discord_unreplied",
                    "description": "Find Discord messages that mention your name but have not been replied to. Useful during heartbeat to check for pending requests.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "channel_id": {"type": "string", "description": "Discord channel ID to search (optional — searches all cached channels if omitted)"},
                            "limit": {"type": "integer", "description": "Maximum number of results (default: 10)"}
                        },
                        "required": []
                    }
                }));
            }
            "enclave" => {
                let enclave = t("enclave.tool.schema_enclave");
                let job_id = t("enclave.tool.schema_job_id");
                schemas.push(serde_json::json!({
                    "name": "enclave_ask",
                    "description": t("enclave.tool.schema_description"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "enclave": {"type": "string", "description": enclave},
                            "question": {"type": "string", "description": t("enclave.tool.schema_question")},
                            "case_id": {"type": "string", "description": t("enclave.tool.schema_case_id")},
                            "model": {"type": "string", "description": t("enclave.tool.schema_model")},
                            "wait_s": {"type": "integer", "minimum": 0, "description": t("enclave.tool.schema_wait_s")}
                        },
                        "required": ["enclave", "question"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "enclave_status",
                    "description": t("enclave.tool.schema_status_description"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "enclave": {"type": "string", "description": enclave},
                            "job_id": {"type": "string", "description": job_id}
                        },
                        "required": ["enclave", "job_id"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "enclave_cancel",
                    "description": t("enclave.tool.schema_cancel_description"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "enclave": {"type": "string", "description": enclave},
                            "job_id": {"type": "string", "description": job_id}
                        },
                        "required": ["enclave", "job_id"]
                    }
                }));
            }
            "google_sheets" => {
                let spreadsheet_id = serde_json::json!({
                    "type": "string",
                    "description": "Spreadsheet ID or full docs.google.com URL"
                });
                let range = serde_json::json!({
                    "type": "string",
                    "description": "A1 range, optionally with sheet name (e.g. 'Sheet1!A1:C10')"
                });
                let values = serde_json::json!({
                    "type": "array",
                    "description": "2D array of cell values (list of rows)",
                    "items": {"type": "array", "items": {}}
                });
                let value_input_option = serde_json::json!({
                    "type": "string",
                    "description": "How input is interpreted: USER_ENTERED (default) or RAW",
                    "enum": ["USER_ENTERED", "RAW"]
                });
                let caution = t("tooling_schema.sheets_write_caution");
                schemas.push(serde_json::json!({
                    "name": "google_sheets_tabs",
                    "description": "List sheet tabs and basic metadata of a spreadsheet (list_tabs).",
                    "parameters": {
                        "type": "object",
                        "properties": {"spreadsheet_id": spreadsheet_id},
                        "required": ["spreadsheet_id"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "google_sheets_read",
                    "description": "Read cell values from a spreadsheet range (read_values).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "spreadsheet_id": spreadsheet_id,
                            "range": {
                                "type": "string",
                                "description": "A1 range, optionally with sheet name (e.g. 'Sheet1!A1:C10') Default: A1:Z1000"
                            }
                        },
                        "required": ["spreadsheet_id"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "google_sheets_write_values",
                    "description": format!("Overwrite cell values in a spreadsheet range (write_values). {caution}"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "spreadsheet_id": spreadsheet_id,
                            "range": range,
                            "values": values,
                            "value_input_option": value_input_option
                        },
                        "required": ["spreadsheet_id", "range", "values"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "google_sheets_append_values",
                    "description": format!("Append rows after the last data in a spreadsheet range/table (append_values). {caution}"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "spreadsheet_id": spreadsheet_id,
                            "range": range,
                            "values": values,
                            "value_input_option": value_input_option
                        },
                        "required": ["spreadsheet_id", "range", "values"]
                    }
                }));
            }
            "meeting" => {
                schemas.push(serde_json::json!({
                    "name": "meeting_board",
                    "description": t("meeting_tool.board"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "file": {"type": "string", "description": t("meeting_tool.board_file")},
                            "text": {"type": "string", "description": t("meeting_tool.board_text")}
                        }
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "meeting_chat",
                    "description": t("meeting_tool.chat"),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "text": {"type": "string", "description": t("meeting_tool.chat_text")}
                        },
                        "required": ["text"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "meeting_leave",
                    "description": t("meeting_tool.leave"),
                    "parameters": {"type": "object", "properties": {}}
                }));
            }
            "slack" => {
                schemas.push(serde_json::json!({
                    "name": "slack_channel_post",
                    "description": "Post a message to an actual Slack channel via Bot Token API. Returns the message ts for future updates via slack_channel_update. Use this for external Slack channels (not internal Board).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "channel_id": {"type": "string", "description": "Slack channel ID (e.g. C0AJ4J5KK46)"},
                            "text": {"type": "string", "description": "Message text (Markdown will be converted to Slack mrkdwn)"},
                            "thread_ts": {"type": "string", "description": "Optional parent message ts to reply in-thread"}
                        },
                        "required": ["channel_id", "text"]
                    }
                }));
                schemas.push(serde_json::json!({
                    "name": "slack_channel_update",
                    "description": "Update an existing Slack message by ts. The message is silently replaced (no notification). Use this for live dashboards like task-board.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "channel_id": {"type": "string", "description": "Slack channel ID"},
                            "ts": {"type": "string", "description": "Message timestamp to update (from slack_channel_post result)"},
                            "text": {"type": "string", "description": "New message text"}
                        },
                        "required": ["channel_id", "ts", "text"]
                    }
                }));
            }
            _ => {}
        }
    }
    schemas
}

fn cycle_clock(spec: &CycleSpec) -> Clock {
    if let Some(clock) = &spec.clock {
        return clock.clone();
    }
    if let Some(now) = spec.fixed_now {
        return Arc::new(move || now);
    }
    Arc::new(crate::rt::state::now_local)
}

struct CycleEpochClock {
    clock: Clock,
}

impl crate::rt::runtime::rate_guard::Clock for CycleEpochClock {
    fn now(&self) -> f64 {
        (self.clock)().timestamp_millis() as f64 / 1000.0
    }
}

pub(crate) fn cycle_fallback_context(spec: &CycleSpec) -> Result<FallbackContext> {
    let path = crate::rt::config::config_path(Some(&spec.data_dir));
    let config = if path.exists() {
        crate::rt::config::load_config(&path)?
    } else {
        crate::rt::config::Config::default()
    };
    let clock = cycle_clock(spec);
    let epoch_clock: Arc<dyn crate::rt::runtime::rate_guard::Clock> = Arc::new(CycleEpochClock {
        clock: clock.clone(),
    });
    let anima_name = spec
        .anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    let guard = crate::rt::runtime::rate_guard::RateGuard::with_clock(
        Some(config.llm_rate_guard.clone()),
        Some(spec.data_dir.join("shared").join("llm_rate_guard.json")),
        epoch_clock.clone(),
    )
    .with_actor(anima_name);
    let mut ctx = FallbackContext::new(
        config,
        guard,
        crate::rt::runtime::busy_probe::BusyProbe::http(),
        Arc::new(fallback::engine_available_letter),
        epoch_clock,
        clock,
    );
    let session_type = crate::rt::prompt::session::resolve_runtime_session_type(&spec.trigger);
    ctx.activity_context =
        crate::rt::activity::activity_context_from_trigger(&spec.trigger, session_type);
    Ok(ctx)
}

/// CY4b. v1 `_cycle_preflight_config` (241-266) via `fallback::preflight_fallback_config`:
/// returns (primary config, active override).
pub(crate) fn cycle_preflight_config(
    spec: &CycleSpec,
) -> Result<(ModelConfig, Option<ModelConfig>)> {
    let primary = match &spec.model_config_override {
        Some(override_config) => override_config.clone(),
        None => crate::rt::config::load_model_config_in(&spec.data_dir, &spec.anima_dir)?,
    };
    if primary.fallback_models.is_empty() || !goal_fallback_allowed(&spec.data_dir, &spec.trigger) {
        return Ok((primary, spec.model_config_override.clone()));
    }
    let ctx = cycle_fallback_context(spec)?;
    let effective = fallback::preflight_fallback_config(
        &ctx,
        &spec.anima_dir,
        &primary,
        &cycle_fallback_channel(&spec.trigger),
    );
    if same_effective_model(&effective, &primary) {
        return Ok((primary, spec.model_config_override.clone()));
    }
    Ok((primary, Some(effective)))
}

/// v1 `_cycle_runtime_fallback` (267-292) via `fallback::runtime_fallback_config`, with the
/// fallback context built for `spec.data_dir` (never the process DATA).
pub(crate) fn cycle_runtime_fallback_with_ctx(
    ctx: &FallbackContext,
    spec: &CycleSpec,
    result: &CycleResult,
    primary: &ModelConfig,
    active_override: Option<&ModelConfig>,
) -> Option<ModelConfig> {
    if primary.fallback_models.is_empty()
        || !goal_fallback_allowed(&spec.data_dir, &spec.trigger)
    {
        return None;
    }
    if result.action != "error" && result.reason.is_empty() {
        return None;
    }
    let active = active_override.unwrap_or(primary);
    fallback::runtime_fallback_config(
        ctx,
        &spec.anima_dir,
        primary,
        active,
        &result.summary,
        &result.reason,
        &cycle_fallback_channel(&spec.trigger),
        fallback::has_partial_execution(result),
    )
}

/// Seam for the full system prompt. Production uses `default_system_prompt_fn` (v1
/// `_collect_event_context` + `_compose_system_prompt`); tests may pass a fixed builder.
pub(crate) type SystemPromptFn =
    Arc<dyn Fn(&SystemPromptRequest) -> Result<String> + Send + Sync + 'static>;

/// What the cycle hands to the system prompt builder (v1 `SystemPromptContext` fields that the
/// cycle owns; the builder reads everything else from DATA).
pub(crate) struct SystemPromptRequest {
    pub anima_dir: std::path::PathBuf,
    pub data_dir: std::path::PathBuf,
    pub execution_mode: String,
    pub message: String,
    pub trigger: String,
    pub context_window: i64,
    pub thread_id: String,
    pub shortterm_text: String,
    /// The cycle's clock (fixed in tests), for the event context and the prompt's time.
    pub clock: Clock,
}

/// What the cycle needs from outside: the system prompt builder and how to start the `aw` MCP
/// server. Production uses `CycleDeps::production()`; tests swap both.
#[derive(Clone)]
pub(crate) struct CycleDeps {
    pub system_prompt: SystemPromptFn,
    /// `None` = the current executable with `mcp-aw` (production).
    pub mcp_launch: Option<McpLaunch>,
}

impl CycleDeps {
    pub(crate) fn production() -> Self {
        Self {
            system_prompt: default_system_prompt_fn(),
            mcp_launch: None,
        }
    }
}

/// v1 `_collect_event_context(trigger)` (prepare 537) then `_compose_system_prompt(ctx)`
/// (prepare 584, `core/agent/priming.py` 41-73).
pub(crate) fn default_system_prompt_fn() -> SystemPromptFn {
    Arc::new(|req| {
        let config = load_cycle_config(&req.data_dir)?;
        let event_context = crate::rt::prompt::build::collect_event_context(
            &req.anima_dir,
            &req.data_dir,
            &req.trigger,
            &req.clock,
        );
        crate::rt::prompt::build::compose_system_prompt(
            &req.anima_dir,
            &req.data_dir,
            &config,
            &req.clock,
            &crate::rt::prompt::build::SystemPromptContext {
                event_context: Some(event_context),
                execution_mode: req.execution_mode.clone(),
                message: req.message.clone(),
                trigger: req.trigger.clone(),
                context_window: req.context_window,
                thread_id: req.thread_id.clone(),
                shortterm_text: req.shortterm_text.clone(),
            },
        )
    })
}

pub(crate) fn load_cycle_config(data_dir: &std::path::Path) -> Result<crate::rt::config::Config> {
    let path = crate::rt::config::config_path(Some(data_dir));
    if path.exists() {
        crate::rt::config::load_config(&path)
    } else {
        Ok(crate::rt::config::Config::default())
    }
}

/// Goal turns only fall back to another model when continuous mode explicitly allows it.
pub(crate) fn goal_fallback_allowed(data_dir: &std::path::Path, trigger: &str) -> bool {
    if !trigger.starts_with("goal:") {
        return true;
    }
    load_cycle_config(data_dir)
        .map(|config| config.continuous_mode.allow_model_fallback)
        .unwrap_or(false)
}

/// v1 `RuntimeSessionContext.create` ids, in the format the engines generate them
/// (`run_env::RuntimeEnvContext::from_request_with_auth`), so the prompt log and the engine's
/// MCP subprocess share one request id and tool session id.
fn new_session_context(trigger: &str, session_type: &str, thread_id: &str) -> PromptLogContext {
    let tool_session_id: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(12)
        .collect();
    PromptLogContext {
        request_id: uuid::Uuid::new_v4().simple().to_string(),
        session_type: session_type.to_string(),
        thread_id: if thread_id.is_empty() {
            "default".to_string()
        } else {
            thread_id.to_string()
        },
        trigger: trigger.to_string(),
        tool_session_id,
    }
}

/// v1 `_prepare_cycle_prompt` (518-628), non-streaming path
/// (`save_prompt_log_after_preflight=False`).
pub(crate) async fn prepare_cycle_prompt(
    spec: &CycleSpec,
    model: &ModelConfig,
    mode: &str,
    deps: &CycleDeps,
) -> Result<PreparedCyclePrompt> {
    prepare_cycle_prompt_inner(spec, model, mode, deps, false).await
}

/// Shared `_prepare_cycle_prompt`; streaming logs the request after preflight
/// (v1 `save_prompt_log_after_preflight=True`).
pub(crate) async fn prepare_cycle_prompt_inner(
    spec: &CycleSpec,
    model: &ModelConfig,
    mode: &str,
    deps: &CycleDeps,
    save_prompt_log_after_preflight: bool,
) -> Result<PreparedCyclePrompt> {
    let config = load_cycle_config(&spec.data_dir)?;
    let overrides: std::collections::BTreeMap<String, i64> = config
        .model_context_windows
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    let context_window = crate::rt::prompt::context::resolve_context_window_in(
        &spec.data_dir,
        &model.model,
        Some(&overrides),
    );
    let session_type =
        crate::rt::prompt::session::resolve_runtime_session_type(&spec.trigger).to_string();
    let uses_chat_session = crate::rt::prompt::session::trigger_uses_chat_session(&spec.trigger);
    let thread_id = if spec.thread_id.is_empty() {
        "default"
    } else {
        spec.thread_id.as_str()
    };
    let engine_mode = Mode::parse(mode);
    let session_state = if engine_mode == Some(Mode::S) && uses_chat_session {
        crate::rt::runtime::session_hooks::guard_chat_sdk_session(
            &spec.anima_dir,
            thread_id,
            model,
            cycle_clock(spec)(),
        )
        .await
    } else {
        None
    };
    let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
        &spec.anima_dir,
        &session_type,
        thread_id,
    );
    shortterm.ensure_ready().await?;
    crate::rt::runtime::session_hooks::prepare_clean_start(
        &spec.anima_dir,
        &spec.trigger,
        &session_type,
        thread_id,
    )
    .await;
    let shortterm_text = if uses_chat_session && shortterm.has_pending() {
        shortterm.render_for_injection()
    } else {
        String::new()
    };

    let mut tracker = crate::rt::engine::litellm::context::ContextTracker::new(
        &model.model,
        model.context_threshold,
        model.context_absolute_ceiling,
        session_state
            .as_ref()
            .map(|state| state.baseline_tokens)
            .unwrap_or(0),
        context_window,
    );
    tracker.context_window_overrides = overrides.iter().map(|(k, v)| (k.clone(), *v)).collect();
    tracker.anima_dir = Some(spec.anima_dir.clone());
    tracker.session_type = if engine_mode == Some(Mode::S) && uses_chat_session {
        session_type.clone()
    } else {
        String::new()
    };
    tracker.thread_id = thread_id.to_string();
    tracker.session_id = session_state
        .as_ref()
        .map(|state| state.session_id.clone())
        .unwrap_or_default();
    tracker.session_created_at = session_state
        .as_ref()
        .map(|state| state.created_at.clone())
        .unwrap_or_default();
    tracker.session_last_ratio = session_state
        .as_ref()
        .map(|state| state.last_ratio)
        .unwrap_or(0.0);
    let system_prompt = (deps.system_prompt)(&SystemPromptRequest {
        anima_dir: spec.anima_dir.clone(),
        data_dir: spec.data_dir.clone(),
        execution_mode: mode.to_string(),
        message: spec.prompt.clone(),
        trigger: spec.trigger.clone(),
        context_window,
        thread_id: spec.thread_id.clone(),
        shortterm_text: shortterm_text.clone(),
        clock: cycle_clock(spec),
    })?;

    let session_ctx = new_session_context(&spec.trigger, &session_type, &spec.thread_id);
    let log_prompt_start = |system_prompt: &str, prompt: &str| -> Result<()> {
        let mut start = PromptLogStart::new(
            &spec.trigger,
            extract_sender(&spec.trigger),
            &model.model,
            mode,
            system_prompt,
            prompt,
            &session_ctx.tool_session_id,
        );
        start.context_window = context_window;
        start.prior_messages = if spec.prior_messages.is_empty() {
            None
        } else {
            Some(spec.prior_messages.clone())
        };
        // v1 `_save_cycle_prompt_log` (cycle.py 586-615): tools is the core tool
        // registry; tool_schemas are the integration modules in registry order,
        // normalized to `{name, description, parameters}` (`load_all_tool_schemas`).
        let (tools, _personal_tools) = crate::rt::prompt::skills::tool_inputs(&spec.anima_dir);
        let tool_schemas = external_tool_schemas(&tools);
        start.tools = tools;
        start.tool_schemas = Some(tool_schemas);
        PromptLog::with_clock_arc(&spec.anima_dir, cycle_clock(spec))
            .log_request_start(&start, Some(&session_ctx))
            .map(|_| ())
    };

    if !save_prompt_log_after_preflight {
        log_prompt_start(&system_prompt, &spec.prompt)?;
    }

    // v1 order: `_preflight_size_check` (priming.py 121-154), then
    // `executor.prepare_tracker` (only Codex estimates the prompt; codex/executor.py 145).
    // Streaming saves the prompt log after preflight; blocking saves it before.
    let (system_prompt, prompt) =
        crate::rt::prompt::build::preflight_size_check(system_prompt, spec.prompt.clone());
    if mode.eq_ignore_ascii_case("c") {
        let estimated = crate::rt::prompt::tokens::estimate_tokens(&system_prompt)
            + crate::rt::prompt::tokens::estimate_tokens(&prompt);
        tracker.update_from_usage(estimated as u64, 0);
    }
    if save_prompt_log_after_preflight {
        log_prompt_start(&system_prompt, &prompt)?;
    }
    Ok(PreparedCyclePrompt {
        prompt,
        system_prompt,
        uses_chat_session,
        session_type,
        mode: mode.to_string(),
        context_window,
        tracker,
        prompt_log: session_ctx,
        shortterm,
        shortterm_text,
    })
}

/// v1 `_compose_system_prompt` for a retry or fallback swap with a changed message,
/// execution mode or context window.
pub(crate) fn compose_system_prompt_for(
    spec: &CycleSpec,
    deps: &CycleDeps,
    mode: &str,
    message: &str,
    context_window: i64,
    shortterm_text: &str,
) -> Result<String> {
    (deps.system_prompt)(&SystemPromptRequest {
        anima_dir: spec.anima_dir.clone(),
        data_dir: spec.data_dir.clone(),
        execution_mode: mode.to_string(),
        message: message.to_string(),
        trigger: spec.trigger.clone(),
        context_window,
        thread_id: spec.thread_id.clone(),
        shortterm_text: shortterm_text.to_string(),
        clock: cycle_clock(spec),
    })
}

/// The engine request for the active model config (v1 executor construction).
pub(crate) fn build_run_request(
    spec: &CycleSpec,
    model: &ModelConfig,
    prepared: &PreparedCyclePrompt,
    deps: &CycleDeps,
) -> Result<RunRequest> {
    let engine_mode = Mode::parse(&prepared.mode)
        .ok_or_else(|| anyhow::anyhow!("unknown execution mode {:?}", prepared.mode))?;
    let anima = spec
        .anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ctx = &prepared.prompt_log;
    Ok(RunRequest {
        effort_override: model.effort_override,
        anima,
        anima_dir: spec.anima_dir.clone(),
        data_dir: spec.data_dir.clone(),
        mode: engine_mode,
        model: model.model.clone(),
        credential: model.credential.clone(),
        thinking_effort: model.effort_for_model(&spec.data_dir),
        system_prompt: prepared.system_prompt.clone(),
        user_prompt: prepared.prompt.clone(),
        cwd: spec.anima_dir.clone(),
        trigger: spec.trigger.clone(),
        session_type: prepared.session_type.clone(),
        thread_id: ctx.thread_id.clone(),
        // Mode S sends only the new message, so without its session it forgets the conversation
        // (v1 executor.py 471). The other engines get the history in the prompt.
        resume: engine_mode == Mode::S,
        streaming: false,
        worker_slot: None,
        idle_timeout: spec.idle_timeout,
        // v1 passes prior messages only to executors that want structured history (LiteLLM).
        prior_messages: if engine_mode == Mode::A {
            spec.prior_messages.clone()
        } else {
            Vec::new()
        },
        images: spec.images.clone(),
        deadline: spec.deadline,
        interrupt: spec.interrupt.clone(),
        mcp: match &deps.mcp_launch {
            Some(launch) => launch.clone(),
            None => McpLaunch {
                command: std::env::current_exe()?,
                args: vec!["mcp-aw".to_string()],
                // Empty: each engine builds v1's MCP env (`run_env::build_mcp_env`).
                env: Vec::new(),
            },
        },
        env: [
            ("ANIMAWORKS_REQUEST_ID".to_string(), ctx.request_id.clone()),
            (
                "ANIMAWORKS_TOOL_SESSION_ID".to_string(),
                ctx.tool_session_id.clone(),
            ),
        ]
        .into_iter()
        .chain(spec.extra_env.iter().cloned())
        .collect(),
    })
}

/// v1 `_run_cycle_inner_scoped` (629-718) for one model config. No streaming journal and no
/// tool activity here: v1 uses the journal only in the streaming path, and the engines record
/// tool evidence themselves.
pub(crate) async fn run_cycle_inner_scoped(
    spec: &CycleSpec,
    model: &ModelConfig,
    deps: &CycleDeps,
) -> Result<CycleResult> {
    let started = std::time::Instant::now();
    let config = load_cycle_config(&spec.data_dir)?;
    let mode = fallback::resolved_mode_for_config(model, &config).to_lowercase();
    let prepared = prepare_cycle_prompt(spec, model, &mode, deps).await?;
    let req = build_run_request(spec, model, &prepared, deps)?;
    let mut events: Vec<Event> = Vec::new();
    match crate::rt::engine::run_engine(&req, &mut events).await {
        Ok(outcome) => {
            finalize_engine_result(spec, model, prepared, outcome, events, started, false).await
        }
        Err(err) => {
            let observed = usage_from_events(&events, None);
            log_session_token_usage(spec, model, &mode, observed.as_ref(), started).await;
            Err(err)
        }
    }
}

/// Token usage from the engine's usage events, else the outcome counters (v1
/// `result.usage.to_dict()`; `None` when the engine reported nothing).
pub(crate) fn usage_from_events(events: &[Event], outcome: Option<&RunOutcome>) -> Option<Value> {
    let mut acc = std::collections::BTreeMap::new();
    for event in events {
        if let Event::Usage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        } = event
        {
            merge_stream_usage(
                &mut acc,
                Some(&serde_json::json!({
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "cache_read_tokens": cache_read_tokens,
                    "cache_write_tokens": cache_write_tokens,
                })),
            );
        }
    }
    if acc.is_empty()
        && let Some(outcome) = outcome
        && (outcome.input_tokens > 0 || outcome.output_tokens > 0)
    {
        acc.insert("input_tokens".to_string(), outcome.input_tokens as i64);
        acc.insert("output_tokens".to_string(), outcome.output_tokens as i64);
    }
    if acc.is_empty() {
        return None;
    }
    Some(serde_json::to_value(acc).unwrap_or(Value::Null))
}

/// v1 `ToolCallRecord` dicts (`core/execution/base.py` 555-562) from the engine's tool events.
fn python_string_repr(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Python `repr()`/`str()` for JSON-derived values (v1 records `str(args_map[id])`).
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => python_string_repr(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!("{}: {}", python_string_repr(key), python_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub(crate) fn tool_call_records(events: &[Event]) -> Vec<Value> {
    let mut records: Vec<serde_json::Map<String, Value>> = Vec::new();
    for event in events {
        match event {
            Event::ToolUse { id, name, input } => {
                let mut record = serde_json::Map::new();
                record.insert("tool_name".into(), Value::String(name.clone()));
                record.insert("tool_id".into(), Value::String(id.clone()));
                let summary = match input {
                    Value::String(text) => text.clone(),
                    other => python_repr(other),
                };
                record.insert("input_summary".into(), Value::String(summary));
                record.insert("result_summary".into(), Value::String(String::new()));
                record.insert("is_error".into(), Value::Bool(false));
                records.push(record);
            }
            Event::ToolResult {
                id,
                name,
                output,
                is_error,
            } => {
                let found = records.iter_mut().rev().find(|record| {
                    record.get("tool_id").and_then(Value::as_str) == Some(id.as_str())
                });
                match found {
                    Some(record) => {
                        record.insert("result_summary".into(), Value::String(output.clone()));
                        record.insert("is_error".into(), Value::Bool(*is_error));
                    }
                    None => {
                        let mut record = serde_json::Map::new();
                        record.insert("tool_name".into(), Value::String(name.clone()));
                        record.insert("tool_id".into(), Value::String(id.clone()));
                        record.insert("input_summary".into(), Value::String(String::new()));
                        record.insert("result_summary".into(), Value::String(output.clone()));
                        record.insert("is_error".into(), Value::Bool(*is_error));
                        records.push(record);
                    }
                }
            }
            _ => {}
        }
    }
    records.into_iter().map(Value::Object).collect()
}

/// v1 reason for a failed engine result (the same mapping the fallback loop uses).
pub(crate) fn failure_reason(failure: &Failure) -> String {
    match failure {
        Failure::RateLimited { .. } => "rate_limit".to_string(),
        Failure::Busy => "overloaded".to_string(),
        Failure::Unavailable => "model_unavailable".to_string(),
        Failure::Timeout => "timeout".to_string(),
        Failure::Other(message) => message.clone(),
    }
}

/// v1 `_finalize_engine_result` (719-828).
pub(crate) async fn finalize_engine_result(
    spec: &CycleSpec,
    model: &ModelConfig,
    mut prepared: PreparedCyclePrompt,
    outcome: RunOutcome,
    events: Vec<Event>,
    started: std::time::Instant,
    streaming: bool,
) -> Result<CycleResult> {
    let records = tool_call_records(&events);
    let mut end = PromptLogEnd::new(&prepared.prompt_log.tool_session_id);
    end.tool_call_count = records.len() as i64;
    PromptLog::with_clock_arc(&spec.anima_dir, cycle_clock(spec))
        .log_request_end(&end, Some(&prepared.prompt_log))?;

    let session_id = outcome.session_id.clone().or_else(|| {
        events.iter().rev().find_map(|event| match event {
            Event::Session(id) => Some(id.clone()),
            _ => None,
        })
    });
    prepared
        .tracker
        .update_from_usage(outcome.input_tokens, outcome.output_tokens);
    if prepared.uses_chat_session && prepared.tracker.threshold_exceeded() {
        let now = cycle_clock(spec)();
        let thread_id = prepared.prompt_log.thread_id.clone();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &thread_id,
        );
        let engine_mode = Mode::parse(&prepared.mode);
        let archive_ts = now.format("%Y%m%d_%H%M%S").to_string();
        if engine_mode != Some(Mode::A) {
            shortterm
                .archive_existing_at(&archive_ts)
                .map_err(|err| anyhow::anyhow!("archive short-term before handoff: {err}"))?;
            crate::rt::runtime::session_hooks::save_handoff_shortterm(
                &shortterm,
                &crate::rt::runtime::session_hooks::HandoffShortterm {
                    result_text: &outcome.text,
                    tool_records: &records,
                    session_id: session_id.as_deref().unwrap_or(""),
                    turn_count: 0,
                    trigger: &spec.trigger,
                    prompt: &prepared.prompt,
                },
                &prepared.tracker,
                now,
            )?;
        }
        if let Some(engine_mode) = engine_mode {
            crate::rt::runtime::session_hooks::clear_engine_session(
                engine_mode,
                &spec.anima_dir,
                &prepared.session_type,
                &thread_id,
            );
        }
    } else if prepared.uses_chat_session && outcome.session_rotation_pending {
        let now = cycle_clock(spec)();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &prepared.prompt_log.thread_id,
        );
        crate::rt::runtime::session_hooks::save_handoff_shortterm(
            &shortterm,
            &crate::rt::runtime::session_hooks::HandoffShortterm {
                result_text: &outcome.text,
                tool_records: &records,
                session_id: session_id.as_deref().unwrap_or(""),
                turn_count: outcome.num_turns,
                trigger: &spec.trigger,
                prompt: &prepared.prompt,
            },
            &prepared.tracker,
            now,
        )?;
    } else if prepared.uses_chat_session {
        let now = cycle_clock(spec)();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &prepared.prompt_log.thread_id,
        );
        shortterm
            .archive_existing_at(&now.format("%Y%m%d_%H%M%S").to_string())
            .map_err(|err| anyhow::anyhow!("archive short-term after chat cycle: {err}"))?;
    }

    let usage = usage_from_events(&events, Some(&outcome));
    log_session_token_usage_turns(
        spec,
        model,
        &prepared.mode,
        usage.as_ref(),
        started,
        outcome.num_turns,
    )
    .await;
    let duration_ms = started.elapsed().as_millis() as i64;

    let is_error = outcome.failure.is_some();
    let error_reason = outcome
        .failure
        .as_ref()
        .map(failure_reason)
        .unwrap_or_default();
    let summary = if is_error {
        outcome
            .failure_text
            .clone()
            .unwrap_or_else(|| outcome.text.clone())
    } else {
        outcome.text.clone()
    };
    let error_category = if is_error {
        resolve_error_category(&error_reason, &summary)
    } else {
        None
    };
    let thinking_text = if streaming {
        let mut text = String::new();
        let mut remaining = 10_000usize;
        for event in &events {
            if let Event::ThinkingDelta(delta) = event
                && remaining > 0
            {
                let taken: String = delta.chars().take(remaining).collect();
                remaining -= taken.chars().count();
                text.push_str(&taken);
            }
        }
        text
    } else {
        String::new()
    };
    let stream_started_work = streaming
        && events.iter().any(|event| match event {
            Event::Text(text) => !text.is_empty(),
            Event::ToolUse { .. } | Event::ToolResult { .. } => true,
            _ => false,
        });
    let fallback_safe = if streaming {
        !(stream_started_work || !records.is_empty())
    } else {
        true
    };
    Ok(CycleResult {
        trigger: spec.trigger.clone(),
        action: if is_error { "error" } else { "responded" }.to_string(),
        stop_kind: if is_error { "stream_error" } else { "normal" }.to_string(),
        reason: if is_error {
            error_category
                .clone()
                .unwrap_or_else(|| "unknown".to_string())
        } else {
            String::new()
        },
        thinking_text,
        session_type: prepared.session_type.clone(),
        thread_id: prepared.prompt_log.thread_id.clone(),
        request_id: prepared.prompt_log.request_id.clone(),
        tool_session_id: prepared.prompt_log.tool_session_id.clone(),
        duration_ms,
        timestamp: crate::rt::state::format_iso(&cycle_clock(spec)()),
        context_usage_ratio: prepared.tracker.usage_ratio(),
        context_window: prepared.tracker.context_window,
        context_threshold: prepared.tracker.threshold,
        total_turns: outcome.num_turns,
        truncated: outcome.truncated,
        tool_call_records: records,
        fallback_safe,
        images: Vec::new(),
        cron_skill_rejections: Vec::new(),
        cron_skill_warnings: Vec::new(),
        summary,
        error_category,
        usage,
        session_id,
    })
}

/// Inputs aggregated by the streaming retry loop for v1's final `cycle_done`
/// (`core/agent/cycle.py` 1287-1370).
pub(crate) struct StreamingFinalizeInput<'a> {
    pub spec: &'a CycleSpec,
    pub prepared: PreparedCyclePrompt,
    pub events: Vec<Event>,
    pub started: std::time::Instant,
    pub original_prompt: String,
    pub full_text: String,
    pub thinking_text: String,
    pub stop_kind: String,
    pub terminal_error_message: String,
    pub terminal_error_reason: String,
    pub total_turns: i64,
    pub truncated: bool,
    pub rotation_pending: bool,
    pub usage: Option<Value>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub session_id: Option<String>,
}

/// v1 `run_cycle_streaming` finalization. The retry loop has already emitted any held
/// terminal error chunk or retry marker; this logs the end of the run, saves short-term
/// handoff state when needed, and builds the aggregated `CycleResult`.
pub(crate) async fn finalize_streaming_result(
    input: StreamingFinalizeInput<'_>,
) -> Result<CycleResult> {
    let StreamingFinalizeInput {
        spec,
        mut prepared,
        events,
        started,
        original_prompt,
        full_text,
        thinking_text,
        stop_kind,
        terminal_error_message,
        terminal_error_reason,
        total_turns,
        truncated,
        rotation_pending,
        usage,
        input_tokens,
        output_tokens,
        session_id,
    } = input;
    let records = tool_call_records(&events);
    let mut end = PromptLogEnd::new(&prepared.prompt_log.tool_session_id);
    end.tool_call_count = records.len() as i64;
    PromptLog::with_clock_arc(&spec.anima_dir, cycle_clock(spec))
        .log_request_end(&end, Some(&prepared.prompt_log))?;

    prepared
        .tracker
        .update_from_usage(input_tokens, output_tokens);
    if prepared.uses_chat_session && prepared.tracker.threshold_exceeded() {
        let now = cycle_clock(spec)();
        let thread_id = prepared.prompt_log.thread_id.clone();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &thread_id,
        );
        let engine_mode = Mode::parse(&prepared.mode);
        let archive_ts = now.format("%Y%m%d_%H%M%S").to_string();
        shortterm
            .archive_existing_at(&archive_ts)
            .map_err(|err| anyhow::anyhow!("archive short-term before handoff: {err}"))?;
        crate::rt::runtime::session_hooks::save_handoff_shortterm(
            &shortterm,
            &crate::rt::runtime::session_hooks::HandoffShortterm {
                result_text: &full_text,
                tool_records: &records,
                session_id: session_id.as_deref().unwrap_or(""),
                turn_count: total_turns,
                trigger: &spec.trigger,
                prompt: &original_prompt,
            },
            &prepared.tracker,
            now,
        )?;
        if let Some(engine_mode) = engine_mode {
            crate::rt::runtime::session_hooks::clear_engine_session(
                engine_mode,
                &spec.anima_dir,
                &prepared.session_type,
                &thread_id,
            );
        }
    } else if prepared.uses_chat_session && rotation_pending {
        let now = cycle_clock(spec)();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &prepared.prompt_log.thread_id,
        );
        crate::rt::runtime::session_hooks::save_handoff_shortterm(
            &shortterm,
            &crate::rt::runtime::session_hooks::HandoffShortterm {
                result_text: &full_text,
                tool_records: &records,
                session_id: session_id.as_deref().unwrap_or(""),
                turn_count: total_turns,
                trigger: &spec.trigger,
                prompt: &original_prompt,
            },
            &prepared.tracker,
            now,
        )?;
    } else if prepared.uses_chat_session {
        let now = cycle_clock(spec)();
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &spec.anima_dir,
            &prepared.session_type,
            &prepared.prompt_log.thread_id,
        );
        shortterm
            .archive_existing_at(&now.format("%Y%m%d_%H%M%S").to_string())
            .map_err(|err| anyhow::anyhow!("archive short-term after chat cycle: {err}"))?;
    }

    let incomplete = matches!(stop_kind.as_str(), "empty_response" | "runaway_halt");
    let mut reason = terminal_error_reason;
    if incomplete && reason.is_empty() {
        reason = stop_kind.clone();
    }
    let is_error = !terminal_error_message.is_empty() || incomplete;
    let final_stop_kind = if terminal_error_message.is_empty() {
        stop_kind
    } else {
        "stream_error".to_string()
    };
    let summary = if full_text.is_empty() {
        terminal_error_message.clone()
    } else {
        full_text
    };
    let error_category = resolve_error_category(&reason, &terminal_error_message);
    let thinking_text: String = thinking_text.chars().take(10_000).collect();
    let duration_ms = started.elapsed().as_millis() as i64;
    Ok(CycleResult {
        trigger: spec.trigger.clone(),
        action: if is_error { "error" } else { "responded" }.to_string(),
        stop_kind: final_stop_kind,
        reason,
        thinking_text,
        session_type: prepared.session_type.clone(),
        thread_id: prepared.prompt_log.thread_id.clone(),
        request_id: prepared.prompt_log.request_id.clone(),
        tool_session_id: prepared.prompt_log.tool_session_id.clone(),
        duration_ms,
        timestamp: crate::rt::state::format_iso(&cycle_clock(spec)()),
        context_usage_ratio: prepared.tracker.usage_ratio(),
        context_window: prepared.tracker.context_window,
        context_threshold: prepared.tracker.threshold,
        total_turns,
        truncated,
        tool_call_records: records,
        fallback_safe: !(events_started_work(&events)),
        images: Vec::new(),
        cron_skill_rejections: Vec::new(),
        cron_skill_warnings: Vec::new(),
        summary,
        error_category,
        usage,
        session_id,
    })
}

fn events_started_work(events: &[Event]) -> bool {
    !tool_call_records(events).is_empty()
        || events.iter().any(|event| match event {
            Event::Text(text) => !text.is_empty(),
            Event::ToolUse { .. } | Event::ToolResult { .. } => true,
            _ => false,
        })
}

fn budget_error_type_name(err: &anyhow::Error) -> &'static str {
    let root = err
        .chain()
        .last()
        .and_then(|cause| cause.downcast_ref::<std::io::Error>());
    match root.map(std::io::Error::kind) {
        Some(std::io::ErrorKind::NotFound) => "FileNotFoundError",
        Some(std::io::ErrorKind::PermissionDenied) => "PermissionError",
        Some(std::io::ErrorKind::AlreadyExists) => "FileExistsError",
        Some(_) => "OSError",
        None => "Exception",
    }
}

fn budget_skipped_result(trigger: &str, summary: &str) -> CycleResult {
    CycleResult {
        trigger: trigger.to_string(),
        action: "skipped".to_string(),
        stop_kind: "budget_skipped".to_string(),
        summary: summary.to_string(),
        ..Default::default()
    }
}

/// v1 `_check_monthly_token_budget` (293-389) and
/// `_write_budget_exceeded_notification` (383-389).
pub(crate) async fn check_monthly_token_budget(
    spec: &CycleSpec,
    model: &ModelConfig,
) -> Result<Option<CycleResult>> {
    let Some(budget) = model.token_budget_monthly else {
        return Ok(None);
    };
    let clock = cycle_clock(spec);
    let now = clock();
    let month = now.format("%Y-%m").to_string();
    let logger =
        crate::rt::usage::token_usage::TokenUsageLogger::new(&spec.anima_dir, &spec.data_dir);
    let status = match logger.monthly_total(now) {
        Ok(consumed) => {
            crate::rt::usage::token_budget::calculate_token_budget_status(Some(budget), consumed)
        }
        Err(err) => {
            let mut meta = serde_json::Map::new();
            meta.insert("budget".into(), serde_json::json!(budget));
            meta.insert("month".into(), serde_json::json!(month));
            meta.insert("trigger".into(), serde_json::json!(spec.trigger));
            meta.insert(
                "error".into(),
                serde_json::json!(budget_error_type_name(&err)),
            );
            let activity =
                crate::rt::activity::ActivityLogger::with_clock_arc(&spec.anima_dir, clock.clone());
            let _ = activity.log(
                "budget_check_failed",
                crate::rt::activity::ActivityFields {
                    summary: "Monthly token budget could not be verified; LLM cycle skipped"
                        .to_string(),
                    meta,
                    safe: true,
                    ..Default::default()
                },
            );
            return Ok(Some(budget_skipped_result(
                &spec.trigger,
                "Monthly token budget could not be verified; LLM cycle skipped",
            )));
        }
    };
    if !status.exceeded {
        return Ok(None);
    }

    let mut meta = serde_json::Map::new();
    meta.insert("budget".into(), serde_json::json!(status.budget));
    meta.insert("consumed".into(), serde_json::json!(status.consumed));
    meta.insert("month".into(), serde_json::json!(month));
    meta.insert("trigger".into(), serde_json::json!(spec.trigger));
    let activity =
        crate::rt::activity::ActivityLogger::with_clock_arc(&spec.anima_dir, clock.clone());
    let _ = activity.log(
        "budget_exceeded",
        crate::rt::activity::ActivityFields {
            summary: "Monthly token budget reached; LLM cycle skipped".to_string(),
            meta: meta.clone(),
            safe: true,
            ..Default::default()
        },
    );
    let _ = crate::rt::usage::token_budget::write_token_budget_notification(
        &spec.anima_dir,
        &month,
        &meta,
        now,
    );
    Ok(Some(budget_skipped_result(
        &spec.trigger,
        "Monthly token budget reached; LLM cycle skipped",
    )))
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// v1 `_log_session_token_usage` (99-130). v1 never passes `auth` (so the
/// optional auth key is absent) and passes `turns=result_message.num_turns`
/// in finalize / the default 0 on the error path; Rust's RunOutcome doesn't
/// expose `num_turns`, so `turns` is 0 here.
pub(crate) async fn log_session_token_usage(
    spec: &CycleSpec,
    model: &ModelConfig,
    mode: &str,
    usage: Option<&Value>,
    started: std::time::Instant,
) {
    log_session_token_usage_turns(spec, model, mode, usage, started, 0).await;
}

/// v1 `_log_session_token_usage` with explicit turns/duration for streaming attempts.
pub(crate) async fn log_session_token_usage_turns(
    spec: &CycleSpec,
    model: &ModelConfig,
    mode: &str,
    usage: Option<&Value>,
    started: std::time::Instant,
    turns: i64,
) {
    let duration_ms = started.elapsed().as_millis() as i64;
    log_session_token_usage_exact(spec, model, mode, usage, duration_ms, turns).await;
}

pub(crate) async fn log_session_token_usage_exact(
    spec: &CycleSpec,
    model: &ModelConfig,
    mode: &str,
    usage: Option<&Value>,
    duration_ms: i64,
    turns: i64,
) {
    let Some(usage) = usage else {
        return;
    };
    if !usage
        .as_object()
        .is_some_and(|obj| obj.values().any(python_truthy))
    {
        return;
    }
    let get = |key: &str| usage.get(key).and_then(Value::as_i64).unwrap_or(0);
    let input_tokens = get("input_tokens");
    let output_tokens = get("output_tokens");
    let cache_read_tokens = get("cache_read_tokens");
    let cache_write_tokens = get("cache_write_tokens");
    let entry = crate::rt::usage::token_usage::TokenUsageInput {
        model: model.model.clone(),
        trigger: spec.trigger.clone(),
        mode: mode.to_string(),
        auth: String::new(),
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        turns,
        chains: 0,
        duration_ms,
    };
    let now = (cycle_clock(spec))();
    let logger =
        crate::rt::usage::token_usage::TokenUsageLogger::new(&spec.anima_dir, &spec.data_dir);
    let _ = logger.log(now, &entry);
}

/// Run one v1 agent cycle with the real system prompt builder.
pub async fn run_cycle(spec: CycleSpec) -> Result<CycleResult> {
    run_cycle_with(spec, CycleDeps::production()).await
}

/// v1 `run_cycle` (411-475): budget check, preflight model config, one run, and one retry with
/// the runtime fallback config when the run failed in a way that allows it. v1 does not use
/// `run_with_model_fallback` here. The per-thread agent lock (v1 `_get_agent_lock`) is the
/// lane's job.
pub(crate) async fn run_cycle_with(spec: CycleSpec, deps: CycleDeps) -> Result<CycleResult> {
    let primary = match &spec.model_config_override {
        Some(config) => config.clone(),
        None => crate::rt::config::load_model_config_in(&spec.data_dir, &spec.anima_dir)?,
    };
    if let Some(result) = check_monthly_token_budget(&spec, &primary).await? {
        return Ok(result);
    }
    let (primary, active_override) = cycle_preflight_config(&spec)?;
    let active = active_override.clone().unwrap_or_else(|| primary.clone());
    let result = run_cycle_inner_scoped(&spec, &active, &deps).await?;
    let ctx = cycle_fallback_context(&spec)?;
    let retry =
        cycle_runtime_fallback_with_ctx(&ctx, &spec, &result, &primary, active_override.as_ref());
    match retry {
        None => Ok(result),
        Some(config) => run_cycle_inner_scoped(&spec, &config, &deps).await,
    }
}

#[cfg(test)]
#[path = "cycle_tests.rs"]
pub(crate) mod tests;
