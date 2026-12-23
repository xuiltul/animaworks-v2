//! Parse the Codex CLI `--json` event stream and classify failures.
//!
//! Ported from v1 `core/execution/engines/codex/events.py` (CLI exec path and
//! shared item helpers) and `core/llm/guard/error_classifier.py` patterns.
use crate::rt::engine::{Event, Failure, RunOutcome};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::time::Duration;

use super::tool_evidence::ToolEvidence;

const TOOL_TYPES: [&str; 7] = [
    "command_execution",
    "mcp_tool_call",
    "file_change",
    "web_search",
    "dynamic_tool_call",
    "collab_agent_tool_call",
    "tool_use",
];

pub(crate) struct EventParser {
    response_parts: Vec<String>,
    tool_names: Vec<String>,
    tool_call_count: usize,
    started_tools: HashSet<String>,
    session_id: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    usage_prev: Option<(u64, u64, u64, u64)>,
    errors: Vec<String>,
    completed_turns: i64,
    thinking_started: bool,
    evidence: ToolEvidence,
}

impl EventParser {
    pub(crate) fn new() -> Self {
        Self::with_evidence(ToolEvidence::new(None))
    }

    pub(crate) fn for_run(req: &super::RunRequest) -> Self {
        Self::with_evidence(ToolEvidence::new(Some(req.anima_dir.clone())).for_run(req))
    }

    pub(crate) fn with_evidence(evidence: ToolEvidence) -> Self {
        Self {
            response_parts: Vec::new(),
            tool_names: Vec::new(),
            tool_call_count: 0,
            started_tools: HashSet::new(),
            session_id: None,
            input_tokens: 0,
            output_tokens: 0,
            usage_prev: None,
            errors: Vec::new(),
            completed_turns: 0,
            thinking_started: false,
            evidence,
        }
    }

