//! Model execution engines (v1 `core/execution/engines/*`). Each engine lives in its own
//! submodule and exposes `pub async fn run(req: &RunRequest, sink: &mut dyn EventSink)
//! -> anyhow::Result<RunOutcome>`; `run()` below dispatches on the execution mode.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// v1 execution mode letters (`status.json` `execution_mode`, `fallback_models` prefixes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Claude Code CLI (v1 Claude Agent SDK).
    S,
    /// Codex CLI.
    C,
    /// OpenAI-compatible chat completions tool loop (v1 LiteLLM).
    A,
    /// Grok CLI (ACP).
    X,
    /// Antigravity `agy` CLI.
    Y,
}

impl Mode {
    pub fn parse(letter: &str) -> Option<Mode> {
        match letter.trim().to_ascii_lowercase().as_str() {
            "s" => Some(Mode::S),
            "c" => Some(Mode::C),
            "a" | "b" => Some(Mode::A),
            "x" => Some(Mode::X),
            "y" => Some(Mode::Y),
            _ => None,
        }
    }
    pub fn letter(self) -> &'static str {
        match self {
            Mode::S => "s",
            Mode::C => "c",
            Mode::A => "a",
            Mode::X => "x",
            Mode::Y => "y",
        }
    }
}

/// How to start the anima's `aw` MCP server (stdio). Built by the runtime.
#[derive(Debug, Clone, Default)]
pub struct McpLaunch {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub anima: String,
    pub anima_dir: PathBuf,
    pub data_dir: PathBuf,
    pub mode: Mode,
    /// Model id as in v1 config, e.g. `codex/gpt-6.3-astra`, `claude-opus-5-5`,
    /// `openai/deepseek-v4.1-flash-1017`, `grok/grok-4.7`, `agy/gemini-4-neon`.
    pub model: String,
    /// v1 credential name (`config.json` `credentials.<name>`), if any.
    pub credential: Option<String>,
    /// `low` | `medium` | `high` | `xhigh` (v1 `thinking_effort`).
    pub thinking_effort: Option<String>,
    /// The person picked `thinking_effort` for this message, so it beats credential and
    /// models.json values.
    pub effort_override: bool,
    pub system_prompt: String,
    pub user_prompt: String,
    /// Working directory of the run (task workspace or the anima directory).
    pub cwd: PathBuf,
    /// v1 trigger string (`chat`, `inbox:rin`, `heartbeat`, `cron:x`, `task:id`).
    pub trigger: String,
    /// v1 session type (`chat`, `inbox`, `heartbeat`, `cron`, `task`).
    pub session_type: String,
    pub thread_id: String,
    /// Resume the engine's stored session for this (session_type, thread) when one exists
    /// (v1 does this for chat only).
    pub resume: bool,
    /// Streaming run (v1 `run_cycle_streaming`); LiteLLM emits `context_update` only then.
    pub streaming: bool,
    /// Background worker slot (v1 `.codex_home/workers/{slot}`), None for main lanes.
    pub worker_slot: Option<usize>,
    /// Abort when no output arrives for this long (v1 idle timeout 1200 s).
    pub idle_timeout: Duration,
    /// Prior OpenAI chat messages to seed the conversation with (v1 Mode A continuity).
    pub prior_messages: Vec<serde_json::Value>,
    /// v1 `images` (`ImageData` list: base64 `data` and `media_type`) for multimodal input.
    pub images: Vec<serde_json::Value>,
    /// Per-run deadline (v1 `run_deadline`).
    pub deadline: Option<std::time::Instant>,
    /// Caller-set flag requesting interruption of the run.
    pub interrupt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub mcp: McpLaunch,
    /// Extra environment for the engine process (workspace/GitHub identity, server URL).
    pub env: Vec<(String, String)>,
}

/// Streaming events, mirrored into the activity log by the runtime.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    Session(String),
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    },
    /// Codex-only streamed `usage` delta (v1 `usage_event(delta.to_dict())`).
    /// Internal totals stay in `Event::Usage`.
    UsageChunk {
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    },
    ThinkingStart,
    ThinkingDelta(String),
    ThinkingEnd,
    ToolDetail {
        id: String,
        name: String,
        detail: String,
    },
    ContextUpdate {
        context_usage_ratio: f64,
        input_tokens: u64,
        context_window: i64,
        threshold: f64,
    },
    /// A steered user line was replayed by the Claude CLI (read, not yet answered).
    SteerRead {
        ts: String,
    },
    /// A steered user line was never replayed by the Claude CLI.
    SteerLost {
        ts: String,
        message: String,
    },
}

pub trait EventSink: Send {
    fn event(&mut self, event: Event);

