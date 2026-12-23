//! OpenAI-compatible `/chat/completions` transport and LiteLLM kwargs builder.
//! Ports `core/execution/engines/litellm/_litellm_context.py:93-227`,
//! `core/execution/base.py:786-821`, `_llm_call.py` and `loop_guards.py`.
use super::config::{
    Config, ModelConfig, is_adaptive_model, is_anthropic_claude, is_bedrock_glm, is_bedrock_kimi,
    is_bedrock_qwen, is_openai_hosted_model, match_models_json, resolve_context_window,
    resolve_max_tokens, resolve_penalties, resolve_thinking_effort,
};
use crate::rt::engine::Failure;
use anyhow::{Context as _, Result, anyhow};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub const LLM_TIMEOUT_SECONDS: i64 = 1200;

#[derive(Debug, Clone, PartialEq)]
pub struct LlmKwargs {
    /// Provider-prefixed model id kept for LiteLLM routing (nanogpt rewritten to openai/).
    pub model: String,
    pub max_tokens: i64,
    pub timeout: i64,
    pub num_retries: i64,
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    /// Provider parameters that LiteLLM passes as top-level request body fields.
    pub top_level: Map<String, Value>,
    /// LiteLLM `extra_body`, flattened into the request body.
    pub extra_body: Map<String, Value>,
}

impl LlmKwargs {
    /// Strip the provider routing segment the way LiteLLM does for OpenAI-compatible requests.
    pub fn body_model(&self) -> &str {
        self.model
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or(&self.model)
    }

    /// Build the OpenAI-compatible request body for this turn.
    pub fn request_body(
        &self,
        messages: &[Value],
        tools: &[Value],
        stream: bool,
        include_usage: bool,
    ) -> Value {
        let mut body = self.top_level.clone();
        for (key, value) in &self.extra_body {
            body.insert(key.clone(), value.clone());
        }
        body.insert("model".into(), Value::String(self.body_model().to_string()));
        body.insert("messages".into(), Value::Array(messages.to_vec()));
        if self.max_tokens > 0 {
            body.insert("max_tokens".into(), json!(self.max_tokens));
        }
        if !tools.is_empty() {
            body.insert("tools".into(), Value::Array(tools.to_vec()));
        }
        if stream {
            body.insert("stream".into(), Value::Bool(true));
            if include_usage {
                body.insert("stream_options".into(), json!({"include_usage": true}));
            } else {
                body.remove("stream_options");
            }
        } else {
            body.remove("stream");
            body.remove("stream_options");
        }
        Value::Object(body)
    }
}

