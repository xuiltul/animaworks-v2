//! v1 Mode A (LiteLLM tool loop) port: OpenAI-compatible `/chat/completions`
//! tool loop reproducing `core/execution/engines/litellm/executor.py`,
//! `_llm_call.py`, `loop_guards.py` and `_litellm_context.py` compaction.
pub mod builtin;
pub mod config;
pub mod context;
pub mod http;
pub mod mcp_client;
pub mod messages;
pub mod shortterm;
pub mod tools;

use crate::rt::activity::{ActivityFields, ActivityLogger};
use crate::rt::engine::litellm::context::ContextTracker;
use crate::rt::engine::litellm::http::{CallResult, LlmCallError, LlmKwargs, Usage};
use crate::rt::engine::litellm::shortterm::{ShortTermMemory, ThresholdHandoff};
use crate::rt::engine::run_env::{self, RuntimeEnvContext};
use crate::rt::engine::{Event, EventSink, Failure, RunOutcome, RunRequest};
use anyhow::Result;
use messages::FINAL_RESPONSE_ERROR_TEXT;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const INTERRUPTED_TEXT: &str = "[Session interrupted by user]";

const MAX_LLM_RETRIES: usize = 3;
const RUNAWAY_WARN_THRESHOLD: usize = 3;
const RUNAWAY_HALT_THRESHOLD: usize = 5;
const RUNAWAY_WINDOW_SIZE: usize = 20;
const RUNAWAY_WINDOW_WARN_THRESHOLD: usize = 8;
const RUNAWAY_WINDOW_HALT_THRESHOLD: usize = 12;

/// Run one Mode A conversation loop against an OpenAI-compatible endpoint.
pub async fn run(req: &RunRequest, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    let config = config::load_config(&req.data_dir)?;
    let model_config = config::load_model_config(
        &req.model,
        req.credential.as_deref(),
        req.thinking_effort.as_deref(),
        &req.anima_dir,
        &config,
    )?;
    let models = config::load_models_json(&req.data_dir);
    let context_window = config::resolve_context_window(&config, &models, &model_config.model);
    let mut llm_kwargs = http::build_llm_kwargs(&model_config, &config, &models);
    llm_kwargs.num_retries = 0;
    let mut context = tools::context_for_run(&config, &req.anima_dir, context_window);
    context.goals &= crate::rt::goals::goal_id_from_thread(&req.thread_id).is_some();

    let session_type = if req.session_type.is_empty() {
        crate::rt::prompt::session::resolve_runtime_session_type(&req.trigger).to_string()
    } else {
        req.session_type.clone()
    };
    let runtime_env = RuntimeEnvContext::from_request(req).with_session_type(&session_type);
    let mcp_env = if req.mcp.env.is_empty() {
        run_env::build_mcp_env(req, &runtime_env)
    } else {
        req.mcp.env.clone()
    };
    let mut mcp = None;
    let mut mcp_tools = Vec::new();
    if !req.mcp.command.as_os_str().is_empty()
        && let Ok(mut client) = mcp_client::McpClient::start(
            &req.mcp.command.to_string_lossy(),
            &req.mcp.args,
            &mcp_env,
            &req.cwd,
        )
        .await
    {
        match client.list_tools().await {
            Ok(listed) => {
                mcp_tools = listed;
                mcp = Some(client);
            }
            Err(_) => {
                let _ = mcp_client::shutdown_client(client).await;
            }
        }
    }

    let catalog = tools::build_tool_catalog(&context, &req.trigger, &mcp_tools);
    let tool_list = catalog.tools.clone();
    let tool_names = catalog.tool_names();
    let mut conversation = messages::initial_messages(
        &req.system_prompt,
        &req.user_prompt,
        &req.images,
        &req.prior_messages,
    );
    let tracker = ContextTracker::new(
        &model_config.model,
        model_config.context_threshold,
        model_config.context_absolute_ceiling,
        0,
        context_window,
    );
    let shortterm = ShortTermMemory::new(&req.anima_dir, &req.session_type, &req.thread_id);
    let client = http::build_http_client()?;
    let supports_stream = config::supports_streaming_tool_use(&models, &model_config.model);
    let mut runtime = tools::ToolRuntime::new(
        &req.anima_dir,
        &req.data_dir,
        &req.cwd,
        &config,
        &model_config,
        context_window,
        &req.trigger,
        mcp.as_mut(),
    );
    runtime.set_runtime_env(runtime_env);
    runtime.set_request_env(req.env.clone());

    let mut loop_state = LoopState {
        req,
        client: &client,
        models: &models,
        model_name: &model_config.model,
        base_kwargs: &llm_kwargs,
        messages: &mut conversation,
        tools: &tool_list,
        tool_names: &tool_names,
        context_window,
        supports_stream,
        runtime: &mut runtime,
        usage: UsageTotals::default(),
        response_text: Vec::new(),
        tool_call_count: 0,
        runaway: RunawayGuard::default(),
        tracker,
        shortterm,
    };

    let outcome = run_turns(&mut loop_state, sink).await;
    let totals = (
        loop_state.usage.input_tokens,
        loop_state.usage.output_tokens,
        loop_state.tool_call_count,
    );
    drop(loop_state);
    drop(runtime);
    if let Some(client) = mcp {
        let _ = mcp_client::shutdown_client(client).await;
    }
    outcome.map(|mut value| {
        value.input_tokens = totals.0;
        value.output_tokens = totals.1;
        value.tool_calls = totals.2;
        value
    })
}

#[derive(Debug, Default)]
struct UsageTotals {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
}

impl UsageTotals {
    fn add(&mut self, usage: &Usage) {
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_read_tokens += usage.cache_read_tokens;
        self.cache_write_tokens += usage.cache_write_tokens;
    }
}

struct LoopState<'a, 'r> {
    req: &'a RunRequest,
    client: &'a reqwest::Client,
    models: &'a Value,
    model_name: &'a str,
    base_kwargs: &'a LlmKwargs,
    messages: &'a mut Vec<Value>,
    tools: &'a [Value],
    tool_names: &'a [String],
    context_window: i64,
    supports_stream: bool,
    runtime: &'a mut tools::ToolRuntime<'r>,
    usage: UsageTotals,
    response_text: Vec<String>,
    tool_call_count: usize,
    runaway: RunawayGuard,
    tracker: ContextTracker,
    shortterm: ShortTermMemory,
}

