//! Streaming anima cycle (v1 `run_cycle_streaming` + `_run_cycle_streaming_inner`).
//!
//! The chunk mapping (v1 chunk type and key order for every engine event) is locked by the
//! golden fixtures. This path shares every step with `cycle::run_cycle_with` (budget
//! check, preflight config, prompt preparation, run request, finalize, usage logging, runtime
//! fallback); only the engine sink differs: it keeps the events for `finalize_streaming_result`
//! and sends each live chunk as it arrives.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::rt::assets::t;
use crate::rt::engine::litellm::shortterm::{ShortTermMemory, StreamCheckpoint};
use crate::rt::engine::{Event, EventSink, Failure, MessageInjector, Mode};
use crate::rt::runtime::cycle::{
    CycleDeps, CycleResult, CycleSpec, StreamingFinalizeInput, build_run_request,
    check_monthly_token_budget, compose_system_prompt_for, cycle_fallback_channel,
    cycle_fallback_context, cycle_preflight_config, failure_reason, finalize_streaming_result,
    load_cycle_config, log_session_token_usage_turns, merge_stream_usage,
    prepare_cycle_prompt_inner, tool_call_records, usage_from_events,
};
use crate::rt::runtime::fallback;

/// Engine sink for the streaming path. `EventSink::event` is synchronous, so chunks go to an
/// unbounded channel; `run_cycle_streaming` forwards them to the caller's bounded channel.
pub(crate) struct StreamSink {
    pub(crate) events: Vec<Event>,
    chunks: mpsc::UnboundedSender<Value>,
    checkpoint: Option<CheckpointState>,
    injection: Option<Arc<MessageInjector>>,
}

struct CheckpointState {
    shortterm: ShortTermMemory,
    trigger: String,
    original_prompt: String,
    completed_tools: Vec<Value>,
    accumulated_text: String,
    retry_count: i64,
}

impl CheckpointState {
    fn record_tool_result(&mut self, id: &str, name: &str, output: &str) {
        // v1 cycle.py 1056-1077: checkpoint before yielding tool_end.
        let summary = if output.is_empty() {
            if name.is_empty() { "unknown" } else { name }
        } else {
            output
        };
        self.completed_tools.push(json!({
            "tool_name": name,
            "tool_id": id,
            "summary": summary,
        }));
        let checkpoint = StreamCheckpoint {
            timestamp: crate::rt::state::now_iso(),
            trigger: self.trigger.clone(),
            original_prompt: self.original_prompt.clone(),
            completed_tools: self.completed_tools.clone(),
            accumulated_text: self.accumulated_text.clone(),
            retry_count: self.retry_count,
        };
        let _ = self.shortterm.save_checkpoint(&checkpoint);
    }
}

impl StreamSink {
    pub(crate) fn new(chunks: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            events: Vec::new(),
            chunks,
            checkpoint: None,
            injection: None,
        }
    }

    fn with_checkpoint(
        chunks: mpsc::UnboundedSender<Value>,
        checkpoint: Option<CheckpointState>,
        injection: Option<Arc<MessageInjector>>,
    ) -> Self {
        Self {
            events: Vec::new(),
            chunks,
            checkpoint,
            injection,
        }
    }
}

impl EventSink for StreamSink {
    fn message_injection(&self) -> Option<Arc<MessageInjector>> {
        self.injection.clone()
    }

    fn event(&mut self, event: Event) {
        if let Event::ToolResult {
            id, name, output, ..
        } = &event
            && let Some(checkpoint) = &mut self.checkpoint
        {
            checkpoint.record_tool_result(id, name, output);
        }
        if let Some(chunk) = event_chunk(&event) {
            // The consumer may be gone (browser closed): v1 keeps running the cycle.
            let _ = self.chunks.send(chunk);
        }
        self.events.push(event);
    }
}