    /// Feed one parsed JSON stdout line, appending emitted events to `events`.
    pub(crate) fn feed(&mut self, payload: &Value, events: &mut Vec<Event>) {
        let Some(obj) = payload.as_object() else {
            return;
        };
        let raw_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let ptype = raw_type.replace('/', ".");
        match ptype.as_str() {
            "thread.started" => {
                let id = first_str(obj, &["thread_id", "threadId"]);
                if !id.is_empty() && self.session_id.as_deref() != Some(id.as_str()) {
                    self.session_id = Some(id.clone());
                    events.push(Event::Session(id));
                }
            }
            "turn.started" => {
                self.usage_prev = None;
            }
            "item.started" => {
                if let Some(item) = obj.get("item").and_then(Value::as_object) {
                    let item_type = normalise_item_type(&item_str(item, "type"));
                    let item_id = item_str(item, "id");
                    if TOOL_TYPES.contains(&item_type.as_str())
                        && !self.started_tools.contains(&item_id)
                    {
                        self.started_tools.insert(item_id.clone());
                        let name = item_tool_name(item, &item_type);
                        events.push(Event::ToolUse {
                            id: item_id,
                            name,
                            input: tool_input(item, &item_type),
                        });
                    }
                }
            }
            "item.completed" => {
                if let Some(item) = obj.get("item").and_then(Value::as_object) {
                    self.handle_item_completed(item, events);
                }
            }
            "turn.completed" => {
                self.completed_turns += 1;
                if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                    self.handle_usage(usage, events);
                }
            }
            "turn.failed" | "thread.failed" => {
                let message = error_message_from_payload(obj);
                if !message.is_empty() {
                    self.errors.push(message);
                }
            }
            "error" => {
                let message = error_message_from_payload(obj);
                if !message.is_empty() {
                    self.errors.push(message);
                }
            }
            _ => {}
        }
    }

    fn handle_item_completed(&mut self, item: &Map<String, Value>, events: &mut Vec<Event>) {
        let item_type = normalise_item_type(&item_str(item, "type"));
        let item_id = item_str(item, "id");
        match item_type.as_str() {
            "agent_message" | "assistant_message" => {
                let text = extract_item_text(item);
                if !text.is_empty() {
                    self.response_parts.push(text.clone());
                    events.push(Event::Text(text));
                }
            }
            "reasoning" => {
                // v1 `_handle_reasoning_item` sends thinking events without
                // folding reasoning into the final answer.
                let text = extract_item_text(item);
                if !text.is_empty() {
                    if !self.thinking_started {
                        self.thinking_started = true;
                        events.push(Event::ThinkingStart);
                    }
                    events.push(Event::ThinkingDelta(text));
                }
            }
            "plan" | "plan_update" => {
                let text = format_plan_update(item);
                if !text.is_empty() {
                    events.push(Event::Text(text));
                }
            }
            "error" => {
                let message = first_str(item, &["message", "text"]);
                if !message.is_empty() {
                    self.errors.push(message);
                } else if let Some(message) = item.get("error") {
                    let message = value_to_text(message);
                    if !message.is_empty() {
                        self.errors.push(message);
                    }
                }
            }
            t if TOOL_TYPES.contains(&t) => {
                self.finish_tool(item, &item_type, &item_id, events);
            }
            _ => {}
        }
    }

    fn finish_tool(
        &mut self,
        item: &Map<String, Value>,
        item_type: &str,
        item_id: &str,
        events: &mut Vec<Event>,
    ) {
        let name = item_tool_name(item, item_type);
        if !self.started_tools.contains(item_id) {
            self.started_tools.insert(item_id.to_string());
            events.push(Event::ToolUse {
                id: item_id.to_string(),
                name: name.clone(),
                input: tool_input(item, item_type),
            });
        }
        let output = tool_output(item, item_type);
        let is_error = tool_is_error(item, item_type);
        if item_type == "command_execution" {
            let exit_code = item
                .get("exit_code")
                .filter(|value| !value.is_null())
                .cloned();
            let evidence_is_error = match exit_code.as_ref() {
                None | Some(Value::Null) => false,
                Some(Value::Number(n)) => n.as_f64().is_none_or(|value| value != 0.0),
                Some(Value::Bool(b)) => *b,
                Some(_) => true,
            };
            let extra = exit_code.map(|value| {
                let mut meta = Map::new();
                meta.insert("exit_code".to_string(), value);
                meta
            });
            let input = tool_input(item, item_type)
                .as_object()
                .cloned()
                .unwrap_or_default();
            self.evidence.record_tool_call(
                "Bash",
                &input,
                item_id,
                &output,
                evidence_is_error,
                extra.as_ref(),
            );
        } else if item_type == "file_change" {
            let input = tool_input(item, item_type)
                .as_object()
                .cloned()
                .unwrap_or_default();
            self.evidence
                .record_tool_call("Edit", &input, item_id, &output, false, None);
        }
        self.tool_call_count += 1;
        self.tool_names
            .push(tool_fallback_name(item, item_type, &name));
        events.push(Event::ToolResult {
            id: item_id.to_string(),
            name,
            output,
            is_error,
        });
    }

    fn handle_usage(&mut self, usage: &Map<String, Value>, events: &mut Vec<Event>) {
        let parsed = usage_tuple(usage);
        let structured = usage_is_structured(usage);
        let last = if structured {
            usage
                .get("last")
                .and_then(Value::as_object)
                .map(usage_tuple)
        } else {
            None
        };
        if self.usage_prev == Some(parsed) {
            return;
        }
        let (delta_in, delta_out, delta_read, delta_write) = match self.usage_prev {
            None => parsed,
            Some((prev_in, prev_out, prev_read, prev_write))
                if parsed.0 >= prev_in
                    && parsed.1 >= prev_out
                    && parsed.2 >= prev_read
                    && parsed.3 >= prev_write =>
            {
                (
                    parsed.0 - prev_in,
                    parsed.1 - prev_out,
                    parsed.2 - prev_read,
                    parsed.3 - prev_write,
                )
            }
            // A counter reset starts a new epoch; v1 charges the request's
            // ``last`` breakdown when present, otherwise the new total.
            Some(_) => last.unwrap_or(parsed),
        };
        self.usage_prev = Some(parsed);
        self.input_tokens = self.input_tokens.saturating_add(delta_in);
        self.output_tokens = self.output_tokens.saturating_add(delta_out);
        if delta_in > 0 || delta_out > 0 || delta_read > 0 || delta_write > 0 {
            events.push(Event::Usage {
                input_tokens: delta_in,
                output_tokens: delta_out,
                cache_read_tokens: delta_read,
                cache_write_tokens: delta_write,
            });
            events.push(Event::UsageChunk {
                input_tokens: delta_in,
                output_tokens: delta_out,
                cache_read_tokens: delta_read,
                cache_write_tokens: delta_write,
            });
        }
    }

    /// The last completed agent message, matching v1 SDK `turn.final_response`.
    pub(crate) fn final_response(&self) -> Option<String> {
        self.response_parts
            .last()
            .filter(|text| !text.is_empty())
            .cloned()
    }

    pub(crate) fn finish_interrupted(self) -> RunOutcome {
        let text = self.response_parts.join("\n");
        let num_turns = if self.completed_turns > 0 {
            self.completed_turns
        } else if !text.is_empty() || self.tool_call_count > 0 {
            1
        } else {
            0
        };
        RunOutcome {
            text,
            tool_calls: self.tool_call_count,
            session_id: self.session_id,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            failure: None,
            failure_text: None,
            stop_kind: Some("interrupted".to_string()),
            num_turns,
            truncated: false,
            session_rotation_pending: false,
            ..RunOutcome::default()
        }
    }

    pub(crate) fn finish(self, exit_code: i32, stderr: &str, timed_out: bool) -> RunOutcome {
        let mut text = self.response_parts.join("\n");
        if text.is_empty() && !self.tool_names.is_empty() {
            text = synthesise_fallback(&self.tool_names);
        }
        let mut failure = None;
        if timed_out {
            failure = Some(Failure::Timeout);
        } else if exit_code != 0 {
            let trimmed = stderr.trim();
            let message = if !trimmed.is_empty() {
                trimmed.to_string()
            } else if let Some(error) = self.errors.last() {
                error.clone()
            } else {
                format!("codex exec exited with code {exit_code}")
            };
            failure = Some(classify_failure(&message));
        }
        // v1 (`codex/events.py:629-636`) ignores error events when codex exits 0, e.g. a
        // retried stream disconnect; failing here would start a fallback run after the turn
        // already did its work.
        let num_turns = if self.completed_turns > 0 {
            self.completed_turns
        } else if !text.is_empty() || self.tool_call_count > 0 {
            1
        } else {
            0
        };
        RunOutcome {
            text,
            tool_calls: self.tool_call_count,
            session_id: self.session_id,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            failure,
            failure_text: None,
            stop_kind: None,
            num_turns,
            truncated: false,
            session_rotation_pending: false,
            ..RunOutcome::default()
        }
    }
}

