//! Antigravity (`agy`) CLI engine. v1 reference: `core/execution/engines/agy/executor.py`,
//! `core/platform/agy.py`.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use super::claude_config;
use super::claude_failure::{Reason, classify_message, failure_from_message};
use super::claude_hook;
use super::process;
use super::run_env;
use super::tool_evidence::{ToolEvidence, tool_input_map};
use super::{Event, EventSink, Failure, RunOutcome, RunRequest, codex_config, codex_env};
use crate::rt::assets::t;
use crate::rt::prompt::session::{is_resumable_trigger, resolve_runtime_session_type};

/// The CLI's own tools, less those that need a person or outlive the run. An agent
/// definition has to name them: without a list it gets only a few read-only ones.
const AGY_BUILTIN_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "run_command",
    "manage_task",
    "search_web",
    "update_steps",
    "define_subagent",
    "invoke_subagent",
    "manage_subagents",
    "send_message",
];

const AGY_SETTINGS: &str = r#"{"artifactReviewPolicy":"always-proceed","allowNonWorkspaceAccess":true,"showTips":false,"notifications":false,"showFeedbackSurvey":false}"#;

const RESUME_BODY: &str = "# AnimaWorks Anima\n\nContinue the existing conversation.\n";

pub async fn run(req: &RunRequest, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    let Some(binary) = find_agy_binary(req) else {
        let message = t("agy_cli.not_installed", &[]);
        sink.event(Event::Text(message.clone()));
        return Ok(RunOutcome {
            text: message,
            failure: Some(Failure::Unavailable),
            ..RunOutcome::default()
        });
    };

    let config = claude_config::load(req);
    let raw_model = if req.model.is_empty() {
        config.model.clone()
    } else {
        req.model.clone()
    };
    let model = strip_agy_prefix(&raw_model).to_string();
    let effort = resolve_effort(req, &config, &raw_model);
    let effort = if model_effort_suffix(&model) {
        None
    } else {
        effort
    };

    let workspace_dir = ensure_workspace(&req.anima_dir)?;
    let resumable = is_resumable_trigger(&req.trigger);
    let session_type = if req.session_type.is_empty() {
        resolve_runtime_session_type(&req.trigger).to_string()
    } else {
        req.session_type.clone()
    };
    let session_path = session_path(req, &session_type);
    let stored = if resumable {
        read_session(&session_path)
    } else {
        None
    };
    let resume_record = stored.filter(|_| req.resume);

    let env = build_env(req, &config)?;

    if let Some(record) = resume_record {
        let attempt = run_attempt(
            AttemptInput {
                req,
                binary: &binary,
                model: &model,
                effort: effort.as_deref(),
                workspace_dir: &workspace_dir,
                env: &env,
                body: RESUME_BODY,
            },
            Some(record.session_id.as_str()),
        )
        .await?;
        if attempt.outcome.failure.is_none() {
            for event in attempt.events {
                sink.event(event);
            }
            save_session_if_needed(
                resumable,
                &session_path,
                attempt.outcome.session_id.as_deref(),
                record.turn_count.saturating_add(1),
            )?;
            return Ok(attempt.outcome);
        }
        // Resume failed: clear the stale session and retry once from a fresh
        // conversation, discarding the failed attempt's events so only the
        // successful attempt is surfaced.
        clear_session(&session_path)?;
    } else if resumable {
        // A fresh chat attempt starts a new conversation; v1 clears the stored
        // session before spawning (so a failed fresh turn leaves no session).
        clear_session(&session_path)?;
    }

    let body = if req.system_prompt.is_empty() {
        RESUME_BODY
    } else {
        req.system_prompt.as_str()
    };
    let attempt = run_attempt(
        AttemptInput {
            req,
            binary: &binary,
            model: &model,
            effort: effort.as_deref(),
            workspace_dir: &workspace_dir,
            env: &env,
            body,
        },
        None,
    )
    .await?;
    for event in attempt.events {
        sink.event(event);
    }
    let failed = attempt.outcome.failure.is_some();
    if !failed {
        save_session_if_needed(
            resumable,
            &session_path,
            attempt.outcome.session_id.as_deref(),
            1,
        )?;
    }
    Ok(attempt.outcome)
}

