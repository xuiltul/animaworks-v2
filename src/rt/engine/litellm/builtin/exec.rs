//! Bash / execute_command ported from v1 `core/tooling/handler_exec.py`.
use super::{ToolContext, arg_str, error_result};
use serde_json::Value;
use std::fs;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::process::Command;

static BG_COUNTER: AtomicU64 = AtomicU64::new(0);
const FG_TIMEOUT_DEFAULT: u64 = 120;
const BG_TIMEOUT_DEFAULT: u64 = 1800;
const CMD_TRUNCATE_BYTES: usize = 10_000;
const CMD_HEAD_BYTES: usize = 5_000;
const CMD_TAIL_BYTES: usize = 3_000;

fn needs_shell(command: &str) -> bool {
    command.contains('|')
        || command.contains("&&")
        || command.contains('>')
        || command.contains('<')
}

fn command_cwd<'a>(ctx: &'a ToolContext<'_>) -> &'a std::path::Path {
    if ctx.cwd.as_os_str().is_empty() {
        ctx.anima_dir
    } else {
        ctx.cwd
    }
}

/// v1 `handler_exec._build_command_env`: the inherited environment plus
/// `update_workspace_env` (scratch dir for this session or task, package caches,
/// board reply channels and run triggers).
pub(crate) fn build_env(ctx: &ToolContext<'_>) -> Vec<(String, String)> {
    let mut env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    for (key, value) in &ctx.request_env {
        env.insert(key.clone(), value.clone());
    }
    let runtime = &ctx.runtime_env;
    let session_type = if runtime.session_type.is_empty() {
        crate::rt::prompt::session::resolve_runtime_session_type(ctx.trigger).to_string()
    } else {
        runtime.session_type.clone()
    };
    let task_id = crate::rt::engine::workspace::task_id_from_identity(&runtime.task_identity)
        .or_else(|| ctx.trigger.strip_prefix("task:").map(str::to_string));
    if let Err(error) = crate::rt::engine::run_env::update_workspace_env_map(
        &mut env,
        ctx.anima_dir,
        &session_type,
        task_id.as_deref(),
        runtime,
    ) {
        eprintln!("workspace env for {}: {error:#}", ctx.anima_dir.display());
    }
    env.into_iter().collect()
}

fn decode_lossy_ignore(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let mut out = Vec::new();
            let mut rest = bytes;
            while !rest.is_empty() {
                match std::str::from_utf8(rest) {
                    Ok(s) => {
                        out.extend_from_slice(s.as_bytes());
                        break;
                    }
                    Err(err) => {
                        let valid = err.valid_up_to();
                        out.extend_from_slice(&rest[..valid]);
                        let skip = err.error_len().unwrap_or(rest.len() - valid).max(1);
                        rest = &rest[valid + skip..];
                    }
                }
            }
            String::from_utf8_lossy(&out).into_owned()
        }
    }
}

fn truncate_output(output: String) -> String {
    let encoded = output.as_bytes();
    if encoded.len() <= CMD_TRUNCATE_BYTES {
        return output;
    }
    let head = decode_lossy_ignore(&encoded[..CMD_HEAD_BYTES.min(encoded.len())]);
    let tail = decode_lossy_ignore(&encoded[encoded.len() - CMD_TAIL_BYTES..]);
    format!(
        "{head}\n\n... [truncated: {} bytes total] ...\n\n{tail}",
        encoded.len()
    )
}

fn check_command(ctx: &mut ToolContext<'_>, command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return Some(error_result("PermissionDenied", "Empty command", None, ""));
    }
    let policy_cwd = command_cwd(ctx);
    let policy_ctx =
        match crate::command_policy::load_context(ctx.anima_dir, Some(policy_cwd), None) {
            Ok(c) => c,
            Err(e) => {
                let msg = crate::rt::assets::t(
                    "tooling.command_policy_check_failed",
                    &[("error", e.to_string().as_str())],
                );
                return Some(error_result("PermissionDenied", &msg, None, ""));
            }
        };
    let decision = crate::command_policy::evaluate(command, &policy_ctx);
    if let Some(hit) = &decision.injection_hit {
        crate::command_policy::record_injection_hit(command, &policy_ctx, hit, ctx.trigger);
    }
    if decision.allowed {
        return None;
    }
    if decision.layer == "injection" {
        return Some(error_result(
            "PermissionDenied",
            &decision.reason,
            None,
            "Use pipes (|) or logical operators (&&) instead of semicolons. Avoid embedded newlines.",
        ));
    }
    if decision.layer == "allowlist" {
        return Some(error_result(
            "PermissionDenied",
            &decision.reason,
            Some(("allowed_commands", serde_json::json!(policy_ctx.allow))),
            "",
        ));
    }
    Some(error_result("PermissionDenied", &decision.reason, None, ""))
}