    /// Active Mode S stream steering handle, when the caller registered one.
    fn message_injection(&self) -> Option<Arc<MessageInjector>> {
        None
    }
}

impl EventSink for Vec<Event> {
    fn event(&mut self, event: Event) {
        self.push(event)
    }
}

/// One JSON user message line as sent on the Claude CLI stream-json stdin (v1 SDK shape).
pub(crate) fn user_stdin_line(prompt: &str, images: &[serde_json::Value]) -> String {
    let uuid = uuid::Uuid::new_v4().to_string();
    user_stdin_line_with_uuid(prompt, images, &uuid)
}

fn user_stdin_line_with_uuid(
    prompt: &str,
    images: &[serde_json::Value],
    uuid: &str,
) -> String {
    let content = if images.is_empty() {
        serde_json::Value::String(prompt.to_string())
    } else {
        let mut blocks: Vec<serde_json::Value> = images
            .iter()
            .map(|image| {
                serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": image.get("media_type").cloned().unwrap_or_else(|| serde_json::json!("")),
                        "data": image.get("data").cloned().unwrap_or_else(|| serde_json::json!("")),
                    }
                })
            })
            .collect();
        blocks.push(serde_json::json!({"type": "text", "text": prompt}));
        serde_json::Value::Array(blocks)
    };
    let line = serde_json::json!({
        "type": "user",
        "uuid": uuid,
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
        "session_id": "",
    });
    format!("{line}\n")
}

/// Commands sent to the Claude CLI writer task while its stdin stays open (Mode S steering).
pub(crate) enum StdinCommand {
    Line(String),
    Close,
}

struct PendingSteer {
    uuid: String,
    ts: String,
    message: String,
}

/// How long an accepted line may stay unread after a result before it counts as lost.
const STEER_READ_GRACE: Duration = Duration::from_secs(60);

struct InjectorState {
    sender: Option<tokio::sync::mpsc::UnboundedSender<StdinCommand>>,
    pending: Vec<PendingSteer>,
    /// When a result arrived with lines still unread. The CLI reads stdin between steps, so a
    /// long tool call can hold a line for minutes; only silence after a result means loss.
    unread_since: Option<tokio::time::Instant>,
}

/// Per-run handle that lets a chat message be injected into the active Claude CLI stream
/// (v1 `ClaudeAgent.inject_message` / `_active_client`).
///
/// The CLI answers a message injected during tool execution in the same result, but a message
/// injected while assistant text is being written (or just before the first result) produces a
/// second assistant message and a second result about a second later. `--replay-user-messages`
/// reports when each line was read, so the run keeps reading while any accepted line has not
/// yet been replayed and ends at the result after all of them were read.
pub(crate) struct MessageInjector {
    inner: Mutex<InjectorState>,
}