fn thinking_format(models: &Value, model: &str) -> Option<String> {
    match_models_json(models, model)
        .and_then(|entry| entry.get("thinking_format"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn apply_deepseek_thinking(kwargs: &mut LlmKwargs, model_config: &ModelConfig, enabled: bool) {
    kwargs.extra_body.insert(
        "thinking".into(),
        json!({"type": if enabled { "enabled" } else { "disabled" }}),
    );
    let template = kwargs
        .extra_body
        .entry("chat_template_kwargs".to_string())
        .or_insert_with(|| json!({}));
    if let Some(obj) = template.as_object_mut() {
        obj.insert("thinking".into(), Value::Bool(enabled));
    }
    if enabled {
        kwargs.extra_body.insert(
            "reasoning_effort".into(),
            Value::String(resolve_thinking_effort(
                &model_config.model,
                model_config.thinking_effort.as_deref(),
            )),
        );
    }
}

fn apply_template_thinking(kwargs: &mut LlmKwargs, enabled: bool) {
    kwargs
        .extra_body
        .insert("enable_thinking".into(), Value::Bool(enabled));
    let template = kwargs
        .extra_body
        .entry("chat_template_kwargs".to_string())
        .or_insert_with(|| json!({}));
    if let Some(obj) = template.as_object_mut() {
        obj.insert("enable_thinking".into(), Value::Bool(enabled));
    }
}

/// v1 `ContextMixin._build_llm_kwargs` (`_litellm_context.py:93-227`).
pub fn build_llm_kwargs(model_config: &ModelConfig, config: &Config, models: &Value) -> LlmKwargs {
    let mut thinking = model_config.thinking;
    if thinking.is_none() && model_config.model.starts_with("openai/") {
        thinking = Some(true);
    }
    let eff_max = resolve_max_tokens(
        config,
        &model_config.model,
        model_config.max_tokens,
        thinking,
    );
    let mut model_name = model_config.model.clone();
    if let Some(rest) = model_name.strip_prefix("nanogpt/") {
        model_name = format!("openai/{rest}");
    }
    let mut kwargs = LlmKwargs {
        model: model_name,
        max_tokens: eff_max,
        timeout: LLM_TIMEOUT_SECONDS,
        num_retries: config.server.llm_num_retries,
        api_key: model_config.api_key.clone().filter(|s| !s.is_empty()),
        api_base: model_config.api_base_url.clone().filter(|s| !s.is_empty()),
        top_level: Map::new(),
        extra_body: Map::new(),
    };

    let model = model_config.model.as_str();
    if model.starts_with("azure/") {
        let api_version = model_config
            .extra_keys
            .get("api_version")
            .cloned()
            .or_else(|| {
                std::env::var("AZURE_API_VERSION")
                    .ok()
                    .filter(|s| !s.is_empty())
            });
        if let Some(v) = api_version {
            kwargs
                .top_level
                .insert("api_version".into(), Value::String(v));
        }
    } else if model.starts_with("vertex_ai/") {
        for key in ["vertex_project", "vertex_location", "vertex_credentials"] {
            let val = model_config.extra_keys.get(key).cloned().or_else(|| {
                std::env::var(key.to_uppercase())
                    .ok()
                    .filter(|s| !s.is_empty())
            });
            if let Some(v) = val {
                kwargs.top_level.insert(key.to_string(), Value::String(v));
            }
        }
    } else if model.starts_with("bedrock/") {
        for key in [
            "aws_access_key_id",
            "aws_secret_access_key",
            "aws_region_name",
        ] {
            let val = model_config.extra_keys.get(key).cloned().or_else(|| {
                std::env::var(key.to_uppercase())
                    .ok()
                    .filter(|s| !s.is_empty())
            });
            if let Some(v) = val {
                kwargs.top_level.insert(key.to_string(), Value::String(v));
            }
        }
    }
    if model_config.thinking.is_some() {
        if is_bedrock_kimi(model) {
            if model_config.thinking == Some(true) {
                kwargs.top_level.insert(
                    "reasoning_config".into(),
                    Value::String(resolve_thinking_effort(
                        model,
                        model_config.thinking_effort.as_deref(),
                    )),
                );
            }
        } else if is_bedrock_qwen(model) || is_bedrock_glm(model) {
            if model_config.thinking == Some(true) {
                kwargs
                    .top_level
                    .insert("enable_thinking".into(), Value::Bool(true));
            }
        } else if model.starts_with("bedrock/") {
            if model_config.thinking == Some(true) {
                kwargs.top_level.insert(
                    "reasoning_effort".into(),
                    Value::String(resolve_thinking_effort(
                        model,
                        model_config.thinking_effort.as_deref(),
                    )),
                );
            }
        } else if is_anthropic_claude(model) {
            if model_config.thinking == Some(true) {
                if is_adaptive_model(model) {
                    kwargs
                        .top_level
                        .insert("thinking".into(), json!({"type": "adaptive"}));
                    kwargs.top_level.insert(
                        "reasoning_effort".into(),
                        Value::String(resolve_thinking_effort(
                            model,
                            model_config.thinking_effort.as_deref(),
                        )),
                    );
                } else {
                    kwargs.top_level.insert(
                        "thinking".into(),
                        json!({"type": "enabled", "budget_tokens": 10000}),
                    );
                    kwargs.top_level.insert("temperature".into(), json!(1));
                }
            }
        } else if model.starts_with("openai/") {
            if thinking_format(models, model).as_deref() == Some("deepseek") {
                let enabled = model_config.thinking.unwrap_or(false);
                apply_deepseek_thinking(&mut kwargs, model_config, enabled);
            } else if !is_openai_hosted_model(model) {
                let enabled = model_config.thinking.unwrap_or(false);
                apply_template_thinking(&mut kwargs, enabled);
            }
        } else {
            kwargs.top_level.insert(
                "think".into(),
                Value::Bool(model_config.thinking.unwrap_or(false)),
            );
        }
    } else if model.starts_with("openai/") {
        if thinking_format(models, model).as_deref() == Some("deepseek") {
            apply_deepseek_thinking(&mut kwargs, model_config, true);
        } else if !is_openai_hosted_model(model) {
            apply_template_thinking(&mut kwargs, true);
        }
    } else if model.starts_with("ollama/") {
        kwargs.top_level.insert("think".into(), Value::Bool(false));
    }

    if model.starts_with("ollama/") {
        kwargs.top_level.insert(
            "num_ctx".into(),
            json!(resolve_context_window(config, models, model)),
        );
        let keep = config.server.ollama_keep_alive.trim();
        if !keep.is_empty() {
            kwargs
                .extra_body
                .insert("keep_alive".into(), Value::String(keep.to_string()));
        }
    }

    if let Some(entry) = match_models_json(models, model)
        && let Some(extra) = entry
            .get("tool_calling")
            .and_then(|tc| tc.get("extra_params"))
            .and_then(Value::as_object)
    {
        for (key, value) in extra {
            if key == "extra_body" {
                if let Some(obj) = value.as_object() {
                    for (k, v) in obj {
                        kwargs.extra_body.insert(k.clone(), v.clone());
                    }
                }
            } else if !kwargs.top_level.contains_key(key) {
                kwargs.top_level.insert(key.clone(), value.clone());
            }
        }
    }

    for (key, value) in resolve_penalties(models, model) {
        kwargs.top_level.insert(key.to_string(), json!(value));
    }
    if let Some(v) = model_config.frequency_penalty {
        kwargs
            .top_level
            .insert("frequency_penalty".into(), json!(v));
    }
    if let Some(v) = model_config.presence_penalty {
        kwargs.top_level.insert("presence_penalty".into(), json!(v));
    }
    kwargs
}

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct RawToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct CallResult {
    pub text: String,
    pub finish_reason: Option<String>,
    pub usage: Option<Usage>,
    pub tool_calls: Vec<RawToolCall>,
    pub thinking: Vec<String>,
    pub incremental: bool,
    pub trailing_text: String,
}

#[derive(Debug, Clone)]
pub struct LlmCallError {
    pub message: String,
    pub failure: Failure,
    pub retryable: bool,
    pub retry_after: Option<Duration>,
    pub context_overflow: bool,
}

impl LlmCallError {
    pub fn failure(&self) -> Failure {
        self.failure.clone()
    }
}

fn duration_from_retry_after(raw: Option<&str>) -> Option<Duration> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some(Duration::from_secs_f64(secs));
    }
    None
}

fn classify_body_overloaded(body_lower: &str) -> bool {
    body_lower.contains("overloaded") || body_lower.contains("capacity")
}

fn classify_body_context_overflow(body_lower: &str) -> bool {
    [
        "context length",
        "context_length_exceeded",
        "maximum context",
        "max context",
        "too many tokens",
        "token limit",
        "prompt is too long",
        "input length",
        "reduce the length of the messages",
        "exceeds the context",
    ]
    .iter()
    .any(|needle| body_lower.contains(needle))
}

/// Classify a non-success HTTP response into v1 failure kinds.
pub fn classify_http_failure(
    status: u16,
    body: &str,
    retry_after_header: Option<&str>,
) -> LlmCallError {
    let lower = body.to_lowercase();
    let mut retry_after = duration_from_retry_after(retry_after_header);
    if retry_after.is_none()
        && let Ok(value) = serde_json::from_str::<Value>(body)
    {
        let candidate = value
            .get("retry_after")
            .or_else(|| value.get("error").and_then(|e| e.get("retry_after")));
        if let Some(v) = candidate {
            if let Some(n) = v.as_f64() {
                if n.is_finite() && n >= 0.0 {
                    retry_after = Some(Duration::from_secs_f64(n));
                }
            } else if let Some(s) = v.as_str() {
                retry_after = duration_from_retry_after(Some(s));
            }
        }
    }
    let message = if body.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", body.trim())
    };
    let context_overflow = classify_body_context_overflow(&lower);
    let (failure, retryable) = match status {
        429 => (Failure::RateLimited { retry_after }, true),
        503 | 529 => (Failure::Busy, true),
        408 => (Failure::Timeout, true),
        _ if classify_body_overloaded(&lower) => (Failure::Busy, true),
        _ if status >= 500 => (Failure::Unavailable, true),
        400 if context_overflow => (Failure::Other(message.clone()), true),
        _ => (Failure::Other(message.clone()), false),
    };
    LlmCallError {
        message,
        failure,
        retryable,
        retry_after,
        context_overflow,
    }
}