/// Effective LiteLLM kwargs dictionary matching the shape passed to
/// `litellm.acompletion` (and consumed by compaction/preflight).
fn kwargs_to_map(kwargs: &LlmKwargs) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("model".into(), json!(kwargs.model));
    map.insert("max_tokens".into(), json!(kwargs.max_tokens));
    map.insert("timeout".into(), json!(kwargs.timeout));
    map.insert("num_retries".into(), json!(kwargs.num_retries));
    if let Some(key) = &kwargs.api_key {
        map.insert("api_key".into(), json!(key));
    }
    if let Some(base) = &kwargs.api_base {
        map.insert("api_base".into(), json!(base));
    }
    for (key, value) in &kwargs.top_level {
        map.insert(key.clone(), value.clone());
    }
    if !kwargs.extra_body.is_empty() {
        map.insert(
            "extra_body".into(),
            Value::Object(kwargs.extra_body.clone()),
        );
    }
    map
}

fn kwargs_from_map(map: &Map<String, Value>) -> LlmKwargs {
    let mut top_level = Map::new();
    let mut extra_body = Map::new();
    let mut api_key = None;
    let mut api_base = None;
    for (key, value) in map {
        match key.as_str() {
            "model" | "max_tokens" | "timeout" | "num_retries" => {}
            "api_key" => api_key = value.as_str().map(str::to_string),
            "api_base" => api_base = value.as_str().map(str::to_string),
            "extra_body" => {
                if let Some(obj) = value.as_object() {
                    extra_body = obj.clone();
                }
            }
            _ => {
                top_level.insert(key.clone(), value.clone());
            }
        }
    }
    LlmKwargs {
        model: map
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        max_tokens: map.get("max_tokens").and_then(Value::as_i64).unwrap_or(0),
        timeout: map.get("timeout").and_then(Value::as_i64).unwrap_or(1200),
        num_retries: map.get("num_retries").and_then(Value::as_i64).unwrap_or(0),
        api_key,
        api_base,
        top_level,
        extra_body,
    }
}

async fn try_compact(state: &mut LoopState<'_, '_>, kwargs_map: &Map<String, Value>) -> bool {
    let Some(plan) = messages::prepare_compaction(state.messages, kwargs_map, state.context_window)
    else {
        return false;
    };
    let compact_kwargs = kwargs_from_map(&plan.compact_kwargs);
    let mut ignore = |_chunk: &str| {};
    match http::call_completion(
        state.client,
        &compact_kwargs,
        &plan.summary_messages,
        &[],
        false,
        0,
        false,
        &mut ignore,
    )
    .await
    {
        Ok(result) => {
            let summary = result.text;
            if summary.trim().is_empty() {
                return false;
            }
            messages::apply_compaction(state.messages, &summary, plan.tail_start, plan.tail);
            true
        }
        Err(_) => false,
    }
}

/// Preflight clamp plus proactive/overflow compaction
/// (`_litellm_context.py:381-420`).
async fn preflight_with_compaction(
    state: &mut LoopState<'_, '_>,
    kwargs_map: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let soft_cap = messages::resolve_compaction_threshold(state.models, state.model_name);
    if let Some(cap) = soft_cap
        && state.messages.len() > 3
    {
        let estimated = messages::estimate_input_tokens(state.messages, state.tools);
        if estimated > cap {
            try_compact(state, kwargs_map).await;
        }
    }
    if let Some(result) = messages::preflight_clamp(
        state.messages,
        state.tools,
        kwargs_map,
        state.context_window,
    ) {
        return Some(result);
    }
    if !try_compact(state, kwargs_map).await {
        return None;
    }
    messages::preflight_clamp(
        state.messages,
        state.tools,
        kwargs_map,
        state.context_window,
    )
}

enum AttemptFailure {
    Llm(LlmCallError),
    Interrupted,
}

fn is_interrupted(state: &LoopState<'_, '_>) -> bool {
    state
        .req
        .interrupt
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// One request with v1 retry/overflow semantics (`loop_guards.py:40-142`,
/// `executor.py:222-274`).
async fn request_with_retry(
    state: &mut LoopState<'_, '_>,
    iteration: usize,
    request_stream: bool,
    kwargs_map: &mut Map<String, Value>,
    sink: &mut dyn EventSink,
) -> Result<CallResult, AttemptFailure> {
    let mut prev_delay = 0.0f64;
    let mut overflow_recovered = false;
    for attempt in 0..=MAX_LLM_RETRIES {
        let request_kwargs = kwargs_from_map(kwargs_map);
        let mut on_text = |chunk: &str| sink.event(Event::Text(chunk.to_string()));
        let result = http::call_completion(
            state.client,
            &request_kwargs,
            state.messages,
            state.tools,
            request_stream,
            iteration,
            false,
            &mut on_text,
        )
        .await;
        let error = match result {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        if error.context_overflow && !overflow_recovered {
            overflow_recovered = true;
            if try_compact(state, kwargs_map).await {
                if let Some(updated) = messages::preflight_clamp(
                    state.messages,
                    state.tools,
                    kwargs_map,
                    state.context_window,
                ) {
                    *kwargs_map = updated;
                }
                continue;
            }
        }
        if request_stream && iteration > 0 {
            return Err(AttemptFailure::Llm(error));
        }
        if !error.retryable || attempt >= MAX_LLM_RETRIES {
            return Err(AttemptFailure::Llm(error));
        }
        if is_interrupted(state) {
            return Err(AttemptFailure::Interrupted);
        }
        let delay = match error.retry_after {
            Some(value) => value,
            None => Duration::from_secs_f64(backoff_delay(prev_delay)),
        };
        prev_delay = delay.as_secs_f64();
        let mut remaining = delay.as_secs_f64();
        while remaining > 0.0 {
            let step = remaining.min(1.0);
            tokio::time::sleep(Duration::from_secs_f64(step)).await;
            remaining -= 1.0;
            if is_interrupted(state) {
                return Err(AttemptFailure::Interrupted);
            }
        }
    }
    Err(AttemptFailure::Llm(http::other_error(
        "retry loop exited without result",
    )))
}

fn interrupted_outcome(sink: &mut dyn EventSink) -> RunOutcome {
    let text = INTERRUPTED_TEXT.to_string();
    sink.event(Event::Text(text.clone()));
    RunOutcome {
        text,
        stop_kind: Some("interrupted".into()),
        truncated: true,
        ..Default::default()
    }
}

fn record_runaway_event(
    anima_dir: &Path,
    decision: RunawayDecision,
    mode: &str,
    iteration: usize,
    count: usize,
    tool_names: &[String],
) {
    let is_halt = decision == RunawayDecision::Halt;
    let level = if is_halt { "ERROR" } else { "WARNING" };
    let event_type = if is_halt { "error" } else { "warning" };
    let summary = format!(
        "{mode} runaway tool loop {}",
        if is_halt { "halted" } else { "warning" }
    );
    let mut meta = Map::new();
    meta.insert("level".into(), json!(level));
    meta.insert("reason".into(), json!("runaway_tool_loop"));
    meta.insert("mode".into(), json!(mode));
    meta.insert("iteration".into(), json!(iteration));
    meta.insert("count".into(), json!(count));
    meta.insert("tools".into(), json!(tool_names));
    let fields = ActivityFields {
        summary,
        meta,
        safe: true,
        ..Default::default()
    };
    let logger = ActivityLogger::new(anima_dir);
    let _ = logger.log(event_type, fields);
}

fn backoff_delay(prev: f64) -> f64 {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0) as f64
        / 1_000_000_000.0;
    http::decorrelated_jitter(prev, 5.0, 15.0, seed)
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()),
                        canonical_json(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
    }
}

