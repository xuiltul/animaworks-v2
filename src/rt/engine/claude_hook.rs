//! `claude-hook` subcommand: Mode S PreToolUse/PostToolUse hooks.
//!
//! PreToolUse protocol: read one Claude Code hook JSON payload from stdin. On
//! plain allow exit 0 with empty stdout (or print allow JSON with
//! `additionalContext`/`updatedInput`); on deny print the PreToolUse deny JSON.
//! `claude-hook post ...` runs PostToolUse (knowledge frontmatter update) and
//! prints `{"async": true}` when v1 scheduled an update.

use super::claude_frontmatter;
use super::claude_policy;
use super::tool_evidence::{chat_thread, sanitise_tool_args, summarise_tool_input};
use crate::command_policy;
use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::{assets, state};
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const BASH_TRUNCATE_BYTES: usize = 10000;
const BASH_HEAD_BYTES: usize = 5000;
const BASH_TAIL_BYTES: usize = 3000;
const READ_DEFAULT_LIMIT: usize = 2000;
const GREP_DEFAULT_HEAD_LIMIT: usize = 200;
const GLOB_DEFAULT_HEAD_LIMIT: usize = 500;
/// v1 `_MARKER_STRING_KEYS` values (ja then en) followed by literals.
const TRUNCATION_MARKERS: &[&str] = &[
    "[出力が50KBを超えたためトランケーションしました。元のサイズ: ",
    "[Output truncated because it exceeded 50KB. Original size: ",
    "[ページ表示: ",
    "[Page: lines ",
    "[Truncated: showing ",
    "[Truncated — content exceeded",
];

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(string) => !string.is_empty(),
        Value::Array(array) => !array.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