fn transport_error(err: reqwest::Error) -> LlmCallError {
    let message = err.to_string();
    if err.is_timeout() {
        LlmCallError {
            message,
            failure: Failure::Timeout,
            retryable: true,
            retry_after: None,
            context_overflow: false,
        }
    } else if err.is_connect() || err.is_request() || err.is_body() || err.is_decode() {
        LlmCallError {
            message,
            failure: Failure::Unavailable,
            retryable: true,
            retry_after: None,
            context_overflow: false,
        }
    } else {
        LlmCallError {
            message: message.clone(),
            failure: Failure::Other(message),
            retryable: false,
            retry_after: None,
            context_overflow: false,
        }
    }
}

fn usage_from_value(usage: &Value) -> Usage {
    let as_u64 = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    let mut cache_read = as_u64(usage.get("cache_read_input_tokens"));
    if cache_read == 0 {
        cache_read = as_u64(
            usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens")),
        );
    }
    Usage {
        input_tokens: as_u64(usage.get("prompt_tokens")),
        output_tokens: as_u64(usage.get("completion_tokens")),
        cache_read_tokens: cache_read,
        cache_write_tokens: as_u64(usage.get("cache_creation_input_tokens")),
    }
}

fn content_string(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn raw_tool_calls_from_message(message: &Value) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return out;
    };
    for call in calls {
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let function = call.get("function");
        let name = function
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let arguments = match function.and_then(|f| f.get("arguments")) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => serde_json::to_string(other).unwrap_or_default(),
        };
        out.push(RawToolCall {
            id,
            name,
            arguments,
        });
    }
    out
}