fn tool_call_signature(name: &str, arguments: Option<&Value>) -> String {
    let canonical = canonical_json(arguments.unwrap_or(&json!({})));
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(canonical.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("{name}:{hex}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunawayDecision {
    Ok,
    Warn,
    Halt,
}

#[derive(Debug, Default)]
struct RunawayGuard {
    last_signature: Option<Vec<String>>,
    streak: usize,
    window: VecDeque<Vec<String>>,
    counts: HashMap<Vec<String>, usize>,
    consecutive_warned: bool,
    window_warned: Vec<Vec<String>>,
}

impl RunawayGuard {
    fn observe(&mut self, signature: Vec<String>) -> RunawayDecision {
        if signature.is_empty() {
            return RunawayDecision::Ok;
        }
        if self.last_signature.as_ref() == Some(&signature) {
            self.streak += 1;
        } else {
            self.last_signature = Some(signature.clone());
            self.streak = 1;
            self.consecutive_warned = false;
        }
        if self.window.len() == RUNAWAY_WINDOW_SIZE
            && let Some(evicted) = self.window.pop_front()
            && let Some(count) = self.counts.get_mut(&evicted)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.counts.remove(&evicted);
                self.window_warned.retain(|item| item != &evicted);
            }
        }
        self.window.push_back(signature.clone());
        let window_count = {
            let count = self.counts.entry(signature.clone()).or_insert(0);
            *count += 1;
            *count
        };
        if self.streak >= RUNAWAY_HALT_THRESHOLD || window_count >= RUNAWAY_WINDOW_HALT_THRESHOLD {
            return RunawayDecision::Halt;
        }
        let consecutive_warn = self.streak >= RUNAWAY_WARN_THRESHOLD && !self.consecutive_warned;
        let window_warn = window_count >= RUNAWAY_WINDOW_WARN_THRESHOLD
            && !self.window_warned.iter().any(|item| item == &signature);
        if consecutive_warn || window_warn {
            if consecutive_warn {
                self.consecutive_warned = true;
            }
            self.window_warned.push(signature.clone());
            return RunawayDecision::Warn;
        }
        RunawayDecision::Ok
    }

    fn repetition_count(&self) -> usize {
        match &self.last_signature {
            Some(signature) => {
                let window = self.counts.get(signature).copied().unwrap_or(0);
                self.streak.max(window)
            }
            None => 0,
        }
    }
}