pub async fn bash(ctx: &mut ToolContext<'_>, args: &Value) -> String {
    let command = arg_str(args, "command");
    if let Some(err) = check_command(ctx, command) {
        return err;
    }
    if args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let timeout = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(BG_TIMEOUT_DEFAULT);
        return start_background(ctx, command, timeout);
    }
    let timeout = args
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(FG_TIMEOUT_DEFAULT);
    let use_shell = needs_shell(command);
    let mut cmd = if use_shell {
        let mut c = Command::new("/bin/bash");
        c.arg("-c").arg(command);
        c
    } else {
        let Some(argv) = shlex::split(command) else {
            return error_result(
                "InvalidArguments",
                "Error parsing command: No closing quotation",
                None,
                "",
            );
        };
        if argv.is_empty() {
            return error_result(
                "ExecutionError",
                "Error executing command: empty argv",
                None,
                "",
            );
        }
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(command_cwd(ctx))
        .env_clear()
        .envs(build_env(ctx))
        .kill_on_drop(true);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return error_result(
                "ExecutionError",
                &format!("Error executing command: {e}"),
                None,
                "",
            );
        }
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(timeout),
        child.wait_with_output(),
    )
    .await;
    match result {
        Err(_) => error_result(
            "Timeout",
            &format!("Command timed out after {timeout}s"),
            None,
            "Increase timeout or use background=true for long-running commands",
        ),
        Ok(Err(e)) => error_result(
            "ExecutionError",
            &format!("Error executing command: {e}"),
            None,
            "",
        ),
        Ok(Ok(output)) => {
            let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.is_empty() {
                text.push_str("\n[stderr]\n");
                text.push_str(&stderr);
            }
            let text = truncate_output(text);
            if text.is_empty() {
                let code = output.status.code().unwrap_or(-1);
                format!("(exit code {code})")
            } else {
                text
            }
        }
    }
}