fn truthy_string(value: &Value) -> String {
    match value {
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

fn data_dir_for(args: &command_policy::HookArgs, anima_dir: &Path) -> PathBuf {
    if let Some(global) = &args.global
        && let Some(parent) = crate::policy::resolve(global).parent()
    {
        return parent.to_path_buf();
    }
    if let Ok(raw) = std::env::var("ANIMAWORKS_DATA_DIR")
        && !raw.is_empty()
    {
        return crate::policy::resolve(&crate::policy::expand_user(&raw));
    }
    crate::policy::resolve(anima_dir)
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf()
}

fn hook_now_override() -> Option<DateTime<FixedOffset>> {
    std::env::var("ANIMAWORKS_NOW_ISO")
        .ok()
        .and_then(|raw| state::parse_iso_aware(&raw))
}

fn hook_now_local() -> DateTime<FixedOffset> {
    hook_now_override().unwrap_or_else(state::now_local)
}

fn hook_now_iso() -> String {
    match hook_now_override() {
        Some(dt) => state::format_iso(&dt),
        None => state::now_iso(),
    }
}

fn hook_epoch() -> f64 {
    let dt = hook_now_local();
    dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1_000_000_000.0
}

#[allow(clippy::too_many_arguments)]
fn log_tool_use(
    anima_dir: &Path,
    tool_name: &str,
    tool_input: &Map<String, Value>,
    tool_use_id: Option<&str>,
    blocked: Option<bool>,
    block_reason: &str,
) {
    let content = summarise_tool_input(tool_name, tool_input);
    let args = sanitise_tool_args(tool_name, tool_input);
    let mut meta = Map::new();
    meta.insert("args".to_string(), args);
    if let Some(id) = tool_use_id.filter(|id| !id.is_empty()) {
        meta.insert("tool_use_id".to_string(), json!(id));
    }
    if blocked == Some(true) {
        meta.insert("blocked".to_string(), json!(true));
        meta.insert("reason".to_string(), json!(block_reason));
    }
    let trigger = std::env::var("ANIMAWORKS_TRIGGER").unwrap_or_default();
    let session_type = std::env::var("ANIMAWORKS_SESSION_TYPE").unwrap_or_default();
    let thread_id = std::env::var("ANIMAWORKS_THREAD_ID").unwrap_or_default();
    if let Some(thread_id) = chat_thread(&session_type, &thread_id) {
        meta.insert("thread_id".to_string(), json!(thread_id));
    }
    let logger = ActivityLogger::with_clock(anima_dir, hook_now_local);
    logger.bind_context(&trigger, &session_type);
    let _ = logger.log(
        "tool_use",
        ActivityFields {
            content,
            summary: String::new(),
            from_person: String::new(),
            to_person: String::new(),
            channel: String::new(),
            tool: tool_name.to_string(),
            via: String::new(),
            ctx: None,
            meta,
            origin: String::new(),
            origin_chain: Vec::new(),
            safe: false,
        },
    );
}

fn deny_output(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

fn allow_output(updated_input: Option<Value>, additional_context: Option<String>) -> Value {
    let mut inner = Map::new();
    inner.insert("hookEventName".to_string(), json!("PreToolUse"));
    inner.insert("permissionDecision".to_string(), json!("allow"));
    if let Some(context) = additional_context {
        inner.insert("additionalContext".to_string(), json!(context));
    }
    if let Some(input) = updated_input {
        inner.insert("updatedInput".to_string(), input);
    }
    json!({"hookSpecificOutput": Value::Object(inner)})
}

fn find_truncation_marker(text: Option<&Value>) -> Option<String> {
    let text = match text {
        Some(Value::String(text)) if !text.is_empty() => text.as_str(),
        _ => return None,
    };
    TRUNCATION_MARKERS
        .iter()
        .find(|marker| text.contains(**marker))
        .map(|marker| (*marker).to_string())
}

fn truncation_marker_message(marker: &str) -> String {
    assets::t(
        "handler.truncation_marker_rejected",
        &[("marker", marker.trim())],
    )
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

fn guard_bash(tool_input: &Map<String, Value>, anima_dir: &Path) -> Map<String, Value> {
    let command = match tool_input.get("command") {
        Some(value) if truthy(value) => truthy_string(value),
        _ => return tool_input.clone(),
    };
    let out_dir = anima_dir.join("shortterm").join("tool_outputs");
    let out_dir = out_dir.to_string_lossy();
    let wrapped = format!(
        "_OUTDIR=\"{out_dir}\"\nmkdir -p \"$_OUTDIR\"\n_OUTF=\"$_OUTDIR/bash_$(date +%s%N).txt\"\n{{ {command}\n}} < /dev/null > \"$_OUTF\" 2>&1\n_EC=$?\n_SZ=$(wc -c < \"$_OUTF\")\nif [ \"$_SZ\" -gt {BASH_TRUNCATE_BYTES} ]; then\n  head -c {BASH_HEAD_BYTES} \"$_OUTF\"\n  echo \"\"\n  echo \"... [truncated: $_SZ bytes total] ...\"\n  echo \"\"\n  tail -c {BASH_TAIL_BYTES} \"$_OUTF\"\n  echo \"\"\n  echo \"[Full output saved: $_OUTF]\"\n  echo \"[Use Read tool with file_path=$_OUTF to view full content]\"\nelse\n  cat \"$_OUTF\"\n  rm -f \"$_OUTF\"\nfi\nexit $_EC"
    );
    let mut out = tool_input.clone();
    out.insert("command".to_string(), Value::String(wrapped));
    out
}

/// Deny roots the operator configured in `permissions.json`, merged with the
/// company-derived ones. Empty when nothing is configured, so animas without
/// the setting keep their behaviour.
fn sandbox_denied_roots(anima_dir: &Path) -> Result<Vec<PathBuf>> {
    if !cfg!(target_os = "macos") || claude_policy::is_debug_superuser(anima_dir) {
        return Ok(Vec::new());
    }
    let permissions = claude_policy::resolve_mode_s_permissions(anima_dir)?;
    if permissions.file_roots_denied.is_empty() {
        return Ok(Vec::new());
    }
    Ok(claude_policy::resolve_denied_roots(
        anima_dir,
        &permissions.file_roots_denied,
    ))
}

fn seatbelt_profile(denied_roots: &[PathBuf]) -> Result<String> {
    let mut rules = String::new();
    for root in denied_roots {
        let path = root
            .to_str()
            .filter(|path| !path.chars().any(char::is_control))
            .ok_or_else(|| anyhow::anyhow!("denied root is not representable"))?;
        let path = path.replace('\\', "\\\\").replace('"', "\\\"");
        rules.push_str(&format!(" (subpath \"{path}\")"));
    }
    Ok(format!(
        "(version 1)(allow default)(deny file-read* file-write*{rules})"
    ))
}

/// Run the whole Bash script under Seatbelt so that the deny roots hold for
/// every child process. The script is passed as one quoted argument: a command
/// cannot close a brace and continue outside the sandbox.
/// `bin/sandbox-env.sh` is an optional place to point tools (gh, docker, git)
/// at settings outside the deny roots; it runs inside the sandbox.
fn sandbox_bash(
    tool_input: Map<String, Value>,
    anima_dir: &Path,
    denied_roots: &[PathBuf],
) -> Result<Map<String, Value>> {
    if denied_roots.is_empty() {
        return Ok(tool_input);
    }
    let Some(script) = tool_input.get("command").and_then(Value::as_str) else {
        return Ok(tool_input);
    };
    let env_file = anima_dir.join("bin").join("sandbox-env.sh");
    let env_file = shlex::try_quote(&env_file.to_string_lossy())?.into_owned();
    let script = format!("if [ -f {env_file} ]; then . {env_file}; fi\n{script}");
    let command = format!(
        "/usr/bin/sandbox-exec -p {} \"${{BASH:-/bin/zsh}}\" -c {}",
        shlex::try_quote(&seatbelt_profile(denied_roots)?)?,
        shlex::try_quote(&script)?,
    );
    let mut out = tool_input;
    out.insert("command".to_string(), Value::String(command));
    Ok(out)
}

fn guard_limit_field(
    tool_input: &Map<String, Value>,
    field: &str,
    default: usize,
) -> Option<Value> {
    if let Some(value) = tool_input.get(field)
        && !value.is_null()
    {
        return None;
    }
    let mut out = tool_input.clone();
    out.insert(field.to_string(), json!(default));
    Some(Value::Object(out))
}

fn build_output_guard(
    tool_name: &str,
    tool_input: &Map<String, Value>,
    anima_dir: &Path,
    denied_roots: &[PathBuf],
) -> Result<Option<Value>> {
    Ok(match tool_name {
        "Bash" => Some(Value::Object(sandbox_bash(
            guard_bash(tool_input, anima_dir),
            anima_dir,
            denied_roots,
        )?)),
        "Read" => guard_limit_field(tool_input, "limit", READ_DEFAULT_LIMIT),
        "Grep" => guard_limit_field(tool_input, "head_limit", GREP_DEFAULT_HEAD_LIMIT),
        "Glob" => guard_limit_field(tool_input, "head_limit", GLOB_DEFAULT_HEAD_LIMIT),
        _ => None,
    })
}

fn write_hook_state(path: &Path, value: &Value) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let text = format!("{}\n", serde_json::to_string(value).unwrap_or_default());
    let _ = state::atomic_write_text(path, &text, None, false);
}

fn heartbeat_reminder() -> Option<String> {
    let trigger = std::env::var("ANIMAWORKS_TRIGGER").unwrap_or_default();
    if trigger != "heartbeat" {
        return None;
    }
    let path = PathBuf::from(
        std::env::var("ANIMAWORKS_CLAUDE_HOOK_STATE_FILE")
            .ok()
            .filter(|value| !value.is_empty())?,
    );
    let read_state = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object);
    let mut state_value = match read_state {
        Some(value) => value,
        None => {
            let value = json!({"start_time": hook_epoch(), "hb_soft_warned": false});
            write_hook_state(&path, &value);
            value
        }
    };
    let start_time = state_value
        .get("start_time")
        .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|v| v as f64)))
        .unwrap_or_else(hook_epoch);
    let warned = state_value
        .get("hb_soft_warned")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let soft_timeout = std::env::var("ANIMAWORKS_HB_SOFT_TIMEOUT")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
        .unwrap_or(300.0);
    if soft_timeout != 0.0 && hook_epoch() - start_time > soft_timeout && !warned {
        if let Some(object) = state_value.as_object_mut() {
            object.insert("hb_soft_warned".to_string(), json!(true));
            object
                .entry("start_time".to_string())
                .or_insert_with(|| json!(start_time));
        }
        write_hook_state(&path, &state_value);
        return Some(assets::t("reminder.hb_time_limit", &[]));
    }
    None
}