async fn run_turns(state: &mut LoopState<'_, '_>, sink: &mut dyn EventSink) -> Result<RunOutcome> {
    let mut iteration = -1i64;
    let mut deadline = state.req.deadline;
    loop {
        iteration += 1;
        let iteration_index = iteration.max(0) as usize;
        let request_stream = state.tools.is_empty() || state.supports_stream;
        if is_interrupted(state) {
            return Ok(interrupted_outcome(sink));
        }
        let kwargs_map = kwargs_to_map(state.base_kwargs);
        let Some(mut iteration_map) = preflight_with_compaction(state, &kwargs_map).await else {
            let message = format!("[Error: prompt too large for {}]", state.model_name);
            sink.event(Event::Text(message.clone()));
            return Ok(RunOutcome {
                text: message,
                failure: Some(Failure::Other("context_overflow".into())),
                ..Default::default()
            });
        };

        let result = match request_with_retry(
            state,
            iteration_index,
            request_stream,
            &mut iteration_map,
            sink,
        )
        .await
        {
            Ok(value) => value,
            Err(AttemptFailure::Interrupted) => return Ok(interrupted_outcome(sink)),
            Err(AttemptFailure::Llm(err)) => {
                return Ok(RunOutcome {
                    text: err.message.clone(),
                    failure: Some(err.failure.clone()),
                    ..Default::default()
                });
            }
        };

        if !result.thinking.is_empty() {
            sink.event(Event::ThinkingStart);
            for thinking in &result.thinking {
                if !thinking.is_empty() {
                    sink.event(Event::ThinkingDelta(thinking.clone()));
                }
            }
            sink.event(Event::ThinkingEnd);
        }
        let mut iter_text = result.text.clone();
        let has_structured_calls = !result.tool_calls.is_empty();
        let mut parsed_calls: Vec<messages::ParsedToolCall> = result
            .tool_calls
            .iter()
            .map(|call| messages::parse_tool_call(&call.id, &call.name, &call.arguments))
            .collect();
        let mut text_tool_call = false;
        if parsed_calls.is_empty()
            && !has_structured_calls
            && !state.tools.is_empty()
            && !iter_text.is_empty()
            && let Some((name, arguments)) =
                messages::try_parse_text_tool_call(&iter_text, state.tool_names)
        {
            let id = format!("text_call_{}_{:04x}", iteration, text_call_hash(&name));
            parsed_calls.push(messages::ParsedToolCall {
                id,
                name,
                arguments: Some(arguments),
                raw_arguments: None,
            });
            text_tool_call = true;
            iter_text.clear();
        }
        parsed_calls.retain(|call| !call.name.is_empty());

        if !request_stream && !text_tool_call && !iter_text.is_empty() {
            sink.event(Event::Text(iter_text.clone()));
        }

        if let Some(usage) = &result.usage {
            state.usage.add(usage);
            sink.event(Event::Usage {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
            });
            let _ = state
                .tracker
                .update_from_usage(usage.input_tokens, usage.output_tokens);
            if state.req.streaming {
                sink.event(Event::ContextUpdate {
                    context_usage_ratio: state.tracker.usage_ratio(),
                    input_tokens: state.tracker.input_tokens() as u64,
                    context_window: state.tracker.context_window,
                    threshold: state.tracker.threshold,
                });
            } else {
                let (_, current_text) = messages::strip_thinking_tags(&result.text);
                let accumulated_response = state.response_text.join("\n");
                let tool_uses = shortterm::extract_tool_uses_from_messages(state.messages);
                let saved = shortterm::asave_threshold_shortterm(
                    &state.tracker,
                    &state.shortterm,
                    ThresholdHandoff {
                        session_id: "litellm-a",
                        trigger: "a_tool_loop",
                        original_prompt: &state.req.user_prompt,
                        accumulated_response: &accumulated_response,
                        current_text: &current_text,
                        turn_count: iteration,
                        tool_uses,
                    },
                )?;
                let _ = saved;
            }
        }

        if parsed_calls.is_empty() && has_structured_calls {
            if !iter_text.is_empty() {
                state.response_text.push(iter_text);
            }
            continue;
        }

        if parsed_calls.is_empty() {
            if !iter_text.is_empty() {
                state.response_text.push(iter_text.clone());
            }
            let mut full_text = messages::join_answer_parts(&state.response_text);
            if result.incremental {
                let (leaked, cleaned) = messages::resolve_streamed_leaked_thinking(&full_text);
                full_text = cleaned;
                if leaked.is_empty() && result.thinking.is_empty() {
                    let (untagged, cleaned) = messages::strip_untagged_thinking(&full_text);
                    if !untagged.is_empty() {
                        full_text = cleaned;
                    }
                }
            }
            let empty_final = full_text.trim().is_empty() || iter_text.trim().is_empty();
            let truncated = empty_final || result.finish_reason.as_deref() == Some("length");
            if empty_final {
                full_text = FINAL_RESPONSE_ERROR_TEXT.to_string();
                if request_stream {
                    sink.event(Event::Text(full_text.clone()));
                }
            }
            let failure = if empty_final {
                Some(Failure::Other("empty_response".into()))
            } else {
                None
            };
            let stop_kind = if failure.is_some() {
                Some("empty_response".to_string())
            } else {
                Some("normal".to_string())
            };
            return Ok(RunOutcome {
                text: full_text,
                failure,
                stop_kind,
                truncated,
                ..Default::default()
            });
        }

        let signature: Vec<String> = parsed_calls
            .iter()
            .map(|call| tool_call_signature(&call.name, call.arguments.as_ref()))
            .collect();
        let decision = state.runaway.observe(signature);
        if decision != RunawayDecision::Ok {
            let mut tool_names: Vec<String> =
                parsed_calls.iter().map(|call| call.name.clone()).collect();
            tool_names.sort();
            tool_names.dedup();
            record_runaway_event(
                &state.req.anima_dir,
                decision,
                "A",
                iteration_index,
                state.runaway.repetition_count(),
                &tool_names,
            );
        }
        if decision == RunawayDecision::Halt {
            let mut full_text = messages::join_answer_parts(&state.response_text);
            if full_text.trim().is_empty() {
                full_text = FINAL_RESPONSE_ERROR_TEXT.to_string();
                if request_stream && state.response_text.is_empty() {
                    sink.event(Event::Text(full_text.clone()));
                }
            }
            return Ok(RunOutcome {
                text: full_text,
                stop_kind: Some("runaway_halt".into()),
                failure: Some(Failure::Other(format!(
                    "runaway_halt:{}",
                    state.runaway.repetition_count()
                ))),
                truncated: true,
                ..Default::default()
            });
        }

        if !iter_text.trim().is_empty() {
            state.response_text.push(iter_text.clone());
        }
        for call in &parsed_calls {
            sink.event(Event::ToolUse {
                id: call.id.clone(),
                name: call.name.clone(),
                input: call.arguments_value(),
            });
        }

        state
            .messages
            .push(messages::assistant_message(&iter_text, &parsed_calls));

        state.tool_call_count += parsed_calls.len();
        let executed = tools::execute_tool_calls(state.runtime, &parsed_calls).await;
        let mut executed_by_id: HashMap<String, tools::ExecutedCall> = executed
            .into_iter()
            .map(|entry| (entry.id.clone(), entry))
            .collect();
        for call in &parsed_calls {
            let Some(entry) = executed_by_id.remove(&call.id) else {
                continue;
            };
            sink.event(Event::ToolResult {
                id: entry.id.clone(),
                name: entry.name.clone(),
                output: entry.output.clone(),
                is_error: entry.is_error,
            });
            state.messages.push(messages::tool_result_message(
                &entry.name,
                &entry.id,
                &entry.output,
            ));
        }
        if let Some(limit) = deadline
            && Instant::now() >= limit
        {
            deadline = None;
            let reminder = crate::rt::assets::t("reminder.hb_time_limit", &[]);
            state.messages.push(json!({
                "role": "user",
                "content": format!("<system-reminder>\n{reminder}\n</system-reminder>"),
            }));
        }
    }
}