/// The v1 chunk for one live engine event, `None` for events v1 does not stream.
/// Golden fixtures lock the key order.
pub(crate) fn event_chunk(event: &Event) -> Option<Value> {
    match event {
        Event::Text(text) => Some(json!({"type": "text_delta", "text": text})),
        Event::ThinkingStart => Some(json!({"type": "thinking_start"})),
        Event::ThinkingDelta(text) => Some(json!({"type": "thinking_delta", "text": text})),
        Event::ThinkingEnd => Some(json!({"type": "thinking_end"})),
        Event::Usage { .. } => None,
        Event::UsageChunk {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        } => Some(json!({
            "type": "usage",
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cache_read_tokens": cache_read_tokens,
                "cache_write_tokens": cache_write_tokens,
            },
        })),
        Event::ContextUpdate {
            context_usage_ratio,
            input_tokens,
            context_window,
            threshold,
        } => Some(json!({
            "type": "context_update",
            "context_usage_ratio": context_usage_ratio,
            "input_tokens": input_tokens,
            "context_window": context_window,
            "threshold": threshold,
        })),
        // v1 `tool_start_event(tool_name, tool_id)` as the codex, claude and litellm engines
        // call it (`core/execution/events.py` 134-136): no optional fields.
        Event::ToolUse { id, name, .. } => Some(json!({
            "type": "tool_start",
            "tool_name": name,
            "tool_id": id,
        })),
        // v1 `tool_detail_event(tool_id, tool_name=..., detail=...)` (events.py 154-169).
        Event::ToolDetail { id, name, detail } => Some(json!({
            "type": "tool_detail",
            "tool_id": id,
            "tool_name": name,
            "detail": detail,
        })),
        // v1 `tool_end_event(tool_name, tool_id)` (events.py 139-151): codex and claude pass no
        // record. Claude sends it when the tool_use block ends; Rust when the result arrives.
        Event::ToolResult { id, name, .. } => Some(json!({
            "type": "tool_end",
            "tool_id": id,
            "tool_name": name,
        })),
        Event::Session(_) => None,
        Event::SteerRead { ts } => Some(json!({"type": "steer_read", "ts": ts})),
        Event::SteerLost { ts, message } => Some(json!({
            "type": "steer_lost",
            "ts": ts,
            "message": message,
        })),
    }
}

/// v1 `run_cycle_streaming`. Sends each chunk (a JSON object with v1's keys in v1's order) on
/// `tx`; the last chunk is `{"type":"cycle_done","cycle_result":{...}}`. Returns the result.
pub async fn run_cycle_streaming(spec: CycleSpec, tx: mpsc::Sender<Value>) -> Result<CycleResult> {
    run_cycle_streaming_with(spec, CycleDeps::production(), tx).await
}

pub(crate) async fn run_cycle_streaming_with(
    spec: CycleSpec,
    deps: CycleDeps,
    tx: mpsc::Sender<Value>,
) -> Result<CycleResult> {
    run_cycle_streaming_with_injection(spec, deps, tx, None).await
}

pub(crate) async fn run_cycle_streaming_with_injection(
    spec: CycleSpec,
    deps: CycleDeps,
    tx: mpsc::Sender<Value>,
    injection: Option<Arc<MessageInjector>>,
) -> Result<CycleResult> {
    let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<Value>();
    let forward = tokio::spawn(async move {
        while let Some(chunk) = chunk_rx.recv().await {
            if tx.send(chunk).await.is_err() {
                // Keep draining so the cycle never blocks on a closed consumer.
                while chunk_rx.recv().await.is_some() {}
                break;
            }
        }
    });
    let result = streaming_cycle(&spec, &deps, &chunk_tx, injection).await;
    if let Ok(result) = &result {
        let _ = chunk_tx.send(json!({"type": "cycle_done", "cycle_result": result.to_value()}));
    }
    drop(chunk_tx);
    let _ = forward.await;
    result
}