fn file_tool_input(payload: &Map<String, Value>) -> Map<String, Value> {
    match payload.get("tool_input") {
        Some(Value::Object(object)) => object.clone(),
        _ => Map::new(),
    }
}

fn tool_use_id_for(payload: &Map<String, Value>) -> Option<String> {
    payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn evaluate_pre(input: &str, args: &command_policy::HookArgs) -> Result<Option<Value>> {
    let value: Value = serde_json::from_str(input)?;
    let payload = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("invalid payload"))?;
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_input = file_tool_input(payload);
    let tool_use_id = tool_use_id_for(payload);
    let trigger = std::env::var("ANIMAWORKS_TRIGGER").unwrap_or_default();
    let bash_trigger =
        std::env::var("ANIMAWORKS_TRIGGER").unwrap_or_else(|_| "unknown".to_string());
    let data_dir = data_dir_for(args, &args.anima_dir);
    let task_cwd = match payload.get("cwd") {
        Some(value) if truthy(value) => {
            Some(crate::policy::resolve(&PathBuf::from(truthy_string(value))))
        }
        _ => None,
    };
    let file_path = match tool_input.get("file_path") {
        Some(value) if truthy(value) => truthy_string(value),
        _ => String::new(),
    };

    let denied_roots = sandbox_denied_roots(&args.anima_dir)?;
    let mut reminder = heartbeat_reminder();
    if denied_roots.is_empty()
        && let Some(context) = reminder.take()
    {
        // v1 lets the reminded call through without further checks. With deny
        // roots configured the reminder must not open that gap.
        return Ok(Some(allow_output(None, Some(context))));
    }

    match tool_name {
        "Agent" | "Task" => {
            let reason = assets::t("sdk_hooks.agent_task_blocked", &[]);
            log_tool_use(
                &args.anima_dir,
                tool_name,
                &tool_input,
                tool_use_id.as_deref(),
                Some(true),
                "Agent/Task hard-blocked",
            );
            return Ok(Some(deny_output(&reason)));
        }
        "submit_tasks" | "mcp__aw__submit_tasks" => {
            if trigger.starts_with("task:") {
                let reason = assets::t("sdk_hooks.task_no_subtask", &[]);
                return Ok(Some(deny_output(&reason)));
            }
            if !submit_tasks_enabled(&trigger) {
                let reason = assets::t("sdk_hooks.submit_tasks_unavailable", &[]);
                return Ok(Some(deny_output(&reason)));
            }
            // v1 intercepts here and submits tasks itself. The Rust `aw` MCP
            // server performs the submission, so let the tool run and log the
            // allowed call as v1's success path does.
            log_tool_use(
                &args.anima_dir,
                "submit_tasks",
                &tool_input,
                tool_use_id.as_deref(),
                None,
                "",
            );
            return Ok(None);
        }
        "TaskOutput" | "AgentOutput" => {
            let reason = assets::t("sdk_hooks.agent_task_blocked", &[]);
            log_tool_use(
                &args.anima_dir,
                tool_name,
                &tool_input,
                tool_use_id.as_deref(),
                Some(true),
                "Agent/Task disabled",
            );
            return Ok(Some(deny_output(&reason)));
        }
        "Write" | "Edit" => {
            let violation = claude_policy::check_mode_s_file_access(
                &file_path,
                &args.anima_dir,
                &data_dir,
                true,
                task_cwd.as_deref(),
            );
            if let Some(violation) = violation {
                log_tool_use(
                    &args.anima_dir,
                    tool_name,
                    &tool_input,
                    tool_use_id.as_deref(),
                    Some(true),
                    &violation,
                );
                return Ok(Some(deny_output(&violation)));
            }
            let marker = find_truncation_marker(tool_input.get("content"))
                .or_else(|| find_truncation_marker(tool_input.get("new_string")));
            if let Some(marker) = marker {
                let reason = truncation_marker_message(&marker);
                log_tool_use(
                    &args.anima_dir,
                    tool_name,
                    &tool_input,
                    tool_use_id.as_deref(),
                    Some(true),
                    "truncation marker in content",
                );
                return Ok(Some(deny_output(&reason)));
            }
        }
        "Read" => {
            let violation = claude_policy::check_mode_s_file_access(
                &file_path,
                &args.anima_dir,
                &data_dir,
                false,
                None,
            );
            if let Some(violation) = violation {
                log_tool_use(
                    &args.anima_dir,
                    tool_name,
                    &tool_input,
                    tool_use_id.as_deref(),
                    Some(true),
                    &violation,
                );
                return Ok(Some(deny_output(&violation)));
            }
        }
        "Bash" => {
            if !claude_policy::is_debug_superuser(&args.anima_dir)
                && let Some(violation) =
                    command_policy::run_claude_bash_payload(input, args, &bash_trigger)?
            {
                log_tool_use(
                    &args.anima_dir,
                    tool_name,
                    &tool_input,
                    tool_use_id.as_deref(),
                    Some(true),
                    &violation,
                );
                return Ok(Some(deny_output(&violation)));
            }
        }
        _ => {}
    }

    if let Some(updated) =
        build_output_guard(tool_name, &tool_input, &args.anima_dir, &denied_roots)?
    {
        log_tool_use(
            &args.anima_dir,
            tool_name,
            &tool_input,
            tool_use_id.as_deref(),
            None,
            "",
        );
        return Ok(Some(allow_output(Some(updated), reminder)));
    }
    log_tool_use(
        &args.anima_dir,
        tool_name,
        &tool_input,
        tool_use_id.as_deref(),
        None,
        "",
    );
    Ok(reminder.map(|context| allow_output(None, Some(context))))
}

