//! Shared engine-process environment helpers ported from v1:
//! `core/execution/session/board_reply.py`, `core/execution/session/session_context.py`,
//! `core/execution/mcp_env.py`, `core/execution/workspace_env.py`, and
//! `core/mcp/server.py::_mcp_tools_env_for_trigger`.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::rt::internal_auth::{ENV as INTERNAL_AUTH_ENV, InternalAuth};
use crate::rt::mcp::surface::{self, ToolSurfaceContext};

use super::workspace;

pub(crate) const BOARD_REPLY_CHANNELS_ENV: &str = "ANIMAWORKS_BOARD_REPLY_CHANNELS";
pub(crate) const RUN_TRIGGERS_ENV: &str = "ANIMAWORKS_RUN_TRIGGERS";
pub(crate) const SERVER_URL_ENV: &str = "ANIMAWORKS_SERVER_URL";
pub(crate) const DATA_DIR_ENV: &str = "ANIMAWORKS_DATA_DIR";
pub(crate) const DEFAULT_SERVER_URL: &str = "http://localhost:18500";

/// Python `json.dumps(value, ensure_ascii=False)` with default separators.
///
/// `serde_json::to_string` is compact and lacks spaces after `,` / `:`; v1
/// exports run triggers and task identities with Python's default formatting,
/// so golden comparisons need the exact bytes.
pub(crate) fn python_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_python_json(value, &mut out);
    out
}

fn write_python_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_python_json_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_python_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_python_json_string(key, out);
                out.push_str(": ");
                write_python_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_python_json_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn is_python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// v1 `board_reply._normalize_trigger`.
pub(crate) fn normalize_trigger(raw: &Value) -> Option<Value> {
    let object = raw.as_object()?;
    let id = object.get("id")?.as_str().filter(|s| !s.is_empty())?;
    let sender = object.get("from")?.as_str().filter(|s| !s.is_empty())?;
    let raw_type = object.get("type");
    let trigger_type = match raw_type.filter(|v| is_python_truthy(v)) {
        None => "message".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => python_json_dumps(other),
    };
    let mut normalized = serde_json::Map::new();
    normalized.insert("id".to_string(), Value::String(id.to_string()));
    normalized.insert("from".to_string(), Value::String(sender.to_string()));
    normalized.insert("type".to_string(), Value::String(trigger_type));
    for key in ["thread_id", "board_channel", "board_post_id"] {
        if let Some(value) = object.get(key).and_then(Value::as_str)
            && !value.is_empty()
        {
            normalized.insert(key.to_string(), Value::String(value.to_string()));
        }
    }
    Some(Value::Object(normalized))
}

/// v1 `board_reply.board_reply_channels_env`.
pub(crate) fn board_reply_channels_env(channels: &BTreeSet<String>) -> (String, String) {
    (
        BOARD_REPLY_CHANNELS_ENV.to_string(),
        channels.iter().cloned().collect::<Vec<_>>().join(","),
    )
}

/// v1 `board_reply.run_triggers_env`.
pub(crate) fn run_triggers_env(triggers: &[Value]) -> (String, String) {
    (
        RUN_TRIGGERS_ENV.to_string(),
        python_json_dumps(&Value::Array(triggers.to_vec())),
    )
}

