//! Mode S execution engine: runs the `claude` CLI directly in stream-json mode.
//!
//! The v1 engine drove the same binary through the Python Claude Agent SDK. Here the
//! argv, environment, hooks, MCP config and stream parsing are built directly; retry,
//! session persistence, failure classification and event mapping follow v1.
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use tokio::io::AsyncWriteExt;

use super::claude_config::{self, ClaudeConfig};
use super::claude_failure;
use super::claude_options;
use super::claude_session;
use super::claude_stream::StreamState;
use super::process;
use super::{Event, EventSink, Failure, RunOutcome, RunRequest};

const RESUME_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct AttemptResult {
    events: Vec<Event>,
    emitted_count: usize,
    stream_started: bool,
    text: String,
    tool_calls: usize,
    session_id: Option<String>,
    result_session_id: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    failure: Option<Failure>,
    failure_text: Option<String>,
    result_seen: bool,
    meaningful: bool,
    spawn_failed: bool,
    timed_out: bool,
    read_error: bool,
    interrupted: bool,
    stream_disconnect_cause: Option<String>,
    stream_disconnect_reason: Option<crate::rt::runtime::fallback::FailoverReason>,
    exit_code: Option<i32>,
    num_turns: i64,
}

fn spawn_failure() -> AttemptResult {
    AttemptResult {
        events: Vec::new(),
        emitted_count: 0,
        stream_started: false,
        text: "(no response)".to_string(),
        tool_calls: 0,
        session_id: None,
        result_session_id: None,
        input_tokens: 0,
        output_tokens: 0,
        failure: Some(Failure::Unavailable),
        failure_text: None,
        result_seen: false,
        meaningful: false,
        spawn_failed: true,
        timed_out: false,
        read_error: false,
        interrupted: false,
        stream_disconnect_cause: None,
        stream_disconnect_reason: None,
        exit_code: None,
        num_turns: 0,
    }
}

fn timeout_result(state: StreamState) -> AttemptResult {
    let meaningful = state.has_meaningful_event();
    let session_id = state.session_id.clone();
    let text = state.outcome_text();
    let tool_calls = state.tool_call_count();
    let (input_tokens, output_tokens) = state.usage_totals();
    let num_turns = state.num_turns();
    let events = state.finish();
    AttemptResult {
        events,
        emitted_count: 0,
        stream_started: false,
        text,
        tool_calls,
        session_id,
        result_session_id: None,
        input_tokens,
        output_tokens,
        failure: Some(Failure::Timeout),
        failure_text: None,
        result_seen: false,
        meaningful,
        spawn_failed: false,
        timed_out: true,
        read_error: false,
        interrupted: false,
        stream_disconnect_cause: None,
        stream_disconnect_reason: None,
        exit_code: None,
        num_turns,
    }
}

struct SinkEmitter {
    emitted: usize,
    started: bool,
}

impl SinkEmitter {
    fn new() -> Self {
        Self {
            emitted: 0,
            started: false,
        }
    }

    fn pump(&mut self, events: &[Event], sink: &mut dyn EventSink) {
        if self.emitted >= events.len() {
            return;
        }
        if !self.started {
            // Keep resume/auth retries from duplicating events already shown to the user.
            if !events[self.emitted..].iter().any(is_meaningful_event) {
                return;
            }
            self.started = true;
        }
        for event in &events[self.emitted..] {
            sink.event(event.clone());
        }
        self.emitted = events.len();
    }
}

fn is_meaningful_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::ToolUse { .. }
            | Event::ToolResult { .. }
            | Event::ToolDetail { .. }
    )
}

fn push_lost(state: &mut StreamState, lost: Vec<(String, String)>) {
    for (ts, message) in lost {
        state.events.push(Event::SteerLost { ts, message });
    }
}

