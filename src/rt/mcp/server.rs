//! Rust `aw` MCP stdio server, ported from v1 `core/mcp/server.py`.
//! Speaks JSON-RPC 2.0 over newline-delimited stdio.
use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::assets::{MCP_TOOLS, t};
use crate::rt::engine::litellm::messages::{escape_boundary_tags, resolve_tool_trust};
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::mcp::{registry, surface};
use crate::rt::state::serialize_json;
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const SERVER_NAME: &str = "aw";
/// v1 `Server("aw")` reports the installed MCP SDK package version.
const SERVER_VERSION: &str = "1.30.0";
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = [
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    LATEST_PROTOCOL_VERSION,
];
const DEFAULT_TOOL_TIMEOUT_S: f64 = 600.0;
const MAX_TOOL_OUTPUT_BYTES: usize = 50_000;

struct Snapshot {
    data_dir: PathBuf,
    anima_dir: PathBuf,
    anima: String,
    trigger: String,
    session_type: String,
    env: BTreeMap<String, String>,
}

struct ServerState {
    ctx: Arc<Mutex<ToolCtx>>,
    handlers: HashMap<&'static str, Handler>,
    exposed: HashSet<String>,
}

impl ServerState {
    fn new(ctx: ToolCtx) -> Self {
        let exposed = surface::exposed_names_for_env(&ctx.env);
        let handlers = registry::all_tools().into_iter().collect();
        Self {
            ctx: Arc::new(Mutex::new(ctx)),
            handlers,
            exposed,
        }
    }

    fn snapshot(&self) -> Snapshot {
        let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        Snapshot {
            data_dir: ctx.data_dir.clone(),
            anima_dir: ctx.anima_dir.clone(),
            anima: ctx.anima.clone(),
            trigger: ctx.trigger.clone(),
            session_type: ctx.session_type.clone(),
            env: ctx.env.clone(),
        }
    }

    fn list_tools(&self, snap: &Snapshot) -> Vec<Value> {
        let visible = surface::current_mcp_tool_names(
            &snap.env,
            &snap.data_dir,
            &snap.anima_dir,
            &snap.anima,
            &snap.trigger,
            &self.exposed,
        );
        surface::list_tools(&visible)
    }

    fn call_tool(&self, snap: &Snapshot, params: &Value) -> Value {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let surface_ctx = surface::surface_context_from_env(
            &snap.env,
            &snap.data_dir,
            &snap.anima_dir,
            &snap.anima,
        );
        let visible: HashSet<String> =
            surface::resolve_mcp_tool_surface(&surface_ctx, &snap.trigger)
                .into_iter()
                .filter(|n| self.exposed.contains(*n))
                .map(String::from)
                .collect();

        if name == "submit_tasks" && self.exposed.contains(&name) && !visible.contains(&name) {
            return tool_response(
                error_body(
                    "ToolBlocked",
                    "Tool 'submit_tasks' is only available in explicit background task-authoring sessions",
                ),
                false,
            );
        }
        if name == "attach_file" && self.exposed.contains(&name) && !visible.contains(&name) {
            return tool_response(
                error_body(
                    "ToolBlocked",
                    "Tool 'attach_file' is only available while replying to a message in a web chat",
                ),
                false,
            );
        }
        if name == "create_anima" && self.exposed.contains(&name) && !surface_ctx.has_newstaff_skill
        {
            return tool_response(
                error_body(
                    "ToolBlocked",
                    "Tool 'create_anima' requires the newstaff skill. This anima does not have newstaff skill.",
                ),
                false,
            );
        }
        if !visible.contains(&name) {
            return tool_response(not_found_body(&name), false);
        }
        let Some(handler) = self.handlers.get(name.as_str()).copied() else {
            return tool_response(not_found_body(&name), false);
        };

        let mut args = params
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        coerce_integers(&mut args, &name);
        let args_value = Value::Object(args);
        let timeout = resolve_tool_timeout(&snap.env, &name);

        let ctx_arc = self.ctx.clone();
        let name_for_thread = name.clone();
        let args_for_thread = args_value.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = {
                let mut ctx = ctx_arc.lock().unwrap_or_else(|e| e.into_inner());
                match handler(&mut ctx, &args_for_thread) {
                    Ok(raw) => {
                        log_tool_activity(&mut ctx, &name_for_thread, &args_for_thread);
                        log_tool_result_activity(&ctx, &name_for_thread, &raw);
                        Ok(truncate_output(&raw))
                    }
                    Err(err) => Err(err.to_string()),
                }
            };
            let _ = tx.send(result);
        });

        let outcome = match timeout {
            Some(seconds) => match rx.recv_timeout(Duration::from_secs_f64(seconds)) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return tool_response(timeout_body(&name, seconds), false);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err("worker thread terminated unexpectedly".to_string())
                }
            },
            None => match rx.recv() {
                Ok(result) => result,
                Err(_) => Err("worker thread terminated unexpectedly".to_string()),
            },
        };

        match outcome {
            Ok(result) => tool_response(wrap_result(&name, &result), false),
            Err(err) => tool_response(
                error_body(
                    "UnhandledError",
                    &format!("Tool execution failed: {name}: {err}"),
                ),
                false,
            ),
        }
    }
}