/// v1 `board_reply.board_reply_channels` env parsing portion.
pub(crate) fn parse_board_reply_channels(raw: Option<&str>) -> BTreeSet<String> {
    raw.unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// v1 `board_reply.current_run_triggers`.
pub(crate) fn current_run_triggers(context: &[Value], env_raw: Option<&str>) -> Vec<Value> {
    let mut candidates: Vec<Value> = context.to_vec();
    if let Some(raw) = env_raw.filter(|raw| !raw.is_empty())
        && let Ok(parsed) = serde_json::from_str::<Value>(raw)
        && let Some(items) = parsed.as_array()
    {
        candidates.extend(items.iter().cloned());
    }
    let mut triggers = Vec::new();
    let mut seen = BTreeSet::new();
    for candidate in &candidates {
        let Some(trigger) = normalize_trigger(candidate) else {
            continue;
        };
        let key = (
            trigger
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            trigger
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        if seen.insert(key) {
            triggers.push(trigger);
        }
    }
    triggers
}

fn lookup_req_env(req: &super::RunRequest, key: &str) -> Option<String> {
    req.env
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value.clone())
}

fn lookup_process_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn resolved_lookup(req: Option<&super::RunRequest>, key: &str) -> Option<String> {
    req.and_then(|req| lookup_req_env(req, key))
        .or_else(|| lookup_process_env(key))
}

/// Per-run context variables v1 keeps in contextvars and exports through
/// `RuntimeSessionContext.to_env()` / `workspace_env`.
#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeEnvContext {
    pub request_id: String,
    pub session_type: String,
    pub thread_id: String,
    pub trigger: String,
    pub tool_session_id: String,
    pub board_reply_channels: BTreeSet<String>,
    pub run_triggers: Vec<Value>,
    /// Already formatted env value (Python JSON or empty string).
    pub task_identity: String,
    pub internal_auth: Option<String>,
}

impl RuntimeEnvContext {
    /// Build context from executor inputs (`RunRequest`), falling back to the
    /// existing `req.env` carrier used by the engine tests/runtime.
    pub(crate) fn from_request(req: &super::RunRequest) -> Self {
        Self::from_request_with_auth(req, None)
    }

    /// Same as [`from_request`], with an `InternalAuth` handle taking
    /// precedence for `ANIMAWORKS_INTERNAL_AUTH` (`InternalAuth::token_for_anima`).
    pub(crate) fn from_request_with_auth(
        req: &super::RunRequest,
        auth: Option<&InternalAuth>,
    ) -> Self {
        let request_id = lookup_req_env(req, "ANIMAWORKS_REQUEST_ID")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let tool_session_id = lookup_req_env(req, "ANIMAWORKS_TOOL_SESSION_ID")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                uuid::Uuid::new_v4()
                    .simple()
                    .to_string()
                    .chars()
                    .take(12)
                    .collect()
            });
        let session_type = if req.session_type.is_empty() {
            "unknown".to_string()
        } else {
            req.session_type.clone()
        };
        let thread_id = if req.thread_id.is_empty() {
            "default".to_string()
        } else {
            req.thread_id.clone()
        };
        let board_reply_channels = if let Some(raw) = lookup_req_env(req, BOARD_REPLY_CHANNELS_ENV)
        {
            parse_board_reply_channels(Some(&raw))
        } else {
            BTreeSet::new()
        };
        let run_triggers = lookup_req_env(req, RUN_TRIGGERS_ENV)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let task_identity =
            normalize_task_identity_env(lookup_req_env(req, "ANIMAWORKS_TASK_IDENTITY").as_deref());
        let internal_auth = match auth {
            Some(auth) => Some(auth.token_for_anima(&req.anima)),
            None => resolved_lookup(Some(req), INTERNAL_AUTH_ENV).filter(|value| !value.is_empty()),
        };
        Self {
            request_id,
            session_type,
            thread_id,
            trigger: req.trigger.clone(),
            tool_session_id,
            board_reply_channels,
            run_triggers,
            task_identity,
            internal_auth,
        }
    }

    /// Build a context from the process environment (used by Mode A's shell
    /// tool, which v1 builds from `os.environ` + workspace contextvars).
    pub(crate) fn from_process_env() -> Self {
        let request_id = lookup_process_env("ANIMAWORKS_REQUEST_ID").unwrap_or_default();
        let session_type = lookup_process_env("ANIMAWORKS_SESSION_TYPE").unwrap_or_default();
        let thread_id = lookup_process_env("ANIMAWORKS_THREAD_ID").unwrap_or_default();
        let trigger = lookup_process_env("ANIMAWORKS_TRIGGER").unwrap_or_default();
        let tool_session_id = lookup_process_env("ANIMAWORKS_TOOL_SESSION_ID").unwrap_or_default();
        let board_reply_channels =
            parse_board_reply_channels(lookup_process_env(BOARD_REPLY_CHANNELS_ENV).as_deref());
        let run_triggers = lookup_process_env(RUN_TRIGGERS_ENV)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let task_identity =
            normalize_task_identity_env(lookup_process_env("ANIMAWORKS_TASK_IDENTITY").as_deref());
        let internal_auth = lookup_process_env(INTERNAL_AUTH_ENV).filter(|value| !value.is_empty());
        Self {
            request_id,
            session_type,
            thread_id,
            trigger,
            tool_session_id,
            board_reply_channels,
            run_triggers,
            task_identity,
            internal_auth,
        }
    }

    pub(crate) fn with_session_type(mut self, session_type: &str) -> Self {
        self.session_type = session_type.to_string();
        self
    }

    /// v1 `RuntimeSessionContext.to_env()`.
    pub(crate) fn to_env_pairs(&self) -> Vec<(String, String)> {
        vec![
            board_reply_channels_env(&self.board_reply_channels),
            run_triggers_env(&self.run_triggers),
            ("ANIMAWORKS_REQUEST_ID".to_string(), self.request_id.clone()),
            (
                "ANIMAWORKS_SESSION_TYPE".to_string(),
                self.session_type.clone(),
            ),
            ("ANIMAWORKS_THREAD_ID".to_string(), self.thread_id.clone()),
            ("ANIMAWORKS_TRIGGER".to_string(), self.trigger.clone()),
            (
                "ANIMAWORKS_TOOL_SESSION_ID".to_string(),
                self.tool_session_id.clone(),
            ),
            (
                "ANIMAWORKS_TASK_IDENTITY".to_string(),
                self.task_identity.clone(),
            ),
        ]
    }

    pub(crate) fn internal_auth_pair(&self) -> Option<(String, String)> {
        self.internal_auth
            .as_ref()
            .filter(|value| !value.is_empty())
            .map(|value| (INTERNAL_AUTH_ENV.to_string(), value.clone()))
    }
}