fn build_tracker(
    req: &RunRequest,
    config: &ClaudeConfig,
    session_type: &str,
    thread_id: &str,
) -> crate::rt::engine::litellm::context::ContextTracker {
    let overrides = config.model_context_windows.clone();
    let context_window = crate::rt::prompt::context::resolve_context_window_in(
        &req.data_dir,
        &config.model,
        if overrides.is_empty() {
            None
        } else {
            Some(&overrides)
        },
    );
    let state = if session_type == "chat" {
        claude_session::load_state(&req.anima_dir, session_type, thread_id)
    } else {
        None
    };
    let mut tracker = crate::rt::engine::litellm::context::ContextTracker::new(
        &config.model,
        config.context_threshold,
        config.context_absolute_ceiling,
        state.as_ref().map(|s| s.baseline_tokens).unwrap_or(0),
        context_window,
    );
    tracker.context_window_overrides = overrides.into_iter().collect();
    tracker.anima_dir = Some(req.anima_dir.clone());
    tracker.session_type = if session_type == "chat" {
        session_type.to_string()
    } else {
        String::new()
    };
    tracker.thread_id = thread_id.to_string();
    if let Some(state) = state {
        tracker.session_id = state.session_id;
        tracker.session_created_at = state.created_at;
        tracker.session_last_ratio = state.last_ratio;
    }
    tracker
}

async fn write_stdin_loop(
    mut stdin: tokio::process::ChildStdin,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<super::StdinCommand>,
) {
    while let Some(command) = rx.recv().await {
        match command {
            super::StdinCommand::Line(line) => {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
            }
            super::StdinCommand::Close => break,
        }
    }
    let _ = stdin.shutdown().await;
}