fn text_call_hash(name: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    (hasher.finish() % 0xFFFF) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::{Event, McpLaunch, Mode, RunRequest};
    use axum::Router;
    use axum::extract::Json;
    use axum::http::StatusCode;
    use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
    use axum::routing::post;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    fn request_with(anima_dir: PathBuf, data_dir: PathBuf, cwd: PathBuf) -> RunRequest {
        RunRequest {
            effort_override: false,
            anima: "golden".into(),
            anima_dir,
            data_dir,
            mode: Mode::A,
            model: "openai/deepseek-v4.1-flash-1017".into(),
            credential: Some("openai-proxy".into()),
            thinking_effort: None,
            system_prompt: "You are a test anima.".into(),
            user_prompt: "Hello golden.".into(),
            cwd,
            trigger: "chat".into(),
            session_type: "chat".into(),
            thread_id: "default".into(),
            resume: false,
            streaming: false,
            worker_slot: None,
            idle_timeout: Duration::from_secs(1200),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: McpLaunch::default(),
            env: vec![],
        }
    }

    #[tokio::test]
    async fn golden_first_request_and_tool_loop_events() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/rt-engine-litellm/golden");
        let golden: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture.join("request_golden.json")).unwrap(),
        )
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let anima_dir = data.join("animas").join("golden");
        std::fs::create_dir_all(&anima_dir).unwrap();
        std::fs::copy(fixture.join("data/models.json"), data.join("models.json")).unwrap();
        std::fs::copy(
            fixture.join("data/animas/golden/status.json"),
            anima_dir.join("status.json"),
        )
        .unwrap();
        std::fs::write(anima_dir.join("permissions.md"), "# Permissions\n").unwrap();
        let file_path = anima_dir.join("hello.txt");
        std::fs::write(&file_path, "hello from golden fixture").unwrap();
        let args = serde_json::to_string(&json!({
            "path": file_path.to_string_lossy(),
        }))
        .unwrap();

        let tool_chunks = [
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0,"id":"call_read","type":"function",
                    "function":{"name":"Read","arguments":args}
                }]},"finish_reason":"tool_calls"}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}})
            ),
            "data: [DONE]\n\n".to_string(),
        ];
        let final_chunks = [
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"final "},"finish_reason":null}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7}})
            ),
            "data: [DONE]\n\n".to_string(),
        ];
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_bodies = bodies.clone();
        let handler_calls = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let bodies = handler_bodies.clone();
                let calls = handler_calls.clone();
                let tool_body = tool_chunks.join("");
                let final_body = final_chunks.join("");
                async move {
                    bodies.lock().unwrap().push(body);
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    let body = if index == 0 { tool_body } else { final_body };
                    (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], body)
                }
            }),
        );
        let base = spawn(app).await;
        let mut config: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture.join("data/config.json")).unwrap(),
        )
        .unwrap();
        config["credentials"]["openai-proxy"]["base_url"] = json!(base);
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let mut sink = Vec::new();
        let outcome = run(
            &request_with(anima_dir, data, tmp.path().to_path_buf()),
            &mut sink,
        )
        .await
        .unwrap();
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0], golden["request_body"]);
        let second = &captured[1];
        let messages = second["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_read");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "Read");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_read");
        let tool_content = messages[3]["content"].as_str().unwrap();
        assert!(tool_content.contains("<tool_result tool=\"Read\" trust=\"medium\">"));
        assert!(tool_content.contains("hello from golden fixture"));

        assert_eq!(outcome.text, "final answer");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.input_tokens, 30);
        assert_eq!(outcome.output_tokens, 10);
        assert!(outcome.failure.is_none());

        let uses: Vec<&Event> = sink
            .iter()
            .filter(|event| matches!(event, Event::ToolUse { .. }))
            .collect();
        assert_eq!(uses.len(), 1);
        match uses[0] {
            Event::ToolUse { id, name, input } => {
                assert_eq!(id, "call_read");
                assert_eq!(name, "Read");
                assert_eq!(input["path"], json!(file_path.to_string_lossy()));
            }
            _ => unreachable!(),
        }
        let results: Vec<&Event> = sink
            .iter()
            .filter(|event| matches!(event, Event::ToolResult { .. }))
            .collect();
        assert_eq!(results.len(), 1);
        match results[0] {
            Event::ToolResult {
                id,
                name,
                output,
                is_error,
            } => {
                assert_eq!(id, "call_read");
                assert_eq!(name, "Read");
                assert!(output.contains("hello from golden fixture"));
                assert!(!is_error);
            }
            _ => unreachable!(),
        }
        let streamed: String = sink
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, "final answer");
        assert!(
            sink.iter()
                .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
                .all(|chunk| chunk["type"] != "usage")
        );
    }

    #[tokio::test]
    async fn compacts_when_messages_exceed_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let anima_dir = data.join("animas").join("golden");
        std::fs::create_dir_all(&anima_dir).unwrap();
        std::fs::write(anima_dir.join("permissions.md"), "# Permissions\n").unwrap();
        let file_path = anima_dir.join("note.txt");
        std::fs::write(&file_path, "compaction file body").unwrap();
        let args = serde_json::to_string(&json!({
            "path": file_path.to_string_lossy(),
        }))
        .unwrap();
        let tool_body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_compact","type":"function",
                "function":{"name":"Read","arguments":args}
            }]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2}})
        );
        let final_body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{
                "delta":{"content":"after compaction"},
                "finish_reason":"stop"
            }]})
        );
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let tool_rounds = Arc::new(AtomicUsize::new(0));
        let handler_bodies = bodies.clone();
        let handler_rounds = tool_rounds.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let bodies = handler_bodies.clone();
                let rounds = handler_rounds.clone();
                let tool_body = tool_body.clone();
                let final_body = final_body.clone();
                async move {
                    let has_tools = body.get("tools").is_some();
                    bodies.lock().unwrap().push(body);
                    if !has_tools {
                        let summary = json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": "COMPACT SUMMARY"
                                }
                            }],
                            "usage": {"prompt_tokens": 3, "completion_tokens": 2}
                        });
                        return (
                            StatusCode::OK,
                            [(CONTENT_TYPE, "application/json")],
                            serde_json::to_string(&summary).unwrap(),
                        );
                    }
                    let round = rounds.fetch_add(1, Ordering::SeqCst);
                    let body = if round == 0 { tool_body } else { final_body };
                    (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], body)
                }
            }),
        );
        let base = spawn(app).await;
        let config = json!({
            "locale": "ja",
            "credentials": {
                "openai-proxy": {
                    "type": "api_key",
                    "api_key": "test-key",
                    "base_url": base
                }
            },
            "animas": {"golden": {}},
            "anima_defaults": {
                "model": "openai/deepseek-v4.1-flash-1017",
                "credential": "openai-proxy",
                "max_tokens": 8192
            },
            "human_notification": {"enabled": false, "channels": [], "web_ui": false}
        });
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        let models = json!({
            "openai/deepseek-v4.1-flash-1017": {
                "context_window": 16000,
                "compaction_threshold_tokens": 100
            }
        });
        std::fs::write(
            data.join("models.json"),
            serde_json::to_string_pretty(&models).unwrap(),
        )
        .unwrap();

        let mut sink = Vec::new();
        let outcome = run(
            &request_with(anima_dir, data, tmp.path().to_path_buf()),
            &mut sink,
        )
        .await
        .unwrap();
        let captured = bodies.lock().unwrap();
        assert_eq!(
            captured.len(),
            3,
            "tool turn + compaction summary + final turn"
        );
        assert!(captured[1].get("tools").is_none());
        assert_eq!(captured[1]["max_tokens"], 4000);
        assert_eq!(captured[1]["messages"][0]["role"], "system");
        let final_messages = captured[2]["messages"].as_array().unwrap();
        assert_eq!(final_messages.len(), 3);
        assert_eq!(final_messages[0]["role"], "system");
        assert_eq!(final_messages[2]["role"], "user");
        assert!(
            final_messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("COMPACT SUMMARY")
        );
        assert_eq!(outcome.text, "after compaction");
        assert_eq!(outcome.tool_calls, 1);
        assert!(outcome.failure.is_none());
    }

    fn write_basic_config(data: &Path, base: &str) {
        let config = json!({
            "locale": "ja",
            "credentials": {
                "openai-proxy": {
                    "type": "api_key",
                    "api_key": "test-key",
                    "base_url": base
                }
            },
            "animas": {"golden": {}},
            "anima_defaults": {
                "model": "openai/deepseek-v4.1-flash-1017",
                "credential": "openai-proxy",
                "max_tokens": 8192
            },
            "human_notification": {"enabled": false, "channels": [], "web_ui": false}
        });
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        std::fs::write(data.join("models.json"), "{}").unwrap();
    }

    fn basic_fixture(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let data = tmp.path().join("data");
        let anima_dir = data.join("animas").join("golden");
        std::fs::create_dir_all(&anima_dir).unwrap();
        std::fs::write(anima_dir.join("permissions.md"), "# Permissions\n").unwrap();
        (data, anima_dir)
    }

    fn sse_text(text: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]})
        )
    }

    #[tokio::test]
    async fn prior_messages_seed_conversation_without_appending_user() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_bodies = bodies.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let bodies = handler_bodies.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        sse_text("seeded answer"),
                    )
                }
            }),
        );
        let base = spawn(app).await;
        write_basic_config(&data, &base);

        let prior = vec![
            json!({"role": "user", "content": "old question"}),
            json!({"role": "assistant", "content": "old answer"}),
        ];
        let mut req = request_with(anima_dir, data, tmp.path().to_path_buf());
        req.prior_messages = prior.clone();
        let mut sink = Vec::new();
        let outcome = run(&req, &mut sink).await.unwrap();
        assert_eq!(outcome.text, "seeded answer");
        assert_eq!(outcome.stop_kind.as_deref(), Some("normal"));
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let messages = captured[0]["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1], prior[0]);
        assert_eq!(messages[2], prior[1]);
        assert!(
            !messages
                .iter()
                .any(|m| m["content"] == json!("Hello golden."))
        );
    }

    #[tokio::test]
    async fn deadline_appends_heartbeat_reminder_after_tool_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        let file_path = anima_dir.join("deadline.txt");
        std::fs::write(&file_path, "deadline body").unwrap();
        let args = serde_json::to_string(&json!({
            "path": file_path.to_string_lossy(),
        }))
        .unwrap();
        let tool_body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_deadline","type":"function",
                "function":{"name":"Read","arguments":args}
            }]},"finish_reason":"tool_calls"}]})
        );
        let final_body = sse_text("done deadline");
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_bodies = bodies.clone();
        let handler_calls = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let bodies = handler_bodies.clone();
                let calls = handler_calls.clone();
                let tool_body = tool_body.clone();
                let final_body = final_body.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    let response = if index == 0 { tool_body } else { final_body };
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let base = spawn(app).await;
        write_basic_config(&data, &base);

        let mut req = request_with(anima_dir, data, tmp.path().to_path_buf());
        req.deadline = Some(Instant::now());
        let mut sink = Vec::new();
        let outcome = run(&req, &mut sink).await.unwrap();
        assert_eq!(outcome.text, "done deadline");
        let captured = bodies.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let messages = captured[1]["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "user");
        let reminder = crate::rt::assets::t("reminder.hb_time_limit", &[]);
        assert_eq!(
            last["content"],
            json!(format!("<system-reminder>\n{reminder}\n</system-reminder>"))
        );
    }

    #[tokio::test]
    async fn engine_writes_shortterm_handoff_at_threshold() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        let file_path = anima_dir.join("shortterm.txt");
        std::fs::write(&file_path, "shortterm body").unwrap();
        let args = serde_json::to_string(&json!({
            "path": file_path.to_string_lossy(),
        }))
        .unwrap();
        let tool_body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_shortterm","type":"function",
                "function":{"name":"Read","arguments":args}
            }]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10000,"completion_tokens":1}})
        );
        let final_body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":"done shortterm"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":110000,"completion_tokens":1}})
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let calls = handler_calls.clone();
                let tool_body = tool_body.clone();
                let final_body = final_body.clone();
                async move {
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    let response = if index == 0 { tool_body } else { final_body };
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let base = spawn(app).await;
        write_basic_config(&data, &base);
        let models = json!({
            "openai/deepseek-v4.1-flash-1017": {"context_window": 200000}
        });
        std::fs::write(
            data.join("models.json"),
            serde_json::to_string_pretty(&models).unwrap(),
        )
        .unwrap();

        let mut sink = Vec::new();
        let outcome = run(
            &request_with(anima_dir.clone(), data, tmp.path().to_path_buf()),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(outcome.text, "done shortterm");
        let dir = anima_dir.join("shortterm").join("chat");
        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("session_state.json")).unwrap())
                .unwrap();
        assert_eq!(state["session_id"], "litellm-a");
        assert_eq!(state["trigger"], "a_tool_loop");
        assert_eq!(state["original_prompt"], "Hello golden.");
        assert_eq!(state["turn_count"], 1);
        assert_eq!(state["context_usage_ratio"], 0.55);
        assert!(state["timestamp"].as_str().unwrap().contains('T'));
        let tool_uses = state["tool_uses"].as_array().unwrap();
        assert_eq!(tool_uses[0]["name"], "Read");
        assert!(
            tool_uses[0]["result"]
                .as_str()
                .unwrap()
                .contains("shortterm body")
        );
        let md = std::fs::read_to_string(dir.join("session_state.md")).unwrap();
        assert!(md.contains("セッションID: litellm-a"));
        assert!(md.contains("a_tool_loop"));
    }

    #[tokio::test]
    async fn streaming_emits_context_update_without_shortterm_and_blocking_writes_raw_handoff() {
        let response = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":160000,"completion_tokens":1}})
        );
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let response = response.clone();
                async move {
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let base = spawn(app).await;

        for streaming in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (data, anima_dir) = basic_fixture(&tmp);
            write_basic_config(&data, &base);
            let models = json!({
                "openai/deepseek-v4.1-flash-1017": {"context_window": 200000}
            });
            std::fs::write(
                data.join("models.json"),
                serde_json::to_string_pretty(&models).unwrap(),
            )
            .unwrap();
            let mut req = request_with(anima_dir.clone(), data, tmp.path().to_path_buf());
            req.streaming = streaming;
            let mut sink = Vec::new();
            let outcome = run(&req, &mut sink).await.unwrap();
            assert_eq!(outcome.text, "done");
            let updates: Vec<_> = sink
                .iter()
                .filter_map(|event| match event {
                    Event::ContextUpdate {
                        context_usage_ratio,
                        input_tokens,
                        context_window,
                        threshold,
                    } => Some((
                        *context_usage_ratio,
                        *input_tokens,
                        *context_window,
                        *threshold,
                    )),
                    _ => None,
                })
                .collect();
            let dir = anima_dir.join("shortterm").join("chat");
            if streaming {
                assert_eq!(updates, vec![(0.8, 160000, 200000, 0.5)]);
                assert!(!dir.join("session_state.json").exists());
                assert!(!dir.join("session_state.md").exists());
            } else {
                assert!(updates.is_empty());
                let raw_json = std::fs::read_to_string(dir.join("session_state.json")).unwrap();
                let raw_md = std::fs::read_to_string(dir.join("session_state.md")).unwrap();
                let parsed: Value = serde_json::from_str(&raw_json).unwrap();
                let timestamp = parsed["timestamp"].as_str().unwrap().to_string();
                let expected_json = format!(
                    "{{\n  \"session_id\": \"litellm-a\",\n  \"timestamp\": \"{timestamp}\",\n  \"trigger\": \"a_tool_loop\",\n  \"original_prompt\": \"Hello golden.\",\n  \"accumulated_response\": \"done\",\n  \"tool_uses\": [],\n  \"context_usage_ratio\": 0.8,\n  \"turn_count\": 0,\n  \"notes\": \"\"\n}}"
                );
                assert_eq!(raw_json, expected_json);
                let expected_md = format!(
                    "# 短期記憶（セッション引き継ぎ）\n\n## メタ情報\n- - セッションID: litellm-a\n- - 時刻: {timestamp}\n- - トリガー: a_tool_loop\n- - コンテキスト使用率: 80%\n- - ターン数: 0\n\n## 元の依頼\nHello golden.\n\n## これまでの作業内容\n**注意: 以下の内容は既にユーザーに送信済みです。繰り返さないでください。**\ndone\n\n## 使用したツール（直近）\n(なし)\n\n## 補足\n(なし)\n"
                );
                assert_eq!(raw_md, expected_md);
            }
        }
    }

    #[tokio::test]
    async fn interrupt_before_iteration_returns_v1_interrupted_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        write_basic_config(&data, "http://127.0.0.1:1/v1");
        let flag = Arc::new(AtomicBool::new(true));
        let mut req = request_with(anima_dir, data, tmp.path().to_path_buf());
        req.interrupt = Some(flag);
        let mut sink = Vec::new();
        let outcome = run(&req, &mut sink).await.unwrap();
        assert_eq!(outcome.text, INTERRUPTED_TEXT);
        assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.input_tokens, 0);
        assert_eq!(outcome.tool_calls, 0);
        let streamed: String = sink
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, INTERRUPTED_TEXT);
    }

    #[tokio::test]
    async fn interrupt_during_retry_backoff_aborts_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        let flag = Arc::new(AtomicBool::new(false));
        let flag_handler = flag.clone();
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_bodies = bodies.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let bodies = handler_bodies.clone();
                let flag = flag_handler.clone();
                async move {
                    bodies.lock().unwrap().push(body);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        flag.store(true, Ordering::SeqCst);
                    });
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [(CONTENT_TYPE, "text/plain"), (RETRY_AFTER, "10")],
                        "temporary failure".to_string(),
                    )
                }
            }),
        );
        let base = spawn(app).await;
        write_basic_config(&data, &base);

        let mut req = request_with(anima_dir, data, tmp.path().to_path_buf());
        req.interrupt = Some(flag);
        let start = Instant::now();
        let mut sink = Vec::new();
        let outcome = run(&req, &mut sink).await.unwrap();
        let elapsed = start.elapsed();
        assert_eq!(outcome.text, INTERRUPTED_TEXT);
        assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
        assert!(outcome.failure.is_none());
        assert_eq!(bodies.lock().unwrap().len(), 1);
        assert!(
            elapsed < Duration::from_secs(5),
            "interrupt should abort the 10s backoff after the 1s sleep chunk, elapsed={elapsed:?}"
        );
    }

    #[tokio::test]
    async fn runaway_warning_writes_v1_activity_event() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = basic_fixture(&tmp);
        let file_path = anima_dir.join("runaway.txt");
        std::fs::write(&file_path, "runaway body").unwrap();
        let args = serde_json::to_string(&json!({
            "path": file_path.to_string_lossy(),
        }))
        .unwrap();
        let tool_body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":0,"id":"call_runaway","type":"function",
                "function":{"name":"Read","arguments":args}
            }]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":5,"completion_tokens":2}})
        );
        let final_body = sse_text("escaped runaway");
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let calls = handler_calls.clone();
                let tool_body = tool_body.clone();
                let final_body = final_body.clone();
                async move {
                    let index = calls.fetch_add(1, Ordering::SeqCst);
                    let response = if index < 3 { tool_body } else { final_body };
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let base = spawn(app).await;
        write_basic_config(&data, &base);

        let mut sink = Vec::new();
        let outcome = run(
            &request_with(anima_dir.clone(), data, tmp.path().to_path_buf()),
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(outcome.text, "escaped runaway");
        assert!(outcome.failure.is_none());
        let log_dir = anima_dir.join("activity_log");
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&log_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                let text = std::fs::read_to_string(path).unwrap();
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    entries.push(serde_json::from_str::<Value>(line).unwrap());
                }
            }
        }
        assert_eq!(entries.len(), 1, "one warning event should be logged");
        let event = &entries[0];
        assert_eq!(event["type"], "warning");
        assert_eq!(event["summary"], "A runaway tool loop warning");
        assert_eq!(event["meta"]["level"], "WARNING");
        assert_eq!(event["meta"]["reason"], "runaway_tool_loop");
        assert_eq!(event["meta"]["mode"], "A");
        assert_eq!(event["meta"]["iteration"], 2);
        assert_eq!(event["meta"]["count"], 3);
        assert_eq!(event["meta"]["tools"], json!(["Read"]));
    }

    #[test]
    fn runaway_guard_matches_v1_thresholds() {
        let mut guard = RunawayGuard::default();
        let turn = vec!["Read:abc".to_string()];
        assert_eq!(guard.observe(turn.clone()), RunawayDecision::Ok);
        assert_eq!(guard.observe(turn.clone()), RunawayDecision::Ok);
        assert_eq!(guard.observe(turn.clone()), RunawayDecision::Warn);
        assert_eq!(guard.observe(turn.clone()), RunawayDecision::Ok);
        assert_eq!(guard.observe(turn.clone()), RunawayDecision::Halt);
        assert_eq!(guard.repetition_count(), 5);
    }

    #[test]
    fn kwargs_map_roundtrip_keeps_provider_fields() {
        let kwargs = LlmKwargs {
            model: "openai/m".into(),
            max_tokens: 100,
            timeout: 1200,
            num_retries: 0,
            api_key: Some("k".into()),
            api_base: Some("http://x/v1".into()),
            top_level: serde_json::from_str(r#"{"temperature":1,"thinking":{"type":"enabled"}}"#)
                .unwrap(),
            extra_body: serde_json::from_str(r#"{"enable_thinking":true}"#).unwrap(),
        };
        let map = kwargs_to_map(&kwargs);
        let back = kwargs_from_map(&map);
        assert_eq!(back.model, kwargs.model);
        assert_eq!(back.max_tokens, kwargs.max_tokens);
        assert_eq!(back.top_level, kwargs.top_level);
        assert_eq!(back.extra_body, kwargs.extra_body);
    }

    #[test]
    fn canonical_signatures_sort_keys() {
        let a = json!({"b": 1, "a": 2});
        let b = json!({"a": 2, "b": 1});
        assert_eq!(
            tool_call_signature("Read", Some(&a)),
            tool_call_signature("Read", Some(&b))
        );
        assert!(tool_call_signature("Read", Some(&a)).starts_with("Read:"));
    }
    fn mask_golden_timestamps(text: &str) -> String {
        let mut masked = text.to_string();
        for key in ["timestamp", "created_at", "updated_at"] {
            let needle = format!("\"{key}\": \"");
            let mut search = 0;
            while let Some(relative) = masked[search..].find(&needle) {
                let start = search + relative + needle.len();
                let Some(end) = masked[start..].find('"') else {
                    break;
                };
                masked.replace_range(start..start + end, "<TIMESTAMP>");
                search = start + "<TIMESTAMP>".len();
            }
        }
        let mut out = String::new();
        for segment in masked.split_inclusive('\n') {
            if let Some(detail) = segment.find("時刻: ") {
                let value_start = detail + "時刻: ".len();
                let value_end = segment.find('\n').unwrap_or(segment.len());
                let mut line = segment.to_string();
                line.replace_range(value_start..value_end, "<TIMESTAMP>");
                out.push_str(&line);
            } else {
                out.push_str(segment);
            }
        }
        out
    }

    fn golden_litellm_fixture(tmp: &tempfile::TempDir, base: &str) -> (PathBuf, PathBuf) {
        let data = tmp.path().join("data");
        let anima_dir = data.join("animas").join("hana");
        std::fs::create_dir_all(&anima_dir).unwrap();
        std::fs::write(anima_dir.join("permissions.md"), "# Permissions\n").unwrap();
        let config = json!({
            "locale": "ja",
            "credentials": {
                "openai-proxy": {
                    "type": "api_key",
                    "api_key": "test-key",
                    "base_url": base
                }
            },
            "animas": {"hana": {}},
            "anima_defaults": {
                "model": "openai/deepseek-v4.1-flash-1017",
                "credential": "openai-proxy",
                "max_tokens": 8192,
                "context_threshold": 0.50,
                "context_absolute_ceiling": 0.75
            },
            "human_notification": {"enabled": false, "channels": [], "web_ui": false}
        });
        std::fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        let models = json!({
            "openai/deepseek-v4.1-flash-1017": {"context_window": 200000}
        });
        std::fs::write(
            data.join("models.json"),
            serde_json::to_string_pretty(&models).unwrap(),
        )
        .unwrap();
        (data, anima_dir)
    }

    fn golden_litellm_request(anima_dir: PathBuf, data_dir: PathBuf, cwd: PathBuf) -> RunRequest {
        let mut request = request_with(anima_dir, data_dir, cwd);
        request.anima = "hana".into();
        request
    }

    #[tokio::test]
    async fn golden_streaming_and_blocking_match_v1_engine() {
        let golden =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/cycle_stream");
        let stream_lines: Vec<Value> =
            std::fs::read_to_string(golden.join("litellm_streaming.jsonl"))
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        let done = stream_lines.last().expect("streaming done chunk");
        assert_eq!(done["type"], "done");
        let expected_chunks = &stream_lines[..stream_lines.len() - 1];
        let blocking: Value = serde_json::from_str(
            &std::fs::read_to_string(golden.join("litellm_blocking.jsonl")).unwrap(),
        )
        .unwrap();

        let response = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":"golden final"},"finish_reason":null}]}),
            json!({"choices":[{"delta":{"content":" answer"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":160000,"completion_tokens":1,"cache_read_input_tokens":2000,"cache_creation_input_tokens":1000}})
        );
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(_body): Json<Value>| {
                let response = response.clone();
                async move {
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        response,
                    )
                }
            }),
        );
        let base = spawn(app).await;

        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = golden_litellm_fixture(&tmp, &base);
        let mut request = golden_litellm_request(anima_dir.clone(), data, tmp.path().to_path_buf());
        request.streaming = true;
        let mut streaming_sink = Vec::new();
        let streaming_outcome = run(&request, &mut streaming_sink).await.unwrap();
        let streaming_chunks: Vec<Value> = streaming_sink
            .iter()
            .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
            .collect();
        assert_eq!(streaming_chunks, expected_chunks);
        assert_eq!(streaming_outcome.text, done["full_text"].as_str().unwrap());
        assert_eq!(
            streaming_outcome.input_tokens,
            done["usage"]["input_tokens"].as_u64().unwrap()
        );
        assert_eq!(
            streaming_outcome.output_tokens,
            done["usage"]["output_tokens"].as_u64().unwrap()
        );
        assert_eq!(
            streaming_outcome.stop_kind.as_deref(),
            done["stop_kind"].as_str()
        );
        assert_eq!(
            streaming_outcome.truncated,
            done["truncated"].as_bool().unwrap()
        );
        let streaming_shortterm = anima_dir.join("shortterm").join("chat");
        assert!(!streaming_shortterm.join("session_state.json").exists());
        assert!(!streaming_shortterm.join("session_state.md").exists());

        let tmp = tempfile::tempdir().unwrap();
        let (data, anima_dir) = golden_litellm_fixture(&tmp, &base);
        let mut request = golden_litellm_request(anima_dir.clone(), data, tmp.path().to_path_buf());
        request.streaming = false;
        let mut blocking_sink = Vec::new();
        let blocking_outcome = run(&request, &mut blocking_sink).await.unwrap();
        assert_eq!(blocking_outcome.text, blocking["text"].as_str().unwrap());
        assert!(blocking_outcome.failure.is_none());
        assert_eq!(
            blocking_outcome.truncated,
            blocking["truncated"].as_bool().unwrap()
        );
        assert_eq!(
            blocking_outcome.input_tokens,
            blocking["usage"]["input_tokens"].as_u64().unwrap()
        );
        assert_eq!(
            blocking_outcome.output_tokens,
            blocking["usage"]["output_tokens"].as_u64().unwrap()
        );
        let blocking_chunks: Vec<Value> = blocking_sink
            .iter()
            .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
            .collect();
        assert!(
            blocking_chunks
                .iter()
                .all(|chunk| { chunk["type"] != "context_update" && chunk["type"] != "usage" })
        );

        let shortterm = anima_dir.join("shortterm").join("chat");
        for name in ["session_state.json", "session_state.md"] {
            let actual = std::fs::read_to_string(shortterm.join(name)).unwrap();
            let expected = std::fs::read_to_string(
                golden
                    .join("litellm_blocking")
                    .join("animas")
                    .join("hana")
                    .join("shortterm")
                    .join("chat")
                    .join(name),
            )
            .unwrap();
            assert_eq!(mask_golden_timestamps(&actual), expected);
        }
        let state: Value = serde_json::from_str(
            &std::fs::read_to_string(shortterm.join("session_state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["session_id"], "litellm-a");
        assert_eq!(state["trigger"], "a_tool_loop");
        assert_eq!(state["original_prompt"], "Hello golden.");
        assert_eq!(state["accumulated_response"], "golden final answer");
        assert_eq!(state["context_usage_ratio"], 0.8);
        assert_eq!(state["turn_count"], 0);
    }
}