fn normalize_task_identity_env(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    if raw.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if is_python_truthy(&value) => python_json_dumps(&value),
        Ok(_) => String::new(),
        Err(_) => raw.to_string(),
    }
}

/// v1 `mcp_env.build_mcp_env`: explicit env map for the `aw` MCP subprocess.
pub(crate) fn build_mcp_env(
    req: &super::RunRequest,
    runtime: &RuntimeEnvContext,
) -> Vec<(String, String)> {
    let project = req
        .env
        .iter()
        .rev()
        .find(|(key, _)| key == "ANIMAWORKS_PROJECT_DIR")
        .map(|(_, value)| value.clone())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            crate::rt::paths::v1_project_dir().map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").to_string());
    let path = resolved_lookup(Some(req), "PATH").unwrap_or_else(|| "/usr/bin:/bin".to_string());
    let mut env = vec![
        (
            "ANIMAWORKS_ANIMA_DIR".to_string(),
            req.anima_dir.to_string_lossy().into_owned(),
        ),
        ("ANIMAWORKS_PROJECT_DIR".to_string(), project.clone()),
        ("PYTHONPATH".to_string(), project),
        ("PATH".to_string(), path),
        (
            SERVER_URL_ENV.to_string(),
            server_url_for_request(Some(req)),
        ),
    ];
    if let Some((key, value)) = runtime.internal_auth_pair() {
        env_set_vec(&mut env, &key, &value);
    } else if let Some(auth) =
        resolved_lookup(Some(req), INTERNAL_AUTH_ENV).filter(|value| !value.is_empty())
    {
        env_set_vec(&mut env, INTERNAL_AUTH_ENV, &auth);
    }
    for (key, value) in runtime.to_env_pairs() {
        env_set_vec(&mut env, &key, &value);
    }
    env
}