async fn run_attempt(
    req: &RunRequest,
    config: &ClaudeConfig,
    resume: Option<&str>,
    resume_guard: bool,
    tracker: Option<&crate::rt::engine::litellm::context::ContextTracker>,
    injector: Option<&super::MessageInjector>,
    sink: &mut dyn EventSink,
) -> Result<AttemptResult> {
    let launch = claude_options::build(req, config, resume)?;
    let stdin = super::user_stdin_line(&req.user_prompt, &req.images);
    let mut writer_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut spawned = if let Some(injector) = injector {
        let mut spawned = match process::spawn_open(
            &launch.cli,
            &launch.args,
            &launch.cwd,
            &launch.env,
            req.idle_timeout,
        )
        .await
        {
            Ok(spawned) => spawned,
            Err(_) => return Ok(spawn_failure()),
        };
        let Some(pipe) = spawned.take_stdin() else {
            return Ok(spawn_failure());
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(super::StdinCommand::Line(stdin));
        injector.register(tx);
        writer_task = Some(tokio::spawn(write_stdin_loop(pipe, rx)));
        spawned
    } else {
        match process::spawn(
            &launch.cli,
            &launch.args,
            &launch.cwd,
            &launch.env,
            Some(&stdin),
            req.idle_timeout,
        )
        .await
        {
            Ok(spawned) => spawned,
            Err(_) => return Ok(spawn_failure()),
        }
    };

    let mut state = StreamState::new()
        .with_run(req)
        .with_tracker(tracker.cloned());
    let mut emitter = SinkEmitter::new();
    let interrupt = req.interrupt.as_deref();
    let mut timed_out = false;
    let mut read_error = false;
    let mut read_error_message: Option<String> = None;
    let mut interrupted = false;
    let mut first_guard = resume_guard;
    loop {
        if interrupt.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            interrupted = true;
            let control_sent = injector.is_some_and(|injector| injector.send_control_request());
            if control_sent {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let mut control_result_seen = false;
                loop {
                    let remaining =
                        deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match spawned.next_line_wait(remaining, None).await {
                        process::LineWait::Line(line) => {
                            let is_result = state.feed_line_with_replay(&line, injector);
                            emitter.pump(&state.events, sink);
                            if is_result {
                                control_result_seen = true;
                                break;
                            }
                        }
                        process::LineWait::Eof => {
                            control_result_seen = state.result_seen();
                            break;
                        }
                        process::LineWait::Timeout => break,
                        process::LineWait::Error(err) => {
                            read_error_message = Some(err.to_string());
                            break;
                        }
                        process::LineWait::Interrupted => {}
                    }
                }
                if !control_result_seen {
                    spawned.kill();
                } else {
                    // Give a CLI that answered the control request a moment to exit itself.
                    let grace = tokio::time::Instant::now() + Duration::from_millis(500);
                    loop {
                        let remaining = grace.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            spawned.kill();
                            break;
                        }
                        match spawned.next_line_wait(remaining, None).await {
                            process::LineWait::Line(line) => {
                                let _ = state.feed_line_with_replay(&line, injector);
                                emitter.pump(&state.events, sink);
                            }
                            process::LineWait::Eof => break,
                            process::LineWait::Timeout => {
                                spawned.kill();
                                break;
                            }
                            process::LineWait::Error(_) => {
                                spawned.kill();
                                break;
                            }
                            process::LineWait::Interrupted => {}
                        }
                    }
                }
            } else {
                spawned.kill();
            }
            if let Some(injector) = injector {
                push_lost(&mut state, injector.drain_pending());
                injector.close();
            }
            emitter.pump(&state.events, sink);
            break;
        }
        if let Some(injector) = injector {
            let lost = injector.expire_pending(tokio::time::Instant::now());
            if !lost.is_empty() {
                push_lost(&mut state, lost);
                emitter.pump(&state.events, sink);
                if state.result_seen() && injector.pending_deadline().is_none() {
                    injector.on_result();
                    break;
                }
            }
        }
        let timeout = if first_guard {
            first_guard = false;
            RESUME_TIMEOUT.min(req.idle_timeout)
        } else {
            req.idle_timeout
        };
        let mut wait_timeout = timeout;
        if let Some(injector) = injector
            && let Some(deadline) = injector.pending_deadline()
        {
            let now = tokio::time::Instant::now();
            if deadline <= now {
                continue;
            }
            let until = deadline - now;
            wait_timeout = if state.result_seen() {
                until
            } else {
                wait_timeout.min(until)
            };
        }
        match spawned.next_line_wait(wait_timeout, interrupt).await {
            process::LineWait::Line(line) => {
                let is_result = state.feed_line_with_replay(&line, injector);
                emitter.pump(&state.events, sink);
                if is_result {
                    if let Some(injector) = injector {
                        if injector.on_result() {
                            continue;
                        }
                        break;
                    }
                    break;
                }
            }
            process::LineWait::Eof => {
                if let Some(injector) = injector {
                    push_lost(&mut state, injector.drain_pending());
                }
                emitter.pump(&state.events, sink);
                break;
            }
            process::LineWait::Timeout => {
                let mut expired = false;
                if let Some(injector) = injector {
                    let now = tokio::time::Instant::now();
                    let lost = injector.expire_pending(now);
                    if !lost.is_empty() {
                        expired = true;
                        push_lost(&mut state, lost);
                        emitter.pump(&state.events, sink);
                        if state.result_seen() && injector.pending_deadline().is_none() {
                            injector.on_result();
                            break;
                        }
                    }
                    if !expired
                        && injector
                            .pending_deadline()
                            .is_some_and(|deadline| deadline <= tokio::time::Instant::now())
                    {
                        continue;
                    }
                }
                if expired {
                    continue;
                }
                if let Some(injector) = injector {
                    push_lost(&mut state, injector.drain_pending());
                    emitter.pump(&state.events, sink);
                }
                timed_out = true;
                break;
            }
            process::LineWait::Interrupted => continue,
            process::LineWait::Error(err) => {
                read_error = true;
                read_error_message = Some(err.to_string());
                if let Some(injector) = injector {
                    push_lost(&mut state, injector.drain_pending());
                }
                emitter.pump(&state.events, sink);
                break;
            }
        }
    }

    let result_seen = state.result_seen();
    if let Some(injector) = injector {
        injector.deactivate();
    }
    if !interrupted && (result_seen || timed_out) {
        spawned.kill();
    }
    if let Some(task) = writer_task.take() {
        let _ = task.await;
    }
    let (exit_code, stderr) = match spawned.finish().await {
        Ok((code, stderr)) => (Some(code), stderr),
        Err(_) => (None, String::new()),
    };
    if timed_out {
        let mut result = timeout_result(state);
        emitter.pump(&result.events, sink);
        result.emitted_count = emitter.emitted;
        result.stream_started = emitter.started;
        return Ok(result);
    }

    let assistant_text = state.assistant_text_joined();
    let assistant_error = state.assistant_error.clone();
    let result_value = state.result_value.clone();
    let result_session_id = result_value
        .as_ref()
        .and_then(|value| value.get("session_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let failure_text = claude_failure::sdk_failure_text(
        result_value.as_ref(),
        &assistant_text,
        assistant_error.as_deref(),
    );

    let mut failure = None;
    let mut effective_failure_text = failure_text.clone();
    let mut stream_disconnect_cause = None;
    let mut stream_disconnect_reason = None;
    if interrupted {
        failure = None;
        effective_failure_text = None;
    } else if result_seen {
        if let Some(text) = failure_text {
            failure = Some(claude_failure::failure_from_message(&text));
        }
    } else if read_error {
        let stderr_trimmed = stderr.trim();
        let cause = if !stderr_trimmed.is_empty() {
            stderr_trimmed.to_string()
        } else {
            read_error_message
                .take()
                .unwrap_or_else(|| "Claude CLI stream read error".to_string())
        };
        let (reason, _) = crate::rt::runtime::fallback::classify_llm_error_message(&cause);
        stream_disconnect_cause = Some(cause);
        stream_disconnect_reason = Some(reason);
        effective_failure_text = Some("Claude CLI stream read error".to_string());
        failure = Some(Failure::Other("Claude CLI stream read error".to_string()));
    } else {
        let stderr_trimmed = stderr.trim();
        if exit_code != Some(0) {
            let message = if !stderr_trimmed.is_empty() {
                stderr_trimmed.to_string()
            } else {
                format!("Claude CLI exited with code {}", exit_code.unwrap_or(-1))
            };
            failure = Some(claude_failure::failure_from_message(&message));
            effective_failure_text = Some(message);
        } else if !stderr_trimmed.is_empty() {
            let message = stderr_trimmed.to_string();
            failure = Some(claude_failure::failure_from_message(&message));
            effective_failure_text = Some(message);
        }
    }

    let meaningful = state.has_meaningful_event();
    let session_id = state.session_id.clone();
    let text = if interrupted {
        state.partial_outcome_text()
    } else {
        state.outcome_text()
    };
    let tool_calls = state.tool_call_count();
    let (input_tokens, output_tokens) = state.usage_totals();
    let num_turns = state.num_turns();
    let events = state.finish();
    let mut result = AttemptResult {
        events,
        emitted_count: 0,
        stream_started: false,
        text,
        tool_calls,
        session_id,
        result_session_id,
        input_tokens,
        output_tokens,
        failure,
        failure_text: effective_failure_text,
        result_seen,
        meaningful,
        spawn_failed: false,
        timed_out: false,
        read_error,
        interrupted,
        stream_disconnect_cause,
        stream_disconnect_reason,
        exit_code,
        num_turns,
    };
    emitter.pump(&result.events, sink);
    result.emitted_count = emitter.emitted;
    result.stream_started = emitter.started;
    Ok(result)
}