fn normalize_nonstream(
    response: &Value,
    incremental: bool,
    token_fallback: bool,
) -> Result<CallResult, LlmCallError> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or_else(|| LlmCallError {
            message: "response has no choices".into(),
            failure: Failure::Other("response has no choices".into()),
            retryable: false,
            retry_after: None,
            context_overflow: false,
        })?;
    let message = choice.get("message").cloned().unwrap_or_else(|| json!({}));
    let raw_content = content_string(&message);
    let (thinking_text, mut text) = super::messages::strip_thinking_tags(&raw_content);
    let mut thinking = Vec::new();
    if token_fallback {
        let reasoning = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| message.get("reasoning").and_then(Value::as_str))
            .unwrap_or("");
        if !reasoning.is_empty() {
            thinking.push(reasoning.to_string());
        } else if !thinking_text.is_empty() {
            thinking.push(thinking_text);
        } else {
            let (untagged, cleaned) = super::messages::strip_untagged_thinking(&text);
            text = cleaned;
            if !untagged.is_empty() {
                thinking.push(untagged);
            }
        }
    } else if !thinking_text.is_empty() {
        thinking.push(thinking_text);
    }
    let tool_calls = raw_tool_calls_from_message(&message);
    let usage = response
        .get("usage")
        .filter(|u| u.is_object())
        .map(usage_from_value);
    Ok(CallResult {
        text: text.clone(),
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        usage,
        tool_calls,
        thinking,
        incremental,
        trailing_text: if incremental { String::new() } else { text },
    })
}

fn normalize_iteration(response: &Value) -> Result<CallResult, LlmCallError> {
    let mut result = normalize_nonstream(response, false, false)?;
    result.trailing_text = String::new();
    Ok(result)
}

fn empty_result(incremental: bool) -> Result<CallResult, LlmCallError> {
    Ok(CallResult {
        text: String::new(),
        finish_reason: None,
        usage: None,
        tool_calls: Vec::new(),
        thinking: Vec::new(),
        incremental,
        trailing_text: String::new(),
    })
}

struct AccCall {
    id: String,
    name: String,
    arguments: String,
}