fn synthesise_fallback(names: &[String]) -> String {
    let shown: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
    let suffix = if names.len() > 5 { ", …" } else { "" };
    format!(
        "(completed {} tool call(s): {}{})",
        names.len(),
        shown.join(", "),
        suffix
    )
}

fn normalise_item_type(raw: &str) -> String {
    match raw {
        "agentMessage" => "agent_message".to_string(),
        "commandExecution" => "command_execution".to_string(),
        "mcpToolCall" => "mcp_tool_call".to_string(),
        "fileChange" => "file_change".to_string(),
        "webSearch" => "web_search".to_string(),
        "dynamicToolCall" => "dynamic_tool_call".to_string(),
        "collabAgentToolCall" => "collab_agent_tool_call".to_string(),
        other => other.to_string(),
    }
}

fn item_str(item: &Map<String, Value>, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn first_str(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            return s.to_string();
        }
    }
    String::new()
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn extract_item_text(item: &Map<String, Value>) -> String {
    if let Some(content) = item.get("content") {
        match content {
            Value::String(s) => return s.clone(),
            Value::Array(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        Value::String(s) => out.push_str(s),
                        Value::Object(map) => {
                            if let Some(text) = map.get("text").and_then(Value::as_str) {
                                out.push_str(text);
                            }
                        }
                        _ => {}
                    }
                }
                return out;
            }
            _ => {}
        }
    }
    if let Some(text) = item.get("text").and_then(Value::as_str)
        && !text.is_empty()
    {
        return text.to_string();
    }
    if let Some(Value::Array(parts)) = item.get("summary") {
        let mut out = String::new();
        for part in parts {
            match part {
                Value::String(s) => out.push_str(s),
                Value::Object(obj) => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    } else {
                        out.push_str(&part.to_string());
                    }
                }
                other => out.push_str(&other.to_string()),
            }
        }
        return out;
    }
    String::new()
}

fn item_tool_name(item: &Map<String, Value>, item_type: &str) -> String {
    match item_type {
        "mcp_tool_call" => {
            let server = item_str(item, "server");
            let tool = item_str(item, "tool");
            if !server.is_empty() {
                format!("{server}/{tool}")
            } else if !tool.is_empty() {
                tool
            } else {
                "mcp_tool".to_string()
            }
        }
        "command_execution" => {
            let cmd = item_str(item, "command");
            if cmd.is_empty() {
                "command".to_string()
            } else {
                cmd.chars().take(60).collect()
            }
        }
        "file_change" => "file_change".to_string(),
        "web_search" => {
            let query = item_str(item, "query");
            if query.is_empty() {
                "web_search".to_string()
            } else {
                format!("web_search: {}", query.chars().take(48).collect::<String>())
            }
        }
        other => {
            let name = item_str(item, "name");
            if !name.is_empty() {
                name
            } else if !other.is_empty() {
                other.to_string()
            } else {
                "unknown".to_string()
            }
        }
    }
}

/// v1 tool-call records use an 80-char command name for fallback text while
/// start/end events expose the 60-char human-readable tool name.
fn tool_fallback_name(item: &Map<String, Value>, item_type: &str, event_name: &str) -> String {
    if item_type == "command_execution" {
        let cmd = item_str(item, "command");
        if !cmd.is_empty() {
            return cmd.chars().take(80).collect();
        }
    }
    event_name.to_string()
}

fn tool_input(item: &Map<String, Value>, item_type: &str) -> Value {
    match item_type {
        "mcp_tool_call" => item.get("arguments").cloned().unwrap_or_else(|| json!({})),
        "command_execution" => json!({"command": item_str(item, "command")}),
        "file_change" => json!({"file_path": format_changes(item.get("changes"))}),
        "web_search" => json!({"query": item_str(item, "query")}),
        _ => item
            .get("input")
            .or_else(|| item.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({})),
    }
}

