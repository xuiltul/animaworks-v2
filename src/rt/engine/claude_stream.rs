//! Parses direct Claude CLI `stream-json` output into engine events and outcome state.
use std::collections::HashMap;

use serde_json::{Map, Value};

use super::Event;
use super::MessageInjector;
use super::litellm::context::ContextTracker;
use super::tool_evidence::ToolEvidence;

#[derive(Debug)]
pub(crate) struct PendingTool {
    id: String,
    name: String,
    input: Value,
    emitted_use: bool,
    emitted_result: bool,
    result_output: String,
    result_is_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSource {
    None,
    Stream,
    Assistant,
}

#[derive(Debug)]
pub(crate) struct StreamState {
    pub(crate) events: Vec<Event>,
    /// Assistant text blocks in the current result segment.
    response_text: Vec<String>,
    /// Streamed deltas in the current result segment.
    streamed_text: String,
    text_source: TextSource,
    /// Completed result segments that carried text, joined with a blank line later.
    finalized_segments: Vec<String>,
    segment_emitted_text: bool,
    pub(crate) pending_tools: Vec<PendingTool>,
    pub(crate) result_value: Option<Value>,
    pub(crate) assistant_error: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) stream_input_tokens: u64,
    pub(crate) stream_output_tokens: u64,
    pub(crate) stream_cache_read_tokens: u64,
    pub(crate) stream_cache_write_tokens: u64,
    pub(crate) result_input_tokens: Option<u64>,
    pub(crate) result_output_tokens: Option<u64>,
    result_num_turns: i64,
    tracker: Option<ContextTracker>,
    result_seen: bool,
    stream_tool_indices: HashMap<u64, String>,
    stream_tool_partials: HashMap<u64, String>,
    stream_thinking_indices: std::collections::HashSet<u64>,
    evidence: ToolEvidence,
}

fn as_u64(value: &Value) -> u64 {
    match value {
        Value::Number(num) => num
            .as_u64()
            .or_else(|| num.as_i64().filter(|v| *v >= 0).map(|v| v as u64))
            .or_else(|| num.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64))
            .unwrap_or(0),
        Value::String(s) => s.parse::<u64>().unwrap_or(0),
        Value::Bool(b) => u64::from(*b),
        _ => 0,
    }
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn usage_fields(value: &Value) -> Option<(u64, u64)> {
    let object = value.as_object()?;
    if object.is_empty() {
        return None;
    }
    let input = object.get("input_tokens").map(as_u64).unwrap_or(0);
    let output = object.get("output_tokens").map(as_u64).unwrap_or(0);
    Some((input, output))
}

fn usage_cache_fields(value: &Value) -> (u64, u64) {
    let Some(object) = value.as_object() else {
        return (0, 0);
    };
    let read = object
        .get("cache_read_input_tokens")
        .or_else(|| object.get("cache_read_tokens"))
        .map(as_u64)
        .unwrap_or(0);
    let write = object
        .get("cache_creation_input_tokens")
        .or_else(|| object.get("cache_write_tokens"))
        .map(as_u64)
        .unwrap_or(0);
    (read, write)
}

impl StreamState {
    pub(crate) fn new() -> Self {
        Self {
            events: Vec::new(),
            response_text: Vec::new(),
            streamed_text: String::new(),
            text_source: TextSource::None,
            finalized_segments: Vec::new(),
            segment_emitted_text: false,
            pending_tools: Vec::new(),
            result_value: None,
            assistant_error: None,
            session_id: None,
            stream_input_tokens: 0,
            stream_output_tokens: 0,
            stream_cache_read_tokens: 0,
            stream_cache_write_tokens: 0,
            result_input_tokens: None,
            result_output_tokens: None,
            result_num_turns: 0,
            tracker: None,
            result_seen: false,
            stream_tool_indices: HashMap::new(),
            stream_tool_partials: HashMap::new(),
            stream_thinking_indices: std::collections::HashSet::new(),
            evidence: ToolEvidence::new(None),
        }
    }

    pub(crate) fn with_run(mut self, req: &super::RunRequest) -> Self {
        self.evidence = ToolEvidence::new(Some(req.anima_dir.clone())).for_run(req);
        self
    }

    pub(crate) fn with_tracker(mut self, tracker: Option<ContextTracker>) -> Self {
        self.tracker = tracker;
        self
    }

    pub(crate) fn result_seen(&self) -> bool {
        self.result_seen
    }

    fn current_segment_text(&self) -> String {
        if !self.response_text.is_empty() {
            return self.response_text.join("\n");
        }
        self.streamed_text.clone()
    }

