//! Grok CLI engine (Mode X, ACP over stdio), port of v1
//! `core/execution/engines/grok/executor.py` and `core/platform/grok.py`.

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::claude_config::{self, ClaudeConfig};
use super::claude_failure::{Reason, classify_message, failure_from_message};
use super::claude_policy;
use super::codex_env;
use super::run_env;
use super::tool_evidence::{ToolEvidence, tool_input_map};
use super::{Event, EventSink, Failure, RunOutcome, RunRequest};
use crate::policy;
use crate::rt::assets::t;
use crate::rt::board::activity::py_dumps_spaced;
use crate::rt::prompt::session::{is_resumable_trigger, resolve_runtime_session_type};

const MAX_SUMMARY_CHARS: usize = 500;
const REAL_ERROR_LOG_BYTES: u64 = 256 * 1024;
const REAL_ERROR_CLOCK_SKEW_SECONDS: f64 = 5.0;
const STDERR_LIMIT_BYTES: u64 = 1024 * 1024;
const AUTH_ERROR_WORDS: &[&str] = &[
    "auth",
    "login",
    "unauthorized",
    "unauthenticated",
    "authentication",
    "credential",
];
const REAL_ERROR_MESSAGES: &[&str] = &["shell.turn.inference_failed", "turn.terminal_failure"];

pub async fn run(req: &RunRequest, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    if is_interrupted(&req.interrupt) {
        let text = "[Session interrupted by user]".to_string();
        sink.event(Event::Text(text.clone()));
        return Ok(RunOutcome {
            text,
            session_id: None,
            failure: None,
            stop_kind: Some("interrupted".to_string()),
            ..RunOutcome::default()
        });
    }

    let Some(binary) = find_grok_binary(req) else {
        let message = t("grok_cli.not_installed", &[]);
        sink.event(Event::Text(message.clone()));
        return Ok(RunOutcome {
            text: message,
            failure: Some(Failure::Unavailable),
            stop_kind: Some("normal".to_string()),
            ..RunOutcome::default()
        });
    };

    let workspace_dir = ensure_workspace(&req.anima_dir)?;
    let resumable = is_resumable_trigger(&req.trigger);
    let session_type = if req.session_type.is_empty() {
        resolve_runtime_session_type(&req.trigger).to_string()
    } else {
        req.session_type.clone()
    };
    let path = session_path(req, &session_type);
    let decision = session_decision(req, resumable, &path)?;

    let resumed = decision.session_id.is_some();
    let mut rotated_during_run = false;
    let mut attempt = run_attempt(
        req,
        sink,
        &binary,
        &workspace_dir,
        decision.session_id.as_deref(),
    )
    .await?;
    if attempt.resume_failed && !attempt.state.interrupted && resumed {
        clear_session(&path)?;
        rotated_during_run = true;
        attempt = run_attempt(req, sink, &binary, &workspace_dir, None).await?;
    }

    let state = attempt.state;
    let session_id = if state.session_id.is_empty() {
        None
    } else {
        Some(state.session_id.clone())
    };
    let completed = state.completed && session_id.is_some();
    let new_turn = if rotated_during_run || !resumed {
        1
    } else {
        decision.turn_count.saturating_add(1)
    };
    if completed && decision.resumable {
        save_session_if_needed(decision.resumable, &path, session_id.as_deref(), new_turn)?;
    }

    let timeout_secs = req.idle_timeout.as_secs().to_string();
    let mut text = state.full_text.clone();
    let mut failure = None;
    let stop_kind = if state.interrupted {
        if text.is_empty() {
            text = "[Session interrupted by user]".to_string();
            sink.event(Event::Text(text.clone()));
        }
        Some("interrupted".to_string())
    } else if state.failed || !state.error_text.is_empty() {
        let error_text = if state.error_text.is_empty() {
            translated_error(&state.raw_detail, false, &timeout_secs)
        } else {
            state.error_text.clone()
        };
        let detail = if !state.raw_detail.trim().is_empty() {
            state.raw_detail.as_str()
        } else {
            error_text.as_str()
        };
        failure = Some(classify_failure(
            state.not_installed,
            state.auth_failed,
            state.timed_out,
            detail,
            &error_text,
        ));
        if text.is_empty() {
            text = error_text.clone();
            sink.event(Event::Text(error_text));
        } else {
            let delta = format!("\n\n{error_text}");
            text.push_str(&delta);
            sink.event(Event::Text(delta));
        }
        Some("normal".to_string())
    } else {
        Some("normal".to_string())
    };

    Ok(RunOutcome {
        text,
        tool_calls: state.tool_calls,
        session_id,
        input_tokens: state.input_tokens,
        output_tokens: state.output_tokens,
        failure,
        failure_text: None,
        stop_kind,
        num_turns: new_turn as i64,
        truncated: false,
        session_rotation_pending: false,
        stream_disconnect_cause: None,
        stream_disconnect_reason: None,
    })
}

fn is_interrupted(flag: &Option<Arc<AtomicBool>>) -> bool {
    flag.as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn ensure_workspace(anima_dir: &Path) -> Result<PathBuf> {
    let workspace_dir = anima_dir.join(".grok-workspace");
    fs::create_dir_all(&workspace_dir)
        .with_context(|| format!("create grok workspace {}", workspace_dir.display()))?;
    Ok(workspace_dir)
}

struct SessionDecision {
    session_id: Option<String>,
    turn_count: u32,
    resumable: bool,
}

struct SessionRecord {
    session_id: String,
    turn_count: u32,
}

fn session_decision(req: &RunRequest, resumable: bool, path: &Path) -> Result<SessionDecision> {
    if !resumable {
        return Ok(SessionDecision {
            session_id: None,
            turn_count: 0,
            resumable: false,
        });
    }
    let Some(record) = read_session(path) else {
        return Ok(SessionDecision {
            session_id: None,
            turn_count: 0,
            resumable: true,
        });
    };
    if !req.resume {
        clear_session(path)?;
        return Ok(SessionDecision {
            session_id: None,
            turn_count: 0,
            resumable: true,
        });
    }
    Ok(SessionDecision {
        session_id: Some(record.session_id),
        turn_count: record.turn_count,
        resumable: true,
    })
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
        .join("grok_session_id.txt")
}

fn read_session(path: &Path) -> Option<SessionRecord> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut lines = trimmed.lines();
    let session_id = lines.next().unwrap_or("").trim();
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
        Err(err) => Err(err).with_context(|| format!("clear grok session {}", path.display())),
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
            .with_context(|| format!("create grok session dir {}", parent.display()))?;
    }
    fs::write(path, format!("{session_id}\n{turn_count}"))
        .with_context(|| format!("write grok session {}", path.display()))?;
    Ok(())
}