/// Find the `agy` executable: explicit env override, then PATH (the v1
/// `shutil.which("agy")` behavior). `req.env` overrides the process environment.
fn find_agy_binary(req: &RunRequest) -> Option<PathBuf> {
    let lookup = |key: &str| -> Option<String> {
        req.env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var(key).ok().filter(|v| !v.is_empty()))
    };
    let home = codex_env::effective_home(req);
    for key in ["ANIMAWORKS_AGY_PATH", "AGY_PATH"] {
        if let Some(raw) = lookup(key) {
            let value = expand_tilde(&raw, &home);
            let path = PathBuf::from(value);
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    let path_var = req
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("agy");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn expand_tilde(raw: &str, home: &str) -> String {
    if raw == "~" {
        return home.to_string();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return format!("{home}/{rest}");
    }
    raw.to_string()
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn strip_agy_prefix(model: &str) -> &str {
    model.strip_prefix("agy/").unwrap_or(model)
}

fn normalize_effort(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "low" | "medium" | "high" | "xhigh" | "max" => Some(lowered),
        _ => None,
    }
}

fn resolve_effort(
    req: &RunRequest,
    config: &claude_config::ClaudeConfig,
    raw_model: &str,
) -> Option<String> {
    let credential_effort = config
        .extra_keys
        .get("agy_effort")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let models_effort =
        codex_config::match_models_json(&req.data_dir, raw_model).and_then(|entry| {
            entry
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    // The runtime already resolved the request's effort for this model.
    let request_effort = req.thinking_effort.clone().filter(|s| !s.trim().is_empty());
    let raw = credential_effort
        .or(request_effort)
        .or(models_effort)
        .or_else(|| {
            config
                .thinking_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })?;
    normalize_effort(&raw)
}

fn model_effort_suffix(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.ends_with("-low") || lower.ends_with("-medium") || lower.ends_with("-high")
}

fn ensure_workspace(anima_dir: &Path) -> Result<PathBuf> {
    let workspace_dir = anima_dir.join(".agy-workspace");
    let agents_dir = workspace_dir.join(".agents").join("agents");
    fs::create_dir_all(&agents_dir)
        .with_context(|| format!("create agy workspace {}", agents_dir.display()))?;
    cleanup_stale_agents(&agents_dir);
    Ok(workspace_dir)
}

/// The operator's deny lists as an Antigravity hook.
fn write_hooks(req: &RunRequest, workspace_dir: &Path) -> Result<()> {
    let command = crate::command_policy::hook_command_line(&req.anima_dir, &req.data_dir)?;
    let hooks = serde_json::json!({"animaworks": {"PreToolUse": [{
        "matcher": "run_command",
        "hooks": [{"type": "command", "command": command, "timeout": 30}],
    }]}});
    let path = workspace_dir.join(".agents").join("hooks.json");
    crate::rt::state::atomic_write_json(&path, &hooks)
        .with_context(|| format!("write agy hooks {}", path.display()))
}

/// Antigravity has no setting for folders it may not read, so with `file_roots_denied` the
/// whole CLI runs under Seatbelt, with the anima's `bin/sandbox-env.sh` as for Claude's Bash.
fn confine(req: &RunRequest, binary: &Path, args: Vec<String>) -> Result<(PathBuf, Vec<String>)> {
    let denied = claude_hook::sandbox_denied_roots(&req.anima_dir)?;
    if denied.is_empty() {
        return Ok((binary.to_path_buf(), args));
    }
    let mut confined = vec![
        "-p".to_string(),
        claude_hook::seatbelt_profile(&denied)?,
        "/bin/sh".to_string(),
        "-c".to_string(),
        r#"if [ -f "$0" ]; then . "$0"; fi; exec "$@""#.to_string(),
        req.anima_dir
            .join("bin")
            .join("sandbox-env.sh")
            .to_string_lossy()
            .into_owned(),
        binary.to_string_lossy().into_owned(),
    ];
    confined.extend(args);
    Ok((PathBuf::from("/usr/bin/sandbox-exec"), confined))
}

fn cleanup_stale_agents(agents_dir: &Path) {
    let Ok(entries) = fs::read_dir(agents_dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("aw-") || !name.ends_with(".md") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .map(|age| age > Duration::from_secs(24 * 60 * 60))
            .unwrap_or(false)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn agent_name() -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("aw-{}", &id[..8])
}

fn workspace_agent_path(workspace_dir: &Path, name: &str) -> PathBuf {
    workspace_dir
        .join(".agents")
        .join("agents")
        .join(format!("{name}.md"))
}

fn write_agent_definition(
    req: &RunRequest,
    workspace_dir: &Path,
    name: &str,
    body: &str,
) -> Result<PathBuf> {
    let path = workspace_agent_path(workspace_dir, name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create agy agents dir {}", parent.display()))?;
    }
    let yaml = build_agent_yaml(req, name);
    let content = format!("---\n{yaml}---\n{body}\n");
    fs::write(&path, content)
        .with_context(|| format!("write agy agent definition {}", path.display()))?;
    Ok(path)
}

fn remove_agent_definition(path: &Path) {
    let _ = fs::remove_file(path);
}

fn build_agent_yaml(req: &RunRequest, agent_name: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("name: {}\n", yaml_scalar(agent_name)));
    out.push_str("description: AnimaWorks anima\n");
    out.push_str("mainAgent: true\n");
    out.push_str("subagent: false\n");
    out.push_str("commandExecutionPolicy: auto\n");
    out.push_str("tools:\n");
    for tool in AGY_BUILTIN_TOOLS {
        out.push_str(&format!("- {}\n", yaml_scalar(tool)));
    }
    out.push_str("mcpServers:\n");
    let anima_name = req
        .anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| req.anima.clone());
    let server_name = mcp_server_name(&anima_name);
    out.push_str(&format!("- name: {}\n", yaml_scalar(&server_name)));
    out.push_str(&format!(
        "  command: {}\n",
        yaml_scalar(&req.mcp.command.to_string_lossy())
    ));
    if req.mcp.args.is_empty() {
        out.push_str("  args: []\n");
    } else {
        out.push_str("  args:\n");
        for arg in &req.mcp.args {
            out.push_str(&format!("  - {}\n", yaml_scalar(arg)));
        }
    }
    let mcp_env = run_env::cli_mcp_env(req);
    if mcp_env.is_empty() {
        out.push_str("  env: {}\n");
    } else {
        out.push_str("  env:\n");
        for (key, value) in &mcp_env {
            out.push_str(&format!(
                "    {}: {}\n",
                yaml_scalar(key),
                yaml_scalar(value)
            ));
        }
    }
    out
}

fn mcp_server_name(anima: &str) -> String {
    let mut safe = String::new();
    for ch in anima.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            safe.push(ch);
        } else {
            safe.push('-');
        }
    }
    let trimmed = safe.trim_matches('-');
    let base = if trimmed.is_empty() { "anima" } else { trimmed };
    format!("aw-{base}")
}

fn yaml_scalar(raw: &str) -> String {
    if raw.is_empty() {
        return "''".to_string();
    }
    if yaml_needs_quote(raw) {
        if raw.chars().any(|c| c.is_control()) {
            serde_json::to_string(raw).unwrap_or_else(|_| format!("'{raw}'"))
        } else {
            format!("'{}'", raw.replace('\'', "''"))
        }
    } else {
        raw.to_string()
    }
}

fn yaml_needs_quote(value: &str) -> bool {
    if value.trim() != value || value.contains('\n') || value.contains('\r') {
        return true;
    }
    if value.contains(": ") || value.contains(" #") || value.ends_with(':') {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "null"
            | "~"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "y"
            | "n"
            | ".nan"
            | ".inf"
            | "-.inf"
    ) {
        return true;
    }
    if value.parse::<f64>().is_ok() {
        return true;
    }
    // PyYAML quotes ISO date/time-looking plain scalars.
    let bytes = value.as_bytes();
    if bytes.len() >= 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return true;
    }
    let first = value.chars().next().unwrap_or(' ');
    let second = value.chars().nth(1);
    if matches!(
        first,
        '[' | ']'
            | '{'
            | '}'
            | ','
            | '#'
            | '&'
            | '*'
            | '!'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '@'
            | '`'
    ) {
        return true;
    }
    if matches!(first, '-' | '?' | ':')
        && (second.is_none() || second.is_some_and(char::is_whitespace))
    {
        return true;
    }
    false
}

fn build_command(
    name: &str,
    model: &str,
    effort: Option<&str>,
    resume_id: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "--agent".to_string(),
        name.to_string(),
        "--model".to_string(),
        model.to_string(),
    ];
    if let Some(effort) = effort {
        args.push("--effort".to_string());
        args.push(effort.to_string());
    }
    args.extend([
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--dangerously-skip-permissions".to_string(),
        "--disable-slash-commands".to_string(),
        "--settings".to_string(),
        AGY_SETTINGS.to_string(),
    ]);
    if let Some(resume_id) = resume_id {
        args.push("--conversation".to_string());
        args.push(resume_id.to_string());
    }
    args.push("-p=".to_string());
    args
}

fn prompt_timestamp() -> String {
    #[cfg(unix)]
    {
        let epoch = chrono::Local::now().timestamp() as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let local = unsafe { libc::localtime_r(&epoch, &mut tm) };
        if !local.is_null() {
            let mut buf = [0u8; 128];
            let format = b"%Y-%m-%d %H:%M %Z\0";
            let len = unsafe {
                libc::strftime(
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    format.as_ptr().cast(),
                    &tm,
                )
            };
            if len > 0
                && let Ok(text) = std::str::from_utf8(&buf[..len])
                && !text.is_empty()
            {
                return text.to_string();
            }
        }
    }
    chrono::Local::now().format("%Y-%m-%d %H:%M %Z").to_string()
}

fn prompt_text(user_prompt: &str) -> String {
    format!("[{}]\n\n{}", prompt_timestamp(), user_prompt)
}

fn stdin_payload(prompt: &str) -> String {
    let encoded = serde_json::to_string(prompt).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "{{\"event\": \"user\", \"message\": {{\"role\": \"user\", \"content\": [{{\"type\": \"text\", \"text\": {encoded}}}]}}}}\n"
    )
}

/// v1 `AgyExecutor._build_env` (`executor.py:237-248`): `_cli_env()` plus `GEMINI_API_KEY`.
fn build_env(
    req: &RunRequest,
    config: &claude_config::ClaudeConfig,
) -> Result<Vec<(String, String)>> {
    let mut env = run_env::cli_engine_env(req)?;

    let direct_api_key = config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let resolved_key = config.resolve_api_key(&env);
    if let Some(key) = resolved_key.filter(|k| !k.is_empty()) {
        let env_name = config.api_key_env.to_uppercase();
        let gemini_credential = env_name.starts_with("GEMINI") || env_name.starts_with("GOOGLE");
        if direct_api_key.is_some() || gemini_credential {
            env.insert("GEMINI_API_KEY".to_string(), key);
        }
    }

    Ok(env.into_iter().collect())
}

fn session_path(req: &RunRequest, session_type: &str) -> PathBuf {
    let thread_id = if req.thread_id.is_empty() {
        "default"
    } else {
        req.thread_id.as_str()
    };
    req.anima_dir
        .join("shortterm")
        .join(session_type)
        .join(thread_id)
        .join("agy_session_id.txt")
}

#[derive(Debug, Clone)]
struct SessionRecord {
    session_id: String,
    turn_count: u32,
}

fn read_session(path: &Path) -> Option<SessionRecord> {
    let raw = fs::read_to_string(path).ok()?;
    let mut lines = raw.lines();
    let session_id = lines.next()?.trim();
    if session_id.is_empty() {
        return None;
    }
    let turn_count = lines
        .next()
        .and_then(|line| line.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Some(SessionRecord {
        session_id: session_id.to_string(),
        turn_count,
    })
}

pub(crate) fn clear_session(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("clear agy session {}", path.display())),
    }
}