    pub(crate) fn full_text(&self) -> String {
        let current = self.current_segment_text();
        if self.finalized_segments.is_empty() {
            return current;
        }
        let mut parts = self.finalized_segments.clone();
        if !current.is_empty() {
            parts.push(current);
        }
        parts.join("\n\n")
    }

    pub(crate) fn assistant_text_joined(&self) -> String {
        self.full_text()
    }

    pub(crate) fn outcome_text(&self) -> String {
        let text = self.full_text();
        if text.is_empty() {
            "(no response)".to_string()
        } else {
            text
        }
    }

    pub(crate) fn partial_outcome_text(&self) -> String {
        self.full_text()
    }

    pub(crate) fn usage_totals(&self) -> (u64, u64) {
        let input = self.result_input_tokens.unwrap_or(self.stream_input_tokens);
        let output = self
            .result_output_tokens
            .unwrap_or(self.stream_output_tokens);
        (input, output)
    }

    pub(crate) fn num_turns(&self) -> i64 {
        self.result_num_turns
    }

    pub(crate) fn tool_call_count(&self) -> usize {
        self.pending_tools.len()
    }

    pub(crate) fn has_meaningful_event(&self) -> bool {
        self.events.iter().any(|event| {
            matches!(
                event,
                Event::Text(_)
                    | Event::ToolUse { .. }
                    | Event::ToolResult { .. }
                    | Event::ToolDetail { .. }
            )
        })
    }

    fn emit_segment_text(&mut self, text: &str) {
        if !self.segment_emitted_text && !self.finalized_segments.is_empty() {
            self.events.push(Event::Text("\n\n".to_string()));
        }
        self.segment_emitted_text = true;
        self.events.push(Event::Text(text.to_string()));
    }

    fn finalize_segment(&mut self) {
        let text = self.current_segment_text();
        if !text.is_empty() {
            self.finalized_segments.push(text);
        }
        self.response_text.clear();
        self.streamed_text.clear();
        self.text_source = TextSource::None;
        self.segment_emitted_text = false;
    }

    fn set_session(&mut self, value: Option<&Value>) {
        let Some(session) = value.and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.session_id.as_deref() == Some(session) {
            return;
        }
        self.session_id = Some(session.to_string());
        self.events.push(Event::Session(session.to_string()));
    }