fn find_grok_binary(req: &RunRequest) -> Option<PathBuf> {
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
    for key in ["ANIMAWORKS_GROK_PATH", "GROK_PATH"] {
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
        let candidate = dir.join("grok");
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
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn strip_grok_model(model: &str) -> &str {
    model.strip_prefix("grok/").unwrap_or(model)
}

/// v1 `_run_acp` env (`executor.py:587-597`): `_cli_env()` plus the Grok sandbox switch and
/// `GROK_CLAUDE_SKILLS_ENABLED=false`.
fn build_env(req: &RunRequest, sandbox_enabled: bool) -> Result<Vec<(String, String)>> {
    let mut env = run_env::cli_engine_env(req)?;
    if sandbox_enabled {
        env.insert("GROK_SANDBOX".to_string(), "animaworks".to_string());
    } else {
        env.remove("GROK_SANDBOX");
    }
    env.insert(
        "GROK_CLAUDE_SKILLS_ENABLED".to_string(),
        "false".to_string(),
    );
    // Hooks of the workspace, which only we write, run without the interactive trust prompt.
    env.insert("GROK_FOLDER_TRUST".to_string(), "0".to_string());
    Ok(env.into_iter().collect())
}

/// The operator's deny lists as a Grok hook; a failing check refuses the command.
fn write_hooks(req: &RunRequest, workspace_dir: &Path) -> Result<()> {
    let hooks_dir = workspace_dir.join(".grok").join("hooks");
    fs::create_dir_all(&hooks_dir)
        .with_context(|| format!("create grok hooks dir {}", hooks_dir.display()))?;
    let command = crate::command_policy::hook_command_line(&req.anima_dir, &req.data_dir)?;
    let hooks = json!({"hooks": {"PreToolUse": [{
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": command, "timeout": 30, "failClosed": true}],
    }]}});
    let path = hooks_dir.join("animaworks.json");
    crate::rt::state::atomic_write_json(&path, &hooks)
        .with_context(|| format!("write grok hooks {}", path.display()))
}

fn write_sandbox_config(
    req: &RunRequest,
    config: &ClaudeConfig,
    workspace_dir: &Path,
) -> Result<bool> {
    if config.extra_keys.get("grok_sandbox").map(String::as_str) == Some("off") {
        return Ok(false);
    }
    let task_cwd = if req.cwd.as_os_str().is_empty()
        || policy::resolve(&req.cwd) == policy::resolve(&req.anima_dir)
    {
        None
    } else {
        Some(req.cwd.as_path())
    };
    let permissions = claude_policy::resolve_mode_s_permissions(&req.anima_dir)?;
    let write_roots =
        claude_policy::effective_write_roots(&req.anima_dir, &permissions.file_roots, task_cwd)?;
    let denied_roots =
        claude_policy::resolve_denied_roots(&req.anima_dir, &permissions.file_roots_denied);
    if denied_roots.is_empty() && permissions.file_roots.iter().any(|root| root == "/") {
        return Ok(false);
    }

    let mut read_write: Vec<PathBuf> = vec![policy::resolve(&req.anima_dir)];
    for root in write_roots {
        push_unique(&mut read_write, root);
    }
    if let Some(cache_root) = claude_policy::shared_tool_cache_write_root(&req.anima_dir) {
        push_unique(&mut read_write, cache_root);
    }
    let deny = denied_roots;

    let grok_dir = workspace_dir.join(".grok");
    fs::create_dir_all(&grok_dir)
        .with_context(|| format!("create grok config dir {}", grok_dir.display()))?;
    let content = format!(
        "[profiles.animaworks]\nextends = \"workspace\"\nread_write = {}\ndeny = {}\n",
        toml_path_array(&read_write)?,
        toml_path_array(&deny)?
    );
    fs::write(grok_dir.join("sandbox.toml"), content)
        .with_context(|| format!("write grok sandbox config {}", grok_dir.display()))?;
    Ok(true)
}

fn push_unique(values: &mut Vec<PathBuf>, value: PathBuf) {
    if !values.contains(&value) {
        values.push(value);
    }
}

fn toml_path_array(paths: &[PathBuf]) -> Result<String> {
    let mut encoded = Vec::with_capacity(paths.len());
    for path in paths {
        let text = path.to_string_lossy().into_owned();
        encoded.push(serde_json::to_string(&text)?);
    }
    Ok(format!("[{}]", encoded.join(", ")))
}

#[derive(Debug, Default)]
struct RunState {
    session_id: String,
    input_tokens: u64,
    output_tokens: u64,
    tool_calls: usize,
    full_text: String,
    stderr: String,
    error_text: String,
    raw_detail: String,
    failed: bool,
    resume_failed: bool,
    interrupted: bool,
    completed: bool,
    timed_out: bool,
    not_installed: bool,
    auth_failed: bool,
}

struct Attempt {
    state: RunState,
    resume_failed: bool,
}

/// Grok keeps its own default unless an effort is set for this model.
fn own_effort(req: &RunRequest) -> Option<String> {
    let efforts = crate::rt::config::load_model_config_in(&req.data_dir, &req.anima_dir)
        .map(|config| config.model_thinking_efforts)
        .unwrap_or_default();
    crate::rt::config::configured_model_effort(&req.data_dir, &efforts, &req.model)
}

async fn run_attempt(
    req: &RunRequest,
    sink: &mut dyn EventSink,
    binary: &Path,
    workspace_dir: &Path,
    resume_id: Option<&str>,
) -> Result<Attempt> {
    let state = RunState::default();
    let started_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let config = claude_config::load(req);
    let sandbox_enabled = write_sandbox_config(req, &config, workspace_dir)?;
    write_hooks(req, workspace_dir)?;
    let env = build_env(req, sandbox_enabled)?;
    let mut argv = vec![
        "agent".to_string(),
        "--always-approve".to_string(),
        "--no-leader".to_string(),
        "-m".to_string(),
        strip_grok_model(&req.model).to_string(),
    ];
    if let Some(effort) = own_effort(req) {
        argv.extend(["--reasoning-effort".to_string(), effort]);
    }
    argv.push("stdio".to_string());

    let spawn_result = spawn_grok(binary, &argv, workspace_dir, &env, sandbox_enabled).await;
    let mut proc = match spawn_result {
        Ok(proc) => proc,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let message = t("grok_cli.not_installed", &[]);
            return Ok(Attempt {
                state: RunState {
                    failed: true,
                    not_installed: true,
                    error_text: message,
                    ..state
                },
                resume_failed: false,
            });
        }
        Err(err) => {
            let detail = err.to_string();
            return Ok(Attempt {
                state: RunState {
                    failed: true,
                    error_text: translated_error(
                        &detail,
                        false,
                        &req.idle_timeout.as_secs().to_string(),
                    ),
                    raw_detail: detail,
                    ..state
                },
                resume_failed: false,
            });
        }
    };

    let mut state = state;
    let timeout_secs = req.idle_timeout.as_secs().to_string();
    let drive_result = drive_acp(&mut proc, req, sink, &mut state, resume_id).await;

    match drive_result {
        Ok(()) => {}
        Err(DriveError::TimedOut) => {
            state.failed = true;
            state.timed_out = true;
            state.resume_failed = resume_id.is_some();
            state.error_text = translated_error("", true, &timeout_secs);
        }
        Err(DriveError::Protocol(detail)) => {
            state.failed = true;
            state.resume_failed = resume_id.is_some() && !is_auth_error(&detail);
            state.error_text = translated_error(&detail, false, &timeout_secs);
            state.raw_detail = detail;
        }
        Err(DriveError::Other(detail)) => {
            state.failed = true;
            state.resume_failed = resume_id.is_some() && !is_auth_error(&detail);
            state.error_text = translated_error(&detail, false, &timeout_secs);
            state.raw_detail = detail;
        }
        Err(DriveError::Interrupted) => {
            state.interrupted = true;
        }
    }

    let force = state.failed || state.interrupted || state.timed_out;
    let (exit_code, stderr) = proc.shutdown(force).await;
    state.stderr = stderr;

    if !state.stderr.is_empty() && state.failed && is_auth_error(&state.stderr) {
        state.error_text = t("grok_cli.not_authenticated", &[]);
        state.raw_detail = state.stderr.trim().to_string();
        state.auth_failed = true;
        state.resume_failed = false;
        state.timed_out = false;
        state.not_installed = false;
    } else if !state.stderr.is_empty()
        && state.failed
        && state.error_text.contains("unexpected EOF")
    {
        let tail = last_chars(state.stderr.trim(), 500);
        let combined = format!("{}: {tail}", state.error_text);
        state.error_text = translated_error(&combined, false, &timeout_secs);
        state.raw_detail = if state.raw_detail.trim().is_empty() {
            tail.to_string()
        } else {
            format!("{}: {tail}", state.raw_detail)
        };
    }

    if let Some(code) = exit_code
        && code != 0
        && !state.completed
        && !state.interrupted
    {
        state.failed = true;
        if state.error_text.is_empty() {
            let stderr_chars: String = state.stderr.chars().take(500).collect();
            let detail = if stderr_chars.is_empty() {
                format!("exit {code}")
            } else {
                stderr_chars
            };
            let raw = format!("exit {code}: {detail}");
            state.raw_detail = raw.clone();
            state.error_text = translated_error(&raw, false, &timeout_secs);
        }
    }

    if state.failed
        && proc.pid > 0
        && let Some(ctx) = resolve_real_error(req, proc.pid, &state.session_id, started_epoch)
        && let Some(message) = ctx.get("message").filter(|value| py_truthy(value))
    {
        let message = py_str(message);
        state.raw_detail = message.clone();
        state.error_text = translated_error(&message, false, &timeout_secs);
        state.timed_out = false;
        state.not_installed = false;
        state.auth_failed = is_auth_error(&message);
    }

    Ok(Attempt {
        resume_failed: state.resume_failed,
        state,
    })
}

fn last_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_string();
    }
    text.chars().skip(count - limit).collect()
}

#[derive(Debug)]
enum DriveError {
    Interrupted,
    TimedOut,
    Protocol(String),
    Other(String),
}

#[derive(Debug)]
enum LineOutcome {
    Line(String),
    Eof,
    TimedOut,
    Interrupted,
    Io(String),
}