impl MessageInjector {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(InjectorState {
                sender: None,
                pending: Vec::new(),
                unread_since: None,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, InjectorState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new engine attempt owns the writer.
    pub(crate) fn register(&self, sender: tokio::sync::mpsc::UnboundedSender<StdinCommand>) {
        let mut state = self.lock_state();
        state.sender = Some(sender);
        state.pending.clear();
        state.unread_since = None;
    }

    pub(crate) fn inject(&self, message: &str) -> bool {
        self.inject_with(message, &[], "").is_some()
    }

    /// Accept one user line while tracking its UUID until the CLI replays it.
    pub(crate) fn inject_with(
        &self,
        message: &str,
        images: &[serde_json::Value],
        ts: &str,
    ) -> Option<String> {
        let mut state = self.lock_state();
        let sender = state.sender.clone()?;
        let uuid = uuid::Uuid::new_v4().to_string();
        let line = user_stdin_line_with_uuid(message, images, &uuid);
        if sender.send(StdinCommand::Line(line)).is_err() {
            return None;
        }
        state.pending.push(PendingSteer {
            uuid: uuid.clone(),
            ts: ts.to_string(),
            message: message.to_string(),
        });
        Some(uuid)
    }

    /// Mark a replayed user line as read; returns its timestamp when it was tracked.
    pub(crate) fn mark_replay(&self, uuid: &str) -> Option<String> {
        let mut state = self.lock_state();
        let index = state.pending.iter().position(|p| p.uuid == uuid)?;
        // Reading a line starts another turn, which ends with its own result.
        state.unread_since = None;
        Some(state.pending.remove(index).ts)
    }

    /// At a result: keep reading while any accepted line is still unread.
    pub(crate) fn on_result(&self) -> bool {
        let mut state = self.lock_state();
        if !state.pending.is_empty() {
            state.unread_since = Some(tokio::time::Instant::now());
            return true;
        }
        if let Some(sender) = state.sender.take() {
            let _ = sender.send(StdinCommand::Close);
        }
        false
    }

    pub(crate) fn send_control_request(&self) -> bool {
        let sender = {
            let state = self.lock_state();
            let Some(sender) = state.sender.clone() else {
                return false;
            };
            sender
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let line = format!(
            "{}\n",
            serde_json::json!({
                "type": "control_request",
                "request_id": request_id,
                "request": {"subtype": "interrupt"},
            })
        );
        sender.send(StdinCommand::Line(line)).is_ok()
    }

    pub(crate) fn pending_deadline(&self) -> Option<tokio::time::Instant> {
        let state = self.lock_state();
        if state.pending.is_empty() {
            return None;
        }
        state.unread_since.map(|since| since + STEER_READ_GRACE)
    }

    /// Remove pending messages that stayed unread after a result.
    pub(crate) fn expire_pending(&self, now: tokio::time::Instant) -> Vec<(String, String)> {
        let mut state = self.lock_state();
        if state
            .unread_since
            .is_none_or(|since| since + STEER_READ_GRACE > now)
        {
            return Vec::new();
        }
        state.unread_since = None;
        state
            .pending
            .drain(..)
            .map(|p| (p.ts, p.message))
            .collect()
    }

    pub(crate) fn drain_pending(&self) -> Vec<(String, String)> {
        let mut state = self.lock_state();
        let lost = state
            .pending
            .drain(..)
            .map(|p| (p.ts, p.message))
            .collect();
        if let Some(sender) = state.sender.take() {
            let _ = sender.send(StdinCommand::Close);
        }
        lost
    }

    /// At the run's result: close stdin and release the writer atomically, so no later
    /// injection is accepted (v1 clears `_active_client` when the stream ends).
    pub(crate) fn close(&self) {
        let mut state = self.lock_state();
        state.pending.clear();
        if let Some(sender) = state.sender.take() {
            let _ = sender.send(StdinCommand::Close);
        }
    }

    /// Clear the active writer on timeout, error, EOF, or attempt completion.
    pub(crate) fn deactivate(&self) {
        let mut state = self.lock_state();
        state.sender = None;
        state.pending.clear();
    }
}

/// Classified failure, used for model fallback (v1 `core/config/model_config.py`
/// `resolve_effective_model_config`, `core/execution/fallback_activity.py`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    RateLimited { retry_after: Option<Duration> },
    Busy,
    Unavailable,
    Timeout,
    Other(String),
}

/// Dispatch to the per-mode engine (v1 executor factory).
pub async fn run_engine(req: &RunRequest, sink: &mut dyn EventSink) -> anyhow::Result<RunOutcome> {
    match req.mode {
        Mode::A => litellm::run(req, sink).await,
        Mode::S => claude::run(req, sink).await,
        Mode::C => codex::run(req, sink).await,
        Mode::X => grok::run(req, sink).await,
        Mode::Y => agy::run(req, sink).await,
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    /// Final assistant text.
    pub text: String,
    pub tool_calls: usize,
    pub session_id: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Set when the run failed in a way the caller may retry with a fallback model.
    pub failure: Option<Failure>,
    /// v1 `failure_message` (e.g. `API Error: 529 overloaded`), when the engine captured one.
    pub failure_text: Option<String>,
    /// Terminal stop kind when the engine reports one (v1 `stop_kind`, e.g.
    /// `interrupted`, `runaway_halt`, `empty_response`, `normal`).
    pub stop_kind: Option<String>,
    /// v1 `result_message.num_turns` when the engine carries one.
    pub num_turns: i64,
    /// v1 `done` `truncated` flag.
    pub truncated: bool,
    /// v1 `done` `session_rotation_pending` flag.
    pub session_rotation_pending: bool,
    /// Original cause text for a Claude stream read error, when available.
    pub stream_disconnect_cause: Option<String>,
    /// Classified cause of a Claude stream read error, for v1 disconnect routing.
    pub stream_disconnect_reason: Option<crate::rt::runtime::fallback::FailoverReason>,
}

pub mod agy;
pub mod claude;
pub mod claude_config;
pub mod claude_failure;
mod claude_frontmatter;
pub mod claude_hook;
pub mod claude_options;
pub mod claude_policy;
pub mod claude_session;
pub mod claude_stream;
pub mod codex;
pub mod codex_config;
pub mod codex_env;
pub mod codex_events;
pub mod github_identity;
pub mod grok;
pub mod litellm;
pub mod process;
pub mod run_env;
pub mod tool_evidence;
mod tool_summary;
pub mod workspace;

#[cfg(test)]
mod engine_env_golden_tests;