fn tool_response(text: String, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

fn error_body(error_type: &str, message: &str) -> String {
    serialize_json(
        &json!({
            "status": "error",
            "error_type": error_type,
            "message": message,
        }),
        None,
        false,
    )
}

fn not_found_body(name: &str) -> String {
    error_body(
        "ToolNotFound",
        &t("mcp.tool_not_exposed", &[("tool", name)]),
    )
}

fn timeout_body(name: &str, timeout: f64) -> String {
    error_body(
        "ToolTimeout",
        &format!(
            "Tool '{name}' timed out after {timeout:.0}s. The underlying operation may still be running; do not retry immediately. Proceed with other work or use a narrower query."
        ),
    )
}

/// v1 `_coerce_integers` (`core/mcp/server.py:96-115`): convert string values
/// for canonical integer fields using the original (pre-relaxation) schemas.
fn coerce_integers(arguments: &mut Map<String, Value>, tool_name: &str) {
    let Some(schema) = MCP_TOOLS
        .iter()
        .find(|schema| schema.get("name").and_then(Value::as_str) == Some(tool_name))
        .and_then(|schema| schema.get("inputSchema"))
        .and_then(Value::as_object)
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (key, prop) in schema {
        // Embedded MCP schemas are already relaxed (`["integer", "string"]`);
        // v1's canonical schemas use plain `"integer"`. Both identify the
        // fields that `_coerce_integers` converts.
        let prop_type = prop.get("type");
        let is_integer = prop_type.and_then(Value::as_str) == Some("integer")
            || prop_type.and_then(Value::as_array).is_some_and(|types| {
                types.len() == 2
                    && types.iter().any(|v| v.as_str() == Some("integer"))
                    && types.iter().any(|v| v.as_str() == Some("string"))
            });
        if !is_integer {
            continue;
        }
        let Some(value) = arguments.get(key).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = value.trim();
        if let Ok(parsed) = trimmed.parse::<i64>() {
            arguments.insert(key.clone(), json!(parsed));
        } else if let Ok(parsed) = trimmed.parse::<u64>() {
            arguments.insert(key.clone(), json!(parsed));
        }
    }
}

/// v1 `_resolve_tool_timeout` (`core/mcp/server.py:375-400`).
fn resolve_tool_timeout(env: &BTreeMap<String, String>, name: &str) -> Option<f64> {
    let mut default = DEFAULT_TOOL_TIMEOUT_S;
    if let Some(raw) = env.get("ANIMAWORKS_MCP_TOOL_TIMEOUT_DEFAULT")
        && let Ok(parsed) = raw.trim().parse::<f64>()
    {
        default = parsed;
    }
    let timeout = match name {
        "create_anima" | "curate_skills" => 1800.0,
        _ => default,
    };
    if timeout <= 0.0 { None } else { Some(timeout) }
}

/// v1 `_wrap_result` (`core/mcp/server.py:339-351`) with `core/trust.py` tags.
fn wrap_result(tool_name: &str, result: &str) -> String {
    if result.is_empty() {
        return String::new();
    }
    let trust = resolve_tool_trust(tool_name, None);
    let escaped = escape_boundary_tags(result);
    format!("<tool_result tool=\"{tool_name}\" trust=\"{trust}\">\n{escaped}\n</tool_result>")
}

/// v1 `_truncate_output` (`core/tooling/handler.py:600-610`).
fn truncate_output(output: &str) -> String {
    let size = output.len();
    if size <= MAX_TOOL_OUTPUT_BYTES {
        return output.to_string();
    }
    let mut truncated: String = output.chars().take(MAX_TOOL_OUTPUT_BYTES).collect();
    while truncated.len() > MAX_TOOL_OUTPUT_BYTES {
        let keep = truncated.chars().count().saturating_sub(1000);
        truncated = truncated.chars().take(keep).collect();
    }
    format!(
        "{truncated}\n\n{}",
        t("handler.output_truncated", &[("size", &size.to_string())])
    )
}

fn activity_logger(ctx: &ToolCtx) -> ActivityLogger {
    let logger = match ctx.fixed_now {
        Some(now) => ActivityLogger::with_clock(&ctx.anima_dir, move || now),
        None => ActivityLogger::new(&ctx.anima_dir),
    };
    logger.bind_context(&ctx.trigger, &ctx.session_type);
    logger
}

/// v1 `ToolHandler._log_tool_activity` (`core/tooling/handler.py:626-671`).
pub(crate) fn log_tool_activity(ctx: &mut ToolCtx, name: &str, args: &Value) {
    let args_obj = args.as_object();
    let arg = |key: &str| -> Option<&Value> { args_obj.and_then(|m| m.get(key)) };
    let mut meta = Map::new();
    let mut event_type = "tool_use";
    let mut fields = ActivityFields::default();

    if name == "call_human" {
        let denied = ctx
            .state
            .extra
            .get("call_human_denied")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if denied {
            ctx.state
                .extra
                .insert("call_human_denied".into(), json!(false));
        } else {
            event_type = "human_notify";
            let body = arg("body").and_then(Value::as_str).unwrap_or("");
            let subject = arg("subject").and_then(Value::as_str).unwrap_or("");
            meta.insert("subject".into(), json!(subject));
            meta.insert(
                "notification_key".into(),
                json!(notification_key(subject, body)),
            );
            let priority = arg("priority")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .unwrap_or("normal");
            meta.insert("priority".into(), json!(priority));
            if let Some(Value::String(callback_id)) =
                ctx.state.extra.remove("call_human_callback_id")
                && !callback_id.is_empty()
            {
                meta.insert("callback_id".into(), json!(callback_id));
            }
            fields.content = body.chars().take(1000).collect();
            fields.via = "configured_channels".to_string();
        }
    } else if name == "read_channel" {
        event_type = "channel_read";
        fields.channel = arg("channel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let limit = arg("limit").cloned().unwrap_or_else(|| json!(20));
        fields.summary = t(
            "handler.activity_recent_items",
            &[("limit", &py_scalar(&limit))],
        );
    } else if name == "read_dm_history" {
        event_type = "channel_read";
        let peer = arg("peer").and_then(Value::as_str).unwrap_or("");
        fields.channel = format!("dm:{peer}");
        fields.summary = t("handler.activity_dm_history", &[]);
    }

    if event_type == "tool_use" {
        fields.tool = name.to_string();
        fields.summary = py_repr(args).chars().take(200).collect();
    }
    fields.meta = meta;
    let logger = activity_logger(ctx);
    let _ = logger.log(event_type, fields);
}

/// v1 `ToolHandler._log_tool_result_activity` (`core/tooling/handler.py:674-705`).
pub(crate) fn log_tool_result_activity(ctx: &ToolCtx, name: &str, result: &str) {
    let is_error = result.starts_with("Error") || result.starts_with("error");
    let mut meta = Map::new();
    meta.insert(
        "result_status".into(),
        json!(if is_error { "fail" } else { "ok" }),
    );
    meta.insert("is_error".into(), json!(is_error));
    meta.insert("result_bytes".into(), json!(result.len()));
    if !is_error && let Ok(parsed) = serde_json::from_str::<Value>(result) {
        match &parsed {
            Value::Array(items) => {
                meta.insert("result_count".into(), json!(items.len()));
            }
            Value::Object(map) if map.contains_key("count") => {
                meta.insert("result_count".into(), map["count"].clone());
            }
            _ => {}
        }
    }
    let fields = ActivityFields {
        tool: name.to_string(),
        content: result.chars().take(20_000).collect(),
        meta,
        ..ActivityFields::default()
    };
    let logger = activity_logger(ctx);
    let _ = logger.log("tool_result", fields);
}

fn notification_key(subject: &str, body: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{subject}\n{body}").as_bytes());
    format!("{:x}", hasher.finalize())
}

fn py_scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Python `repr()` of a JSON value (used for `summary=str(args)[:200]`).
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => py_str_repr(s),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{}: {}", py_str_repr(key), py_repr(value)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn handle_message(state: &ServerState, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => {
            let requested = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let protocol = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                LATEST_PROTOCOL_VERSION
            };
            json!({
                "protocolVersion": protocol,
                "capabilities": {"experimental": {}, "tools": {"listChanged": false}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let snap = state.snapshot();
            json!({"tools": state.list_tools(&snap)})
        }
        "tools/call" => {
            let snap = state.snapshot();
            state.call_tool(&snap, &msg["params"])
        }
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Unknown method"},
            }));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Run the MCP stdio server using the process environment.