async fn drive_acp(
    proc: &mut AcpProcess,
    req: &RunRequest,
    sink: &mut dyn EventSink,
    state: &mut RunState,
    resume_id: Option<&str>,
) -> std::result::Result<(), DriveError> {
    let mut next_id: i64 = 1;
    let deadline = req.deadline;
    let idle_timeout = req.idle_timeout;

    send_request(
        proc,
        next_id,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false
            }
        }),
    )
    .await
    .map_err(DriveError::Other)?;
    let Some(_) = read_response_handled(
        proc,
        req,
        state,
        next_id,
        "initialize",
        idle_timeout,
        deadline,
    )
    .await?
    else {
        return Ok(());
    };
    next_id += 1;

    let cwd = policy::resolve(&proc.workspace_dir)
        .to_string_lossy()
        .into_owned();
    let mut session_params = Map::new();
    let method = if let Some(resume_id) = resume_id {
        session_params.insert(
            "sessionId".to_string(),
            Value::String(resume_id.to_string()),
        );
        session_params.insert("cwd".to_string(), Value::String(cwd));
        session_params.insert("mcpServers".to_string(), mcp_servers(req));
        "session/load"
    } else {
        session_params.insert("cwd".to_string(), Value::String(cwd));
        session_params.insert("mcpServers".to_string(), mcp_servers(req));
        session_params.insert(
            "_meta".to_string(),
            json!({"systemPromptOverride": req.system_prompt}),
        );
        "session/new"
    };
    send_request(proc, next_id, method, Value::Object(session_params))
        .await
        .map_err(DriveError::Other)?;
    let Some(session_result) =
        read_response_handled(proc, req, state, next_id, method, idle_timeout, deadline).await?
    else {
        return Ok(());
    };
    let session_id = session_id_from_result(&session_result, resume_id);
    if session_id.is_empty() {
        return Err(DriveError::Protocol(format!(
            "{method}: response did not contain sessionId"
        )));
    }
    if state.session_id != session_id {
        state.session_id = session_id.clone();
        sink.event(Event::Session(session_id));
    }
    next_id += 1;

    let prompt_request_id = next_id;
    send_request(
        proc,
        prompt_request_id,
        "session/prompt",
        json!({
            "sessionId": state.session_id,
            "prompt": [{"type": "text", "text": req.user_prompt}]
        }),
    )
    .await
    .map_err(DriveError::Other)?;
    next_id += 1;

    let mut pending_tools: HashMap<String, Value> = HashMap::new();
    let mut pending_inputs: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut evidence = ToolEvidence::new(Some(req.anima_dir.clone())).for_run(req);
    loop {
        let line = match proc
            .read_line_controlled(idle_timeout, deadline, &req.interrupt)
            .await
        {
            LineOutcome::Line(line) => line,
            LineOutcome::Eof => {
                return Err(DriveError::Protocol(
                    "session/prompt: unexpected EOF".to_string(),
                ));
            }
            LineOutcome::TimedOut => return Err(DriveError::TimedOut),
            LineOutcome::Interrupted => {
                state.interrupted = true;
                proc.cancel_session(&state.session_id, next_id, &req.interrupt)
                    .await;
                return Ok(());
            }
            LineOutcome::Io(err) => return Err(DriveError::Other(err)),
        };
        let Some(message) = parse_ndjson_event(&line) else {
            continue;
        };
        if message.get("id").is_some() && message.get("method").is_some() {
            proc.answer_server_request(&message)
                .await
                .map_err(|err| DriveError::Other(err.to_string()))?;
            continue;
        }
        if message.get("id") == Some(&Value::Number(prompt_request_id.into())) {
            if let Some(error) = message.get("error") {
                let detail = acp_error_detail(error);
                return Err(DriveError::Protocol(format!("session/prompt: {detail}")));
            }
            let result = message
                .get("result")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            update_usage_from_result(&result, state);
            if let Some(meta) = result.get("_meta").and_then(Value::as_object)
                && let Some(sid) = meta.get("sessionId").filter(|value| py_truthy(value))
            {
                let new_session_id = py_str(sid);
                if !new_session_id.is_empty() && new_session_id != state.session_id {
                    state.session_id = new_session_id.clone();
                    sink.event(Event::Session(new_session_id));
                }
            }
            if state.input_tokens > 0 || state.output_tokens > 0 {
                sink.event(Event::Usage {
                    input_tokens: state.input_tokens,
                    output_tokens: state.output_tokens,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                });
            }
            state.completed = true;
            return Ok(());
        }
        let Some(update) = message.get("params").and_then(Value::as_object) else {
            continue;
        };
        if message.get("method").and_then(Value::as_str) != Some("session/update") {
            continue;
        }
        let Some(kind) = update.get("update").and_then(Value::as_object) else {
            continue;
        };
        match kind
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "agent_message_chunk" => {
                let Some(content) = kind.get("content").and_then(Value::as_object) else {
                    continue;
                };
                let Some(text) = content.get("text").filter(|value| py_truthy(value)) else {
                    continue;
                };
                let text = py_str(text);
                state.full_text.push_str(&text);
                sink.event(Event::Text(text));
            }
            "agent_thought_chunk" => {
                let text = kind
                    .get("content")
                    .and_then(Value::as_object)
                    .and_then(|content| content.get("text"))
                    .filter(|value| py_truthy(value))
                    .map(py_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    sink.event(Event::ThinkingDelta(text));
                }
            }
            "usage_update" => {}
            "tool_call" => {
                let tool_id = py_str_truthy_or_empty(kind.get("toolCallId"));
                pending_tools.insert(tool_id.clone(), Value::Object(kind.clone()));
                let raw_input = kind.get("rawInput").unwrap_or(&Value::Null);
                // v1 grok emits `tool_detail` (summarised rawInput) on tool_start,
                // which cli_stream stores as `{"input": <detail>}` (or `{}`).
                let evidence_input = tool_input_map(&Value::String(summarize(raw_input)));
                pending_inputs.insert(tool_id.clone(), evidence_input);
                let name = tool_name(&Value::Object(kind.clone()));
                let input = kind
                    .get("rawInput")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                sink.event(Event::ToolUse {
                    id: tool_id,
                    name,
                    input,
                });
            }
            "tool_call_update" => {
                let status = kind.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "completed" && status != "failed" {
                    continue;
                }
                let tool_id = py_str_truthy_or_empty(kind.get("toolCallId"));
                let start = pending_tools
                    .remove(&tool_id)
                    .unwrap_or_else(|| json!({"toolCallId": tool_id}));
                let update_value = Value::Object(kind.clone());
                let record_name = tool_record_name(&update_value, &start);
                let record_id = tool_record_id(&update_value, &start);
                let raw_output = kind
                    .get("rawOutput")
                    .filter(|value| !is_none_or_empty_string(value))
                    .or_else(|| kind.get("content"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let output = summarize(&raw_output);
                let is_error = status == "failed";
                let evidence_input = pending_inputs
                    .remove(&record_id)
                    .or_else(|| pending_inputs.remove(&tool_id))
                    .unwrap_or_default();
                evidence.record_tool_call(
                    &record_name,
                    &evidence_input,
                    &record_id,
                    &output,
                    is_error,
                    None,
                );
                state.tool_calls += 1;
                sink.event(Event::ToolResult {
                    id: record_id,
                    name: record_name,
                    output,
                    is_error,
                });
            }
            _ => {}
        }
    }
}

async fn read_response_handled(
    proc: &mut AcpProcess,
    req: &RunRequest,
    state: &mut RunState,
    request_id: i64,
    method: &str,
    idle_timeout: Duration,
    deadline: Option<Instant>,
) -> std::result::Result<Option<Value>, DriveError> {
    match read_response(
        proc,
        request_id,
        method,
        idle_timeout,
        deadline,
        &req.interrupt,
    )
    .await
    {
        Ok(value) => Ok(Some(value)),
        Err(DriveError::Interrupted) => {
            state.interrupted = true;
            proc.cancel_session(&state.session_id, request_id, &req.interrupt)
                .await;
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

async fn read_response(
    proc: &mut AcpProcess,
    request_id: i64,
    method: &str,
    idle_timeout: Duration,
    deadline: Option<Instant>,
    interrupt: &Option<Arc<AtomicBool>>,
) -> std::result::Result<Value, DriveError> {
    loop {
        if is_interrupted(interrupt) {
            return Err(DriveError::Interrupted);
        }
        let line = match proc
            .read_line_controlled(idle_timeout, deadline, interrupt)
            .await
        {
            LineOutcome::Line(line) => line,
            LineOutcome::Eof => {
                return Err(DriveError::Protocol(format!("{method}: unexpected EOF")));
            }
            LineOutcome::TimedOut => return Err(DriveError::TimedOut),
            LineOutcome::Interrupted => return Err(DriveError::Interrupted),
            LineOutcome::Io(err) => return Err(DriveError::Other(err)),
        };
        let Some(message) = parse_ndjson_event(&line) else {
            continue;
        };
        if message.get("id").is_some() && message.get("method").is_some() {
            proc.answer_server_request(&message)
                .await
                .map_err(|err| DriveError::Other(err.to_string()))?;
            continue;
        }
        if message.get("id") != Some(&Value::Number(request_id.into())) {
            continue;
        }
        if let Some(error) = message.get("error") {
            let detail = acp_error_detail(error);
            return Err(DriveError::Protocol(format!("{method}: {detail}")));
        }
        let result = message
            .get("result")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        return Ok(result);
    }
}

fn session_id_from_result(result: &Value, resume_id: Option<&str>) -> String {
    if let Some(sid) = result.get("sessionId").filter(|value| py_truthy(value)) {
        return py_str(sid);
    }
    resume_id.unwrap_or("").to_string()
}

fn acp_error_detail(error: &Value) -> String {
    match error {
        Value::Object(map) => map
            .get("message")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .or_else(|| py_dumps_spaced(error).ok())
            .unwrap_or_else(|| py_str(error)),
        other => py_str(other),
    }
}

fn parse_ndjson_event(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    value.is_object().then_some(value)
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(value) => value.clone(),
        Value::Number(number) => number.to_string(),
        Value::Array(_) | Value::Object(_) => {
            py_dumps_spaced(value).unwrap_or_else(|_| value.to_string())
        }
    }
}

fn py_str_truthy_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if py_truthy(value) => py_str(value),
        _ => String::new(),
    }
}

fn is_none_or_empty_string(value: &Value) -> bool {
    value.is_null() || matches!(value, Value::String(text) if text.is_empty())
}

fn summarize(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) if text.is_empty() => String::new(),
        Value::Array(items) if items.is_empty() => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::String(text) => {
            let count = text.chars().count();
            if count > MAX_SUMMARY_CHARS {
                format!(
                    "{}...",
                    text.chars().take(MAX_SUMMARY_CHARS).collect::<String>()
                )
            } else {
                text.clone()
            }
        }
        other => {
            let text = py_dumps_spaced(other).unwrap_or_else(|_| other.to_string());
            let count = text.chars().count();
            if count > MAX_SUMMARY_CHARS {
                format!(
                    "{}...",
                    text.chars().take(MAX_SUMMARY_CHARS).collect::<String>()
                )
            } else {
                text
            }
        }
    }
}