fn tool_output(item: &Map<String, Value>, item_type: &str) -> String {
    match item_type {
        "mcp_tool_call" => cli_exec_result_text(item.get("result")),
        "command_execution" => {
            let aggregated = item.get("aggregated_output");
            let value = match aggregated {
                Some(v) if is_truthy(v) => v,
                _ => item.get("output").unwrap_or(&Value::Null),
            };
            value_to_text(value)
        }
        "file_change" => {
            let detail = format_changes(item.get("changes"));
            let status = item_str(item, "status");
            if status.is_empty() { detail } else { status }
        }
        "web_search" => cli_exec_result_text(item.get("result")),
        _ => item
            .get("result")
            .map(|value| cli_exec_result_text(Some(value)))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item.get("output").map(value_to_text).unwrap_or_default()),
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn tool_is_error(item: &Map<String, Value>, item_type: &str) -> bool {
    match item_type {
        "mcp_tool_call" => item.get("error").is_some_and(|v| !v.is_null()),
        "command_execution" => {
            let code = item.get("exit_code").or_else(|| item.get("exitCode"));
            match code {
                Some(Value::Number(n)) => n.as_f64().is_none_or(|v| v != 0.0),
                // Python's ``exit_code is not None and exit_code != 0`` treats
                // every non-numeric JSON value (including "0") as an error.
                Some(Value::String(_)) => true,
                Some(Value::Bool(b)) => *b,
                Some(Value::Null) | None => false,
                Some(_) => true,
            }
        }
        _ => false,
    }
}

fn format_changes(changes: Option<&Value>) -> String {
    let Some(Value::Array(items)) = changes else {
        return String::new();
    };
    let mut parts = Vec::new();
    for change in items.iter().take(10) {
        let Some(obj) = change.as_object() else {
            continue;
        };
        let kind = match obj.get("kind") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Object(m)) => m
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !kind.is_empty() || !path.is_empty() {
            let joined = if kind.is_empty() {
                path.clone()
            } else if path.is_empty() {
                kind.clone()
            } else {
                format!("{kind}: {path}")
            };
            parts.push(joined.trim_matches(|c| c == ':' || c == ' ').to_string());
        }
    }
    parts.join("; ")
}

fn format_plan_update(item: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    let explanation = item_str(item, "explanation").trim().to_string();
    if !explanation.is_empty() {
        lines.push(explanation);
    }
    if let Some(Value::Array(plan)) = item.get("plan") {
        for step in plan.iter().take(10) {
            let Some(obj) = step.as_object() else {
                continue;
            };
            let step_text = first_str(obj, &["step", "text"]).trim().to_string();
            if step_text.is_empty() {
                continue;
            }
            let status = match obj.get("status") {
                Some(Value::Object(map)) => map
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                other => other.map(value_to_text).unwrap_or_default(),
            }
            .trim()
            .to_string();
            if status.is_empty() {
                lines.push(step_text);
            } else {
                lines.push(format!("[{status}] {step_text}"));
            }
        }
    }
    lines.join("\n")
}