fn evaluate_post(input: &str, args: &command_policy::HookArgs) -> Result<Option<Value>> {
    let value: Value = serde_json::from_str(input)?;
    let payload = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("invalid payload"))?;
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_name != "Write" && tool_name != "Edit" {
        return Ok(None);
    }
    let tool_input = file_tool_input(payload);
    let file_path = tool_input
        .get("file_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let knowledge_dir = args.anima_dir.join("knowledge");
    let prefix = format!("{}/", knowledge_dir.to_string_lossy());
    if !file_path.starts_with(&prefix) || !file_path.ends_with(".md") {
        return Ok(None);
    }
    // v1 spawns the update fire-and-forget and returns `{"async_": true}`
    // (converted to `"async"` for the CLI). This hook process does the update
    // synchronously before exiting, then emits the same CLI shape.
    let _ = claude_frontmatter::update_knowledge_frontmatter(Path::new(file_path), hook_now_iso);
    Ok(Some(json!({"async": true})))
}

pub fn main() {
    let mut raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
    let post = raw_args
        .first()
        .map(|arg| arg.to_string_lossy() == "post")
        .unwrap_or(false);
    if post {
        raw_args.remove(0);
    }
    let outcome = (|| -> Result<Option<Value>> {
        let args = command_policy::parse_hook_args(raw_args.into_iter())?;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        if post {
            evaluate_post(&input, &args)
        } else {
            evaluate_pre(&input, &args)
        }
    })();
    match outcome {
        Ok(Some(value)) => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let _ = writeln!(lock, "{value}");
        }
        Ok(None) => {
            if post {
                println!("{{}}");
            }
        }
        Err(err) => {
            if post {
                println!("{{}}");
            } else {
                let reason = format!(
                    "Command policy check failed: {}",
                    command_policy::hook_error_kind(&err)
                );
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                let _ = writeln!(lock, "{}", deny_output(&reason));
            }
        }
    }
}