fn tool_name(update: &Value) -> String {
    let meta_name = update
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("x.ai/tool"))
        .and_then(Value::as_object)
        .and_then(|tool| tool.get("name"))
        .filter(|value| py_truthy(value));
    let raw = meta_name
        .or_else(|| update.get("title").filter(|value| py_truthy(value)))
        .or_else(|| update.get("toolName").filter(|value| py_truthy(value)));
    let raw = raw.map(py_str).unwrap_or_else(|| "unknown".to_string());
    strip_tool_prefix(&raw).to_string()
}

fn strip_tool_prefix(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("mcp__aw__") {
        rest
    } else if let Some(rest) = name.strip_prefix("mcp_aw_") {
        rest
    } else {
        name
    }
}

fn tool_record_name(update: &Value, start: &Value) -> String {
    let name = tool_name(update);
    if name == "unknown" {
        tool_name(start)
    } else {
        name
    }
}

fn tool_record_id(update: &Value, start: &Value) -> String {
    let update_id = update.get("toolCallId").filter(|value| py_truthy(value));
    update_id
        .or_else(|| start.get("toolCallId").filter(|value| py_truthy(value)))
        .map(py_str)
        .unwrap_or_default()
}

fn py_int_or_zero(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Bool(value)) => i64::from(*value),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn update_usage_from_result(result: &Value, state: &mut RunState) {
    let empty = Map::new();
    let meta = result
        .get("_meta")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let usage = meta.get("usage").and_then(Value::as_object).unwrap_or(meta);
    let input = py_int_or_zero(usage.get("inputTokens")).max(0) as u64;
    let output = py_int_or_zero(usage.get("outputTokens")).max(0) as u64;
    state.input_tokens = input;
    state.output_tokens = output;
}

fn is_auth_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    AUTH_ERROR_WORDS.iter().any(|needle| lower.contains(needle))
}

fn translated_error(detail: &str, timed_out: bool, timeout_secs: &str) -> String {
    if timed_out {
        return t("grok_cli.timeout", &[("timeout", timeout_secs)]);
    }
    if is_auth_error(detail) {
        return t("grok_cli.not_authenticated", &[]);
    }
    format!("[Grok CLI Error: {detail}]")
}

fn classify_failure(
    not_installed: bool,
    auth_failed: bool,
    timed_out: bool,
    detail: &str,
    error_text: &str,
) -> Failure {
    if not_installed {
        return Failure::Unavailable;
    }
    if auth_failed || is_auth_error(detail) || is_auth_error(error_text) {
        return Failure::Unavailable;
    }
    if timed_out {
        return Failure::Timeout;
    }
    let source = if detail.trim().is_empty() {
        error_text.trim()
    } else {
        detail.trim()
    };
    let (reason, _) = classify_message(source);
    if reason != Reason::Unknown {
        return failure_from_message(source);
    }
    let lower = source.to_ascii_lowercase();
    let quota = ["quota", "rate limit", "resource_exhausted", "429", "credit"]
        .iter()
        .any(|needle| lower.contains(needle));
    if quota {
        if lower.contains("credit") {
            return Failure::Unavailable;
        }
        return Failure::RateLimited { retry_after: None };
    }
    Failure::Other(source.to_string())
}

fn resolve_real_error(
    req: &RunRequest,
    pid: u32,
    session_id: &str,
    since_ts: f64,
) -> Option<Value> {
    let path = PathBuf::from(codex_env::effective_home(req))
        .join(".grok")
        .join("logs")
        .join("unified.jsonl");
    let mut file = fs::File::open(&path).ok()?;
    let size = file.metadata().ok()?.len();
    let start = size.saturating_sub(REAL_ERROR_LOG_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(REAL_ERROR_LOG_BYTES)
        .read_to_end(&mut tail)
        .ok()?;
    let mut content: &[u8] = &tail;
    if start > 0 {
        let newline = content.iter().position(|&byte| byte == b'\n')?;
        content = &content[newline + 1..];
    }
    let text = String::from_utf8_lossy(content);
    let threshold = since_ts - REAL_ERROR_CLOCK_SKEW_SECONDS;
    let mut newest: Option<(f64, Value)> = None;
    for raw_line in text.lines() {
        let Some(entry) = serde_json::from_str::<Value>(raw_line)
            .ok()
            .and_then(|value| value.as_object().cloned())
        else {
            continue;
        };
        let msg_name = entry.get("msg").and_then(Value::as_str).unwrap_or("");
        if !REAL_ERROR_MESSAGES.contains(&msg_name) {
            continue;
        }
        let pid_matches = entry
            .get("pid")
            .is_some_and(|value| number_eq_u32(value, pid));
        let sid_matches =
            !session_id.is_empty() && entry.get("sid").and_then(Value::as_str) == Some(session_id);
        if !(pid_matches || sid_matches) {
            continue;
        }
        let Some(raw_ts) = entry.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let Some(timestamp) = parse_iso_timestamp(raw_ts) else {
            continue;
        };
        if timestamp < threshold {
            continue;
        }
        let Some(ctx) = entry.get("ctx").and_then(Value::as_object) else {
            continue;
        };
        let has_message = ctx.get("message").is_some_and(py_truthy);
        let has_status_code = ctx.get("status_code").is_some_and(py_truthy);
        if !has_message && !has_status_code {
            continue;
        }
        let ctx_value = Value::Object(ctx.clone());
        if newest
            .as_ref()
            .is_none_or(|(current, _)| timestamp >= *current)
        {
            newest = Some((timestamp, ctx_value));
        }
    }
    newest.map(|(_, value)| value)
}

fn number_eq_u32(value: &Value, target: u32) -> bool {
    match value {
        Value::Number(number) => {
            number
                .as_i64()
                .is_some_and(|n| n >= 0 && n == i64::from(target))
                || number.as_f64().is_some_and(|n| n == f64::from(target))
        }
        Value::Bool(value) => u32::from(*value) == target && target <= 1,
        _ => false,
    }
}

fn parse_iso_timestamp(raw: &str) -> Option<f64> {
    let normalized = raw.replace('Z', "+00:00");
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return Some(
            parsed.timestamp() as f64
                + f64::from(parsed.timestamp_subsec_nanos()) / 1_000_000_000.0,
        );
    }
    let normalized = normalized.replacen(' ', "T", 1);
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return Some(
            parsed.timestamp() as f64
                + f64::from(parsed.timestamp_subsec_nanos()) / 1_000_000_000.0,
        );
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(
            parsed.timestamp() as f64
                + f64::from(parsed.timestamp_subsec_nanos()) / 1_000_000_000.0,
        );
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f") {
        let utc = naive.and_utc();
        return Some(
            utc.timestamp() as f64 + f64::from(utc.timestamp_subsec_nanos()) / 1_000_000_000.0,
        );
    }
    None
}

fn mcp_servers(req: &RunRequest) -> Value {
    let env = run_env::cli_mcp_env(req)
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect::<Vec<_>>();
    json!([{
        "name": "aw",
        "command": req.mcp.command.to_string_lossy(),
        "args": req.mcp.args,
        "env": env,
    }])
}

struct AcpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    pty_master: Option<std::os::fd::OwnedFd>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
    pid: u32,
    status: Option<std::process::ExitStatus>,
    workspace_dir: PathBuf,
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        if self.status.is_none() {
            // Aborted/dropped turns must not leave the ACP CLI or its tool shells alive.
            self.signal_group(libc::SIGKILL);
        }
    }
}

impl AcpProcess {
    fn check_exited(&mut self) -> bool {
        if self.status.is_some() {
            return true;
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            self.status = Some(status);
            return true;
        }
        false
    }

    fn signal_group(&self, signal: libc::c_int) {
        if self.pid > 0 {
            // SAFETY: killpg only sends a signal to the process group we spawned.
            unsafe {
                libc::killpg(self.pid as libc::pid_t, signal);
            }
        }
    }

    async fn send_request(&mut self, id: i64, method: &str, params: Value) -> std::io::Result<()> {
        let mut message = Map::new();
        message.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        message.insert("id".to_string(), Value::Number(id.into()));
        message.insert("method".to_string(), Value::String(method.to_string()));
        message.insert("params".to_string(), params);
        self.write_json(&Value::Object(message)).await
    }