/// Longest `/compact` run; a large session takes a minute or two.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) struct CompactReport {
    pub session_id: String,
    pub pre_tokens: i64,
    pub post_tokens: i64,
}

/// Run the CLI's own `/compact` inside `session_id`. Only a reported compaction is a success;
/// after any error the session is still the one from before.
pub(crate) async fn compact(req: &RunRequest, session_id: &str) -> Result<CompactReport> {
    let config = claude_config::load(req);
    let launch = claude_options::build(req, &config, Some(session_id))?;
    let stdin = super::user_stdin_line(&req.user_prompt, &[]);
    let mut spawned = process::spawn(
        &launch.cli,
        &launch.args,
        &launch.cwd,
        &launch.env,
        Some(&stdin),
        COMPACT_TIMEOUT,
    )
    .await?;
    let deadline = tokio::time::Instant::now() + COMPACT_TIMEOUT;
    let mut boundary = None;
    let mut detail = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("/compact timed out");
        }
        let line = match spawned
            .next_line_wait(remaining, req.interrupt.as_deref())
            .await
        {
            process::LineWait::Line(line) => line,
            process::LineWait::Eof => break,
            process::LineWait::Timeout => anyhow::bail!("/compact timed out"),
            process::LineWait::Interrupted => anyhow::bail!("/compact interrupted"),
            process::LineWait::Error(err) => return Err(err.into()),
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value["subtype"] == "compact_boundary" {
            let tokens = |key: &str| value["compact_metadata"][key].as_i64().unwrap_or(0);
            boundary = Some(CompactReport {
                session_id: value["session_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .unwrap_or(session_id)
                    .to_string(),
                pre_tokens: tokens("pre_tokens"),
                post_tokens: tokens("post_tokens"),
            });
        }
        if value["type"] == "result" {
            detail = value["result"].as_str().unwrap_or_default().to_string();
            break;
        }
    }
    // Closing stdin already ends the CLI; let it finish writing the session.
    let (code, stderr) = tokio::time::timeout(Duration::from_secs(10), spawned.finish())
        .await
        .unwrap_or(Ok((-1, String::new())))?;
    boundary.ok_or_else(|| {
        anyhow::anyhow!(
            "Claude did not compact the session (exit {code}): {detail} {}",
            stderr.trim()
        )
    })
}