fn save_session_if_needed(
    resumable: bool,
    path: &Path,
    session_id: Option<&str>,
    turn_count: u32,
) -> Result<()> {
    if !resumable {
        return Ok(());
    }
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create agy session dir {}", parent.display()))?;
    }
    fs::write(path, format!("{session_id}\n{turn_count}"))
        .with_context(|| format!("write agy session {}", path.display()))?;
    Ok(())
}

struct Attempt {
    outcome: RunOutcome,
    events: Vec<Event>,
}

struct AttemptInput<'a> {
    req: &'a RunRequest,
    binary: &'a Path,
    model: &'a str,
    effort: Option<&'a str>,
    workspace_dir: &'a Path,
    env: &'a [(String, String)],
    body: &'a str,
}

async fn run_attempt(input: AttemptInput<'_>, resume_id: Option<&str>) -> Result<Attempt> {
    let AttemptInput {
        req,
        binary,
        model,
        effort,
        workspace_dir,
        env,
        body,
    } = input;
    let name = agent_name();
    let agent_path = write_agent_definition(req, workspace_dir, &name, body)?;
    let args = build_command(&name, model, effort, resume_id);
    let prompt = prompt_text(&req.user_prompt);
    let stdin = stdin_payload(&prompt);

    write_hooks(req, workspace_dir)?;
    let (program, args) = confine(req, binary, args)?;
    let spawn_result = process::spawn(
        &program,
        &args,
        workspace_dir,
        env,
        Some(&stdin),
        req.idle_timeout,
    )
    .await;
    let mut spawned = match spawn_result {
        Ok(spawned) => spawned,
        Err(err) => {
            remove_agent_definition(&agent_path);
            return Err(err);
        }
    };

    let mut parser = EventParser::default();
    let mut events: Vec<Event> = Vec::new();
    let mut evidence = ToolEvidence::new(Some(req.anima_dir.clone())).for_run(req);
    let mut pending_inputs: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut observed = 0usize;
    loop {
        match spawned.next_line().await {
            Ok(Some(line)) => {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    parser.feed(&value, &mut events);
                    observed = observe_tool_evidence(
                        &events,
                        observed,
                        &mut evidence,
                        &mut pending_inputs,
                    );
                }
            }
            Ok(None) => {
                let (exit_code, stderr) = spawned.finish().await?;
                let outcome = parser.finish(req, exit_code, &stderr, false, &mut events);
                observe_tool_evidence(&events, observed, &mut evidence, &mut pending_inputs);
                remove_agent_definition(&agent_path);
                return Ok(Attempt { outcome, events });
            }
            Err(err) => {
                if err.to_string().starts_with("idle timeout after") {
                    let (exit_code, stderr) = spawned.finish().await?;
                    let outcome = parser.finish(req, exit_code, &stderr, true, &mut events);
                    observe_tool_evidence(&events, observed, &mut evidence, &mut pending_inputs);
                    remove_agent_definition(&agent_path);
                    return Ok(Attempt { outcome, events });
                }
                spawned.kill();
                let _ = spawned.finish().await;
                remove_agent_definition(&agent_path);
                return Err(err);
            }
        }
    }
}

fn observe_tool_evidence(
    events: &[Event],
    start: usize,
    evidence: &mut ToolEvidence,
    pending_inputs: &mut HashMap<String, Map<String, Value>>,
) -> usize {
    for event in &events[start.min(events.len())..] {
        match event {
            Event::ToolUse { id, input, .. } => {
                pending_inputs.insert(id.clone(), tool_input_map(input));
            }
            Event::ToolResult {
                id,
                name,
                output,
                is_error,
            } => {
                let input = pending_inputs.remove(id).unwrap_or_default();
                evidence.record_tool_call(name, &input, id, output, *is_error, None);
            }
            _ => {}
        }
    }
    events.len()
}

#[derive(Debug, Clone)]
struct ToolInfo {
    name: String,
    input: Value,
}

#[derive(Debug, Default)]
struct EventParser {
    session_id: Option<String>,
    streamed_text: String,
    streamed_usage: Option<(u64, u64)>,
    result_usage: Option<(u64, u64)>,
    result_response: Option<String>,
    response_emitted: bool,
    status_error: bool,
    result_error: Option<String>,
    result_message: Option<String>,
    started_tools: HashMap<String, ToolInfo>,
    pending_tools: HashMap<String, ToolInfo>,
    tool_records: Vec<(String, bool)>,
}

impl EventParser {
    fn feed(&mut self, value: &Value, events: &mut Vec<Event>) {
        let Some(obj) = value.as_object() else {
            return;
        };
        match obj.get("event").and_then(Value::as_str) {
            Some("init") => self.handle_init(obj, events),
            Some("step_update") => self.handle_step_update(obj, events),
            Some("result") => self.handle_result(obj, events),
            _ => {}
        }
    }

    fn set_session(&mut self, id: &str, events: &mut Vec<Event>) {
        if id.is_empty() {
            return;
        }
        if self.session_id.as_deref() != Some(id) {
            self.session_id = Some(id.to_string());
            events.push(Event::Session(id.to_string()));
        }
    }

    fn handle_init(&mut self, obj: &Map<String, Value>, events: &mut Vec<Event>) {
        let top = obj
            .get("conversation_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let nested = obj
            .get("init")
            .and_then(Value::as_object)
            .and_then(|init| init.get("conversation_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(id) = top.or(nested) {
            self.set_session(id, events);
        }
    }

    fn handle_step_update(&mut self, obj: &Map<String, Value>, events: &mut Vec<Event>) {
        let Some(step) = obj.get("step_update").and_then(Value::as_object) else {
            return;
        };
        let step_type = step.get("step_type").and_then(Value::as_str).unwrap_or("");
        if step_type == "agent_response" {
            if let Some(delta) = step.get("text_delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                self.streamed_text.push_str(delta);
                events.push(Event::Text(delta.to_string()));
            }
            let state = step
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            if state == "DONE"
                && let Some(usage) = usage_from_map(step)
            {
                self.streamed_usage = Some(usage);
            }
            return;
        }
        if step_type != "tool" && !step.contains_key("tool_info") {
            return;
        }

        let id = tool_id(step, self.pending_tools.len(), self.tool_records.len());
        let info = parse_tool_info(step);
        let state = step
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let active = matches!(
            state.as_str(),
            "ACTIVE" | "PENDING" | "RUNNING" | "STARTED" | "IN_PROGRESS"
        );
        if active {
            if !self.started_tools.contains_key(&id) {
                self.started_tools.insert(id.clone(), info.clone());
                self.pending_tools.insert(id.clone(), info.clone());
                events.push(Event::ToolUse {
                    id,
                    name: info.name,
                    input: info.input,
                });
            }
            return;
        }

        if !self.started_tools.contains_key(&id) {
            self.started_tools.insert(id.clone(), info.clone());
            self.pending_tools.insert(id.clone(), info.clone());
            events.push(Event::ToolUse {
                id: id.clone(),
                name: info.name.clone(),
                input: info.input.clone(),
            });
        }
        let name = info.name;
        let output = tool_output(step);
        let output = truncate_tool_output(&output);
        let is_error = state != "DONE";
        self.pending_tools.remove(&id);
        self.tool_records.push((id.clone(), is_error));
        events.push(Event::ToolResult {
            id,
            name,
            output,
            is_error,
        });
    }

    fn handle_result(&mut self, obj: &Map<String, Value>, events: &mut Vec<Event>) {
        let payload = obj.get("result").and_then(Value::as_object).unwrap_or(obj);
        let session_id = payload
            .get("conversation_id")
            .and_then(Value::as_str)
            .or_else(|| obj.get("conversation_id").and_then(Value::as_str));
        if let Some(id) = session_id {
            self.set_session(id, events);
        }
        if payload
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("ERROR"))
        {
            self.status_error = true;
        }
        if let Some(error) = payload.get("error").and_then(Value::as_str)
            && !error.is_empty()
        {
            self.result_error = Some(error.to_string());
        }
        if let Some(message) = payload.get("message").and_then(Value::as_str)
            && !message.is_empty()
        {
            self.result_message = Some(message.to_string());
        }
        if let Some(response) = payload.get("response").and_then(Value::as_str)
            && !response.is_empty()
        {
            let auth_error = self.status_error
                && payload
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(is_auth_text);
            self.result_response = Some(response.to_string());
            if self.streamed_text.is_empty() && !self.response_emitted && !auth_error {
                self.response_emitted = true;
                events.push(Event::Text(response.to_string()));
            }
        }
        if let Some(usage) = usage_from_map(payload) {
            self.result_usage = Some(usage);
        }
    }

    fn base_text(&self) -> String {
        self.result_response
            .clone()
            .unwrap_or_else(|| self.streamed_text.clone())
    }

    fn finish(
        self,
        req: &RunRequest,
        exit_code: i32,
        stderr: &str,
        timed_out: bool,
        events: &mut Vec<Event>,
    ) -> RunOutcome {
        let usage = self.result_usage.or(self.streamed_usage);
        let (text, failure) = if timed_out {
            let timeout_message = t(
                "agy_cli.timeout",
                &[("timeout", &req.idle_timeout.as_secs().to_string())],
            );
            let existing = self.base_text();
            let delta = if existing.is_empty() {
                timeout_message.clone()
            } else {
                format!("\n\n{timeout_message}")
            };
            events.push(Event::Text(delta));
            let text = if existing.is_empty() {
                timeout_message
            } else {
                format!("{existing}\n\n{timeout_message}")
            };
            (text, Some(Failure::Timeout))
        } else {
            let base = self.base_text();
            let exit_error = exit_code != 0;
            let failed = self.status_error || exit_error;
            if !failed {
                (base, None)
            } else {
                let detail = self
                    .result_error
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| self.result_message.clone().filter(|s| !s.is_empty()))
                    .or_else(|| {
                        let trimmed = stderr.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    })
                    .unwrap_or_else(|| {
                        if exit_error {
                            format!("agy exited with code {exit_code}")
                        } else {
                            String::new()
                        }
                    });
                let auth = is_auth_text(&detail);
                let failure = classify_failure(&detail);
                let final_text = if auth {
                    let auth_message = t("agy_cli.not_authenticated", &[]);
                    if base.is_empty() {
                        events.push(Event::Text(auth_message.clone()));
                        auth_message
                    } else {
                        let delta = if self.streamed_text.is_empty() {
                            auth_message.clone()
                        } else {
                            format!("\n\n{auth_message}")
                        };
                        events.push(Event::Text(delta));
                        format!("{base}\n\n{auth_message}")
                    }
                } else if base.is_empty() {
                    let error_text = format!("[agy CLI Error: {detail}]");
                    events.push(Event::Text(error_text.clone()));
                    error_text
                } else {
                    base
                };
                (final_text, Some(failure))
            }
        };

        if let Some((input_tokens, output_tokens)) = usage
            && (input_tokens > 0 || output_tokens > 0)
        {
            events.push(Event::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            });
        }
        let (input_tokens, output_tokens) = usage.unwrap_or((0, 0));
        RunOutcome {
            text,
            tool_calls: self.tool_records.len(),
            session_id: self.session_id.clone(),
            input_tokens,
            output_tokens,
            failure,
            stop_kind: None,
            ..RunOutcome::default()
        }
    }
}