fn cli_exec_result_text(result: Option<&Value>) -> String {
    match result {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(obj)) => {
            if let Some(Value::Array(content)) = obj.get("content") {
                let mut parts = String::new();
                let mut saw_text_part = false;
                for part in content {
                    if let Some(p) = part.as_object()
                        && p.get("type").and_then(Value::as_str) == Some("text")
                    {
                        saw_text_part = true;
                        parts.push_str(&value_to_text(p.get("text").unwrap_or(&Value::Null)));
                    }
                }
                if saw_text_part {
                    return parts;
                }
            }
            if let Some(text) = obj.get("text") {
                return value_to_text(text);
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn push_unique_part(parts: &mut Vec<String>, value: String) {
    if !value.is_empty() && !parts.iter().any(|p| p == &value) {
        parts.push(value);
    }
}

fn error_message_from_payload(obj: &Map<String, Value>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(error) = obj.get("error") {
        match error {
            Value::String(s) => push_unique_part(&mut parts, s.clone()),
            Value::Object(map) => {
                push_unique_part(&mut parts, first_str(map, &["message", "error"]));
                let code = first_str(map, &["code", "type"]);
                if !code.is_empty() && !parts.iter().any(|p| p.contains(&code)) {
                    push_unique_part(&mut parts, code);
                }
            }
            _ => {}
        }
    }
    push_unique_part(&mut parts, first_str(obj, &["message"]));
    for code in [first_str(obj, &["code"]), first_str(obj, &["error_code"])] {
        if !code.is_empty() && !parts.iter().any(|p| p.contains(&code)) {
            push_unique_part(&mut parts, code);
        }
    }
    parts.join(" ")
}

fn get_u64(obj: &Map<String, Value>, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(value) = obj.get(*key) {
            match value {
                Value::Number(n) => {
                    if let Some(v) = n.as_u64() {
                        return v;
                    }
                    if let Some(v) = n.as_f64()
                        && v > 0.0
                    {
                        return v as u64;
                    }
                }
                Value::String(s) => {
                    if let Ok(v) = s.parse::<u64>() {
                        return v;
                    }
                }
                _ => {}
            }
        }
    }
    0
}

fn has_usage_key(usage: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|k| usage.contains_key(*k))
}

const INPUT_TOKEN_KEYS: [&str; 4] = [
    "input_tokens",
    "inputTokens",
    "prompt_tokens",
    "promptTokens",
];
const OUTPUT_TOKEN_KEYS: [&str; 4] = [
    "output_tokens",
    "outputTokens",
    "completion_tokens",
    "completionTokens",
];
const CACHE_READ_KEYS: [&str; 3] = [
    "cached_input_tokens",
    "cachedInputTokens",
    "cache_read_tokens",
];
const CACHE_WRITE_KEYS: [&str; 3] = [
    "cache_write_input_tokens",
    "cacheWriteInputTokens",
    "cache_write_tokens",
];

fn usage_is_structured(usage: &Map<String, Value>) -> bool {
    !has_usage_key(usage, &INPUT_TOKEN_KEYS)
        && !has_usage_key(usage, &OUTPUT_TOKEN_KEYS)
        && usage.get("total").is_some_and(Value::is_object)
}

fn usage_tuple(usage: &Map<String, Value>) -> (u64, u64, u64, u64) {
    if usage_is_structured(usage)
        && let Some(Value::Object(total)) = usage.get("total")
    {
        return usage_tuple(total);
    }
    let input = get_u64(usage, &INPUT_TOKEN_KEYS);
    let output = get_u64(usage, &OUTPUT_TOKEN_KEYS);
    let cache_read = get_u64(usage, &CACHE_READ_KEYS);
    let cache_write = get_u64(usage, &CACHE_WRITE_KEYS);
    (input, output, cache_read, cache_write)
}

/// Map a provider/tool error message to the shared failure enum.
pub(crate) fn classify_failure(message: &str) -> Failure {
    let msg = message.to_lowercase();
    let retry_after = extract_retry_after(&msg);

    // Safety-filter refusals are deterministic and classified before quota or
    // status heuristics (v1 `_CONTENT_POLICY_PATTERNS`).
    if contains_any(
        &msg,
        &[
            "flagged for possible cybersecurity risk",
            "trusted access for cyber",
            "violates our usage policies",
            "violates openai's usage policies",
            "your request was flagged by",
            "prompt was flagged by our safety",
            "responses cannot be generated due to safety",
            "content_filter",
            "responsibleaipolicyviolation",
        ],
    ) {
        return Failure::Other(message.trim().to_string());
    }

    if contains_any(
        &msg,
        &[
            "usagelimitexceeded",
            "usage limit exceeded",
            "hit your usage limit",
            "usage limit reached",
            "usage balance exhausted",
            "weekly limit",
            "usage_limit_reached",
            "limit. switch to another model",
            "limit_message, to continue",
            "quota exceeded",
            "insufficient_quota",
            "exceeded your current quota",
        ],
    ) {
        return Failure::RateLimited { retry_after: None };
    }
    if contains_any(
        &msg,
        &[
            "overloaded",
            "temporarily overloaded",
            "server is overloaded",
            "service is overloaded",
            "currently overloaded",
            "at capacity",
            "over capacity",
        ],
    ) {
        return Failure::Busy;
    }
    if contains_any(
        &msg,
        &[
            "rate limit",
            "rate_limit",
            "too many requests",
            "throttled",
            "throttlingexception",
            "requests per minute",
            "tokens per minute",
            "requests per day",
            "resource_exhausted",
            "please retry after",
            "try again in",
        ],
    ) {
        return Failure::RateLimited { retry_after };
    }
    if contains_any(
        &msg,
        &[
            "insufficient credits",
            "insufficient balance",
            "credit balance",
            "credits exhausted",
            "payment required",
            "billing hard limit",
            "account is deactivated",
            "out of funds",
            "balance_depleted",
        ],
    ) {
        return Failure::Other(message.trim().to_string());
    }
    if contains_any(
        &msg,
        &[
            "context length",
            "context size",
            "maximum context",
            "context window",
            "token limit",
            "too many tokens",
            "reduce the length",
            "prompt is too long",
            "prompt exceeds max length",
            "context_length_exceeded",
            "maximum number of tokens",
            "input is too long",
            "max_model_len",
        ],
    ) {
        return Failure::Other(message.trim().to_string());
    }
    if contains_any(
        &msg,
        &[
            "invalid model selection",
            "invalid model",
            "is not recognized as a known model",
            "model not available",
            "model_not_available",
            "model is not available",
            "model not found",
            "model_not_found",
        ],
    ) {
        return Failure::Unavailable;
    }
    if contains_any(
        &msg,
        &[
            "missing credentials",
            "invalid api key",
            "invalid_api_key",
            "authentication",
            "unauthorized",
            "forbidden",
            "invalid token",
            "token expired",
            "token revoked",
            "access denied",
            "permission denied",
        ],
    ) {
        return Failure::Unavailable;
    }
    if contains_any(&msg, &["timed out", "timeout", "deadline exceeded"]) {
        return Failure::Timeout;
    }
    if contains_any(
        &msg,
        &[
            "connectionrefused",
            "econnrefused",
            "connection reset",
            "connection refused",
            "connection aborted",
            "connection error",
            "server disconnected",
            "broken pipe",
            "peer closed connection",
            "network is unreachable",
            "name resolution",
            "temporary failure in name resolution",
        ],
    ) {
        return Failure::Other(message.trim().to_string());
    }
    if msg.contains("429") {
        return Failure::RateLimited { retry_after };
    }
    if msg.contains("401") || msg.contains("403") {
        return Failure::Unavailable;
    }
    if msg.contains("502") || msg.contains("503") {
        return Failure::Busy;
    }
    Failure::Other(message.trim().to_string())
}

fn contains_any(msg: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| msg.contains(p))
}