fn should_fallback_resume(attempt: &AttemptResult) -> bool {
    !attempt.interrupted
        && !attempt.stream_started
        && !attempt.result_seen
        && (attempt.spawn_failed
            || attempt.timed_out
            || attempt.read_error
            || attempt.exit_code != Some(0)
            || !attempt.meaningful)
}

fn should_retry_auth(_req: &RunRequest, config: &ClaudeConfig, attempt: &AttemptResult) -> bool {
    if config.auth_mode() != "max" || attempt.interrupted || attempt.stream_started {
        return false;
    }
    attempt
        .failure_text
        .as_deref()
        .and_then(claude_failure::detect_sdk_auth_failure)
        .is_some()
}

/// Run one Mode S request against the Claude CLI and stream parsed events to `sink`.
pub async fn run(req: &RunRequest, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    let injector = sink.message_injection();
    let config = claude_config::load(req);
    let session_type = req.session_type.as_str();
    let thread_id = if req.thread_id.is_empty() {
        "default"
    } else {
        req.thread_id.as_str()
    };
    let tracker = req
        .streaming
        .then(|| build_tracker(req, &config, session_type, thread_id));
    let resumable = req.resume && session_type == "chat";
    let resume_session = if resumable {
        claude_session::load_session_id(&req.anima_dir, session_type, thread_id)
    } else {
        claude_session::clear_session(&req.anima_dir, session_type, thread_id);
        None
    };

    let mut attempt = run_attempt(
        req,
        &config,
        resume_session.as_deref(),
        resume_session.is_some(),
        tracker.as_ref(),
        injector.as_deref(),
        sink,
    )
    .await?;

    if resume_session.is_some() && should_fallback_resume(&attempt) {
        claude_session::clear_session(&req.anima_dir, session_type, thread_id);
        attempt = run_attempt(
            req,
            &config,
            None,
            false,
            tracker.as_ref(),
            injector.as_deref(),
            sink,
        )
        .await?;
    }

    let mut auth_retried = false;
    while should_retry_auth(req, &config, &attempt) && !auth_retried {
        auth_retried = true;
        if session_type == "chat" {
            claude_session::clear_session(&req.anima_dir, session_type, thread_id);
        }
        attempt = run_attempt(
            req,
            &config,
            None,
            false,
            tracker.as_ref(),
            injector.as_deref(),
            sink,
        )
        .await?;
    }

    if session_type == "chat" {
        let session_id = if attempt.interrupted {
            attempt
                .result_session_id
                .as_deref()
                .or(attempt.session_id.as_deref())
        } else {
            attempt.result_session_id.as_deref()
        };
        if let Some(session_id) = session_id {
            let _ = claude_session::save_session_id(
                &req.anima_dir,
                session_type,
                thread_id,
                session_id,
            );
        }
    }

    let emitted = attempt.emitted_count;
    if emitted < attempt.events.len() {
        for event in &attempt.events[emitted..] {
            sink.event(event.clone());
        }
    }
    // v1 claude executor reports `empty_response` for a completed stream with no response.
    let stop_kind = if attempt.interrupted {
        Some("interrupted".to_string())
    } else if attempt.failure.is_none() && attempt.text == "(no response)" {
        Some("empty_response".to_string())
    } else {
        None
    };
    Ok(RunOutcome {
        text: attempt.text,
        tool_calls: attempt.tool_calls,
        session_id: attempt.session_id,
        input_tokens: attempt.input_tokens,
        output_tokens: attempt.output_tokens,
        failure: attempt.failure,
        failure_text: attempt.failure_text,
        stop_kind,
        num_turns: attempt.num_turns,
        truncated: false,
        session_rotation_pending: false,
        stream_disconnect_cause: attempt.stream_disconnect_cause,
        stream_disconnect_reason: attempt.stream_disconnect_reason,
    })
}

#[cfg(test)]
#[path = "claude_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "claude_parity_tests.rs"]
mod parity_tests;