fn start_background(ctx: &ToolContext<'_>, command: &str, timeout: u64) -> String {
    let output_dir = ctx.anima_dir.join("state").join("cmd_output");
    if let Err(e) = fs::create_dir_all(&output_dir) {
        return error_result(
            "ExecutionError",
            &format!("Failed to start background command: {e}"),
            None,
            "",
        );
    }
    let counter = BG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let cmd_id = format!("bg_{millis}_{counter}");
    let output_path = output_dir.join(format!("{cmd_id}.txt"));
    let file = match fs::File::create(&output_path) {
        Ok(f) => f,
        Err(e) => {
            return error_result(
                "ExecutionError",
                &format!("Failed to start background command: {e}"),
                None,
                "",
            );
        }
    };
    let stdout = match file.try_clone() {
        Ok(f) => Stdio::from(f),
        Err(e) => {
            return error_result(
                "ExecutionError",
                &format!("Failed to start background command: {e}"),
                None,
                "",
            );
        }
    };
    let stderr = match file.try_clone() {
        Ok(f) => Stdio::from(f),
        Err(e) => {
            return error_result(
                "ExecutionError",
                &format!("Failed to start background command: {e}"),
                None,
                "",
            );
        }
    };
    let use_shell = needs_shell(command);
    let mut cmd = if use_shell {
        let mut c = Command::new("/bin/bash");
        c.arg("-c").arg(command);
        c
    } else {
        let Some(argv) = shlex::split(command) else {
            return error_result(
                "InvalidArguments",
                "Error parsing command: No closing quotation",
                None,
                "",
            );
        };
        if argv.is_empty() {
            return error_result(
                "ExecutionError",
                "Failed to start background command: empty argv",
                None,
                "",
            );
        }
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .current_dir(command_cwd(ctx))
        .env_clear()
        .envs(build_env(ctx));
    match cmd.spawn() {
        Ok(_child) => {
            let _ = timeout;
            format!(
                "{{\"status\":\"background\",\"cmd_id\":\"{cmd_id}\",\"output_file\":{}}}",
                serde_json::to_string(&output_path.display().to_string()).unwrap_or_default()
            )
        }
        Err(e) => error_result(
            "ExecutionError",
            &format!("Failed to start background command: {e}"),
            None,
            "",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::litellm::config::{Config, ModelConfig};
    use serde_json::json;
    use tempfile::tempdir;

    fn fixture() -> (tempfile::TempDir, Config, ModelConfig) {
        let tmp = tempdir().unwrap();
        let data = tmp.path();
        let anima = data.join("animas/alice");
        std::fs::create_dir_all(&anima).unwrap();
        std::fs::write(data.join("config.json"), r#"{"credentials":{}}"#).unwrap();
        std::fs::write(
            anima.join("permissions.json"),
            r#"{"commands":{"allow_all":true}}"#,
        )
        .unwrap();
        (
            tmp,
            Config::default(),
            ModelConfig {
                model: "x".into(),
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn bash_runs_and_reports_stderr_and_exit_code() {
        let (tmp, cfg, mc) = fixture();
        let anima = tmp.path().join("animas/alice");
        let mut cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "test",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        };
        let out = bash(&mut cx, &json!({"command": "printf hello"})).await;
        assert_eq!(out, "hello");
        let out = bash(&mut cx, &json!({"command": "true"})).await;
        assert_eq!(out, "(exit code 0)");
        let out = bash(&mut cx, &json!({"command": "printf err >&2; false"})).await;
        assert_eq!(out, "\n[stderr]\nerr");
        let out = bash(&mut cx, &json!({"command": "printf 'a;b'"})).await;
        assert!(out.contains("\"error_type\":\"PermissionDenied\"") || out == "a;b");
    }

    #[tokio::test]
    async fn bash_inherits_request_env_over_process_env() {
        let (tmp, cfg, mc) = fixture();
        let anima = tmp.path().join("animas/alice");
        let mut cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "test",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: vec![
                ("ANIMAWORKS_PROCESS_ROLE".to_string(), "anima".to_string()),
                (
                    "ANIMAWORKS_INTERNAL_AUTH".to_string(),
                    "request-token".to_string(),
                ),
            ],
        };
        // macOS printenv takes one name per call; no shell is involved, like v1 (shlex argv).
        let role = bash(
            &mut cx,
            &json!({"command": "printenv ANIMAWORKS_PROCESS_ROLE"}),
        )
        .await;
        let auth = bash(
            &mut cx,
            &json!({"command": "printenv ANIMAWORKS_INTERNAL_AUTH"}),
        )
        .await;
        assert_eq!(role, "anima\n");
        assert_eq!(auth, "request-token\n");
    }

    #[tokio::test]
    async fn bash_policy_denies_injection_and_empty() {
        let (tmp, cfg, mc) = fixture();
        let anima = tmp.path().join("animas/alice");
        std::fs::write(
            anima.join("permissions.json"),
            r#"{"commands":{"allow_all":false,"deny":["rm"],"allow":["printf"]}}"#,
        )
        .unwrap();
        let mut cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "test",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        };
        let out = bash(&mut cx, &json!({"command": "rm -rf x"})).await;
        assert!(out.contains("\"error_type\":\"PermissionDenied\""));
        let out = bash(&mut cx, &json!({"command": "ls"})).await;
        assert!(out.contains("allowed_commands"));
        let out = bash(&mut cx, &json!({"command": "   "})).await;
        assert!(out.contains("\"message\":\"Empty command\""));
        std::fs::write(
            tmp.path().join("permissions.global.json"),
            r#"{"injection_patterns":[{"name":"semi","pattern":"; ","reason":"semicolon"}],"sdk_bash_injection":{"mode":"enforce"}}"#,
        )
        .unwrap();
        let out = bash(&mut cx, &json!({"command": "printf a; printf b"})).await;
        assert!(out.contains("\"suggestion\":\"Use pipes"));
    }
}