/// v1 Claude `_build_mcp_env`: `build_mcp_env` plus trigger-scoped
/// `ANIMAWORKS_MCP_TOOLS` when the runtime context exists and the trigger is scoped.
pub(crate) fn build_claude_mcp_env(
    req: &super::RunRequest,
    runtime: &RuntimeEnvContext,
) -> Vec<(String, String)> {
    let mut env = build_mcp_env(req, runtime);
    let enabled = surface::trigger_scoped_tools_enabled(&req.data_dir);
    if let Some(names) = mcp_tools_env_for_trigger(&runtime.trigger, enabled)
        && !names.is_empty()
    {
        env_set_vec(&mut env, "ANIMAWORKS_MCP_TOOLS", &names);
    }
    env
}

/// v1 `core/mcp/server.py::_mcp_tools_env_for_trigger`.
pub(crate) fn mcp_tools_env_for_trigger(trigger: &str, enabled: bool) -> Option<String> {
    if !enabled || surface::is_full_tool_trigger(Some(trigger)) {
        return None;
    }
    let ctx = ToolSurfaceContext {
        has_subordinates: true,
        has_newstaff_skill: true,
        include_notification_tools: true,
        trigger_scoped_tools: true,
        force_submit_tasks: false,
    };
    let mut names: Vec<String> = surface::resolve_tool_surface(&ctx, trigger, "S")
        .unwrap_or_default()
        .into_iter()
        .map(str::to_string)
        .collect();
    names.sort();
    Some(names.join(","))
}

/// v1 `core/platform/env.py::server_url` (reads `ANIMAWORKS_SERVER_URL`).
pub(crate) fn server_url_for_request(req: Option<&super::RunRequest>) -> String {
    if let Some(raw) = resolved_lookup(req, SERVER_URL_ENV)
        && !raw.trim().is_empty()
    {
        return raw.trim().trim_end_matches('/').to_string();
    }
    DEFAULT_SERVER_URL.to_string()
}

/// v1 `core/execution/workspace_env.py::build_workspace_env`.
pub(crate) fn build_workspace_env(
    anima_dir: &Path,
    session_type: &str,
    task_id: Option<&str>,
    runtime: &RuntimeEnvContext,
) -> Result<Vec<(String, String)>> {
    let scratch = workspace::resolve_scratch_dir(anima_dir, session_type, task_id)?;
    let mut env = vec![(
        "ANIMAWORKS_SCRATCH_DIR".to_string(),
        scratch.to_string_lossy().into_owned(),
    )];
    env.push(board_reply_channels_env(&runtime.board_reply_channels));
    env.push(run_triggers_env(&runtime.run_triggers));
    if let Some(cache_root) = super::claude_policy::shared_tool_cache_write_root(anima_dir) {
        for (name, directory) in workspace::PACKAGE_CACHE_DIRS {
            env.push((
                (*name).to_string(),
                cache_root.join(directory).to_string_lossy().into_owned(),
            ));
        }
    }
    Ok(env)
}

/// v1 `core/execution/workspace_env.py::update_workspace_env` for ordered pair maps.
pub(crate) fn update_workspace_env_vec(
    env: &mut Vec<(String, String)>,
    anima_dir: &Path,
    session_type: &str,
    task_id: Option<&str>,
    runtime: &RuntimeEnvContext,
) -> Result<()> {
    let workspace_env = build_workspace_env(anima_dir, session_type, task_id, runtime)?;
    let has_cache = workspace_env.iter().any(|(name, _)| {
        workspace::PACKAGE_CACHE_DIRS
            .iter()
            .any(|(key, _)| key == name)
    });
    if !has_cache {
        for (name, _) in workspace::PACKAGE_CACHE_DIRS {
            env.retain(|(key, _)| key != name);
        }
    }
    for (key, value) in workspace_env {
        env_set_vec(env, &key, &value);
    }
    Ok(())
}