async fn parse_stream_response<F>(
    response: reqwest::Response,
    iteration: usize,
    iteration_adapter: bool,
    on_text: &mut F,
) -> Result<CallResult, LlmCallError>
where
    F: FnMut(&str),
{
    let mut text_parts: Vec<String> = Vec::new();
    let mut trailing_text = String::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut thinking_blocks: Vec<String> = Vec::new();
    let mut tool_calls_acc: BTreeMap<usize, AccCall> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut usage: Option<Usage> = None;
    let mut think_filter = super::messages::StreamingThinkFilter::default();
    let mut buffer: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();

    let process_line = |line: &str,
                        text_parts: &mut Vec<String>,
                        _trailing_text: &mut String,
                        reasoning_parts: &mut Vec<String>,
                        thinking_blocks: &mut Vec<String>,
                        tool_calls_acc: &mut BTreeMap<usize, AccCall>,
                        finish_reason: &mut Option<String>,
                        usage: &mut Option<Usage>,
                        think_filter: &mut super::messages::StreamingThinkFilter,
                        on_text: &mut F| {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            *usage = Some(usage_from_value(u));
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                let (thinking, visible) = think_filter.feed(content);
                if !thinking.is_empty() {
                    thinking_blocks.push(thinking);
                }
                if !visible.is_empty() {
                    text_parts.push(visible.clone());
                    on_text(&visible);
                }
            }
            if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str)
                && !reasoning.is_empty()
            {
                reasoning_parts.push(reasoning.to_string());
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for (fallback_idx, tc) in calls.iter().enumerate() {
                    let index = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(fallback_idx);
                    let entry = tool_calls_acc.entry(index).or_insert_with(|| AccCall {
                        id: tc
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        name: tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        arguments: String::new(),
                    });
                    if entry.id.is_empty()
                        && let Some(id) = tc.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        entry.id = id.to_string();
                    }
                    if entry.name.is_empty()
                        && let Some(name) = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                        && !name.is_empty()
                    {
                        entry.name = name.to_string();
                    }
                    if let Some(frag) = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                    {
                        entry.arguments.push_str(frag);
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            *finish_reason = Some(reason.to_string());
        }
    };

    loop {
        let next = stream.next().await;
        let Some(chunk) = next else {
            break;
        };
        let bytes = chunk.map_err(transport_error)?;
        buffer.extend_from_slice(&bytes);
        while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
            let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len().saturating_sub(1)]);
            process_line(
                line.trim_end_matches('\r'),
                &mut text_parts,
                &mut trailing_text,
                &mut reasoning_parts,
                &mut thinking_blocks,
                &mut tool_calls_acc,
                &mut finish_reason,
                &mut usage,
                &mut think_filter,
                on_text,
            );
        }
    }
    if !buffer.is_empty() {
        let line = String::from_utf8_lossy(&buffer);
        process_line(
            line.trim_end_matches('\r'),
            &mut text_parts,
            &mut trailing_text,
            &mut reasoning_parts,
            &mut thinking_blocks,
            &mut tool_calls_acc,
            &mut finish_reason,
            &mut usage,
            &mut think_filter,
            on_text,
        );
    }
    let flushed = think_filter.flush();
    if !flushed.is_empty() {
        if !reasoning_parts.is_empty() || !thinking_blocks.is_empty() {
            thinking_blocks.push(flushed);
        } else {
            on_text(&flushed);
            trailing_text = flushed;
        }
    }
    let tool_calls = tool_calls_acc
        .into_values()
        .enumerate()
        .filter(|(_, call)| !call.name.is_empty())
        .map(|(index, mut call)| {
            if iteration_adapter && call.id.is_empty() {
                call.id = format!("ollama_{iteration}_{index}");
            }
            RawToolCall {
                id: call.id,
                name: call.name,
                arguments: call.arguments,
            }
        })
        .collect::<Vec<_>>();
    let text = format!("{}{}", text_parts.join(""), trailing_text);
    let mut thinking = thinking_blocks;
    if !reasoning_parts.is_empty() {
        thinking.push(reasoning_parts.join(""));
    }
    Ok(CallResult {
        text,
        finish_reason,
        usage,
        tool_calls,
        thinking,
        incremental: true,
        trailing_text,
    })
}

/// Make one completion request against an OpenAI-compatible endpoint.
#[allow(clippy::too_many_arguments)]
pub async fn call_completion<F>(
    client: &reqwest::Client,
    kwargs: &LlmKwargs,
    messages: &[Value],
    tools: &[Value],
    stream: bool,
    iteration: usize,
    iteration_adapter: bool,
    on_text: &mut F,
) -> Result<CallResult, LlmCallError>
where
    F: FnMut(&str),
{
    let api_base = kwargs
        .api_base
        .as_ref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LlmCallError {
            message: "api_base is required".into(),
            failure: Failure::Other("api_base is required".into()),
            retryable: false,
            retry_after: None,
            context_overflow: false,
        })?;
    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));
    let body = kwargs.request_body(messages, tools, stream, true);
    let mut request = client.post(url).json(&body);
    if let Some(key) = kwargs.api_key.as_ref().filter(|s| !s.is_empty()) {
        request = request.header("Authorization", format!("Bearer {key}"));
    }
    let response = request.send().await.map_err(transport_error)?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        let retry_after_header = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let text = response.text().await.unwrap_or_default();
        return Err(classify_http_failure(
            status,
            &text,
            retry_after_header.as_deref(),
        ));
    }
    if stream {
        parse_stream_response(response, iteration, iteration_adapter, on_text).await
    } else {
        let text = response.text().await.map_err(transport_error)?;
        let value: Value = serde_json::from_str(&text).map_err(|e| LlmCallError {
            message: format!("invalid JSON response: {e}"),
            failure: Failure::Other(format!("invalid JSON response: {e}")),
            retryable: false,
            retry_after: None,
            context_overflow: false,
        })?;
        if iteration_adapter {
            normalize_iteration(&value)
        } else {
            normalize_nonstream(&value, false, true)
        }
    }
}