fn tool_id(step: &Map<String, Value>, pending_len: usize, records_len: usize) -> String {
    match step.get("step_index") {
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => (pending_len + records_len).to_string(),
    }
}

fn parse_tool_info(step: &Map<String, Value>) -> ToolInfo {
    let tool_info = step.get("tool_info").and_then(Value::as_object);
    let parameters = tool_info
        .and_then(|info| info.get("parameters"))
        .and_then(Value::as_object);
    let raw_name = tool_info
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| step.get("tool_name").and_then(Value::as_str))
        .unwrap_or("");
    if raw_name == "call_mcp_tool" {
        let name = parameters
            .and_then(|params| params.get("ToolName"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_name)
            .to_string();
        let input = match parameters
            .and_then(|params| params.get("Arguments"))
            .cloned()
            .unwrap_or(Value::Null)
        {
            Value::Object(map) => Value::Object(map),
            other => json!({"Arguments": other}),
        };
        ToolInfo { name, input }
    } else {
        let input = match parameters {
            Some(params) => Value::Object(params.clone()),
            None => Value::Object(Map::new()),
        };
        ToolInfo {
            name: raw_name.to_string(),
            input,
        }
    }
}

fn tool_output(step: &Map<String, Value>) -> String {
    step.get("tool_info")
        .and_then(Value::as_object)
        .and_then(|info| info.get("output"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

fn truncate_tool_output(output: &str) -> String {
    let mut chars = output.chars();
    let prefix: String = chars.by_ref().take(500).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn usage_from_map(map: &Map<String, Value>) -> Option<(u64, u64)> {
    let source = if let Some(usage) = map.get("usage").and_then(Value::as_object) {
        usage
    } else if map.contains_key("input_tokens") || map.contains_key("output_tokens") {
        map
    } else {
        return None;
    };
    Some((
        number_to_u64(source.get("input_tokens")).unwrap_or(0),
        number_to_u64(source.get("output_tokens")).unwrap_or(0),
    ))
}

fn number_to_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
            .or_else(|| number.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64)),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    }
}

fn is_auth_text(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "auth",
        "login",
        "unauthorized",
        "unauthenticated",
        "oauth",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_failure(detail: &str) -> Failure {
    if is_auth_text(detail) {
        return Failure::Unavailable;
    }
    let (reason, _) = classify_message(detail);
    if reason != Reason::Unknown {
        return failure_from_message(detail);
    }
    let lower = detail.to_ascii_lowercase();
    let quota = ["quota", "rate limit", "resource_exhausted", "429", "credit"]
        .iter()
        .any(|needle| lower.contains(needle));
    if quota {
        if lower.contains("credit") {
            return Failure::Unavailable;
        }
        return Failure::RateLimited { retry_after: None };
    }
    Failure::Other(detail.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::{McpLaunch, Mode};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    const GOLDEN_ENV_KEYS: &[&str] = &[
        "ANIMAWORKS_SCRATCH_DIR",
        "ANIMAWORKS_BOARD_REPLY_CHANNELS",
        "ANIMAWORKS_RUN_TRIGGERS",
        "UV_CACHE_DIR",
        "PIP_CACHE_DIR",
        "npm_config_cache",
        "npm_config_store_dir",
        "GRADLE_USER_HOME",
        "NUGET_PACKAGES",
        "COMPOSER_CACHE_DIR",
        "GEMINI_API_KEY",
    ];
    const V1_ROOT: &str = "/Users/user/dev/animaworks";

    fn activity_lines_without_ts(anima_dir: &Path) -> Vec<Value> {
        let dir = anima_dir.join("activity_log");
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .expect("activity_log dir")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
            .collect();
        files.sort();
        assert_eq!(files.len(), 1, "expected one activity log file");
        fs::read_to_string(&files[0])
            .expect("activity log")
            .lines()
            .map(|line| {
                let mut value: Value = serde_json::from_str(line).expect("activity json");
                value.as_object_mut().expect("activity object").remove("ts");
                value
            })
            .collect()
    }

    #[derive(Default)]
    struct CollectSink {
        events: Vec<Event>,
    }

    impl EventSink for CollectSink {
        fn event(&mut self, event: Event) {
            self.events.push(event);
        }
    }

    struct Capture {
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        stdin: String,
        cwd: String,
        agent_name: String,
        agent_file: String,
    }

    struct AttemptSpec {
        events: Vec<Value>,
        exit_code: i32,
        stderr: String,
        delay: String,
    }

    impl AttemptSpec {
        fn success(events: Vec<Value>) -> Self {
            Self {
                events,
                exit_code: 0,
                stderr: String::new(),
                delay: "0".to_string(),
            }
        }
    }

    struct FakeAgy {
        _tmp: TempDir,
        root: PathBuf,
        data_dir: PathBuf,
        anima_dir: PathBuf,
        script: PathBuf,
        capture_dir: PathBuf,
    }

    impl FakeAgy {
        fn new(attempts: Vec<AttemptSpec>) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical temp root");
            let data_dir = root.join("data");
            let anima_dir = data_dir.join("animas").join("test-agy");
            let home = root.join("home");
            let bin = root.join("bin");
            let capture_dir = root.join("capture");
            let attempts_dir = root.join("attempts");
            for dir in [&anima_dir, &home, &bin, &capture_dir, &attempts_dir] {
                fs::create_dir_all(dir).expect("create fixture dir");
            }
            for (index, spec) in attempts.iter().enumerate() {
                let n = index + 1;
                let events = spec
                    .events
                    .iter()
                    .map(|event| serde_json::to_string(event).expect("event json"))
                    .collect::<Vec<_>>()
                    .join("\n");
                fs::write(attempts_dir.join(format!("events_{n}.jsonl")), events)
                    .expect("write events");
                fs::write(attempts_dir.join(format!("stderr_{n}.err")), &spec.stderr)
                    .expect("write stderr");
                fs::write(
                    attempts_dir.join(format!("code_{n}.txt")),
                    spec.exit_code.to_string(),
                )
                .expect("write exit code");
                fs::write(attempts_dir.join(format!("delay_{n}.txt")), &spec.delay)
                    .expect("write delay");
            }
            let script = bin.join("agy");
            let agents_dir = anima_dir
                .join(".agy-workspace")
                .join(".agents")
                .join("agents");
            let quote = |path: &Path| shell_quote(path);
            let text = format!(
                "#!/bin/sh\n\
                 CAP_DIR={cap}\n\
                 BASE={base}\n\
                 COUNTER={counter}\n\
                 AGENTS_DIR={agents}\n\
                 if [ -f \"$COUNTER\" ]; then c=$(cat \"$COUNTER\"); else c=0; fi\n\
                 c=$((c+1))\n\
                 echo \"$c\" > \"$COUNTER\"\n\
                 CAP=\"$CAP_DIR/$c\"\n\
                 mkdir -p \"$CAP\"\n\
                 printf '%s\\n' \"$@\" > \"$CAP/argv\"\n\
                 env > \"$CAP/env\"\n\
                 pwd > \"$CAP/cwd\"\n\
                 cat > \"$CAP/stdin\"\n\
                 agent=\"\"\n\
                 prev=\"\"\n\
                 for a in \"$@\"; do\n\
                   if [ \"$prev\" = \"--agent\" ]; then agent=\"$a\"; fi\n\
                   prev=\"$a\"\n\
                 done\n\
                 printf '%s\\n' \"$agent\" > \"$CAP/agent_name\"\n\
                 if [ -n \"$agent\" ]; then cp \"$AGENTS_DIR/$agent.md\" \"$CAP/$agent.md\" 2>/dev/null || true; fi\n\
                 sleep \"$(cat \"$BASE/delay_$c.txt\")\"\n\
                 cat \"$BASE/events_$c.jsonl\"\n\
                 cat \"$BASE/stderr_$c.err\" >&2\n\
                 exit \"$(cat \"$BASE/code_$c.txt\")\"\n",
                cap = quote(&capture_dir),
                base = quote(&attempts_dir),
                counter = quote(&root.join("counter")),
                agents = quote(&agents_dir),
            );
            fs::write(&script, text).expect("write fake agy script");
            let mut perms = fs::metadata(&script)
                .expect("script metadata")
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script, perms).expect("script permissions");
            Self {
                _tmp: tmp,
                root,
                data_dir,
                anima_dir,
                script,
                capture_dir,
            }
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn request(&self) -> RunRequest {
            let env = vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                (
                    "HOME".to_string(),
                    self.root.join("home").display().to_string(),
                ),
                ("GEMINI_API_KEY".to_string(), String::new()),
                ("GOOGLE_API_KEY".to_string(), String::new()),
                ("ANTHROPIC_API_KEY".to_string(), String::new()),
                ("GH_TOKEN".to_string(), String::new()),
                ("AGY_PATH".to_string(), self.script.display().to_string()),
                (
                    "ANIMAWORKS_DATA_DIR".to_string(),
                    self.data_dir.display().to_string(),
                ),
                ("FAKE_AGY_DELAY".to_string(), "0".to_string()),
                (
                    "ANIMAWORKS_SERVER_URL".to_string(),
                    "http://localhost:18500".to_string(),
                ),
            ];
            RunRequest {
                effort_override: false,
                anima: "test-agy".to_string(),
                anima_dir: self.anima_dir.clone(),
                data_dir: self.data_dir.clone(),
                mode: Mode::Y,
                model: "agy/gemini-4-argon".to_string(),
                credential: Some("gemini".to_string()),
                thinking_effort: None,
                system_prompt: "You are Agy.".to_string(),
                user_prompt: "hello".to_string(),
                cwd: self.anima_dir.clone(),
                trigger: "chat".to_string(),
                session_type: "chat".to_string(),
                thread_id: "default".to_string(),
                resume: false,
                streaming: false,
                worker_slot: None,
                // Give the fake CLI room to start and record captures under load.
                idle_timeout: Duration::from_secs(30),
                prior_messages: Vec::new(),
                images: Vec::new(),
                deadline: None,
                interrupt: None,
                mcp: McpLaunch {
                    command: PathBuf::from("/bin/true"),
                    args: Vec::new(),
                    env: Vec::new(),
                },
                env,
            }
        }

        fn captures(&self) -> Vec<Capture> {
            let Ok(entries) = fs::read_dir(&self.capture_dir) else {
                return Vec::new();
            };
            let mut dirs: Vec<(u32, PathBuf)> = entries
                .flatten()
                .filter_map(|entry| {
                    let path = entry.path();
                    if !path.is_dir() {
                        return None;
                    }
                    let n = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
                    Some((n, path))
                })
                .collect();
            dirs.sort_by_key(|(n, _)| *n);
            dirs.into_iter()
                .map(|(_, dir)| {
                    let mut argv = vec![self.script.display().to_string()];
                    argv.extend(
                        fs::read_to_string(dir.join("argv"))
                            .expect("captured argv")
                            .lines()
                            .map(str::to_string),
                    );
                    let env = fs::read_to_string(dir.join("env"))
                        .expect("captured env")
                        .lines()
                        .filter_map(|line| {
                            let (key, value) = line.split_once('=')?;
                            Some((key.to_string(), value.to_string()))
                        })
                        .collect();
                    let stdin = fs::read_to_string(dir.join("stdin")).expect("captured stdin");
                    let cwd = fs::read_to_string(dir.join("cwd"))
                        .expect("captured cwd")
                        .trim()
                        .to_string();
                    let agent_name = fs::read_to_string(dir.join("agent_name"))
                        .expect("captured agent name")
                        .trim()
                        .to_string();
                    let agent_file = fs::read_to_string(dir.join(format!("{agent_name}.md")))
                        .expect("captured agent definition");
                    Capture {
                        argv,
                        env,
                        stdin,
                        cwd,
                        agent_name,
                        agent_file,
                    }
                })
                .collect()
        }

        async fn run(&self, req: &RunRequest) -> (RunOutcome, Vec<Event>, Vec<Capture>) {
            let mut sink = CollectSink::default();
            let outcome = super::run(req, &mut sink).await.expect("agy run");
            (outcome, sink.events, self.captures())
        }
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    fn success_events(
        conversation_id: &str,
        response: &str,
        streamed: &[&str],
        with_tool: bool,
    ) -> Vec<Value> {
        let usage = json!({
            "input_tokens": 100,
            "output_tokens": 5,
            "cache_read_tokens": 20,
        });
        let mut events = vec![json!({
            "event": "init",
            "init": {"conversation_id": conversation_id},
        })];
        for delta in streamed {
            events.push(json!({
                "event": "step_update",
                "step_update": {
                    "step_type": "agent_response",
                    "state": "ACTIVE",
                    "step_index": 1,
                    "text_delta": delta,
                },
            }));
        }
        if with_tool {
            events.push(json!({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "step_index": 2,
                    "tool_info": {
                        "name": "call_mcp_tool",
                        "parameters": {
                            "ToolName": "web_search",
                            "Arguments": {"query": "anima"},
                        },
                    },
                },
            }));
            events.push(json!({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool",
                    "state": "DONE",
                    "step_index": 2,
                    "tool_info": {
                        "name": "call_mcp_tool",
                        "parameters": {
                            "ToolName": "web_search",
                            "Arguments": {"query": "anima"},
                        },
                        "output": "search-result",
                    },
                },
            }));
        }
        events.push(json!({
            "event": "step_update",
            "step_update": {
                "step_type": "agent_response",
                "state": "DONE",
                "step_index": 3,
                "usage": usage,
            },
        }));
        events.push(json!({
            "event": "result",
            "result": {
                "status": "SUCCESS",
                "response": response,
                "conversation_id": conversation_id,
                "usage": usage,
            },
        }));
        events
    }

    fn error_result(error: &str, conversation_id: Option<&str>) -> Vec<Value> {
        let mut result = Map::new();
        result.insert("status".to_string(), json!("ERROR"));
        result.insert("response".to_string(), json!(""));
        result.insert("error".to_string(), json!(error));
        if let Some(id) = conversation_id {
            result.insert("conversation_id".to_string(), json!(id));
        }
        vec![json!({
            "event": "result",
            "result": Value::Object(result),
        })]
    }

    fn replace_tokens(value: Value, tokens: &[(&str, &str)]) -> Value {
        match value {
            Value::String(s) => {
                Value::String(tokens.iter().fold(s, |acc, (token, replacement)| {
                    acc.replace(token, replacement)
                }))
            }
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|v| replace_tokens(v, tokens))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, replace_tokens(v, tokens)))
                    .collect(),
            ),
            other => other,
        }
    }

    fn prompt_timestamp(stdin: &str) -> String {
        let payload: Value = serde_json::from_str(stdin).expect("stdin json");
        let text = payload["message"]["content"][0]["text"]
            .as_str()
            .expect("prompt text");
        text.split_once('[')
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(timestamp, _)| timestamp.to_string())
            .expect("prompt timestamp")
    }

    #[test]
    fn effort_normalization_and_yaml_scalars() {
        assert_eq!(normalize_effort("HIGH"), Some("high".into()));
        assert_eq!(normalize_effort("xhigh"), Some("xhigh".into()));
        assert_eq!(normalize_effort("invalid"), None);
        assert_eq!(mcp_server_name("Test_Agy"), "aw-test-agy");
        assert_eq!(mcp_server_name("a__b"), "aw-a--b");
        assert_eq!(mcp_server_name("-Foo-"), "aw-foo");
        assert_eq!(mcp_server_name("テスト-agy"), "aw-agy");
        assert_eq!(mcp_server_name("Ünicode"), "aw-nicode");
        assert_eq!(mcp_server_name("***"), "aw-anima");
        assert_eq!(yaml_scalar("true"), "'true'");
        assert_eq!(yaml_scalar("123"), "'123'");
        assert_eq!(yaml_scalar("-m"), "-m");
        assert_eq!(yaml_scalar("a: b"), "'a: b'");
        assert_eq!(yaml_scalar("it's"), "it's");
        assert_eq!(yaml_scalar("it's: x"), "'it''s: x'");
        assert_eq!(yaml_scalar(""), "''");
        assert!(truncate_tool_output(&"x".repeat(500)) == "x".repeat(500));
        assert_eq!(
            truncate_tool_output(&"x".repeat(501)),
            format!("{}...", "x".repeat(500))
        );
    }

    #[test]
    fn build_env_applies_request_process_role_once() {
        let fake = FakeAgy::new(Vec::new());
        let mut req = fake.request();
        req.env
            .push(("ANIMAWORKS_PROCESS_ROLE".to_string(), "anima".to_string()));
        let config = crate::rt::engine::claude_config::load(&req);
        let env = build_env(&req, &config).expect("build env");
        assert_eq!(
            env.iter()
                .filter(|(key, _)| key == "ANIMAWORKS_PROCESS_ROLE")
                .count(),
            1
        );
        assert_eq!(
            env.iter()
                .find(|(key, _)| key == "ANIMAWORKS_PROCESS_ROLE")
                .map(|(_, value)| value.as_str()),
            Some("anima")
        );
    }

    #[tokio::test]
    async fn golden_command_agent_stdin_and_env_match_v1() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-new",
            "Hello world!",
            &["Hello ", "world"],
            false,
        ))]);
        let mut req = fake.request();
        req.anima = "display-name".to_string();
        // The v1 fixture was generated without a runtime session scope, where v1 puts the
        // scratch dir under `scratch/misc`.
        req.session_type = "misc".to_string();
        let root_text = fake.root().to_string_lossy().into_owned();
        req.mcp = McpLaunch {
            command: PathBuf::from(format!("{V1_ROOT}/.venv/bin/python")),
            args: vec!["-m".to_string(), "core.mcp.server".to_string()],
            env: vec![
                (
                    "ANIMAWORKS_ANIMA_DIR".to_string(),
                    fake.anima_dir.display().to_string(),
                ),
                ("ANIMAWORKS_PROJECT_DIR".to_string(), V1_ROOT.to_string()),
                ("PYTHONPATH".to_string(), V1_ROOT.to_string()),
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                (
                    "ANIMAWORKS_SERVER_URL".to_string(),
                    "http://localhost:18500".to_string(),
                ),
            ],
        };
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(captures.len(), 1);
        let capture = &captures[0];
        let uuid = capture
            .agent_name
            .strip_prefix("aw-")
            .expect("agent name prefix");
        let timestamp = prompt_timestamp(&capture.stdin);

        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/rt-engine-agy");
        let expected_agent = fs::read_to_string(fixtures.join("agent.md"))
            .expect("agent golden")
            .replace("{{ROOT}}", &root_text)
            .replace("{{V1_ROOT}}", V1_ROOT)
            .replace("{{UUID}}", uuid);
        assert_eq!(capture.agent_file, expected_agent);
        let expected_stdin = fs::read_to_string(fixtures.join("stdin.txt"))
            .expect("stdin golden")
            .replace("{{TIMESTAMP}}", &timestamp);
        assert_eq!(capture.stdin, expected_stdin);

        let fixture: Value = serde_json::from_str(
            &fs::read_to_string(fixtures.join("command.json")).expect("command golden"),
        )
        .expect("golden json");
        let expected = replace_tokens(
            fixture,
            &[
                ("{{ROOT}}", &root_text),
                ("{{V1_ROOT}}", V1_ROOT),
                ("{{UUID}}", uuid),
            ],
        );
        let selected_env: Map<String, Value> = GOLDEN_ENV_KEYS
            .iter()
            .filter_map(|key| {
                let value = capture.env.get(*key)?;
                if *key != "ANIMAWORKS_BOARD_REPLY_CHANNELS" && value.is_empty() {
                    return None;
                }
                Some(((*key).to_string(), Value::String(value.clone())))
            })
            .collect();
        let agent_path = fake
            .anima_dir
            .join(".agy-workspace")
            .join(".agents")
            .join("agents")
            .join(format!("{}.md", capture.agent_name));
        let actual = json!({
            "argv": capture.argv.clone(),
            "cwd": capture.cwd.clone(),
            "agent_path": agent_path.to_string_lossy(),
            "env": Value::Object(selected_env),
        });
        assert_eq!(actual, expected);
        assert_eq!(
            capture.cwd,
            fake.anima_dir.join(".agy-workspace").display().to_string()
        );
        let agents_dir = fake.anima_dir.join(".agy-workspace/.agents/agents");
        assert!(
            !agents_dir
                .read_dir()
                .expect("agents dir")
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("aw-"))
        );
    }

    #[tokio::test]
    async fn success_streams_text_tools_usage_and_persists_session() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-new",
            "Hello world!",
            &["Hello ", "world"],
            true,
        ))]);
        let req = fake.request();
        let (outcome, events, captures) = fake.run(&req).await;
        assert_eq!(outcome.text, "Hello world!");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.session_id.as_deref(), Some("conv-new"));
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (100, 5));
        assert!(outcome.failure.is_none());
        assert_eq!(captures.len(), 1);

        let text_events: String = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text_events, "Hello world");
        assert!(events.contains(&Event::Session("conv-new".to_string())));
        assert!(events.contains(&Event::ToolUse {
            id: "2".to_string(),
            name: "web_search".to_string(),
            input: json!({"query": "anima"}),
        }));
        assert!(events.contains(&Event::ToolResult {
            id: "2".to_string(),
            name: "web_search".to_string(),
            output: "search-result".to_string(),
            is_error: false,
        }));
        assert_eq!(
            activity_lines_without_ts(&fake.anima_dir),
            vec![
                json!({
                    "type": "tool_use",
                    "content": "{'query': 'anima'}",
                    "tool": "web_search",
                    "meta": {
                        "args": {"query": "anima"},
                        "tool_use_id": "2"
                    }
                }),
                json!({
                    "type": "tool_result",
                    "content": "search-result",
                    "tool": "web_search",
                    "meta": {"tool_use_id": "2", "is_error": false}
                })
            ]
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Usage { .. }))
                .count(),
            1
        );
        assert!(events.contains(&Event::Usage {
            input_tokens: 100,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }));
        let session_file = fake
            .anima_dir
            .join("shortterm/chat/default/agy_session_id.txt");
        assert_eq!(
            fs::read_to_string(session_file).expect("session file"),
            "conv-new\n1"
        );
        assert!(captures[0].stdin.starts_with("{\"event\": \"user\""));
        assert!(captures[0].stdin.contains("\\n\\nhello"));
        assert_eq!(captures[0].argv[0], fake.script.display().to_string());
        assert_eq!(
            captures[0]
                .argv
                .iter()
                .position(|arg| arg == "--model")
                .map(|idx| captures[0].argv[idx + 1].as_str()),
            Some("gemini-4-argon")
        );
        assert!(!captures[0].argv.iter().any(|arg| arg == "--conversation"));
    }

    #[tokio::test]
    async fn auth_error_reports_not_authenticated_and_does_not_persist() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(error_result(
            "authentication required",
            Some("conv-auth"),
        ))]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        let message = t("agy_cli.not_authenticated", &[]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert!(events.contains(&Event::Text(message)));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Usage { .. }))
        );
        assert!(
            !fake
                .anima_dir
                .join("shortterm/chat/default/agy_session_id.txt")
                .exists()
        );
    }

    #[tokio::test]
    async fn failed_fresh_chat_turn_does_not_persist_session() {
        let events_values = vec![
            json!({
                "event": "init",
                "conversation_id": "conv-broken",
                "init": {"model": "gemini-4-argon"},
            }),
            json!({
                "event": "result",
                "result": {
                    "status": "ERROR",
                    "response": "",
                    "error": "failed to construct executor",
                    "conversation_id": "conv-broken",
                },
            }),
        ];
        let fake = FakeAgy::new(vec![AttemptSpec::success(events_values)]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(
            outcome.text,
            "[agy CLI Error: failed to construct executor]"
        );
        assert!(matches!(outcome.failure, Some(Failure::Other(_))));
        assert!(events.contains(&Event::Session("conv-broken".to_string())));
        assert!(
            !fake
                .anima_dir
                .join("shortterm/chat/default/agy_session_id.txt")
                .exists()
        );
    }

    #[tokio::test]
    async fn quota_error_classifies_rate_limited() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(error_result(
            "quota exceeded for this project",
            None,
        ))]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(
            outcome.text,
            "[agy CLI Error: quota exceeded for this project]"
        );
        assert!(matches!(
            outcome.failure,
            Some(Failure::RateLimited { retry_after: None })
        ));
        assert!(events.contains(&Event::Text(
            "[agy CLI Error: quota exceeded for this project]".to_string()
        )));
    }

    #[tokio::test]
    async fn failed_tool_step_records_error() {
        let events_values = vec![
            json!({"event": "init", "init": {"conversation_id": "conv-tool"}}),
            json!({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool",
                    "state": "ACTIVE",
                    "step_index": 2,
                    "tool_name": "run_command",
                    "tool_info": {
                        "name": "run_command",
                        "parameters": {"CommandLine": "false"},
                    },
                },
            }),
            json!({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool",
                    "state": "FAILED",
                    "step_index": 2,
                    "tool_name": "run_command",
                    "tool_info": {
                        "name": "run_command",
                        "parameters": {"CommandLine": "false"},
                        "output": "boom",
                    },
                },
            }),
            json!({
                "event": "result",
                "result": {
                    "status": "SUCCESS",
                    "response": "done",
                    "conversation_id": "conv-tool",
                },
            }),
        ];
        let fake = FakeAgy::new(vec![AttemptSpec::success(events_values)]);
        let mut req = fake.request();
        req.trigger = "heartbeat".to_string();
        req.session_type = "heartbeat".to_string();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(outcome.text, "done");
        assert_eq!(outcome.tool_calls, 1);
        assert!(outcome.failure.is_none());
        assert!(events.contains(&Event::ToolUse {
            id: "2".to_string(),
            name: "run_command".to_string(),
            input: json!({"CommandLine": "false"}),
        }));
        assert!(events.contains(&Event::ToolResult {
            id: "2".to_string(),
            name: "run_command".to_string(),
            output: "boom".to_string(),
            is_error: true,
        }));
        assert!(events.contains(&Event::Text("done".to_string())));
    }

    #[tokio::test]
    async fn nonzero_exit_without_text_reports_detail() {
        let fake = FakeAgy::new(vec![AttemptSpec {
            events: Vec::new(),
            exit_code: 3,
            stderr: "boom\n".to_string(),
            delay: "0".to_string(),
        }]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(outcome.text, "[agy CLI Error: boom]");
        assert!(matches!(outcome.failure, Some(Failure::Other(ref s)) if s == "boom"));
        assert!(events.contains(&Event::Text("[agy CLI Error: boom]".to_string())));
    }

    #[tokio::test]
    async fn idle_timeout_reports_timeout_message() {
        let fake = FakeAgy::new(vec![AttemptSpec {
            events: success_events("conv-slow", "late", &["late"], false),
            exit_code: 0,
            stderr: String::new(),
            delay: "60".to_string(),
        }]);
        let mut req = fake.request();
        // 10 s lets the fake CLI record argv, env and agent files before the timeout on a
        // loaded machine; the 60 s child delay keeps this a timeout rather than a success.
        req.idle_timeout = Duration::from_secs(10);
        let (outcome, events, captures) = fake.run(&req).await;
        let message = t("agy_cli.timeout", &[("timeout", "10")]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Timeout)));
        assert!(events.contains(&Event::Text(message)));
        assert_eq!(captures.len(), 1);
        let agents_dir = fake.anima_dir.join(".agy-workspace/.agents/agents");
        assert!(
            !agents_dir
                .read_dir()
                .expect("agents dir")
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().starts_with("aw-"))
        );
    }

    #[tokio::test]
    async fn resume_reuses_conversation_updates_turn_count() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-resumed",
            "ok",
            &["ok"],
            false,
        ))]);
        let session_path = fake
            .anima_dir
            .join("shortterm/chat/default/agy_session_id.txt");
        fs::create_dir_all(session_path.parent().expect("session parent")).expect("session dir");
        fs::write(&session_path, "conv-old\n2").expect("seed session");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.text, "ok");
        assert_eq!(captures.len(), 1);
        let conversation_pos = captures[0]
            .argv
            .iter()
            .position(|arg| arg == "--conversation")
            .expect("conversation flag");
        assert_eq!(captures[0].argv[conversation_pos + 1], "conv-old");
        assert_eq!(captures[0].argv.last().map(String::as_str), Some("-p="));
        let body = captures[0]
            .agent_file
            .split_once("\n---\n")
            .expect("agent body")
            .1
            .trim();
        assert_eq!(
            body,
            "# AnimaWorks Anima\n\nContinue the existing conversation."
        );
        assert!(
            captures[0]
                .agent_file
                .ends_with("---\n# AnimaWorks Anima\n\nContinue the existing conversation.\n\n")
        );
        assert_eq!(
            fs::read_to_string(&session_path).expect("session"),
            "conv-resumed\n3"
        );
    }

    #[tokio::test]
    async fn resume_failure_retries_once_with_fresh_session() {
        let fake = FakeAgy::new(vec![
            AttemptSpec::success(error_result("conversation not found", Some("conv-old"))),
            AttemptSpec::success(success_events("conv-new", "fresh", &["fresh"], false)),
        ]);
        let session_path = fake
            .anima_dir
            .join("shortterm/chat/default/agy_session_id.txt");
        fs::create_dir_all(session_path.parent().expect("session parent")).expect("session dir");
        fs::write(&session_path, "conv-old\n2").expect("seed session");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, events, captures) = fake.run(&req).await;
        assert_eq!(captures.len(), 2);
        assert!(captures[0].argv.iter().any(|arg| arg == "--conversation"));
        assert_eq!(
            captures[0]
                .argv
                .iter()
                .position(|arg| arg == "--conversation")
                .map(|idx| captures[0].argv[idx + 1].as_str()),
            Some("conv-old")
        );
        assert!(!captures[1].argv.iter().any(|arg| arg == "--conversation"));
        assert_eq!(
            captures[0]
                .agent_file
                .split_once("\n---\n")
                .expect("first body")
                .1
                .trim(),
            "# AnimaWorks Anima\n\nContinue the existing conversation."
        );
        assert_eq!(
            captures[1]
                .agent_file
                .split_once("\n---\n")
                .expect("second body")
                .1
                .trim(),
            "You are Agy."
        );
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.text, "fresh");
        assert!(!events.contains(&Event::Session("conv-old".to_string())));
        assert!(events.contains(&Event::Session("conv-new".to_string())));
        assert_eq!(
            fs::read_to_string(&session_path).expect("session"),
            "conv-new\n1"
        );
    }

    #[tokio::test]
    async fn failed_fresh_chat_clears_the_stored_session() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(error_result(
            "failed fresh",
            None,
        ))]);
        let session_path = fake
            .anima_dir
            .join("shortterm/chat/default/agy_session_id.txt");
        fs::create_dir_all(session_path.parent().expect("session parent")).expect("session dir");
        fs::write(&session_path, "conv-old\n10").expect("seed session");
        let req = fake.request();
        let (outcome, _events, captures) = fake.run(&req).await;
        assert_eq!(captures.len(), 1);
        assert!(!captures[0].argv.iter().any(|arg| arg == "--conversation"));
        assert!(matches!(outcome.failure, Some(Failure::Other(_))));
        assert!(!session_path.exists());
    }

    #[tokio::test]
    async fn a_long_conversation_continues_and_non_chat_does_not_persist() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-old",
            "ok",
            &["ok"],
            false,
        ))]);
        let session_path = fake
            .anima_dir
            .join("shortterm/chat/default/agy_session_id.txt");
        fs::create_dir_all(session_path.parent().expect("session parent")).expect("session dir");
        fs::write(&session_path, "conv-old\n10").expect("seed session");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert!(captures[0].argv.iter().any(|arg| arg == "--conversation"));
        assert_eq!(
            fs::read_to_string(&session_path).expect("session"),
            "conv-old\n11"
        );

        let heartbeat = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-hb",
            "pulse",
            &["pulse"],
            false,
        ))]);
        let mut req = heartbeat.request();
        req.trigger = "heartbeat".to_string();
        req.session_type = "heartbeat".to_string();
        let (outcome, _events, _captures) = heartbeat.run(&req).await;
        assert!(outcome.failure.is_none());
        assert!(
            !heartbeat
                .anima_dir
                .join("shortterm/heartbeat/default/agy_session_id.txt")
                .exists()
        );
    }

    #[test]
    fn deny_lists_and_denied_folders_reach_the_cli() {
        let fake = FakeAgy::new(Vec::new());
        let req = fake.request();
        let workspace = ensure_workspace(&req.anima_dir).expect("workspace");
        write_hooks(&req, &workspace).expect("hooks");
        let hooks: Value = serde_json::from_str(
            &fs::read_to_string(workspace.join(".agents/hooks.json")).expect("hooks"),
        )
        .expect("json");
        let entry = &hooks["animaworks"]["PreToolUse"][0];
        assert_eq!(entry["matcher"], "run_command");
        let command = entry["hooks"][0]["command"].as_str().expect("command");
        assert!(command.contains(" codex-hook --anima-dir "), "{command}");

        let args = vec!["-p=".to_string()];
        let (program, plain) = confine(&req, Path::new("/bin/agy"), args.clone()).expect("plain");
        assert_eq!((program, plain), (PathBuf::from("/bin/agy"), args));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_denied_folder_is_unreadable_for_the_whole_cli() {
        let fake = FakeAgy::new(Vec::new());
        let req = fake.request();
        let root = req.data_dir.canonicalize().expect("root");
        let denied = root.join("private");
        fs::create_dir_all(&denied).expect("denied");
        fs::write(denied.join("f"), "SYNTHETIC").expect("file");
        fs::write(root.join("open"), "OPEN").expect("open");
        fs::write(
            req.anima_dir.join("permissions.json"),
            json!({"file_roots_denied": [denied]}).to_string(),
        )
        .expect("permissions");
        let files = [denied.join("f"), root.join("open")].map(|p| p.display().to_string());
        let (program, args) =
            confine(&req, Path::new("/bin/cat"), files.to_vec()).expect("confined");
        let out = std::process::Command::new(program)
            .args(args)
            .output()
            .expect("run");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "OPEN");
    }

    #[tokio::test]
    async fn effort_suffix_and_gemini_env_follow_v1() {
        let fake = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-new",
            "Hello world!",
            &["Hello ", "world"],
            false,
        ))]);
        fs::write(
            fake.data_dir.join("config.json"),
            json!({
                "credentials": {
                    "gemini": {
                        "api_key": "test-key",
                        "keys": {"agy_effort": "high"},
                    },
                },
            })
            .to_string(),
        )
        .expect("config");
        let mut req = fake.request();
        req.thinking_effort = Some("low".to_string());
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(captures.len(), 1);
        let effort_pos = captures[0]
            .argv
            .iter()
            .position(|arg| arg == "--effort")
            .expect("effort flag");
        assert_eq!(captures[0].argv[effort_pos + 1], "high");
        assert_eq!(
            captures[0].env.get("GEMINI_API_KEY").map(String::as_str),
            Some("test-key")
        );

        let suffix = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-new",
            "Hello world!",
            &["Hello ", "world"],
            false,
        ))]);
        fs::write(
            suffix.data_dir.join("config.json"),
            json!({
                "credentials": {
                    "gemini": {"keys": {"agy_effort": "max"}},
                },
            })
            .to_string(),
        )
        .expect("config");
        let mut req = suffix.request();
        req.model = "agy/gemini-4-argon-low".to_string();
        let (outcome, _events, captures) = suffix.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(captures.len(), 1);
        assert!(!captures[0].argv.iter().any(|arg| arg == "--effort"));
        assert_eq!(
            captures[0]
                .argv
                .iter()
                .position(|arg| arg == "--model")
                .map(|idx| captures[0].argv[idx + 1].as_str()),
            Some("gemini-4-argon-low")
        );

        let google = FakeAgy::new(vec![AttemptSpec::success(success_events(
            "conv-new",
            "Hello world!",
            &["Hello ", "world"],
            false,
        ))]);
        let mut req = google.request();
        req.credential = Some("google".to_string());
        req.env
            .push(("GOOGLE_API_KEY".to_string(), "g-test".to_string()));
        let (outcome, _events, captures) = google.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(
            captures[0].env.get("GEMINI_API_KEY").map(String::as_str),
            Some("g-test")
        );
    }

    #[tokio::test]
    async fn missing_binary_reports_not_installed() {
        let fake = FakeAgy::new(Vec::new());
        let empty_bin = fake.root().join("empty-bin");
        fs::create_dir_all(&empty_bin).expect("empty bin");
        let missing = fake.root().join("missing-agy").display().to_string();
        let mut req = fake.request();
        req.env
            .retain(|(key, _)| key != "AGY_PATH" && key != "ANIMAWORKS_AGY_PATH");
        req.env.push(("AGY_PATH".to_string(), missing.clone()));
        req.env.push(("ANIMAWORKS_AGY_PATH".to_string(), missing));
        req.env.retain(|(key, _)| key != "PATH");
        req.env
            .push(("PATH".to_string(), empty_bin.display().to_string()));
        let (outcome, events, captures) = fake.run(&req).await;
        let message = t("agy_cli.not_installed", &[]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert_eq!(events, vec![Event::Text(message)]);
        assert!(captures.is_empty());
    }
}