/// v1 `_run_cycle_streaming_inner` retry loop (`core/agent/cycle.py` 960-1375): checkpoint
/// saves on `tool_end`, stream disconnects retry from the checkpoint (up to
/// `server.stream_retry_max`), terminal provider errors/engine errors swap to a fallback once,
/// and all attempts aggregate into one final result.
async fn streaming_cycle(
    spec: &CycleSpec,
    deps: &CycleDeps,
    chunks: &mpsc::UnboundedSender<Value>,
    injection: Option<Arc<MessageInjector>>,
) -> Result<CycleResult> {
    let primary = match &spec.model_config_override {
        Some(config) => config.clone(),
        None => crate::rt::config::load_model_config_in(&spec.data_dir, &spec.anima_dir)?,
    };
    if let Some(mut result) = check_monthly_token_budget(spec, &primary).await? {
        // v1 streaming wrapper stamps the budget result with the runtime session
        // context (`run_cycle_streaming`, cycle.py 862-869).
        result.session_type =
            crate::rt::prompt::session::resolve_runtime_session_type(&spec.trigger).to_string();
        result.thread_id = if spec.thread_id.is_empty() {
            "default".to_string()
        } else {
            spec.thread_id.clone()
        };
        result.request_id = uuid::Uuid::new_v4().simple().to_string();
        return Ok(result);
    }
    let (primary, active_override) = cycle_preflight_config(spec)?;
    let config = load_cycle_config(&spec.data_dir)?;
    let mut active_model = active_override.clone().unwrap_or_else(|| primary.clone());
    let mut mode = fallback::resolved_mode_for_config(&active_model, &config).to_lowercase();
    let started = std::time::Instant::now();
    let mut prepared = prepare_cycle_prompt_inner(spec, &active_model, &mode, deps, true).await?;
    let original_prompt = prepared.prompt.clone();
    let (checkpoint_enabled, max_retries, retry_delay_s) = stream_retry_config(&config);

    let mut all_events: Vec<Event> = Vec::new();
    let mut full_text_parts: Vec<String> = Vec::new();
    let mut thinking_text = String::new();
    let mut stream_usage: BTreeMap<String, i64> = BTreeMap::new();
    let mut rotation_pending = false;
    let mut retry_count: i64 = 0;
    let mut fallback_swapped = false;
    let mut terminal_error_message = String::new();
    let mut terminal_error_reason = String::new();
    let mut held_error: Option<Value> = None;
    let mut stream_started_work = false;
    let mut stream_stop_kind = "normal".to_string();
    let mut stream_truncated = false;
    let mut total_turns: i64 = 0;
    let mut last_input_tokens: u64;
    let mut last_output_tokens: u64;
    let mut session_id: Option<String> = None;

    loop {
        let attempt_started = std::time::Instant::now();
        let checkpoint = if checkpoint_enabled {
            Some(CheckpointState {
                shortterm: prepared.shortterm.clone(),
                trigger: spec.trigger.clone(),
                original_prompt: original_prompt.clone(),
                completed_tools: Vec::new(),
                accumulated_text: full_text_parts.join("\n"),
                retry_count,
            })
        } else {
            None
        };
        let mut req = build_run_request(spec, &active_model, &prepared, deps)?;
        req.streaming = true;
        let mut sink = StreamSink::with_checkpoint(chunks.clone(), checkpoint, injection.clone());
        let run_result = crate::rt::engine::run_engine(&req, &mut sink).await;
        let attempt_events = sink.events;
        for event in &attempt_events {
            if let Event::ThinkingDelta(delta) = event {
                thinking_text.push_str(delta);
            }
        }
        if attempt_events.iter().any(|event| match event {
            Event::Text(text) => !text.is_empty(),
            Event::ToolUse { .. } | Event::ToolResult { .. } => true,
            _ => false,
        }) {
            stream_started_work = true;
        }
        let attempt_usage = usage_from_events(&attempt_events, run_result.as_ref().ok());
        if let Some(usage) = &attempt_usage {
            merge_stream_usage(&mut stream_usage, Some(usage));
        }
        let attempt_records = tool_call_records(&attempt_events);
        let attempt_mode = prepared.mode.clone();
        let attempt_turns = match &run_result {
            Ok(outcome) => outcome.num_turns,
            Err(_) => 0,
        };
        log_session_token_usage_turns(
            spec,
            &active_model,
            &attempt_mode,
            attempt_usage.as_ref(),
            attempt_started,
            attempt_turns,
        )
        .await;
        all_events.extend(attempt_events);

        match run_result {
            Ok(outcome) if is_stream_disconnect(&outcome) => {
                // v1 cycle.py 1104-1131: a known cause that is terminal, or can route to a
                // fallback before any work has started, is a terminal error rather than a
                // retryable stream disconnect.
                last_input_tokens = outcome.input_tokens;
                last_output_tokens = outcome.output_tokens;
                let classified_terminal = outcome
                    .stream_disconnect_reason
                    .filter(|reason| *reason != fallback::FailoverReason::Unknown)
                    .map(|reason| {
                        let hint = fallback::hint_for_reason(reason);
                        let can_route = hint.fallback_ok
                            && !primary.fallback_models.is_empty()
                            && !stream_started_work
                            && tool_call_records(&all_events).is_empty();
                        (reason, hint.is_terminal || can_route)
                    })
                    .filter(|(_, terminal)| *terminal)
                    .map(|(reason, _)| reason);
                if let Some(reason) = classified_terminal {
                    let cause_text = outcome
                        .stream_disconnect_cause
                        .as_deref()
                        .or(outcome.failure_text.as_deref())
                        .unwrap_or("stream read error");
                    terminal_error_message = format!("[Agent SDK Error: {cause_text}]");
                    terminal_error_reason = reason.value().to_string();
                    held_error = Some(json!({
                        "type": "error",
                        "message": terminal_error_message,
                    }));
                } else {
                    // v1 cycle.py 1100-1200: a stream disconnect appends partial_text, then
                    // either exhausts retries or retries from the saved checkpoint.
                    if outcome.text != "(no response)" && !outcome.text.is_empty() {
                        full_text_parts.push(outcome.text.clone());
                    }
                    if retry_count >= max_retries {
                        terminal_error_message = t(
                            "agent.stream_retry_exhausted",
                            &[("retry_count", &retry_count.to_string())],
                        );
                        let _ = chunks.send(json!({
                            "type": "error",
                            "message": terminal_error_message,
                        }));
                        break;
                    }
                    retry_count += 1;
                    if retry_count == 1
                        && prepared.uses_chat_session
                        && let Some(engine_mode) = Mode::parse(&prepared.mode)
                    {
                        crate::rt::runtime::session_hooks::clear_engine_session(
                            engine_mode,
                            &spec.anima_dir,
                            &prepared.session_type,
                            &prepared.prompt_log.thread_id,
                        );
                    }
                    let _ = chunks.send(json!({
                        "type": "retry_start",
                        "retry": retry_count,
                        "max_retries": max_retries,
                    }));
                    let mut checkpoint =
                        prepared
                            .shortterm
                            .load_checkpoint()
                            .unwrap_or_else(|| StreamCheckpoint {
                                timestamp: crate::rt::state::now_iso(),
                                trigger: spec.trigger.clone(),
                                original_prompt: original_prompt.clone(),
                                completed_tools: Vec::new(),
                                accumulated_text: full_text_parts.join("\n"),
                                retry_count,
                            });
                    checkpoint.retry_count = retry_count;
                    let current_prompt = build_stream_retry_prompt(&checkpoint);
                    prepared.tracker.reset();
                    let composed = compose_system_prompt_for(
                        spec,
                        deps,
                        &prepared.mode,
                        &current_prompt,
                        prepared.context_window,
                        &prepared.shortterm_text,
                    )?;
                    let (system_prompt, prompt) =
                        crate::rt::prompt::build::preflight_size_check(composed, current_prompt);
                    prepared.system_prompt = system_prompt;
                    prepared.prompt = prompt;
                    if retry_delay_s > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(retry_delay_s)).await;
                    }
                    continue;
                }
            }
            Ok(outcome) if outcome.failure.is_some() => {
                ends_attempt_with_held_error(
                    &outcome,
                    attempt_usage,
                    attempt_records,
                    &mut terminal_error_message,
                    &mut terminal_error_reason,
                    &mut held_error,
                );
                last_input_tokens = outcome.input_tokens;
                last_output_tokens = outcome.output_tokens;
            }
            Ok(outcome) => {
                full_text_parts.push(outcome.text.clone());
                total_turns = outcome.num_turns;
                stream_stop_kind = outcome
                    .stop_kind
                    .clone()
                    .unwrap_or_else(|| "normal".to_string());
                stream_truncated |= outcome.truncated;
                rotation_pending = outcome.session_rotation_pending;
                session_id = outcome.session_id.clone().or_else(|| {
                    all_events.iter().rev().find_map(|event| match event {
                        Event::Session(id) => Some(id.clone()),
                        _ => None,
                    })
                });
                last_input_tokens = outcome.input_tokens;
                last_output_tokens = outcome.output_tokens;
                let _ = prepared.shortterm.clear_checkpoint();
                break;
            }
            Err(err) => {
                last_input_tokens = 0;
                last_output_tokens = 0;
                let message = format!("[Agent SDK Error: {err}]");
                terminal_error_message = message.clone();
                terminal_error_reason.clear();
                held_error = Some(json!({"type": "error", "message": message}));
            }
        }

        // v1 cycle.py 1225-1272: held terminal errors are eligible for one fallback swap.
        if !fallback_swapped
            && stream_stop_kind != "interrupted"
            && !primary.fallback_models.is_empty()
            && crate::rt::runtime::cycle::goal_fallback_allowed(&spec.data_dir, &spec.trigger)
            && let Ok(ctx) = cycle_fallback_context(spec)
            && let Some(swap_config) = fallback::runtime_fallback_config(
                &ctx,
                &spec.anima_dir,
                &primary,
                &active_model,
                &terminal_error_message,
                &terminal_error_reason,
                &cycle_fallback_channel(&spec.trigger),
                stream_started_work || !tool_call_records(&all_events).is_empty(),
            )
        {
            fallback_swapped = true;
            active_model = swap_config;
            mode = fallback::resolved_mode_for_config(&active_model, &config).to_lowercase();
            prepared.mode = mode.clone();
            terminal_error_message.clear();
            terminal_error_reason.clear();
            held_error = None;
            let current_prompt = original_prompt.clone();
            prepared.tracker.reset();
            let overrides: BTreeMap<String, i64> = config
                .model_context_windows
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let context_window = crate::rt::prompt::context::resolve_context_window_in(
                &spec.data_dir,
                &active_model.model,
                Some(&overrides),
            );
            let composed = compose_system_prompt_for(
                spec,
                deps,
                &mode,
                &current_prompt,
                context_window,
                &prepared.shortterm_text,
            )?;
            let (system_prompt, prompt) =
                crate::rt::prompt::build::preflight_size_check(composed, current_prompt);
            prepared.system_prompt = system_prompt;
            prepared.prompt = prompt;
            let _ = chunks.send(json!({
                "type": "retry_start",
                "retry": retry_count,
                "max_retries": max_retries,
                "fallback_model": active_model.model,
            }));
            continue;
        }
        if let Some(chunk) = held_error.take() {
            let _ = chunks.send(chunk);
        }
        let _ = prepared.shortterm.clear_checkpoint();
        break;
    }

    if !prepared.uses_chat_session {
        let _ = prepared.shortterm.clear_checkpoint();
    }

    let usage = stream_usage_value(&stream_usage);
    let full_text = full_text_parts.join("\n");
    finalize_streaming_result(StreamingFinalizeInput {
        spec,
        prepared,
        events: all_events,
        started,
        original_prompt,
        full_text,
        thinking_text,
        stop_kind: stream_stop_kind,
        terminal_error_message,
        terminal_error_reason,
        total_turns,
        truncated: stream_truncated,
        rotation_pending,
        usage,
        input_tokens: last_input_tokens,
        output_tokens: last_output_tokens,
        session_id,
    })
    .await
}