/// AWS decorrelated jitter (`core/llm/guard/backoff.py:20-39`).
pub fn decorrelated_jitter(prev: f64, base: f64, cap: f64, rand: f64) -> f64 {
    let base = if base <= 0.0 { 0.0 } else { base };
    let cap = if cap < base { base } else { cap };
    let mut upper = prev.max(base) * 3.0;
    if upper < base {
        upper = base;
    }
    let rand = rand.clamp(0.0, 1.0);
    (base + rand * (upper - base)).min(cap)
}

/// Build a reqwest client with the v1 LiteLLM event timeout.
pub fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(LLM_TIMEOUT_SECONDS as u64))
        .build()
        .context("build http client")
}

/// Helper used by `run` to turn an unclassified local error into `Other`.
pub fn other_error(message: impl Into<String>) -> LlmCallError {
    let message = message.into();
    LlmCallError {
        failure: Failure::Other(message.clone()),
        message,
        retryable: false,
        retry_after: None,
        context_overflow: false,
    }
}

/// Ensure an `anyhow` error is produced for callers that only need fallback info.
pub fn failure_outcome(failure: Failure) -> anyhow::Result<()> {
    Err(anyhow!("llm failure: {failure:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn cfg_with_credential() -> Config {
        let mut config = Config::default();
        config.credentials.insert(
            "local".into(),
            super::super::config::Credential {
                r#type: "openai".into(),
                api_key: "test-key".into(),
                base_url: Some("http://127.0.0.1:9/v1".into()),
                keys: Default::default(),
            },
        );
        config
    }

    fn model_config() -> ModelConfig {
        ModelConfig {
            model: "openai/deepseek-v4.1-flash-1017".into(),
            credential: Some("local".into()),
            credential_type: Some("openai".into()),
            api_key: Some("test-key".into()),
            api_base_url: Some("http://127.0.0.1:9/v1".into()),
            max_tokens: 8192,
            ..Default::default()
        }
    }

    #[test]
    fn kwargs_deepseek_extra_body_and_timeout() {
        let config = cfg_with_credential();
        let models = json!({
            "openai/deepseek-v4.1-flash-1017": {
                "thinking_format": "deepseek",
                "frequency_penalty": 0.5,
                "tool_calling": {"extra_params": {"tool_choice": "auto", "extra_body": {"foo": "bar"}}}
            }
        });
        let kwargs = build_llm_kwargs(&model_config(), &config, &models);
        assert_eq!(kwargs.model, "openai/deepseek-v4.1-flash-1017");
        assert_eq!(kwargs.body_model(), "deepseek-v4.1-flash-1017");
        assert_eq!(kwargs.max_tokens, 16384);
        assert_eq!(kwargs.timeout, 1200);
        assert_eq!(kwargs.num_retries, 3);
        assert_eq!(kwargs.api_key.as_deref(), Some("test-key"));
        assert_eq!(kwargs.api_base.as_deref(), Some("http://127.0.0.1:9/v1"));
        assert_eq!(kwargs.top_level["tool_choice"], "auto");
        assert_eq!(kwargs.top_level["frequency_penalty"], 0.5);
        assert_eq!(kwargs.extra_body["thinking"]["type"], "enabled");
        assert_eq!(kwargs.extra_body["reasoning_effort"], "high");
        assert_eq!(kwargs.extra_body["foo"], "bar");
        let body = kwargs.request_body(&[json!({"role":"user","content":"hi"})], &[], true, true);
        assert_eq!(body["model"], "deepseek-v4.1-flash-1017");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["max_tokens"], 16384);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["foo"], "bar");
        assert!(body.get("api_key").is_none());
        assert!(body.get("timeout").is_none());
        assert!(body.get("num_retries").is_none());
    }

    #[test]
    fn kwargs_nanogpt_rewrite_and_hosted_openai_thinking() {
        let config = Config::default();
        let models = json!({});
        let mut mc = model_config();
        mc.model = "nanogpt/gpt-4o".into();
        mc.thinking = Some(true);
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.model, "openai/gpt-4o");
        assert_eq!(kwargs.top_level.get("think"), Some(&json!(true)));
        assert!(kwargs.extra_body.is_empty());

        mc.model = "openai/gpt-4o".into();
        mc.thinking = Some(false);
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert!(kwargs.top_level.get("think").is_none());
    }

    #[test]
    fn kwargs_self_hosted_template_and_ollama_and_anthropic() {
        let config = Config::default();
        let models = json!({});
        let mut mc = model_config();
        mc.model = "openai/qwen3.5".into();
        mc.thinking = Some(true);
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.extra_body["enable_thinking"], true);
        assert_eq!(
            kwargs.extra_body["chat_template_kwargs"]["enable_thinking"],
            true
        );

        mc.model = "openai/qwen3.5".into();
        mc.thinking = None;
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.extra_body["enable_thinking"], true);

        mc.model = "ollama/llama3".into();
        mc.thinking = None;
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.top_level["think"], false);
        assert_eq!(kwargs.top_level["num_ctx"], 128000);

        mc.model = "anthropic/claude-3-5-sonnet".into();
        mc.thinking = Some(true);
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.top_level["thinking"]["budget_tokens"], 10000);
        assert_eq!(kwargs.top_level["temperature"], 1);
    }

    #[test]
    fn max_tokens_config_precedence_and_penalties_clamp() {
        let mut config = Config::default();
        config
            .model_max_tokens
            .insert("openai/deepseek-*".into(), 4096);
        config.server.llm_num_retries = 7;
        let models = json!({"openai/deepseek-v4.1": {
            "frequency_penalty": 5.0, "presence_penalty": -0.2
        }});
        let mut mc = model_config();
        mc.model = "openai/deepseek-v4.1".into();
        mc.thinking = Some(true);
        let kwargs = build_llm_kwargs(&mc, &config, &models);
        assert_eq!(kwargs.max_tokens, 4096);
        assert_eq!(kwargs.num_retries, 7);
        assert_eq!(kwargs.top_level["frequency_penalty"], 2.0);
        assert_eq!(kwargs.top_level["presence_penalty"], -0.2);
    }

    #[test]
    fn classify_http_failure_covers_fallback_categories() {
        let rate = classify_http_failure(429, "{}", Some("12"));
        assert!(
            matches!(rate.failure, Failure::RateLimited { retry_after: Some(d) } if d.as_secs() == 12)
        );
        assert!(rate.retryable);
        let busy = classify_http_failure(529, "{}", None);
        assert_eq!(busy.failure, Failure::Busy);
        assert!(busy.retryable);
        let overloaded = classify_http_failure(500, "Model overloaded", None);
        assert_eq!(overloaded.failure, Failure::Busy);
        let unavailable = classify_http_failure(502, "bad gateway", None);
        assert_eq!(unavailable.failure, Failure::Unavailable);
        let timeout = classify_http_failure(408, "", None);
        assert_eq!(timeout.failure, Failure::Timeout);
        let other = classify_http_failure(401, "unauthorized", None);
        assert!(matches!(other.failure, Failure::Other(_)));
        assert!(!other.retryable);
        let overflow = classify_http_failure(400, "maximum context length exceeded", None);
        assert!(overflow.context_overflow);
        assert!(overflow.retryable);
    }

    #[test]
    fn jitter_and_request_body_stream_flags() {
        let d = decorrelated_jitter(0.0, 5.0, 15.0, 0.5);
        assert!((5.0..=15.0).contains(&d));
        let kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        let body = kwargs.request_body(&[], &[], false, true);
        assert!(body.get("stream").is_none());
        assert!(body.get("stream_options").is_none());
        let body = kwargs.request_body(&[], &[json!({"type":"function"})], true, false);
        assert!(body.get("stream_options").is_none());
        assert_eq!(body["tools"][0]["type"], "function");
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn call_completion_nonstream_and_tool_calls() {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    Json(json!({
                        "choices": [{
                            "finish_reason": "tool_calls",
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {"name": "Read", "arguments": "{\"path\":\"/x\"}"}
                                }]
                            }
                        }],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 3}
                    }))
                }
            }),
        );
        let base = spawn(app).await;
        let mut kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        kwargs.api_base = Some(base.clone());
        let client = build_http_client().unwrap();
        let mut texts = Vec::new();
        let result = call_completion(
            &client,
            &kwargs,
            &[json!({"role":"user","content":"hi"})],
            &[json!({"type":"function","function":{"name":"Read"}})],
            false,
            0,
            false,
            &mut |t| texts.push(t.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(result.text, "");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "Read");
        assert_eq!(result.tool_calls[0].arguments, "{\"path\":\"/x\"}");
        assert_eq!(result.usage.unwrap().input_tokens, 10);
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["model"], "deepseek-v4.1-flash-1017");
        assert_eq!(body["messages"][0]["content"], "hi");
        assert!(body.get("stream").is_none());
        assert_eq!(body["max_tokens"], 16384);
    }

    #[tokio::test]
    async fn call_completion_streams_text_tools_and_usage() {
        let chunks = [
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"Hel"},"finish_reason":null}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"lo"},"finish_reason":null}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","function":{"name":"Bash","arguments":"{\"command\""}}]}}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"pwd\"}"}}]},"finish_reason":"tool_calls"}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":5}})
            ),
            "data: [DONE]\n\n".to_string(),
        ];
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async move {
                let body = chunks.join("");
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        );
        let base = spawn(app).await;
        let mut kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        kwargs.api_base = Some(base);
        let client = build_http_client().unwrap();
        let mut texts = Vec::new();
        let result = call_completion(
            &client,
            &kwargs,
            &[json!({"role":"user","content":"hi"})],
            &[],
            true,
            0,
            false,
            &mut |t| texts.push(t.to_string()),
        )
        .await
        .unwrap();
        assert_eq!(texts, vec!["Hel", "lo"]);
        assert_eq!(result.text, "Hello");
        assert_eq!(result.tool_calls[0].name, "Bash");
        assert_eq!(result.tool_calls[0].arguments, "{\"command\":\"pwd\"}");
        assert_eq!(result.usage.unwrap().output_tokens, 5);
        assert!(result.incremental);
    }

    #[tokio::test]
    async fn call_completion_classifies_http_errors() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async move {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    [(axum::http::header::RETRY_AFTER, "3")],
                    "rate limit",
                )
            }),
        );
        let base = spawn(app).await;
        let mut kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        kwargs.api_base = Some(base);
        let client = build_http_client().unwrap();
        let err = call_completion(&client, &kwargs, &[], &[], false, 0, false, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(
            err.failure,
            Failure::RateLimited { retry_after: Some(d) } if d.as_secs() == 3
        ));
        assert!(err.retryable);
    }

    #[tokio::test]
    async fn stream_think_filter_and_ollama_empty_id() {
        let chunks = [
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"<think>why</think>ok"},"finish_reason":"stop"}]})
            ),
            format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"Read","arguments":"{}"}}]}}]})
            ),
            "data: [DONE]\n\n".to_string(),
        ];
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let body = chunks.join("");
                async move { body }
            }),
        );
        let base = spawn(app).await;
        let mut kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        kwargs.api_base = Some(base);
        let client = build_http_client().unwrap();
        let result = call_completion(&client, &kwargs, &[], &[], true, 2, true, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(result.text, "ok");
        assert_eq!(result.tool_calls[0].id, "ollama_2_0");
        assert_eq!(result.tool_calls.len(), 1);
    }

    #[test]
    fn public_error_helpers_and_iteration_normalization() {
        let err = other_error("boom");
        assert!(matches!(err.failure, Failure::Other(_)));
        assert!(failure_outcome(Failure::Busy).is_err());
        let value = json!({
            "choices": [{"finish_reason":"stop","message":{"content":"<think>x</think>answer"}}]
        });
        let result = normalize_iteration(&value).unwrap();
        assert_eq!(result.text, "answer");
        let fallback = normalize_nonstream(
            &json!({
                "choices": [{"message":{"content":"Thinking Process\n\nshort"}}]
            }),
            false,
            true,
        )
        .unwrap();
        assert_eq!(fallback.text, "short");
    }

    #[tokio::test]
    async fn stream_invalid_json_body_is_retryable_unavailable() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async move { (axum::http::StatusCode::OK, "not json") }),
        );
        let base = spawn(app).await;
        let mut kwargs = build_llm_kwargs(&model_config(), &Config::default(), &json!({}));
        kwargs.api_base = Some(base);
        let client = build_http_client().unwrap();
        let err = call_completion(&client, &kwargs, &[], &[], false, 0, false, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err.failure, Failure::Other(_)));
        assert!(!err.retryable);
    }
}