/// v1 `update_workspace_env` for BTreeMap-based engine environments.
pub(crate) fn update_workspace_env_map(
    env: &mut BTreeMap<String, String>,
    anima_dir: &Path,
    session_type: &str,
    task_id: Option<&str>,
    runtime: &RuntimeEnvContext,
) -> Result<()> {
    let workspace_env = build_workspace_env(anima_dir, session_type, task_id, runtime)?;
    let has_cache = workspace_env.iter().any(|(name, _)| {
        workspace::PACKAGE_CACHE_DIRS
            .iter()
            .any(|(key, _)| key == name)
    });
    if !has_cache {
        for (name, _) in workspace::PACKAGE_CACHE_DIRS {
            env.remove(*name);
        }
    }
    for (key, value) in workspace_env {
        env.insert(key, value);
    }
    Ok(())
}

/// Insert/override an environment entry in a Vec preserving first-seen order.
pub(crate) fn env_set_vec(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        env.push((key.to_string(), value.to_string()));
    }
}

/// Build the common env entries every engine process gets: inherited process
/// env (like v1 `os.environ.copy()`), `ANIMAWORKS_DATA_DIR`, normalized server
/// URL, and internal auth. Engine-specific overrides are applied after this.
pub(crate) fn inherited_engine_env(
    req: &super::RunRequest,
    runtime: &RuntimeEnvContext,
    include_process_env: bool,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = if include_process_env {
        let mut inherited: Vec<(String, String)> = std::env::vars().collect();
        inherited.sort_by(|a, b| a.0.cmp(&b.0));
        inherited
    } else {
        Vec::new()
    };
    env_set_vec(&mut env, DATA_DIR_ENV, &req.data_dir.to_string_lossy());
    env_set_vec(&mut env, SERVER_URL_ENV, &server_url_for_request(Some(req)));
    if let Some((key, value)) = runtime.internal_auth_pair() {
        env_set_vec(&mut env, &key, &value);
    }
    env
}

/// v1 `CLIStreamExecutor._cli_env` (`core/execution/cli_stream.py:67-75`) for the Grok (X) and
/// Antigravity (Y) engines: the inherited environment, `update_workspace_env` and the anima's
/// GitHub identity. PATH is inherited unchanged, as in v1. `req.env` carries the per-run values v1
/// keeps in the anima process environment and contextvars, so it is applied before the GitHub
/// token lookup (which finds `gh` on the resulting PATH).
pub(crate) fn cli_engine_env(req: &super::RunRequest) -> Result<BTreeMap<String, String>> {
    let session_type = if !req.session_type.is_empty() {
        req.session_type.clone()
    } else if !req.trigger.is_empty() {
        super::codex_env::resolve_runtime_session_type(&req.trigger).to_string()
    } else {
        "unknown".to_string()
    };
    let runtime = RuntimeEnvContext::from_request(req).with_session_type(&session_type);
    let mut env: BTreeMap<String, String> = inherited_engine_env(req, &runtime, true)
        .into_iter()
        .collect();
    let task_id = workspace::task_id_from_identity(&runtime.task_identity);
    update_workspace_env_map(
        &mut env,
        &req.anima_dir,
        &runtime.session_type,
        task_id.as_deref(),
        &runtime,
    )?;
    for (key, value) in &req.env {
        env.insert(key.clone(), value.clone());
    }
    let identities = super::github_identity::identities_from_data_dir(&req.data_dir);
    let search_path = env.get("PATH").cloned();
    for (key, value) in super::github_identity::resolve_github_token_env(
        &req.anima_dir,
        &identities,
        search_path.as_deref(),
    ) {
        env.insert(key, value);
    }
    Ok(env)
}