fn ends_attempt_with_held_error(
    outcome: &crate::rt::engine::RunOutcome,
    attempt_usage: Option<Value>,
    attempt_records: Vec<Value>,
    terminal_error_message: &mut String,
    terminal_error_reason: &mut String,
    held_error: &mut Option<Value>,
) {
    let message = outcome
        .failure_text
        .clone()
        .unwrap_or_else(|| outcome.text.clone());
    let reason = outcome
        .failure
        .as_ref()
        .map(failure_reason)
        .unwrap_or_default();
    terminal_error_message.clone_from(&message);
    terminal_error_reason.clone_from(&reason);
    let mut chunk = Map::new();
    chunk.insert("type".into(), json!("error"));
    chunk.insert("terminal".into(), json!(true));
    chunk.insert("message".into(), json!(message));
    if !reason.is_empty() {
        chunk.insert("reason".into(), json!(reason));
    }
    chunk.insert("usage".into(), attempt_usage.unwrap_or_else(|| json!({})));
    chunk.insert("tool_call_records".into(), json!(attempt_records));
    *held_error = Some(Value::Object(chunk));
}

/// Rust claude maps `StreamDisconnectedError` reads to this failure text.
fn is_stream_disconnect(outcome: &crate::rt::engine::RunOutcome) -> bool {
    outcome.failure_text.as_deref() == Some("Claude CLI stream read error")
        || matches!(
            &outcome.failure,
            Some(Failure::Other(message)) if message == "Claude CLI stream read error"
        )
}