fn extract_retry_after(msg: &str) -> Option<Duration> {
    let patterns = [
        r"(?:retry after|try again in|please retry after)\s+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|m|min|minutes?|s|sec|seconds?)?",
    ];
    for pattern in patterns {
        if let Ok(re) = regex::Regex::new(pattern)
            && let Some(caps) = re.captures(msg)
            && let Some(raw) = caps.get(1)
            && let Ok(value) = raw.as_str().parse::<f64>()
            && value.is_finite()
            && value > 0.0
        {
            let unit = caps
                .get(2)
                .map(|m| m.as_str().to_lowercase())
                .unwrap_or_else(|| "s".to_string());
            let seconds = if unit.starts_with("ms") || unit.starts_with("milli") {
                value / 1000.0
            } else if unit.starts_with('m') && !unit.starts_with("ms") {
                value * 60.0
            } else {
                value
            };
            return Duration::try_from_secs_f64(seconds).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_line(parser: &mut EventParser, line: &str) -> Vec<Event> {
        let payload: Value = serde_json::from_str(line).unwrap();
        let mut events = Vec::new();
        parser.feed(&payload, &mut events);
        events
    }

    #[test]
    fn parses_cli_stream_into_events() {
        let mut parser = EventParser::new();
        let mut all = Vec::new();
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"thread.started","thread_id":"tid-1"}"#,
        ));
        all.extend(feed_line(&mut parser, r#"{"type":"turn.started"}"#));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"ls -la"}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"ls -la","aggregated_output":"a\nb","exit_code":0}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"hello"}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":3}}"#,
        ));
        assert_eq!(all[0], Event::Session("tid-1".into()));
        assert_eq!(
            all[1],
            Event::ToolUse {
                id: "i1".into(),
                name: "ls -la".into(),
                input: json!({"command": "ls -la"}),
            }
        );
        assert_eq!(
            all[2],
            Event::ToolResult {
                id: "i1".into(),
                name: "ls -la".into(),
                output: "a\nb".into(),
                is_error: false,
            }
        );
        assert_eq!(all[3], Event::Text("hello".into()));
        assert_eq!(
            all[4],
            Event::Usage {
                input_tokens: 12,
                output_tokens: 3,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(
            all[5],
            Event::UsageChunk {
                input_tokens: 12,
                output_tokens: 3,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        let outcome = parser.finish(0, "", false);
        assert_eq!(outcome.text, "hello");
        assert_eq!(outcome.tool_calls, 1);
        assert_eq!(outcome.session_id.as_deref(), Some("tid-1"));
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (12, 3));
        assert!(outcome.failure.is_none());
    }

    #[test]
    fn parses_reasoning_mcp_file_change_and_aliases() {
        let mut parser = EventParser::new();
        let mut all = Vec::new();
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"type":"reasoning","summary":["think ","more"]}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"id":"m1","type":"mcpToolCall","server":"aw","tool":"search","arguments":{"q":"x"},"result":{"content":[{"type":"text","text":"ok"}]}}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"id":"f1","type":"fileChange","changes":[{"kind":"update","path":"a.rs"}],"status":"applied"}}"#,
        ));
        all.extend(feed_line(
            &mut parser,
            r#"{"type":"item.completed","item":{"id":"c1","type":"commandExecution","command":"false","aggregated_output":"boom","exit_code":2}}"#,
        ));
        assert_eq!(all[0], Event::ThinkingStart);
        assert_eq!(all[1], Event::ThinkingDelta("think more".into()));
        assert!(matches!(&all[2], Event::ToolUse { name, .. } if name == "aw/search"));
        assert!(
            matches!(&all[3], Event::ToolResult { name, output, is_error: false, .. } if name == "aw/search" && output == "ok")
        );
        assert!(
            matches!(&all[5], Event::ToolResult { name, output, is_error: false, .. } if name == "file_change" && output == "applied")
        );
        assert!(matches!(&all[7], Event::ToolResult { is_error: true, .. }));
        let outcome = parser.finish(0, "", false);
        assert_eq!(
            outcome.text,
            "(completed 3 tool call(s): aw/search, file_change, false)"
        );
        assert_eq!(outcome.tool_calls, 3);
    }

    #[test]
    fn classifies_errors() {
        assert!(matches!(
            classify_failure("You have hit your usage limit"),
            Failure::RateLimited { retry_after: None }
        ));
        let Failure::RateLimited { retry_after } =
            classify_failure("Rate limit exceeded, try again in 2.5 seconds")
        else {
            panic!("expected rate limit");
        };
        assert_eq!(retry_after, Some(Duration::from_secs_f64(2.5)));
        assert_eq!(classify_failure("server is overloaded"), Failure::Busy);
        assert_eq!(
            classify_failure("invalid model selection"),
            Failure::Unavailable
        );
        assert_eq!(
            classify_failure("HTTP 401 unauthorized"),
            Failure::Unavailable
        );
        assert_eq!(classify_failure("request timed out"), Failure::Timeout);
        assert!(matches!(classify_failure("boom"), Failure::Other(s) if s == "boom"));
    }

    #[test]
    fn errors_and_fallback_outcomes() {
        let mut parser = EventParser::new();
        let mut events = Vec::new();
        parser.feed(
            &json!({"type":"turn.failed","error":{"message":"Rate limit exceeded"}}),
            &mut events,
        );
        // Like v1, only a non-zero exit is a failure; its message falls back to the error event.
        let failed = EventParser {
            errors: parser.errors.clone(),
            ..EventParser::new()
        }
        .finish(1, "", false);
        assert!(matches!(failed.failure, Some(Failure::RateLimited { .. })));
        let outcome = parser.finish(0, "", false);
        assert_eq!(outcome.failure, None);

        let mut parser = EventParser::new();
        let mut events = Vec::new();
        parser.feed(
            &json!({"type":"item.completed","item":{"id":"c","type":"command_execution","command":"echo","exit_code":0}}),
            &mut events,
        );
        let outcome = parser.finish(0, "", false);
        assert_eq!(outcome.text, "(completed 1 tool call(s): echo)");

        let timed_out = EventParser::new().finish(0, "", true);
        assert_eq!(timed_out.failure, Some(Failure::Timeout));
    }

    #[test]
    fn parses_synthetic_jsonl_fixture() {
        let fixture = include_str!("../../../tests/fixtures/rt/rt-engine-codex/stream.jsonl");
        let mut parser = EventParser::new();
        let mut all = Vec::new();
        for line in fixture.lines().filter(|line| !line.trim().is_empty()) {
            let payload: Value = serde_json::from_str(line).unwrap();
            parser.feed(&payload, &mut all);
        }
        let outcome = parser.finish(0, "", false);
        assert_eq!(all[0], Event::Session("tid-fixture-1".into()));
        assert!(matches!(&all[1], Event::ToolUse { name, .. } if name == "printf hello"));
        assert!(
            matches!(&all[2], Event::ToolResult { name, is_error: false, output, .. } if name == "printf hello" && output == "hello\n")
        );
        assert_eq!(all[3], Event::Text("First part.".into()));
        assert_eq!(all[4], Event::ThinkingStart);
        assert_eq!(all[5], Event::ThinkingDelta("thinking.".into()));
        assert!(matches!(&all[6], Event::ToolUse { name, .. } if name == "aw/search"));
        assert!(
            matches!(&all[7], Event::ToolResult { name, output, is_error: false, .. } if name == "aw/search" && output == "found")
        );
        assert!(matches!(&all[8], Event::ToolUse { name, .. } if name == "file_change"));
        assert!(
            matches!(&all[9], Event::ToolResult { name, is_error: false, output, .. } if name == "file_change" && output == "applied")
        );
        assert_eq!(all[10], Event::Text("Final part.".into()));
        assert!(matches!(&all[11], Event::ToolUse { name, .. } if name.starts_with("web_search")));
        assert!(matches!(
            &all[12],
            Event::ToolResult {
                is_error: false,
                ..
            }
        ));
        assert_eq!(
            all[13],
            Event::Usage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(
            all[14],
            Event::UsageChunk {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            }
        );
        assert_eq!(outcome.text, "First part.\nFinal part.");
        assert_eq!(outcome.tool_calls, 4);
        assert_eq!(outcome.session_id.as_deref(), Some("tid-fixture-1"));
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (100, 20));
        assert!(outcome.failure.is_none());
    }

    #[test]
    fn usage_structured_reset_and_output_edge_cases() {
        let mut parser = EventParser::new();
        let mut all = Vec::new();
        parser.feed(
            &json!({"type":"turn.completed","usage":{
                "total":{"input_tokens":100,"output_tokens":20},
                "last":{"input_tokens":10,"output_tokens":2}
            }}),
            &mut all,
        );
        parser.feed(
            &json!({"type":"turn.completed","usage":{
                "total":{"input_tokens":100,"output_tokens":20},
                "last":{"input_tokens":10,"output_tokens":2}
            }}),
            &mut all,
        );
        parser.feed(
            &json!({"type":"turn.completed","usage":{
                "total":{"input_tokens":5,"output_tokens":3},
                "last":{"input_tokens":4,"output_tokens":1}
            }}),
            &mut all,
        );
        assert_eq!(
            all,
            vec![
                Event::Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                Event::UsageChunk {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                Event::Usage {
                    input_tokens: 4,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                Event::UsageChunk {
                    input_tokens: 4,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            ]
        );
        let mut flat = EventParser::new();
        let mut flat_events = Vec::new();
        flat.feed(
            &json!({"type":"turn.completed","usage":{"prompt_tokens":7,"completion_tokens":2}}),
            &mut flat_events,
        );
        assert_eq!(
            flat_events,
            vec![
                Event::Usage {
                    input_tokens: 7,
                    output_tokens: 2,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                Event::UsageChunk {
                    input_tokens: 7,
                    output_tokens: 2,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
            ]
        );

        let with_text = json!({"content":[{"type":"text","text":"value"}],"text":"fallback"});
        assert_eq!(cli_exec_result_text(Some(&with_text)), "value");
        let empty_text = json!({"content":[{"type":"text","text":""}],"text":"fallback"});
        assert_eq!(cli_exec_result_text(Some(&empty_text)), "");
        let no_content = json!({"text":"fallback"});
        assert_eq!(cli_exec_result_text(Some(&no_content)), "fallback");
    }

    #[test]
    fn tool_errors_truncation_and_payload_codes() {
        let mut item = Map::new();
        item.insert("exit_code".into(), json!("0"));
        assert!(tool_is_error(&item, "command_execution"));
        item.insert("exit_code".into(), json!(false));
        assert!(!tool_is_error(&item, "command_execution"));
        item.insert("exit_code".into(), json!(true));
        assert!(tool_is_error(&item, "command_execution"));

        let payload = json!({
            "error":{"message":"Denied","code":"insufficient_quota"},
            "code":"insufficient_quota"
        });
        assert_eq!(
            error_message_from_payload(payload.as_object().unwrap()),
            "Denied insufficient_quota"
        );
        assert!(matches!(
            classify_failure(&error_message_from_payload(payload.as_object().unwrap())),
            Failure::RateLimited { retry_after: None }
        ));

        let content = classify_failure(
            "API Error 429: rate limit exceeded; prompt was flagged by our safety",
        );
        assert!(matches!(content, Failure::Other(s) if s.contains("flagged")));
        assert_eq!(
            classify_failure("temporary failure in name resolution"),
            Failure::Other("temporary failure in name resolution".into())
        );
    }

    #[test]
    fn usage_delta_cache_tokens_emit_v1_usage_chunk() {
        let mut parser = EventParser::new();
        let mut events = Vec::new();
        parser.feed(
            &json!({"type":"turn.completed","usage":{
                "input_tokens":10,"output_tokens":2,
                "cached_input_tokens":4,"cache_write_input_tokens":1
            }}),
            &mut events,
        );
        parser.feed(
            &json!({"type":"turn.completed","usage":{
                "input_tokens":15,"output_tokens":3,
                "cached_input_tokens":6,"cache_write_input_tokens":2
            }}),
            &mut events,
        );
        let chunks: Vec<String> = events
            .iter()
            .filter(|event| matches!(event, Event::UsageChunk { .. }))
            .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
            .map(|value| value.to_string())
            .collect();
        assert_eq!(
            chunks,
            vec![
                r#"{"type":"usage","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":4,"cache_write_tokens":1}}"#.to_string(),
                r#"{"type":"usage","usage":{"input_tokens":5,"output_tokens":1,"cache_read_tokens":2,"cache_write_tokens":1}}"#.to_string(),
            ]
        );
        assert!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Usage { .. }))
                .any(|event| matches!(
                    event,
                    Event::Usage {
                        input_tokens: 5,
                        output_tokens: 1,
                        cache_read_tokens: 2,
                        cache_write_tokens: 1
                    }
                ))
        );
        let outcome = parser.finish(0, "", false);
        assert_eq!((outcome.input_tokens, outcome.output_tokens), (15, 3));
    }

    #[test]
    fn fallback_truncates_to_first_five_names() {
        let mut parser = EventParser::new();
        let mut events = Vec::new();
        for index in 0..6 {
            parser.feed(
                &json!({"type":"item.completed","item":{
                    "id":format!("c{index}"),
                    "type":"command_execution",
                    "command":"x".repeat(100),
                    "exit_code":0
                }}),
                &mut events,
            );
        }
        let outcome = parser.finish(0, "", false);
        assert!(outcome.text.starts_with("(completed 6 tool call(s): "));
        assert!(outcome.text.contains(", …"));
        assert_eq!(outcome.tool_calls, 6);
    }
}