/// MCP server env for the Grok (X) and Antigravity (Y) engines: v1 passes
/// `build_mcp_env(anima_dir)`; an explicit `req.mcp.env` wins, as for Codex.
pub(crate) fn cli_mcp_env(req: &super::RunRequest) -> Vec<(String, String)> {
    if !req.mcp.env.is_empty() {
        return req.mcp.env.clone();
    }
    let runtime = RuntimeEnvContext::from_request(req);
    build_mcp_env(req, &runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::{Mode, RunRequest};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Duration;

    fn request(trigger: &str) -> RunRequest {
        RunRequest {
            effort_override: false,
            anima: "alice".into(),
            anima_dir: PathBuf::from("/tmp/data/animas/alice"),
            data_dir: PathBuf::from("/tmp/data"),
            mode: Mode::S,
            model: String::new(),
            credential: None,
            thinking_effort: None,
            system_prompt: String::new(),
            user_prompt: String::new(),
            cwd: PathBuf::from("/tmp/data/animas/alice"),
            trigger: trigger.into(),
            session_type: "chat".into(),
            thread_id: "default".into(),
            resume: false,
            streaming: false,
            worker_slot: None,
            idle_timeout: Duration::from_secs(1),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: Default::default(),
            env: Vec::new(),
        }
    }

    #[test]
    fn python_json_formatting_matches_v1() {
        let value = json!([
            {
                "id": "m1",
                "from": "bob",
                "type": "message",
                "thread_id": "t1",
                "board_channel": "general"
            }
        ]);
        assert_eq!(
            python_json_dumps(&value),
            r#"[{"id": "m1", "from": "bob", "type": "message", "thread_id": "t1", "board_channel": "general"}]"#
        );
        assert_eq!(python_json_dumps(&json!("日本")), r#""日本""#);
    }

    #[test]
    fn trigger_normalization_and_merge_match_v1() {
        let normalized = normalize_trigger(&json!({
            "id": "m1",
            "from": "bob",
            "type": "",
            "thread_id": "t1",
            "board_channel": "",
            "board_post_id": "p1",
            "extra": "ignored"
        }))
        .expect("valid trigger");
        assert_eq!(
            python_json_dumps(&normalized),
            r#"{"id": "m1", "from": "bob", "type": "message", "thread_id": "t1", "board_post_id": "p1"}"#
        );
        assert!(normalize_trigger(&json!({"id": "", "from": "bob"})).is_none());
        assert!(normalize_trigger(&json!({"id": "m", "from": 1})).is_none());
        let merged = current_run_triggers(
            &[normalized],
            Some(
                r#"[{"id": "m1", "from": "bob", "type": "message"}, {"id": "m2", "from": "carol"}]"#,
            ),
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(
            run_triggers_env(&merged).1,
            r#"[{"id": "m1", "from": "bob", "type": "message", "thread_id": "t1", "board_post_id": "p1"}, {"id": "m2", "from": "carol", "type": "message"}]"#
        );
    }

    #[test]
    fn board_channels_and_context_env_match_v1() {
        let mut req = request("message:bob");
        req.env.push((
            BOARD_REPLY_CHANNELS_ENV.into(),
            "team, general, team".into(),
        ));
        req.env.push((
            RUN_TRIGGERS_ENV.into(),
            r#"[{"id":"m1","from":"bob","type":"message","board_channel":"general"}]"#.into(),
        ));
        req.env.push((
            "ANIMAWORKS_TASK_IDENTITY".into(),
            r#"{"anima":"alice","task_id":"t1"}"#.into(),
        ));
        let runtime = RuntimeEnvContext::from_request(&req);
        let pairs = runtime.to_env_pairs();
        let map: BTreeMap<_, _> = pairs.into_iter().collect();
        assert_eq!(map[BOARD_REPLY_CHANNELS_ENV], "general,team");
        assert_eq!(
            map[RUN_TRIGGERS_ENV],
            r#"[{"id": "m1", "from": "bob", "type": "message", "board_channel": "general"}]"#
        );
        assert_eq!(
            map["ANIMAWORKS_TASK_IDENTITY"],
            r#"{"anima": "alice", "task_id": "t1"}"#
        );
    }

    #[test]
    fn mcp_env_includes_server_auth_and_runtime() {
        let mut req = request("chat");
        req.env.push(("PATH".into(), "/fake/bin:/usr/bin".into()));
        req.env
            .push((SERVER_URL_ENV.into(), "http://test.local/".into()));
        req.env
            .push((INTERNAL_AUTH_ENV.into(), "alice.secret".into()));
        let runtime = RuntimeEnvContext::from_request(&req);
        let map: BTreeMap<_, _> = build_mcp_env(&req, &runtime).into_iter().collect();
        assert_eq!(map[SERVER_URL_ENV], "http://test.local");
        assert_eq!(map["PATH"], "/fake/bin:/usr/bin");
        assert_eq!(map[INTERNAL_AUTH_ENV], "alice.secret");
        assert_eq!(map["ANIMAWORKS_SESSION_TYPE"], "chat");
        assert_eq!(map[BOARD_REPLY_CHANNELS_ENV], "");
        assert_eq!(map[RUN_TRIGGERS_ENV], "[]");
        assert!(!map.contains_key("ANIMAWORKS_DATA_DIR"));
    }

    #[test]
    fn scoped_mcp_tools_match_v1() {
        assert!(mcp_tools_env_for_trigger("chat", false).is_none());
        assert!(mcp_tools_env_for_trigger("", true).is_none());
        let chat = mcp_tools_env_for_trigger("chat", true).expect("chat tools");
        assert_eq!(
            chat,
            "archive_memory_file,call_human,create_anima,create_skill,delegate_task,grant_workspace_access,list_tasks,read_memory_file,report_knowledge_outcome,report_procedure_outcome,review_initiative,send_message,update_task,write_memory_file"
        );
        let heartbeat = mcp_tools_env_for_trigger("heartbeat", true).expect("heartbeat tools");
        assert!(heartbeat.split(',').all(|name| !name.is_empty()));
        assert_ne!(heartbeat, chat);
    }

    #[test]
    fn workspace_env_contains_board_and_triggers() {
        let tmp = tempfile::tempdir().unwrap();
        // v1 resolves the data dir, so compare against the canonical temp path
        // (macOS /var -> /private/var).
        let root = tmp.path().canonicalize().unwrap();
        let anima = root.join("animas/alice");
        std::fs::create_dir_all(&anima).unwrap();
        let mut req = request("chat");
        req.env
            .push((BOARD_REPLY_CHANNELS_ENV.into(), "ops,general".into()));
        let runtime = RuntimeEnvContext::from_request(&req);
        let mut env = BTreeMap::new();
        env.insert("UV_CACHE_DIR".into(), "inherited".into());
        update_workspace_env_map(&mut env, &anima, "chat", None, &runtime).unwrap();
        assert_eq!(env[BOARD_REPLY_CHANNELS_ENV], "general,ops");
        assert_eq!(env[RUN_TRIGGERS_ENV], "[]");
        assert!(env.contains_key("ANIMAWORKS_SCRATCH_DIR"));
        assert_eq!(
            env["UV_CACHE_DIR"],
            root.as_path().join("cache").join("uv").to_string_lossy()
        );
        std::fs::remove_dir_all(root.as_path().join("cache")).unwrap();
        std::os::unix::fs::symlink(
            root.as_path().join("elsewhere"),
            root.as_path().join("cache"),
        )
        .unwrap();
        update_workspace_env_map(&mut env, &anima, "chat", None, &runtime).unwrap();
        assert!(!env.contains_key("UV_CACHE_DIR"));
    }
}