/// v1 `_load_stream_retry_config` (`core/agent/priming.py` 87-104).
fn stream_retry_config(config: &crate::rt::config::Config) -> (bool, i64, f64) {
    (
        config.server.stream_checkpoint_enabled,
        config.server.stream_retry_max,
        config.server.stream_retry_delay_s,
    )
}

fn stream_usage_value(acc: &BTreeMap<String, i64>) -> Option<Value> {
    if !acc.values().any(|value| *value != 0) {
        return None;
    }
    let mut map = Map::new();
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
    ] {
        map.insert(key.to_string(), json!(acc.get(key).copied().unwrap_or(0)));
    }
    Some(Value::Object(map))
}

/// v1 `build_stream_retry_prompt` (`core/execution/_shortterm_handoff.py` 103-145).
fn build_stream_retry_prompt(checkpoint: &StreamCheckpoint) -> String {
    let mut completed_lines = Vec::new();
    for (index, tool) in checkpoint.completed_tools.iter().enumerate() {
        let name = tool
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let summary = tool.get("summary").and_then(Value::as_str).unwrap_or("");
        completed_lines.push(format!("{}. ✅ {}: {}", index + 1, name, summary));
    }
    let completed_section = if completed_lines.is_empty() {
        t("session.completed_none", &[])
    } else {
        completed_lines.join("\n")
    };
    let mut acc_text = checkpoint.accumulated_text.clone();
    if acc_text.chars().count() > 2000 {
        let mut chars: Vec<char> = acc_text.chars().collect();
        let tail: String = chars.split_off(chars.len() - 2000).into_iter().collect();
        acc_text = format!("{}\n{}", t("session.text_truncated", &[]), tail);
    }
    format!(
        "{}\n\n{}\n{}\n\n{}\n{}\n\n{}\n{}\n\n{}\n- {}\n- {}\n- {}\n",
        t("session.continuation_intro", &[]),
        t("session.original_instruction_header", &[]),
        checkpoint.original_prompt,
        t("session.completed_steps_header", &[]),
        completed_section,
        t("session.output_so_far_header", &[]),
        acc_text,
        t("session.caution_header", &[]),
        t("session.caution_no_repeat", &[]),
        t("session.caution_skip_existing", &[]),
        t("session.caution_continue", &[]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(event: Event) -> String {
        event_chunk(&event)
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    #[test]
    fn tool_chunks_have_v1_keys_in_v1_order() {
        assert_eq!(
            text(Event::ToolUse {
                id: "t1".into(),
                name: "Bash".into(),
                input: json!({"command": "ls"}),
            }),
            r#"{"type":"tool_start","tool_name":"Bash","tool_id":"t1"}"#
        );
        assert_eq!(
            text(Event::ToolDetail {
                id: "t1".into(),
                name: "Bash".into(),
                detail: "ls".into(),
            }),
            r#"{"type":"tool_detail","tool_id":"t1","tool_name":"Bash","detail":"ls"}"#
        );
        assert_eq!(
            text(Event::ToolResult {
                id: "t1".into(),
                name: "Bash".into(),
                output: "a".into(),
                is_error: false,
            }),
            r#"{"type":"tool_end","tool_id":"t1","tool_name":"Bash"}"#
        );
        assert_eq!(text(Event::Session("s".into())), "");
    }

    #[test]
    fn structured_failure_yields_terminal_error_shape() {
        let outcome = crate::rt::engine::RunOutcome {
            text: "(no response)".into(),
            failure: Some(Failure::RateLimited { retry_after: None }),
            failure_text: Some("boom".into()),
            ..Default::default()
        };
        let mut message = String::new();
        let mut reason = String::new();
        let mut held = None;
        ends_attempt_with_held_error(
            &outcome,
            None,
            Vec::new(),
            &mut message,
            &mut reason,
            &mut held,
        );
        assert_eq!(
            held.unwrap().to_string(),
            r#"{"type":"error","terminal":true,"message":"boom","reason":"rate_limit","usage":{},"tool_call_records":[]}"#
        );
        let disconnected = crate::rt::engine::RunOutcome {
            failure: Some(Failure::Other("Claude CLI stream read error".into())),
            failure_text: Some("Claude CLI stream read error".into()),
            ..Default::default()
        };
        assert!(is_stream_disconnect(&disconnected));
    }
}

#[cfg(test)]
#[path = "cycle_stream_tests.rs"]
mod golden_tests;