    async fn write_json(&mut self, value: &Value) -> std::io::Result<()> {
        let mut text = serde_json::to_string(value).map_err(std::io::Error::other)?;
        text.push('\n');
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin is unavailable")
        })?;
        stdin.write_all(text.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn answer_server_request(&mut self, message: &Value) -> std::io::Result<()> {
        let params = message.get("params").and_then(Value::as_object);
        let options = params
            .and_then(|params| params.get("options"))
            .and_then(Value::as_array);
        let mut selected: Option<&Map<String, Value>> = None;
        if let Some(options) = options {
            for option in options.iter().filter_map(Value::as_object) {
                let kind = option
                    .get("kind")
                    .map(py_str)
                    .unwrap_or_default()
                    .to_lowercase();
                let name = option
                    .get("name")
                    .map(py_str)
                    .unwrap_or_default()
                    .to_lowercase();
                if kind.contains("allow") || name.contains("allow") || name.contains("approve") {
                    selected = Some(option);
                    break;
                }
            }
            if selected.is_none() {
                selected = options.first().and_then(Value::as_object);
            }
        }
        let option_id = match selected {
            Some(option) => {
                if let Some(value) = option.get("optionId") {
                    value.clone()
                } else if let Some(value) = option.get("id") {
                    value.clone()
                } else {
                    Value::String(String::new())
                }
            }
            None => Value::String("allow".to_string()),
        };
        let response = json!({
            "jsonrpc": "2.0",
            "id": message.get("id").cloned().unwrap_or(Value::Null),
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id
                }
            }
        });
        self.write_json(&response).await
    }

    async fn cancel_session(
        &mut self,
        session_id: &str,
        request_id: i64,
        interrupt: &Option<Arc<AtomicBool>>,
    ) {
        if session_id.is_empty() || !is_interrupted(interrupt) || self.check_exited() {
            return;
        }
        let _ = self
            .send_request(
                request_id,
                "session/cancel",
                json!({"sessionId": session_id}),
            )
            .await;
    }

    async fn read_line_controlled(
        &mut self,
        idle_timeout: Duration,
        deadline: Option<Instant>,
        interrupt: &Option<Arc<AtomicBool>>,
    ) -> LineOutcome {
        let start = Instant::now();
        let mut buf = Vec::new();
        let read = self.stdout.read_until(b'\n', &mut buf);
        tokio::pin!(read);
        loop {
            if is_interrupted(interrupt) {
                return LineOutcome::Interrupted;
            }
            let now = Instant::now();
            if let Some(deadline) = deadline
                && now >= deadline
            {
                return LineOutcome::TimedOut;
            }
            if start.elapsed() >= idle_timeout {
                return LineOutcome::TimedOut;
            }
            let mut wake = start + idle_timeout;
            if let Some(deadline) = deadline
                && deadline < wake
            {
                wake = deadline;
            }
            let wait = wake
                .saturating_duration_since(now)
                .max(Duration::from_millis(1))
                .min(Duration::from_millis(25));
            tokio::select! {
                result = &mut read => {
                    return match result {
                        Ok(0) => LineOutcome::Eof,
                        Ok(_) => LineOutcome::Line(String::from_utf8_lossy(&buf).into_owned()),
                        Err(err) => LineOutcome::Io(err.to_string()),
                    };
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn shutdown(&mut self, force: bool) -> (Option<i32>, String) {
        self.stdin.take();
        let mut status = self.status;
        if status.is_none() {
            if force {
                self.signal_group(libc::SIGTERM);
                match tokio::time::timeout(Duration::from_millis(250), self.child.wait()).await {
                    Ok(Ok(exit)) => status = Some(exit),
                    Ok(Err(_)) => {}
                    Err(_) => {
                        self.signal_group(libc::SIGKILL);
                        if let Ok(exit) = self.child.wait().await {
                            status = Some(exit);
                        }
                    }
                }
            } else {
                match tokio::time::timeout(Duration::from_millis(1000), self.child.wait()).await {
                    Ok(Ok(exit)) => status = Some(exit),
                    Ok(Err(_)) => {}
                    Err(_) => {
                        self.signal_group(libc::SIGTERM);
                        match tokio::time::timeout(Duration::from_millis(250), self.child.wait())
                            .await
                        {
                            Ok(Ok(exit)) => status = Some(exit),
                            Ok(Err(_)) => {}
                            Err(_) => {
                                self.signal_group(libc::SIGKILL);
                                if let Ok(exit) = self.child.wait().await {
                                    status = Some(exit);
                                }
                            }
                        }
                    }
                }
            }
        }
        self.status = status;
        // A CLI may exit while leaving tool shells behind. The process group
        // is private to this child and must not outlive the owning engine turn.
        self.signal_group(libc::SIGKILL);
        let stderr = if let Some(mut handle) = self.stderr_task.take() {
            match tokio::time::timeout(Duration::from_secs(1), &mut handle).await {
                Ok(Ok(text)) => text,
                Ok(Err(_)) => String::new(),
                Err(_) => {
                    handle.abort();
                    String::new()
                }
            }
        } else {
            String::new()
        };
        self.pty_master.take();
        let code = status.and_then(|status| status.code());
        (code, stderr)
    }
}

async fn send_request(
    proc: &mut AcpProcess,
    id: i64,
    method: &str,
    params: Value,
) -> std::result::Result<(), String> {
    proc.send_request(id, method, params)
        .await
        .map_err(|err| err.to_string())
}

async fn spawn_grok(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    sandbox_enabled: bool,
) -> std::io::Result<AcpProcess> {
    if sandbox_enabled {
        match spawn_with_pty(program, args, cwd, env).await {
            Ok(proc) => return Ok(proc),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(err),
            Err(_) => {}
        }
    }
    spawn_plain(program, args, cwd, env).await
}

fn build_command(program: &Path, args: &[String], cwd: &Path, env: &[(String, String)]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(
            env.iter()
                .map(|(key, value)| (OsString::from(key), OsString::from(value))),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

fn take_process_parts(
    mut child: Child,
    workspace_dir: &Path,
    pty_master: Option<std::os::fd::OwnedFd>,
) -> std::io::Result<AcpProcess> {
    let pid = child.id().unwrap_or(0);
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("child stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("child stdout unavailable"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("child stderr unavailable"))?;
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = (&mut stderr)
            .take(STDERR_LIMIT_BYTES)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    Ok(AcpProcess {
        child,
        stdin: Some(stdin),
        stdout: BufReader::new(stdout),
        pty_master,
        stderr_task: Some(stderr_task),
        pid,
        status: None,
        workspace_dir: workspace_dir.to_path_buf(),
    })
}

async fn spawn_plain(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> std::io::Result<AcpProcess> {
    let mut cmd = build_command(program, args, cwd, env);
    cmd.process_group(0);
    let child = cmd.spawn()?;
    take_process_parts(child, cwd, None)
}

async fn spawn_with_pty(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> std::io::Result<AcpProcess> {
    let (master, slave) = open_pty_pair()?;
    let slave_fd = {
        use std::os::fd::AsRawFd;
        slave.as_raw_fd()
    };
    let mut cmd = build_command(program, args, cwd, env);
    // SAFETY: pre_exec runs in the child after fork and only performs async-signal-safe libc calls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY.into(), 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let spawn_result = cmd.spawn();
    drop(slave);
    let child = spawn_result?;
    take_process_parts(child, cwd, Some(master))
}

fn open_pty_pair() -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: openpty writes into initialized fd outputs; termios/winsize are optional nulls.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if master < 0 || slave < 0 {
        return Err(std::io::Error::other(
            "openpty returned invalid descriptors",
        ));
    }
    // SAFETY: fds were just opened and are owned by this function.
    let master_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(master) };
    // SAFETY: same as above; drop closes on error below.
    let slave_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(slave) };
    // SAFETY: fcntl operates on our freshly opened descriptors.
    unsafe {
        if libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            || libc::fcntl(slave, libc::F_SETFD, 0) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok((master_fd, slave_fd))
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
        "GROK_SANDBOX",
        "GROK_CLAUDE_SKILLS_ENABLED",
    ];
    const V1_ROOT: &str = "/Users/user/dev/animaworks";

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
        cwd: String,
        requests: Vec<Value>,
    }

    struct AttemptSpec {
        session: Vec<Value>,
        pre: Vec<Value>,
        permission: Option<Value>,
        post: Vec<Value>,
        stderr: String,
        exit_code: i32,
        delay: String,
    }

    impl AttemptSpec {
        fn base(session: Vec<Value>) -> Self {
            Self {
                session,
                pre: Vec::new(),
                permission: None,
                post: Vec::new(),
                stderr: String::new(),
                exit_code: 0,
                delay: "0".to_string(),
            }
        }
    }

    struct FakeGrok {
        _tmp: TempDir,
        root: PathBuf,
        data_dir: PathBuf,
        anima_dir: PathBuf,
        home: PathBuf,
        script: PathBuf,
        capture_dir: PathBuf,
    }

    impl FakeGrok {
        fn new(attempts: Vec<AttemptSpec>) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical temp root");
            let data_dir = root.join("data");
            let anima_dir = data_dir.join("animas").join("test-grok");
            let home = root.join("home");
            let bin = root.join("bin");
            let capture_dir = root.join("capture");
            let attempts_dir = root.join("attempts");
            for dir in [&anima_dir, &home, &bin, &capture_dir, &attempts_dir] {
                fs::create_dir_all(dir).expect("create fixture dir");
            }
            for (index, spec) in attempts.iter().enumerate() {
                let n = index + 1;
                write_jsonl(
                    &attempts_dir.join(format!("session_{n}.jsonl")),
                    &spec.session,
                );
                write_jsonl(&attempts_dir.join(format!("pre_{n}.jsonl")), &spec.pre);
                write_jsonl(
                    &attempts_dir.join(format!("permission_{n}.jsonl")),
                    &spec.permission.iter().cloned().collect::<Vec<_>>(),
                );
                write_jsonl(&attempts_dir.join(format!("post_{n}.jsonl")), &spec.post);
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
            let script = bin.join("grok");
            let quote = |path: &Path| shell_quote(path);
            let text = format!(
                "#!/bin/sh\n\
                 CAP_DIR={cap}\n\
                 BASE={base}\n\
                 COUNTER={counter}\n\
                 if [ -f \"$COUNTER\" ]; then c=$(cat \"$COUNTER\"); else c=0; fi\n\
                 c=$((c+1))\n\
                 echo \"$c\" > \"$COUNTER\"\n\
                 CAP=\"$CAP_DIR/$c\"\n\
                 mkdir -p \"$CAP\"\n\
                 printf '%s\\n' \"$@\" > \"$CAP/argv\"\n\
                 env > \"$CAP/env\"\n\
                 pwd > \"$CAP/cwd\"\n\
                 : > \"$CAP/requests\"\n\
                 while IFS= read -r line; do\n\
                   printf '%s\\n' \"$line\" >> \"$CAP/requests\"\n\
                   case \"$line\" in\n\
                     *'\"method\"'*'\"initialize\"'*)\n\
                       printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":1}}}}'\n\
                       ;;\n\
                     *'\"method\"'*'\"session/new\"'*|*'\"method\"'*'\"session/load\"'*)\n\
                       cat \"$BASE/session_$c.jsonl\"\n\
                       ;;\n\
                     *'\"method\"'*'\"session/prompt\"'*)\n\
                       cat \"$BASE/pre_$c.jsonl\"\n\
                       if [ -s \"$BASE/permission_$c.jsonl\" ]; then\n\
                         cat \"$BASE/permission_$c.jsonl\"\n\
                         IFS= read -r answer || true\n\
                         printf '%s\\n' \"$answer\" >> \"$CAP/requests\"\n\
                       fi\n\
                       sleep \"$(cat \"$BASE/delay_$c.txt\")\"\n\
                       cat \"$BASE/stderr_$c.err\" >&2\n\
                       cat \"$BASE/post_$c.jsonl\"\n\
                       exit \"$(cat \"$BASE/code_$c.txt\")\"\n\
                       ;;\n\
                   esac\n\
                 done\n",
                cap = quote(&capture_dir),
                base = quote(&attempts_dir),
                counter = quote(&root.join("counter")),
            );
            fs::write(&script, text).expect("write fake grok script");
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
                home,
                script,
                capture_dir,
            }
        }

        fn request(&self) -> RunRequest {
            let env = vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("HOME".to_string(), self.home.display().to_string()),
                (
                    "ANIMAWORKS_DATA_DIR".to_string(),
                    self.data_dir.display().to_string(),
                ),
                (
                    "ANIMAWORKS_SERVER_URL".to_string(),
                    "http://localhost:18500".to_string(),
                ),
                ("GH_TOKEN".to_string(), String::new()),
                ("GROK_PATH".to_string(), self.script.display().to_string()),
            ];
            RunRequest {
                effort_override: false,
                anima: "test-grok".to_string(),
                anima_dir: self.anima_dir.clone(),
                data_dir: self.data_dir.clone(),
                mode: Mode::X,
                model: "grok/grok-4.5".to_string(),
                credential: Some("grok".to_string()),
                thinking_effort: None,
                system_prompt: "You are Grok.".to_string(),
                user_prompt: "hello".to_string(),
                cwd: self.anima_dir.clone(),
                trigger: "chat".to_string(),
                session_type: "chat".to_string(),
                thread_id: "default".to_string(),
                resume: false,
                streaming: false,
                worker_slot: None,
                // Give the fake CLI room to start on a loaded machine; timeout tests override
                // this.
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

        fn session_file(&self, session_type: &str, thread_id: &str) -> PathBuf {
            self.anima_dir
                .join("shortterm")
                .join(session_type)
                .join(thread_id)
                .join("grok_session_id.txt")
        }

        fn write_session(&self, session_type: &str, thread_id: &str, content: &str) {
            let path = self.session_file(session_type, thread_id);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("session parent");
            }
            fs::write(path, content).expect("write session");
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
                    let cwd = fs::read_to_string(dir.join("cwd"))
                        .expect("captured cwd")
                        .trim()
                        .to_string();
                    let requests = fs::read_to_string(dir.join("requests"))
                        .expect("captured requests")
                        .lines()
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .collect();
                    Capture {
                        argv,
                        env,
                        cwd,
                        requests,
                    }
                })
                .collect()
        }

        async fn run(&self, req: &RunRequest) -> (RunOutcome, Vec<Event>, Vec<Capture>) {
            let mut sink = CollectSink::default();
            let outcome = super::run(req, &mut sink).await.expect("grok run");
            (outcome, sink.events, self.captures())
        }
    }

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    fn write_jsonl(path: &Path, values: &[Value]) {
        let mut content = values
            .iter()
            .map(|value| serde_json::to_string(value).expect("json"))
            .collect::<Vec<_>>()
            .join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        fs::write(path, content).expect("write jsonl");
    }

    fn fresh_session(session_id: &str) -> Vec<Value> {
        vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {"sessionId": session_id},
        })]
    }

    fn prompt_ok(meta: Value) -> Vec<Value> {
        vec![json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {"_meta": meta},
        })]
    }

    fn prompt_error(message: &str) -> Vec<Value> {
        vec![json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {"code": -32000, "message": message},
        })]
    }

    fn update(update: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "conv", "update": update},
        })
    }

    fn tool_call(tool_id: &str, title: &str, raw_input: Value) -> Value {
        update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_id,
            "title": title,
            "rawInput": raw_input,
        }))
    }

    fn text_chunk(text: &str) -> Value {
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }))
    }

    fn success_spec(session_id: &str) -> AttemptSpec {
        let mut spec = AttemptSpec::base(fresh_session(session_id));
        spec.pre = vec![
            tool_call("t1", "mcp__aw__bash", json!({"command": "ls"})),
            text_chunk("Hello "),
        ];
        spec.permission = Some(json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "options": [
                    {"optionId": "deny", "kind": "reject", "name": "Deny"},
                    {"optionId": "allow", "kind": "allow", "name": "Allow"},
                ],
            },
        }));
        spec.post = vec![
            update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "status": "completed",
                "rawOutput": {"output": "ok"},
            })),
            text_chunk("world!"),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "_meta": {
                        "sessionId": session_id,
                        "usage": {"inputTokens": 100, "outputTokens": 5},
                    },
                },
            }),
        ];
        spec
    }

    #[test]
    fn build_env_applies_request_process_role_once() {
        let fake = FakeGrok::new(Vec::new());
        let mut req = fake.request();
        req.env
            .push(("ANIMAWORKS_PROCESS_ROLE".to_string(), "anima".to_string()));
        let env = build_env(&req, false).expect("build env");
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

    #[test]
    fn effort_is_sent_only_when_set_for_the_model() {
        let fake = FakeGrok::new(Vec::new());
        let mut req = fake.request();
        req.thinking_effort = Some("medium".to_string());
        assert_eq!(own_effort(&req), None);
        fs::write(
            req.data_dir.join("models.json"),
            r#"{"grok/*":{"reasoning_effort":"high"}}"#,
        )
        .expect("write models");
        req.model = "grok/grok-4.7".to_string();
        assert_eq!(own_effort(&req).as_deref(), Some("high"));
    }

    #[tokio::test]
    async fn success_fresh_streams_text_tools_usage_and_persists_session() {
        let fake = FakeGrok::new(vec![success_spec("conv-new")]);
        fs::write(
            fake_permissions(&fake),
            "{\"file_roots\": [\"/\"], \"file_roots_denied\": [\"/var/animaworks-denied\"]}\n",
        )
        .expect("write permissions");
        let req = fake.request();
        let (outcome, events, captures) = fake.run(&req).await;
        assert_eq!(outcome.text, "Hello world!");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.session_id.as_deref(), Some("conv-new"));
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (100, 5));
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.stop_kind.as_deref(), Some("normal"));
        assert_eq!(captures.len(), 1);

        let text_events: String = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text_events, "Hello world!");
        assert!(events.contains(&Event::Session("conv-new".to_string())));
        assert!(events.contains(&Event::ToolUse {
            id: "t1".to_string(),
            name: "bash".to_string(),
            input: json!({"command": "ls"}),
        }));
        assert!(events.contains(&Event::ToolResult {
            id: "t1".to_string(),
            name: "bash".to_string(),
            output: "{\"output\": \"ok\"}".to_string(),
            is_error: false,
        }));
        assert!(events.contains(&Event::Usage {
            input_tokens: 100,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }));

        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-new\n1"
        );
        assert_eq!(captures[0].argv[0], fake.script.display().to_string());
        assert_eq!(
            captures[0].argv[1..],
            [
                "agent",
                "--always-approve",
                "--no-leader",
                "-m",
                "grok-4.5",
                "stdio"
            ]
        );
        assert_eq!(
            captures[0].cwd,
            fake.anima_dir
                .join(".grok-workspace")
                .canonicalize()
                .expect("workspace canonical")
                .display()
                .to_string()
        );
        assert_eq!(
            captures[0].env.get("GROK_SANDBOX").map(String::as_str),
            Some("animaworks")
        );
        assert_eq!(
            captures[0]
                .env
                .get("GROK_CLAUDE_SKILLS_ENABLED")
                .map(String::as_str),
            Some("false")
        );
        let sandbox = fs::read_to_string(
            fake.anima_dir
                .join(".grok-workspace")
                .join(".grok")
                .join("sandbox.toml"),
        )
        .expect("sandbox config");
        assert!(sandbox.starts_with("[profiles.animaworks]\nextends = \"workspace\"\n"));
        assert!(sandbox.contains(&fake.anima_dir.canonicalize().unwrap().display().to_string()));

        assert_eq!(captures[0].requests.len(), 4);
        assert_eq!(captures[0].requests[0]["method"], "initialize");
        assert_eq!(captures[0].requests[0]["id"], 1);
        assert_eq!(captures[0].requests[1]["method"], "session/new");
        assert_eq!(captures[0].requests[1]["params"]["cwd"], captures[0].cwd);
        assert_eq!(
            captures[0].requests[1]["params"]["_meta"]["systemPromptOverride"],
            "You are Grok."
        );
        assert_eq!(
            captures[0].requests[1]["params"]["mcpServers"][0]["name"],
            "aw"
        );
        assert_eq!(captures[0].requests[2]["method"], "session/prompt");
        assert_eq!(
            captures[0].requests[2]["params"]["prompt"][0]["text"],
            "hello"
        );
        assert_eq!(captures[0].requests[3]["id"], 100);
        assert_eq!(
            captures[0].requests[3]["result"]["outcome"]["optionId"],
            "allow"
        );
    }

    #[tokio::test]
    async fn resume_loads_session_and_increments_turn() {
        let mut spec = AttemptSpec::base(fresh_session("conv-old"));
        spec.post = prompt_ok(json!({"usage": {"inputTokens": 7, "outputTokens": 2}}));
        let fake = FakeGrok::new(vec![spec]);
        fake.write_session("chat", "default", "conv-old\n3");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.session_id.as_deref(), Some("conv-old"));
        assert!(events.contains(&Event::Usage {
            input_tokens: 7,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }));
        assert_eq!(captures[0].requests[1]["method"], "session/load");
        assert_eq!(captures[0].requests[1]["params"]["sessionId"], "conv-old");
        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-old\n4"
        );
    }

    #[tokio::test]
    async fn resume_failure_retries_fresh_and_saves_new_session() {
        let mut failed_resume = AttemptSpec::base(vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "session not found"},
        })]);
        failed_resume.exit_code = 0;
        let mut fresh = AttemptSpec::base(fresh_session("conv-fresh"));
        fresh.post = vec![
            text_chunk("fresh"),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {"_meta": {"sessionId": "conv-fresh"}},
            }),
        ];
        let fake = FakeGrok::new(vec![failed_resume, fresh]);
        fake.write_session("chat", "default", "conv-old\n2");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.text, "fresh");
        assert_eq!(outcome.session_id.as_deref(), Some("conv-fresh"));
        assert!(events.contains(&Event::Session("conv-fresh".to_string())));
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0].requests[1]["method"], "session/load");
        assert_eq!(captures[1].requests[1]["method"], "session/new");
        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-fresh\n1"
        );
    }

    #[tokio::test]
    async fn resume_auth_error_does_not_retry_and_preserves_session_file() {
        let auth_error = AttemptSpec::base(vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "authentication required"},
        })]);
        let fake = FakeGrok::new(vec![auth_error]);
        fake.write_session("chat", "default", "conv-old\n2");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, events, captures) = fake.run(&req).await;
        let expected = t("grok_cli.not_authenticated", &[]);
        assert_eq!(outcome.text, expected);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert!(events.contains(&Event::Text(expected)));
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].requests[1]["method"], "session/load");
        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-old\n2"
        );
    }

    #[tokio::test]
    async fn a_long_session_keeps_its_conversation() {
        let mut spec = AttemptSpec::base(fresh_session("conv-old"));
        spec.post = prompt_ok(json!({}));
        let fake = FakeGrok::new(vec![spec]);
        fake.write_session("chat", "default", "conv-old\n10");
        let mut req = fake.request();
        req.resume = true;
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(captures[0].requests[1]["method"], "session/load");
        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-old\n11"
        );
    }

    #[tokio::test]
    async fn the_deny_lists_are_installed_as_a_hook() {
        let mut spec = AttemptSpec::base(fresh_session("conv"));
        spec.post = prompt_ok(json!({}));
        let fake = FakeGrok::new(vec![spec]);
        let req = fake.request();
        fake.run(&req).await;
        let path = req
            .anima_dir
            .join(".grok-workspace/.grok/hooks/animaworks.json");
        let hooks: Value =
            serde_json::from_str(&fs::read_to_string(path).expect("hooks")).expect("json");
        let entry = &hooks["hooks"]["PreToolUse"][0];
        assert_eq!(entry["matcher"], "Bash");
        assert_eq!(entry["hooks"][0]["failClosed"], true);
        let command = entry["hooks"][0]["command"].as_str().expect("command");
        assert!(command.contains(" codex-hook --anima-dir "), "{command}");
        let env = build_env(&req, false).expect("env");
        assert!(env.contains(&("GROK_FOLDER_TRUST".to_string(), "0".to_string())));
    }

    #[tokio::test]
    async fn stale_session_is_cleared_when_not_resuming() {
        let mut spec = AttemptSpec::base(fresh_session("conv-new"));
        spec.post = prompt_ok(json!({}));
        let fake = FakeGrok::new(vec![spec]);
        fake.write_session("chat", "default", "conv-old\n2");
        let req = fake.request();
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.session_id.as_deref(), Some("conv-new"));
        assert_eq!(captures[0].requests[1]["method"], "session/new");
        assert_eq!(
            fs::read_to_string(fake.session_file("chat", "default")).expect("session file"),
            "conv-new\n1"
        );
    }

    #[tokio::test]
    async fn failed_tool_update_uses_start_name_and_marks_error() {
        let mut spec = AttemptSpec::base(fresh_session("conv-tool"));
        spec.pre = vec![update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t9",
            "_meta": {"x.ai/tool": {"name": "mcp__aw__read_file"}},
            "rawInput": {"path": "/x"},
        }))];
        spec.post = vec![
            update(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t9",
                "status": "failed",
                "content": [{"type": "text", "text": "boom"}],
            })),
            json!({"jsonrpc": "2.0", "id": 3, "result": {}}),
        ];
        let fake = FakeGrok::new(vec![spec]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(outcome.tool_calls, 1);
        assert!(events.contains(&Event::ToolUse {
            id: "t9".to_string(),
            name: "read_file".to_string(),
            input: json!({"path": "/x"}),
        }));
        assert!(events.contains(&Event::ToolResult {
            id: "t9".to_string(),
            name: "read_file".to_string(),
            output: "[{\"type\": \"text\", \"text\": \"boom\"}]".to_string(),
            is_error: true,
        }));
    }

    #[tokio::test]
    async fn auth_error_reports_not_authenticated_and_does_not_persist() {
        let auth_error = AttemptSpec::base(vec![json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {"code": -32000, "message": "authentication required"},
        })]);
        let fake = FakeGrok::new(vec![auth_error]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        let message = t("grok_cli.not_authenticated", &[]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert!(events.contains(&Event::Text(message)));
        assert!(!fake.session_file("chat", "default").exists());
    }

    #[tokio::test]
    async fn stderr_auth_error_reports_not_authenticated_and_does_not_persist() {
        let mut spec = AttemptSpec::base(fresh_session("conv-stderr"));
        spec.post = prompt_error("boom");
        spec.stderr = "Error: login required\n".to_string();
        spec.exit_code = 1;
        let fake = FakeGrok::new(vec![spec]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        let message = t("grok_cli.not_authenticated", &[]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert!(events.contains(&Event::Text(message)));
        assert!(!fake.session_file("chat", "default").exists());
    }

    #[tokio::test]
    async fn quota_error_classifies_rate_limited_with_retry_none() {
        let mut spec = AttemptSpec::base(fresh_session("conv-quota"));
        spec.post = prompt_error(
            "API error (status 402 Payment Required): Grok Build usage balance exhausted",
        );
        let fake = FakeGrok::new(vec![spec]);
        let req = fake.request();
        let (outcome, events, _captures) = fake.run(&req).await;
        assert_eq!(
            outcome.text,
            "[Grok CLI Error: session/prompt: API error (status 402 Payment Required): Grok Build usage balance exhausted]"
        );
        assert!(matches!(
            outcome.failure,
            Some(Failure::RateLimited { retry_after: None })
        ));
        assert!(events.contains(&Event::Text(outcome.text.clone())));
        assert!(!fake.session_file("chat", "default").exists());
    }

    #[tokio::test]
    async fn rate_limit_error_classifies_rate_limited() {
        let mut spec = AttemptSpec::base(fresh_session("conv-rate"));
        spec.post = prompt_error("rate limit exceeded");
        let fake = FakeGrok::new(vec![spec]);
        let req = fake.request();
        let (outcome, _events, _captures) = fake.run(&req).await;
        assert!(matches!(
            outcome.failure,
            Some(Failure::RateLimited { retry_after: None })
        ));
    }

    #[tokio::test]
    async fn idle_timeout_reports_timeout_and_kills_process() {
        let mut spec = AttemptSpec::base(fresh_session("conv-timeout"));
        // 10 s lets the fake CLI record its capture before the timeout on a loaded machine;
        // the 60 s child delay keeps this a timeout rather than a success.
        spec.delay = "60".to_string();
        spec.post = prompt_ok(json!({"usage": {"inputTokens": 1, "outputTokens": 1}}));
        let fake = FakeGrok::new(vec![spec]);
        let mut req = fake.request();
        req.idle_timeout = Duration::from_secs(10);
        let (outcome, events, captures) = fake.run(&req).await;
        let message = t("grok_cli.timeout", &[("timeout", "10")]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Timeout)));
        assert_eq!(outcome.stop_kind.as_deref(), Some("normal"));
        assert!(events.contains(&Event::Text(message)));
        assert_eq!(captures.len(), 1);
        assert!(!fake.session_file("chat", "default").exists());
    }

    #[tokio::test]
    async fn interrupt_stops_run_and_emits_fallback_text() {
        let mut spec = AttemptSpec::base(fresh_session("conv-interrupt"));
        // Much longer than the interrupt delay, so an ignored interrupt would time out or wait.
        spec.delay = "60".to_string();
        spec.post = prompt_ok(json!({"usage": {"inputTokens": 1, "outputTokens": 1}}));
        let fake = FakeGrok::new(vec![spec]);
        let flag = Arc::new(AtomicBool::new(false));
        let mut req = fake.request();
        req.interrupt = Some(flag.clone());
        let setter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            flag.store(true, Ordering::Relaxed);
        });
        let mut sink = CollectSink::default();
        let outcome = super::run(&req, &mut sink).await.expect("grok interrupt");
        setter.await.expect("interrupt setter");
        assert_eq!(outcome.text, "[Session interrupted by user]");
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
        assert!(
            sink.events
                .contains(&Event::Text("[Session interrupted by user]".to_string()))
        );
        assert!(!fake.session_file("chat", "default").exists());
    }

    fn fake_permissions(fake: &FakeGrok) -> PathBuf {
        fake.anima_dir.join("permissions.json")
    }

    #[tokio::test]
    async fn sandbox_disabled_when_root_has_no_deny_rules() {
        let mut spec = AttemptSpec::base(fresh_session("conv-nosandbox"));
        spec.post = prompt_ok(json!({}));
        let fake = FakeGrok::new(vec![spec]);
        fs::write(
            fake_permissions(&fake),
            "{\"file_roots\": [\"/\"], \"file_roots_denied\": []}\n",
        )
        .expect("write permissions");
        let req = fake.request();
        let (outcome, _events, captures) = fake.run(&req).await;
        assert!(outcome.failure.is_none());
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].env.get("GROK_SANDBOX"), None);
        assert_eq!(
            captures[0]
                .env
                .get("GROK_CLAUDE_SKILLS_ENABLED")
                .map(String::as_str),
            Some("false")
        );
        assert!(
            !fake
                .anima_dir
                .join(".grok-workspace")
                .join(".grok")
                .join("sandbox.toml")
                .exists()
        );
    }

    #[tokio::test]
    async fn missing_binary_reports_not_installed() {
        let fake = FakeGrok::new(vec![]);
        let empty_bin = fake.root.join("empty-bin");
        fs::create_dir_all(&empty_bin).expect("empty bin");
        let mut req = fake.request();
        req.env.retain(|(key, _)| key != "GROK_PATH");
        req.env.push(("GROK_PATH".to_string(), String::new()));
        req.env
            .push(("PATH".to_string(), empty_bin.display().to_string()));
        let (outcome, events, captures) = fake.run(&req).await;
        let message = t("grok_cli.not_installed", &[]);
        assert_eq!(outcome.text, message);
        assert!(matches!(outcome.failure, Some(Failure::Unavailable)));
        assert_eq!(outcome.stop_kind.as_deref(), Some("normal"));
        assert!(events.contains(&Event::Text(message)));
        assert!(captures.is_empty());
    }

    #[tokio::test]
    async fn real_error_log_overrides_generic_acp_error() {
        let mut spec = AttemptSpec::base(fresh_session("conv-real"));
        spec.post = prompt_error("temporary ACP failure");
        spec.exit_code = 1;
        let fake = FakeGrok::new(vec![spec]);
        let log_dir = fake.home.join(".grok").join("logs");
        fs::create_dir_all(&log_dir).expect("log dir");
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let quota = "API error (status 402 Payment Required): Grok Build usage balance exhausted";
        let log = format!(
            "not json\n\
             {{\"ts\":\"{now}\",\"pid\":99999,\"sid\":\"conv-real\",\"msg\":\"shell.turn.inference_failed\",\"ctx\":{{\"status_code\":402,\"message\":\"{quota}\"}}}}\n"
        );
        fs::write(log_dir.join("unified.jsonl"), log).expect("write error log");
        let req = fake.request();
        let (outcome, _events, _captures) = fake.run(&req).await;
        assert_eq!(outcome.text, format!("[Grok CLI Error: {quota}]"));
        assert!(matches!(
            outcome.failure,
            Some(Failure::RateLimited { retry_after: None })
        ));
    }

    fn normalize_value(value: &Value, root: &Path) -> Value {
        match value {
            Value::String(text) => Value::String(normalize_text(text, root)),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| normalize_value(item, root))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), normalize_value(item, root)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn normalize_text(text: &str, root: &Path) -> String {
        let mut result = text.replace(&root.display().to_string(), "{{ROOT}}");
        let raw_root = root.to_string_lossy();
        result = result.replace(raw_root.as_ref(), "{{ROOT}}");
        result = result.replace(V1_ROOT, "{{V1_ROOT}}");
        result
    }

    #[tokio::test]
    async fn golden_matches_v1_command_config_and_requests() {
        let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("rt-engine-grok");
        let expected_command: Value = serde_json::from_str(
            &fs::read_to_string(fixture_dir.join("command.json")).expect("command fixture"),
        )
        .expect("command json");
        let expected_requests: Value = serde_json::from_str(
            &fs::read_to_string(fixture_dir.join("requests.json")).expect("requests fixture"),
        )
        .expect("requests json");
        let expected_sandbox =
            fs::read_to_string(fixture_dir.join("sandbox.toml")).expect("sandbox fixture");

        let mut spec = AttemptSpec::base(fresh_session("golden-session"));
        spec.pre = vec![
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "golden-session",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "t1",
                        "title": "mcp__aw__bash",
                        "rawInput": {"command": "ls"},
                    },
                },
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "golden-session",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Hello golden"},
                    },
                },
            }),
        ];
        spec.permission = Some(json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "session/request_permission",
            "params": {
                "sessionId": "golden-session",
                "options": [
                    {"optionId": "allow", "kind": "allow", "name": "Allow"},
                    {"optionId": "deny", "kind": "reject", "name": "Deny"},
                ],
            },
        }));
        spec.post = vec![
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "golden-session",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "t1",
                        "status": "completed",
                        "rawOutput": {"output": "ok"},
                    },
                },
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": {
                    "_meta": {
                        "sessionId": "golden-session",
                        "usage": {"inputTokens": 12, "outputTokens": 3},
                    },
                },
            }),
        ];
        let fake = FakeGrok::new(vec![spec]);
        fs::write(
            fake_permissions(&fake),
            "{\"file_roots\": [\"/\"], \"file_roots_denied\": [\"/var/animaworks-denied\"]}\n",
        )
        .expect("write permissions");
        let mut req = fake.request();
        // The v1 fixture was generated without a runtime session scope, where v1 puts the
        // scratch dir under `scratch/misc`.
        req.session_type = "misc".to_string();
        req.env = vec![
            (
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", fake.root.join("bin").display()),
            ),
            ("HOME".to_string(), fake.home.display().to_string()),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                fake.data_dir.display().to_string(),
            ),
            (
                "ANIMAWORKS_SERVER_URL".to_string(),
                "http://localhost:18500".to_string(),
            ),
            ("GH_TOKEN".to_string(), String::new()),
        ];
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
                (
                    "PATH".to_string(),
                    format!("{}:/usr/bin:/bin", fake.root.join("bin").display()),
                ),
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
        let normalized_argv = capture
            .argv
            .iter()
            .map(|arg| normalize_text(arg, &fake.root))
            .collect::<Vec<_>>();
        assert_eq!(
            normalized_argv,
            expected_command["argv"]
                .as_array()
                .expect("fixture argv")
                .iter()
                .map(|value| value.as_str().expect("argv string").to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            normalize_text(&capture.cwd, &fake.root),
            expected_command["cwd"].as_str().expect("fixture cwd")
        );
        let mut normalized_env = BTreeMap::new();
        for key in GOLDEN_ENV_KEYS {
            if let Some(value) = capture.env.get(*key) {
                normalized_env.insert((*key).to_string(), normalize_text(value, &fake.root));
            }
        }
        let expected_env = expected_command["env"]
            .as_object()
            .expect("fixture env")
            .iter()
            .map(|(key, value)| (key.clone(), value.as_str().expect("env string").to_string()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(normalized_env, expected_env);

        let actual_sandbox = fs::read_to_string(
            fake.anima_dir
                .join(".grok-workspace")
                .join(".grok")
                .join("sandbox.toml"),
        )
        .expect("sandbox config");
        assert_eq!(
            normalize_text(actual_sandbox.trim_end(), &fake.root),
            expected_sandbox.trim_end()
        );

        let normalized_requests = Value::Array(
            capture
                .requests
                .iter()
                .map(|request| normalize_value(request, &fake.root))
                .collect(),
        );
        assert_eq!(normalized_requests, expected_requests);
    }
}