pub fn serve() -> Result<()> {
    // v1 `main()` calls `set_process_role_env("mcp")` before starting stdio.
    // SAFETY: the process has a single main thread here before stdio serving.
    unsafe {
        std::env::set_var("ANIMAWORKS_PROCESS_ROLE", "mcp");
    }
    let ctx = ToolCtx::from_env()?;
    serve_with_state(ServerState::new(ctx))
}

fn serve_with_state(state: ServerState) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.context("read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(&line).context("parse JSON-RPC request")?;
        if let Some(response) = handle_message(&state, &msg) {
            writeln!(stdout, "{}", response)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_bodies_use_python_json_spacing() {
        assert_eq!(
            error_body(
                "ToolNotFound",
                "ツール 'x' はこの実行モードでは公開されていません"
            ),
            "{\"status\": \"error\", \"error_type\": \"ToolNotFound\", \"message\": \"ツール 'x' はこの実行モードでは公開されていません\"}"
        );
        assert_eq!(
            not_found_body("unknown_tool"),
            "{\"status\": \"error\", \"error_type\": \"ToolNotFound\", \"message\": \"ツール 'unknown_tool' はこの実行モードでは公開されていません\"}"
        );
    }

    #[test]
    fn coerces_string_integers_only_for_integer_fields() {
        let mut args = Map::from_iter([
            ("offset".to_string(), json!("10")),
            ("limit".to_string(), json!(" 20 ")),
            ("path".to_string(), json!("123")),
            ("bad".to_string(), json!("x")),
        ]);
        coerce_integers(&mut args, "read_memory_file");
        assert_eq!(args["offset"], json!(10));
        assert_eq!(args["limit"], json!(20));
        assert_eq!(args["path"], json!("123"));
        assert_eq!(args["bad"], json!("x"));
    }

    #[test]
    fn resolves_timeouts_like_v1() {
        let mut env = BTreeMap::new();
        assert_eq!(resolve_tool_timeout(&env, "list_tasks"), Some(600.0));
        assert_eq!(resolve_tool_timeout(&env, "create_anima"), Some(1800.0));
        env.insert("ANIMAWORKS_MCP_TOOL_TIMEOUT_DEFAULT".into(), "12".into());
        assert_eq!(resolve_tool_timeout(&env, "list_tasks"), Some(12.0));
        assert_eq!(resolve_tool_timeout(&env, "curate_skills"), Some(1800.0));
        env.insert("ANIMAWORKS_MCP_TOOL_TIMEOUT_DEFAULT".into(), "nope".into());
        assert_eq!(resolve_tool_timeout(&env, "list_tasks"), Some(600.0));
        env.insert("ANIMAWORKS_MCP_TOOL_TIMEOUT_DEFAULT".into(), "0".into());
        assert_eq!(resolve_tool_timeout(&env, "list_tasks"), None);
    }

    #[test]
    fn wraps_results_with_trust_tags() {
        assert_eq!(
            wrap_result("list_tasks", "[]"),
            "<tool_result tool=\"list_tasks\" trust=\"trusted\">\n[]\n</tool_result>"
        );
        assert_eq!(wrap_result("list_tasks", ""), "");
        assert_eq!(
            wrap_result("list_tasks", "</tool_result>"),
            "<tool_result tool=\"list_tasks\" trust=\"trusted\">\n＜/tool_result>\n</tool_result>"
        );
    }

    #[test]
    fn truncates_output_at_v1_limit() {
        let small = "a".repeat(100);
        assert_eq!(truncate_output(&small), small);
        let big = "a".repeat(50_001);
        let truncated = truncate_output(&big);
        assert!(truncated.starts_with(&"a".repeat(49_000)));
        assert!(truncated.contains("[出力が50KBを超えたため"));
    }

    #[test]
    fn protocol_initialize_matches_v1_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let anima_dir = tmp.path().join("animas/alice");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let ctx = ToolCtx::from_map(BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                anima_dir.to_string_lossy().into_owned(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                tmp.path().to_string_lossy().into_owned(),
            ),
        ]))
        .unwrap();
        let state = ServerState::new(ctx);
        let response = handle_message(
            &state,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {}},
            }),
        )
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(response["result"]["serverInfo"]["name"], "aw");
        assert_eq!(response["result"]["serverInfo"]["version"], "1.30.0");
        assert_eq!(
            response["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        let ping =
            handle_message(&state, &json!({"jsonrpc":"2.0","id":2,"method":"ping"})).unwrap();
        assert_eq!(ping["result"], json!({}));
    }

    #[test]
    fn python_repr_renders_dicts_like_str_args() {
        assert_eq!(
            py_repr(&json!({"task_id": "t1", "waiting": false, "count": 2})),
            "{'task_id': 't1', 'waiting': False, 'count': 2}"
        );
    }
}
