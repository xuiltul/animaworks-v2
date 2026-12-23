//! Command-type task execution (v1 `core/tasks/pending_executor.py:_dispatch_fn`).

use std::time::Duration;

use tokio::process::Command;

use crate::rt::runtime::command_cron::exec::{ProcessWaitOutcome, run_process_group};

pub(crate) enum CommandTaskOutcome {
    Completed(String),
    Failed(String),
}

pub(crate) const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(1800);

/// Build v1's `animaworks-tool` CLI argv for a command task.
pub(crate) fn build_argv(tool_name: &str, subcommand: &str, raw_args: &[String]) -> Vec<String> {
    let module_name = tool_name.split(':').next().unwrap_or(tool_name);
    let mut cmd = vec!["animaworks-tool".to_string(), module_name.to_string()];
    if !subcommand.is_empty() {
        cmd.push(subcommand.to_string());
    }
    cmd.extend(raw_args.iter().cloned());
    if !subcommand.is_empty() && raw_args.first().is_some_and(|arg| arg == subcommand) {
        cmd = vec!["animaworks-tool".to_string(), module_name.to_string()];
        cmd.extend(raw_args.iter().cloned());
    }
    cmd.push("-j".to_string());
    cmd
}

/// Run one command task in its own process group and map the outcome to v1's
/// `BackgroundTask` result/error strings.
pub(crate) async fn run_command_task(
    program: &str,
    composite_name: &str,
    argv: &[String],
    anima_dir: &str,
    data_dir: &str,
    child_env: &[(String, String)],
    timeout: Duration,
) -> CommandTaskOutcome {
    let mut command = Command::new(program);
    command.args(argv.iter().skip(1));
    command.envs(child_env.iter().map(|(key, value)| (key, value)));
    command.env("ANIMAWORKS_ANIMA_DIR", anima_dir);
    command.env("ANIMAWORKS_DATA_DIR", data_dir);
    match run_process_group(command, timeout).await {
        Ok(ProcessWaitOutcome::Exited {
            stdout,
            stderr,
            exit_code,
        }) => {
            if exit_code == 0 {
                CommandTaskOutcome::Completed(stdout.trim().to_string())
            } else {
                let stderr_trim = stderr.trim();
                let error_msg = if stderr_trim.is_empty() {
                    format!("Exit code {exit_code}")
                } else {
                    stderr_trim.to_string()
                };
                CommandTaskOutcome::Failed(format!(
                    "ToolExecutionError: Tool {composite_name} failed: {error_msg}"
                ))
            }
        }
        Ok(ProcessWaitOutcome::TimedOut) => CommandTaskOutcome::Failed(format!(
            "TimeoutExpired: Command '{}' timed out after {} seconds",
            python_repr_list(argv),
            python_timeout_seconds(timeout)
        )),
        Err(err) => {
            let name = match err.kind() {
                std::io::ErrorKind::NotFound => "FileNotFoundError",
                std::io::ErrorKind::PermissionDenied => "PermissionError",
                _ => "OSError",
            };
            CommandTaskOutcome::Failed(format!("{name}: {err}"))
        }
    }
}

fn python_timeout_seconds(timeout: Duration) -> String {
    if timeout.subsec_nanos() == 0 {
        timeout.as_secs().to_string()
    } else {
        timeout.as_secs_f64().to_string()
    }
}

fn python_repr_list(argv: &[String]) -> String {
    let parts: Vec<String> = argv.iter().map(|arg| python_repr_str(arg)).collect();
    format!("[{}]", parts.join(", "))
}

fn python_repr_str(value: &str) -> String {
    let has_single = value.contains('\'');
    let has_double = value.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}
