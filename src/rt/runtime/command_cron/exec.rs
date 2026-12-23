//! One cron command execution, ported from v1
//! `core/anima/lifecycle.py` (`run_cron_command` / `_run_cron_command_inner`).

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;

use super::CommandResult;
use super::cron_log::CronLogger;
use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::assets::t;
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::mcp::registry::all_tools;
use crate::rt::state::now_local;

pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_TOOL_OUTPUT_BYTES: usize = 50_000;
const PREVIEW_CHARS: usize = 1000;
const ERROR_MESSAGE_CHARS: usize = 200;

#[derive(Clone)]
pub struct ExecuteOptions {
    pub timeout: Duration,
    pub clock: Clock,
    pub env: Option<BTreeMap<String, String>>,
    pub dispatcher: Option<Vec<String>>,
    /// Serialize with `background_lock` before executing (v1 background lock).
    pub serialize: bool,
    pub background_lock: Option<Arc<Mutex<()>>>,
}

impl Default for ExecuteOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_COMMAND_TIMEOUT,
            clock: Arc::new(now_local),
            env: None,
            dispatcher: None,
            serialize: true,
            background_lock: None,
        }
    }
}

struct ProcessGroupGuard {
    pid: i32,
    armed: bool,
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.armed {
            unsafe {
                libc::killpg(self.pid, libc::SIGKILL);
            }
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn format_timeout_seconds(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    format!("{seconds}")
}

pub(crate) enum ProcessWaitOutcome {
    Exited {
        stdout: String,
        stderr: String,
        exit_code: i32,
    },
    TimedOut,
}

/// Spawn `command` in its own process group and wait for completion or timeout.
///
/// On timeout the whole process group is killed and this returns promptly without joining
/// the stdout/stderr pipes, so a surviving grandchild cannot block the caller.
pub(crate) async fn run_process_group(
    mut command: Command,
    timeout: Duration,
) -> std::io::Result<ProcessWaitOutcome> {
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let pid = child.id().unwrap_or(0) as i32;
    let mut guard = ProcessGroupGuard { pid, armed: true };
    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let wait_fut = async {
        let out_read = async {
            if let Some(pipe) = child_stdout.as_mut() {
                let _ = pipe.read_to_end(&mut out_buf).await;
            }
        };
        let err_read = async {
            if let Some(pipe) = child_stderr.as_mut() {
                let _ = pipe.read_to_end(&mut err_buf).await;
            }
        };
        let (_, _, wait_res) = tokio::join!(out_read, err_read, child.wait());
        wait_res
    };
    match tokio::time::timeout(timeout, wait_fut).await {
        Ok(wait_res) => {
            guard.armed = false;
            let status = wait_res?;
            let stdout = String::from_utf8_lossy(&out_buf).into_owned();
            let stderr = String::from_utf8_lossy(&err_buf).into_owned();
            let exit_code = status
                .code()
                .unwrap_or_else(|| status.signal().map(|s| -s).unwrap_or(0));
            Ok(ProcessWaitOutcome::Exited {
                stdout,
                stderr,
                exit_code,
            })
        }
        Err(_) => {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            guard.armed = false;
            Ok(ProcessWaitOutcome::TimedOut)
        }
    }
}

fn exception_name(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

fn tool_truncate_output(output: &str) -> String {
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

/// Hex SHA-1 for v1 thread ids (`hashlib.sha1(...).hexdigest()`), shared by the cron and
/// task lanes.
pub(crate) fn sha1_hex(input: &[u8]) -> String {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *word = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

/// `_cron_thread_id` (`core/anima/lifecycle.py:60-72`).
pub fn cron_thread_id(task_name: &str) -> String {
    let safe_name: String = task_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let thread_id = format!("cron-{safe_name}");
    if thread_id.chars().count() <= 36 && task_name.is_ascii() {
        return thread_id;
    }
    let digest = &sha1_hex(task_name.as_bytes())[..10];
    let max_head = 36usize
        .saturating_sub("cron--".len())
        .saturating_sub(digest.len());
    let head = safe_name
        .trim_matches('_')
        .chars()
        .take(max_head)
        .collect::<String>();
    let head = head.trim_end_matches('_');
    if head.is_empty() {
        format!("cron-{digest}")
    } else {
        format!("cron-{head}-{digest}")
    }
}

/// Build the child environment (`TaskRunnerSupervisor.build_cron_command_environment`).
/// `base` is normally the current process environment.
pub fn build_cron_environment_from(
    anima_dir: &Path,
    root_epoch: &str,
    base: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    for (key, value) in base {
        env.insert(key.clone(), value.clone());
    }
    let urls: Vec<(String, String)> = env
        .iter()
        .filter(|(key, _)| is_anima_url_key(key))
        .map(|(k, v)| (k.clone(), v.trim().to_string()))
        .collect();
    for (key, _) in &urls {
        env.remove(key);
    }
    for (key, value) in urls {
        if !value.is_empty() {
            env.insert(key, value);
        }
    }
    let root = anima_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(anima_dir);
    let anima_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    env.insert(
        "ANIMAWORKS_DATA_DIR".into(),
        root.to_string_lossy().into_owned(),
    );
    env.insert("ANIMAWORKS_ANIMA_NAME".into(), anima_name.to_string());
    env.insert(
        "ANIMAWORKS_ANIMA_DIR".into(),
        anima_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "ANIMAWORKS_TASK_IPC_PATH".into(),
        root.join("run")
            .join("sockets")
            .join(format!("{anima_name}.task-v2.sock"))
            .to_string_lossy()
            .into_owned(),
    );
    env.insert("ANIMAWORKS_TASK_ROOT_EPOCH".into(), root_epoch.to_string());
    env.insert("ANIMAWORKS_TASK_ATTEMPT".into(), "1".into());
    env.insert("ANIMAWORKS_TASK_DISPLAY_LANE".into(), "background".into());
    env.insert(
        "ANIMAWORKS_TASK_ROOT_PID".into(),
        std::process::id().to_string(),
    );
    env
}

fn is_anima_url_key(key: &str) -> bool {
    key.starts_with("ANIMAWORKS_") && key.ends_with("_URL")
}

/// Default child environment from the current process environment.
pub fn build_cron_environment(anima_dir: &Path, root_epoch: &str) -> BTreeMap<String, String> {
    let base: BTreeMap<String, String> = std::env::vars().collect();
    build_cron_environment_from(anima_dir, root_epoch, &base)
}

fn log_command_error(anima_dir: &Path, clock: &Clock, exc_name: &str, message: &str) {
    let logger = ActivityLogger::with_clock_arc(anima_dir, clock.clone());
    let mut meta = Map::new();
    meta.insert("phase".into(), json!("run_cron_command"));
    meta.insert(
        "error".into(),
        json!(truncate_chars(message, ERROR_MESSAGE_CHARS)),
    );
    let fields = ActivityFields {
        summary: t("anima.cron_cmd_error", &[("exc", exc_name)]),
        meta,
        safe: true,
        ..ActivityFields::default()
    };
    let _ = logger.log("error", fields);
}

/// `run_cron_command` (`core/anima/lifecycle.py:410-530`).
pub async fn execute_command(
    anima_dir: &Path,
    task_name: &str,
    command: Option<&str>,
    tool: Option<&str>,
    args: Option<&Value>,
    options: &ExecuteOptions,
) -> Result<CommandResult> {
    let start = Instant::now();
    let _lock_guard = if options.serialize {
        match &options.background_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        }
    } else {
        None
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    let exit_code: i32;
    let mut error_activity: Option<(String, String)> = None;
    let command_text = command.filter(|c| !c.is_empty());
    let tool_text = tool.filter(|t| !t.is_empty());

    if let Some(command_text) = command_text {
        let mut child_cmd =
            if let Some(dispatcher) = options.dispatcher.as_ref().filter(|d| !d.is_empty()) {
                let mut c = Command::new(&dispatcher[0]);
                c.args(&dispatcher[1..]);
                c
            } else {
                let mut c = Command::new("/bin/sh");
                c.arg("-c").arg(command_text);
                c
            };
        if let Some(env) = options.env.as_ref() {
            child_cmd.env_clear();
            child_cmd.envs(env);
        }
        match run_process_group(child_cmd, options.timeout).await {
            Ok(ProcessWaitOutcome::Exited {
                stdout: out_s,
                stderr: err_s,
                exit_code: code,
            }) => {
                stdout = out_s;
                stderr = err_s;
                exit_code = code;
            }
            Ok(ProcessWaitOutcome::TimedOut) => {
                stdout = String::new();
                stderr = format!(
                    "TimeoutError: cron command exceeded {}s limit",
                    format_timeout_seconds(options.timeout)
                );
                exit_code = 1;
            }
            Err(err) => {
                let exc_name = exception_name(&err);
                let message = err.to_string();
                stderr = format!("{exc_name}: {message}");
                exit_code = 1;
                error_activity = Some((exc_name.to_string(), message));
            }
        }
    } else if let Some(tool_name) = tool_text {
        let root = anima_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(anima_dir);
        let anima_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut env_map: BTreeMap<String, String> = options
            .env
            .clone()
            .unwrap_or_else(|| std::env::vars().collect());
        env_map
            .entry("ANIMAWORKS_DATA_DIR".into())
            .or_insert_with(|| root.to_string_lossy().into_owned());
        env_map
            .entry("ANIMAWORKS_ANIMA_NAME".into())
            .or_insert_with(|| anima_name.to_string());
        env_map
            .entry("ANIMAWORKS_ANIMA_DIR".into())
            .or_insert_with(|| anima_dir.to_string_lossy().into_owned());
        env_map.insert("ANIMAWORKS_SESSION_TYPE".into(), "cron".into());
        env_map.insert("ANIMAWORKS_THREAD_ID".into(), cron_thread_id(task_name));
        env_map.insert("ANIMAWORKS_TRIGGER".into(), format!("cron:{task_name}"));
        match cron_tool_ctx(env_map) {
            Ok(mut ctx) => {
                ctx.fixed_now = Some((options.clock)());
                let found = all_tools()
                    .into_iter()
                    .find(|(name, _)| *name == tool_name)
                    .map(|(_, handler)| handler);
                match found {
                    None => {
                        stdout = format!("Unknown tool: {tool_name}");
                        exit_code = 0;
                    }
                    Some(handler) => {
                        let empty = json!({});
                        let tool_args = args.unwrap_or(&empty);
                        match handler(&mut ctx, tool_args) {
                            Ok(output) => {
                                stdout = tool_truncate_output(&output);
                                exit_code = 0;
                            }
                            Err(err) => {
                                let message = format!("Tool execution failed: {tool_name}: {err}");
                                stderr = format!("ToolExecutionError: {message}");
                                exit_code = 1;
                                error_activity = Some(("ToolExecutionError".into(), message));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                let message = err.to_string();
                stderr = format!("ToolExecutionError: {message}");
                exit_code = 1;
                error_activity = Some(("ToolExecutionError".into(), message));
            }
        }
    } else {
        stderr = "Neither command nor tool specified".into();
        exit_code = 1;
    }

    if let Some((exc_name, message)) = error_activity {
        log_command_error(anima_dir, &options.clock, &exc_name, &message);
    }

    let duration_ms = start.elapsed().as_millis() as i64;
    CronLogger::with_clock_arc(anima_dir, options.clock.clone()).append_cron_command_log(
        task_name,
        exit_code,
        &stdout,
        &stderr,
        duration_ms,
    )?;

    let mut meta = Map::new();
    meta.insert("task_name".into(), json!(task_name));
    meta.insert("exit_code".into(), json!(exit_code));
    meta.insert("command".into(), json!(command.unwrap_or("")));
    meta.insert("tool".into(), json!(tool.unwrap_or("")));
    let fields = ActivityFields {
        summary: t("anima.cron_cmd_summary", &[("task", task_name)]),
        meta,
        ..ActivityFields::default()
    };
    let logger = ActivityLogger::with_clock_arc(anima_dir, options.clock.clone());
    logger.log("cron_executed", fields)?;

    Ok(CommandResult {
        task: task_name.to_string(),
        exit_code,
        stdout: truncate_chars(&stdout, PREVIEW_CHARS),
        stderr: truncate_chars(&stderr, PREVIEW_CHARS),
        duration_ms,
    })
}

/// The tool context of a `type: tool` cron run. v1 `lifecycle.py` 577-579 binds the cron
/// runtime session and then calls `set_session_origin(ORIGIN_SYSTEM)`, so outgoing messages
/// and task submissions from the tool carry the system origin.
pub(super) fn cron_tool_ctx(
    env_map: std::collections::BTreeMap<String, String>,
) -> anyhow::Result<ToolCtx> {
    let mut ctx = ToolCtx::from_map(env_map)?;
    ctx.session_origin = crate::rt::triggers::trust::ORIGIN_SYSTEM.to_string();
    ctx.session_origin_chain = Vec::new();
    Ok(ctx)
}