    fn emit_usage(&mut self, input: u64, output: u64, cache_read: u64, cache_write: u64) {
        self.events.push(Event::Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
        });
    }

    fn handle_stream_delta(&mut self, event: &Value) {
        let delta = event.get("delta").cloned().unwrap_or(Value::Null);
        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
            "text_delta" => {
                if let Some(text) = delta.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.streamed_text.push_str(text);
                    if self.text_source != TextSource::Assistant {
                        self.text_source = TextSource::Stream;
                        self.emit_segment_text(text);
                    }
                }
            }
            "thinking_delta" => {
                if let Some(text) = delta.get("thinking").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.events.push(Event::ThinkingDelta(text.to_string()));
                }
            }
            "input_json_delta" => {
                if let Some(index) = event.get("index").and_then(Value::as_u64)
                    && let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                {
                    self.stream_tool_partials
                        .entry(index)
                        .or_default()
                        .push_str(partial);
                }
            }
            _ => {}
        }
    }

    fn flush_stream_tool_partials(&mut self) {
        for (index, partial) in self.stream_tool_partials.drain() {
            let Some(id) = self.stream_tool_indices.get(&index).cloned() else {
                continue;
            };
            if let Ok(parsed) = serde_json::from_str::<Value>(&partial)
                && let Some(pending) = self.pending_tools.iter_mut().find(|tool| tool.id == id)
                && pending.input.as_object().is_none_or(|obj| obj.is_empty())
            {
                pending.input = parsed;
            }
        }
    }

    fn handle_stream_event(&mut self, event: &Value) {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "message_start" => {
                if let Some(usage) = event
                    .get("message")
                    .and_then(|message| message.get("usage"))
                    && let Some((input, output)) = usage_fields(usage)
                {
                    self.stream_input_tokens = input;
                    self.stream_output_tokens = output;
                    let tracker_update = self.tracker.as_mut().map(|tracker| {
                        let (cache_read, cache_write) = usage_cache_fields(usage);
                        tracker.update_from_message_start(Some(usage));
                        tracker.persist_session_measurement();
                        self.stream_cache_read_tokens =
                            self.stream_cache_read_tokens.saturating_add(cache_read);
                        self.stream_cache_write_tokens =
                            self.stream_cache_write_tokens.saturating_add(cache_write);
                        (
                            tracker.usage_ratio(),
                            tracker.input_tokens().max(0) as u64,
                            tracker.context_window,
                            tracker.threshold,
                        )
                    });
                    if let Some((ratio, tracker_input, window, threshold)) = tracker_update {
                        self.emit_usage(
                            input,
                            output,
                            self.stream_cache_read_tokens,
                            self.stream_cache_write_tokens,
                        );
                        self.events.push(Event::ContextUpdate {
                            context_usage_ratio: ratio,
                            input_tokens: tracker_input,
                            context_window: window,
                            threshold,
                        });
                    } else {
                        self.emit_usage(input, output, 0, 0);
                    }
                }
            }
            "content_block_start" => {
                let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                if block.get("type").and_then(Value::as_str) == Some("thinking") {
                    if let Some(index) = event.get("index").and_then(Value::as_u64) {
                        self.stream_thinking_indices.insert(index);
                    }
                    self.events.push(Event::ThinkingStart);
                }
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let input = block
                        .get("input")
                        .cloned()
                        .unwrap_or_else(|| Value::Object(Map::new()));
                    if let Some(index) = event.get("index").and_then(Value::as_u64) {
                        self.stream_tool_indices.insert(index, id.clone());
                    }
                    if !self.pending_tools.iter().any(|tool| tool.id == id) {
                        self.pending_tools.push(PendingTool {
                            id,
                            name,
                            input,
                            emitted_use: false,
                            emitted_result: false,
                            result_output: String::new(),
                            result_is_error: false,
                        });
                    }
                }
            }
            "content_block_delta" => self.handle_stream_delta(event),
            "content_block_stop" => {
                if let Some(index) = event.get("index").and_then(Value::as_u64) {
                    self.flush_stream_tool_partials();
                    self.stream_tool_indices.remove(&index);
                    if self.stream_thinking_indices.remove(&index) {
                        self.events.push(Event::ThinkingEnd);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_assistant_block(&mut self, block: &Value) {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    self.response_text.push(text.to_string());
                    if self.text_source == TextSource::None {
                        self.text_source = TextSource::Assistant;
                        self.emit_segment_text(text);
                    }
                }
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                if let Some(pending) = self.pending_tools.iter_mut().find(|tool| tool.id == id) {
                    pending.name = name.clone();
                    pending.input = input.clone();
                    let detail = super::tool_summary::summarize_tool_args(&name, &input);
                    if !pending.emitted_use {
                        pending.emitted_use = true;
                        self.events.push(Event::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input,
                        });
                    }
                    if !detail.is_empty() {
                        self.events.push(Event::ToolDetail {
                            id: id.clone(),
                            name,
                            detail,
                        });
                    }
                } else {
                    self.pending_tools.push(PendingTool {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        emitted_use: true,
                        emitted_result: false,
                        result_output: String::new(),
                        result_is_error: false,
                    });
                    let detail = super::tool_summary::summarize_tool_args(&name, &input);
                    self.events.push(Event::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input,
                    });
                    if !detail.is_empty() {
                        self.events.push(Event::ToolDetail { id, name, detail });
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_assistant(&mut self, message: &Value) {
        self.set_session(message.get("session_id"));
        if let Some(error) = message.get("error").and_then(Value::as_str)
            && !error.is_empty()
        {
            self.assistant_error = Some(error.to_string());
        }
        let nested = message.get("message").unwrap_or(message);
        if let Some(error) = nested.get("error").and_then(Value::as_str)
            && !error.is_empty()
        {
            self.assistant_error = Some(error.to_string());
        }
        if let Some(blocks) = nested.get("content").and_then(Value::as_array) {
            for block in blocks {
                self.handle_assistant_block(block);
            }
        }
    }

    fn ensure_tool_use_emitted(&mut self, index: usize) {
        let Some(pending) = self.pending_tools.get_mut(index) else {
            return;
        };
        if pending.emitted_use {
            return;
        }
        pending.emitted_use = true;
        let event = Event::ToolUse {
            id: pending.id.clone(),
            name: pending.name.clone(),
            input: pending.input.clone(),
        };
        self.events.push(event);
    }

    fn tool_result_content(block: &Value) -> String {
        let content = block.get("content").cloned().unwrap_or(Value::Null);
        match &content {
            Value::Array(items) => items
                .iter()
                .filter_map(|item| item.as_object())
                .map(|item| item.get("text").map(python_str).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" "),
            Value::Null => String::new(),
            Value::String(s) if s.is_empty() => String::new(),
            Value::Bool(false) => String::new(),
            Value::Number(num) if num.as_f64() == Some(0.0) => String::new(),
            other => python_str(other),
        }
    }

    fn handle_tool_result_block(&mut self, block: &Value) {
        let id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let content = Self::tool_result_content(block);
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let evidence_name = self
            .pending_tools
            .iter()
            .find(|tool| tool.id == id)
            .map(|tool| tool.name.clone())
            .unwrap_or_else(|| "unknown".to_string());
        self.evidence
            .record_tool_result(&evidence_name, &id, &content, is_error, None);
        if let Some(index) = self.pending_tools.iter().position(|tool| tool.id == id) {
            self.ensure_tool_use_emitted(index);
            let (name, first_result) = {
                let pending = &mut self.pending_tools[index];
                let first = !pending.emitted_result;
                if first {
                    pending.result_output = content.clone();
                    pending.result_is_error = is_error;
                    pending.emitted_result = true;
                }
                (pending.name.clone(), first)
            };
            if first_result {
                self.events.push(Event::ToolResult {
                    id,
                    name,
                    output: content,
                    is_error,
                });
            }
        } else {
            self.events.push(Event::ToolResult {
                id,
                name: "unknown".to_string(),
                output: content,
                is_error,
            });
        }
    }

    fn handle_user(&mut self, message: &Value) {
        self.set_session(message.get("session_id"));
        let nested = message.get("message").unwrap_or(message);
        if let Some(blocks) = nested.get("content").and_then(Value::as_array) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                    self.handle_tool_result_block(block);
                }
            }
        }
    }

    fn handle_result(&mut self, message: &Value) {
        self.set_session(message.get("session_id"));
        self.finalize_segment();
        self.result_seen = true;
        self.result_value = Some(message.clone());
        if let Some(turns) = message.get("num_turns").and_then(Value::as_i64) {
            self.result_num_turns += turns;
        }
        if let Some(usage) = message.get("usage")
            && let Some((input, output)) = usage_fields(usage)
        {
            let (cache_read, cache_write) = usage_cache_fields(usage);
            self.result_input_tokens = Some(self.result_input_tokens.unwrap_or(0) + input);
            self.result_output_tokens = Some(self.result_output_tokens.unwrap_or(0) + output);
            self.emit_usage(input, output, cache_read, cache_write);
        }
    }

    /// Parse one line; returns whether this line itself was a result message.
    fn feed_line_message(&mut self, line: &str, injector: Option<&MessageInjector>) -> Option<bool> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            return None;
        };
        let message_type = message.get("type").and_then(Value::as_str).unwrap_or("");
        if message_type == "user"
            && (message.get("isReplay").and_then(Value::as_bool) == Some(true)
                || message
                    .get("message")
                    .and_then(|nested| nested.get("isReplay"))
                    .and_then(Value::as_bool)
                    == Some(true))
        {
            if let Some(uuid) = message.get("uuid").and_then(Value::as_str)
                && let Some(injector) = injector
                && let Some(ts) = injector.mark_replay(uuid)
            {
                self.events.push(Event::SteerRead { ts });
            }
            return Some(false);
        }
        match message_type {
            "stream_event" => {
                self.set_session(message.get("session_id"));
                if let Some(event) = message.get("event") {
                    self.handle_stream_event(event);
                }
            }
            "message_start"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop" => {
                self.handle_stream_event(&message);
            }
            "assistant" => self.handle_assistant(&message),
            "user" => self.handle_user(&message),
            "result" => {
                self.handle_result(&message);
                return Some(true);
            }
            "system" => self.set_session(message.get("session_id")),
            _ => self.set_session(message.get("session_id")),
        }
        Some(false)
    }

    /// Feed one stdout line. Returns true once a terminal result message was seen.
    pub(crate) fn feed_line(&mut self, line: &str) -> bool {
        match self.feed_line_message(line, None) {
            None => false,
            Some(is_result) => is_result || self.result_seen,
        }
    }

    /// Feed one line during a run, treating replay user lines as invisible and returning true
    /// only when this line is a new result.
    pub(crate) fn feed_line_with_replay(
        &mut self,
        line: &str,
        injector: Option<&MessageInjector>,
    ) -> bool {
        self.feed_line_message(line, injector).unwrap_or(false)
    }

    /// Finalize pending tools (missing results become errors) and return all events.
    pub(crate) fn finish(mut self) -> Vec<Event> {
        self.flush_stream_tool_partials();
        for index in 0..self.pending_tools.len() {
            self.ensure_tool_use_emitted(index);
            if !self.pending_tools[index].emitted_result {
                let pending = &mut self.pending_tools[index];
                pending.emitted_result = true;
                pending.result_is_error = true;
                let event = Event::ToolResult {
                    id: pending.id.clone(),
                    name: pending.name.clone(),
                    output: String::new(),
                    is_error: true,
                };
                self.events.push(event);
            }
        }
        self.events
    }
}
