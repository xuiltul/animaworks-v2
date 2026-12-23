//! Message construction, trust-boundary wrapping, thinking cleanup and context
//! compaction/preflight ported from v1 `core/trust.py`,
//! `core/execution/base.py`, and `core/execution/engines/litellm/_litellm_context.py`.
use crate::rt::assets::t;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::LazyLock;

pub const COMPACT_MSG_TRUNCATE_CHARS: usize = 2000;
pub const COMPACT_TOOL_ARGS_TRUNCATE_CHARS: usize = 200;
pub const COMPACT_MIN_CONTEXT_WINDOW: i64 = 16_000;
pub const COMPACT_MAX_SUMMARY_TOKENS: i64 = 4096;
pub const COMPACT_KEEP_RECENT_MSGS: usize = 6;
pub const FINAL_RESPONSE_ERROR_TEXT: &str =
    "Unable to generate a final response. Please try again.";

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Option<Value>,
    pub raw_arguments: Option<String>,
}

impl ParsedToolCall {
    pub fn arguments_value(&self) -> Value {
        self.arguments.clone().unwrap_or_else(|| json!({}))
    }
}

static BOUNDARY_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?(?:external_message|tool_result|priming)\b").unwrap());
static THINK_CLOSE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</think>\s*").unwrap());
static PARAGRAPH_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{2,}").unwrap());
static RULE_ONLY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[-*_] ?){3,}$").unwrap());
static UNTAGGED_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:Thinking Process|思考プロセス|Let me think|考え|Let me analyze|Reasoning)")
        .unwrap()
});
static TEXT_FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)```(?:json|tool_call)?\s*\n?(.*?)```").unwrap());
static PY_CALL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\w+)\(([^)]*)\)$").unwrap());
static PY_ARG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(\w+)=(?:"([^"]*?)"|'([^']*?)')"#).unwrap());

pub fn invalid_arguments_content(raw: &str) -> String {
    let truncated: String = raw.chars().take(500).collect();
    let mut out = String::from(
        "{\"status\":\"error\",\"error_type\":\"InvalidArguments\",\"message\":\"Failed to parse tool arguments\",\"context\":{\"raw_arguments\":",
    );
    out.push_str(&serde_json::to_string(&truncated).unwrap_or_else(|_| "\"\"".into()));
    out.push_str("},\"suggestion\":\"Ensure arguments are valid JSON\"}");
    out
}

pub fn tool_trust_level(name: &str) -> &'static str {
    let effective = name.strip_prefix("mcp__aw__").unwrap_or(name);
    match effective {
        "read_memory_file"
        | "write_memory_file"
        | "archive_memory_file"
        | "create_skill"
        | "promote_procedure_to_skill"
        | "list_directory"
        | "report_procedure_outcome"
        | "report_knowledge_outcome"
        | "refresh_tools"
        | "share_tool"
        | "backlog_task"
        | "update_task"
        | "list_tasks"
        | "heartbeat_done"
        | "review_initiative"
        | "post_channel"
        | "send_message"
        | "attach_file"
        | "create_anima"
        | "disable_subordinate"
        | "enable_subordinate"
        | "set_subordinate_model"
        | "restart_subordinate"
        | "call_human"
        | "delegate_task"
        | "submit_tasks"
        | "todo_write"
        | "task_tracker"
        | "grant_workspace_access"
        | "ping_subordinate"
        | "org_dashboard"
        | "set_subordinate_background_model"
        | "manage_channel"
        | "check_permissions"
        | "list_background_tasks"
        | "vault_get"
        | "vault_store"
        | "vault_list"
        | "trust_skill"
        | "archive_skill"
        | "restore_skill"
        | "block_skill"
        | "unblock_skill"
        | "delete_skill"
        | "curate_skills"
        | "set_skill_lifecycle" => "trusted",
        "read_file"
        | "search_code"
        | "write_file"
        | "edit_file"
        | "execute_command"
        | "Read"
        | "Write"
        | "Edit"
        | "Bash"
        | "Grep"
        | "Glob"
        | "read_subordinate_state"
        | "audit_subordinate" => "medium",
        _ => "untrusted",
    }
}

pub fn resolve_tool_trust(name: &str, args: Option<&Value>) -> &'static str {
    let mut effective = name.strip_prefix("mcp__aw__").unwrap_or(name);
    if (effective.eq_ignore_ascii_case("bash") || effective.eq_ignore_ascii_case("execute_command"))
        && let Some(command) = args.and_then(|a| a.get("command")).and_then(Value::as_str)
        && (command.contains("animaworks-tool board read")
            || command.contains("animaworks-tool board dm-history"))
    {
        return "untrusted";
    }
    if effective == "use_tool" {
        let tool = args
            .and_then(|a| a.get("tool_name"))
            .and_then(Value::as_str);
        let action = args.and_then(|a| a.get("action")).and_then(Value::as_str);
        if let (Some(tool), Some(action)) = (tool, action)
            && !tool.is_empty()
            && !action.is_empty()
        {
            let combined = format!("{tool}_{action}");
            return tool_trust_level(&combined);
        }
        return "untrusted";
    }
    let _ = &mut effective;
    tool_trust_level(effective)
}

pub fn escape_boundary_tags(content: &str) -> String {
    BOUNDARY_TAG_RE
        .replace_all(content, |caps: &regex::Captures| {
            let matched = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            if let Some(rest) = matched.strip_prefix('<') {
                format!("＜{rest}")
            } else {
                matched.to_string()
            }
        })
        .into_owned()
}

fn already_wrapped(result: &str) -> bool {
    let trimmed = result.trim_end();
    trimmed.starts_with("<tool_result tool=\"")
        && trimmed.contains(" trust=\"")
        && trimmed.ends_with("</tool_result>")
}

pub fn wrap_tool_result(name: &str, result: &str) -> String {
    if result.is_empty() {
        return String::new();
    }
    // The AnimaWorks MCP server already trust-wraps successful results.
    if already_wrapped(result) {
        return result.to_string();
    }
    let trust = tool_trust_level(name);
    let escaped = escape_boundary_tags(result);
    format!("<tool_result tool=\"{name}\" trust=\"{trust}\">\n{escaped}\n</tool_result>")
}

pub fn tool_result_message(name: &str, id: &str, output: &str) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": id,
        "content": wrap_tool_result(name, output),
    })
}

fn image_url_parts(images: &[Value]) -> Vec<Value> {
    images
        .iter()
        .map(|img| {
            let media_type = img.get("media_type").and_then(Value::as_str).unwrap_or("");
            let data = img.get("data").and_then(Value::as_str).unwrap_or("");
            json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{media_type};base64,{data}"),
                },
            })
        })
        .collect()
}

pub fn initial_messages(
    system_prompt: &str,
    user_prompt: &str,
    images: &[Value],
    prior_messages: &[Value],
) -> Vec<Value> {
    let mut messages = vec![json!({"role": "system", "content": system_prompt})];
    if !prior_messages.is_empty() {
        messages.extend(prior_messages.iter().cloned());
        if !images.is_empty()
            && messages
                .last()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("user")
        {
            let text = messages
                .last()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut parts = image_url_parts(images);
            parts.push(json!({"type": "text", "text": text}));
            if let Some(last) = messages.last_mut() {
                *last = json!({"role": "user", "content": parts});
            }
        }
        return messages;
    }
    if images.is_empty() {
        messages.push(json!({"role": "user", "content": user_prompt}));
    } else {
        let mut parts = image_url_parts(images);
        parts.push(json!({"type": "text", "text": user_prompt}));
        messages.push(json!({"role": "user", "content": parts}));
    }
    messages
}

pub fn assistant_message(text: &str, calls: &[ParsedToolCall]) -> Value {
    let serialized: Vec<Value> = calls
        .iter()
        .map(|call| {
            let arguments = match &call.arguments {
                Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "{}".into()),
                None => "{}".to_string(),
            };
            json!({
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": arguments},
            })
        })
        .collect();
    let content = if text.is_empty() {
        Value::Null
    } else {
        Value::String(text.to_string())
    };
    json!({
        "role": "assistant",
        "content": content,
        "tool_calls": serialized,
    })
}

/// Port of `_repair_json_arguments`: scan for balanced JSON objects in a
/// malformed argument string.
pub fn repair_json_arguments(raw: &str) -> Option<Value> {
    if raw.trim().is_empty() {
        return None;
    }
    let chars: Vec<char> = raw.chars().collect();
    for i in 0..chars.len() {
        if chars[i] != '{' {
            continue;
        }
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escape = false;
        for j in i..chars.len() {
            let ch = chars[j];
            if in_string {
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let candidate: String = chars[i..=j].iter().collect();
                        if let Ok(parsed) = serde_json::from_str::<Value>(&candidate)
                            && parsed.is_object()
                        {
                            return Some(parsed);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub fn parse_tool_call(id: &str, name: &str, raw_arguments: &str) -> ParsedToolCall {
    let parsed = if raw_arguments.trim().is_empty() {
        Some(json!({}))
    } else {
        serde_json::from_str::<Value>(raw_arguments)
            .ok()
            .filter(Value::is_object)
            .or_else(|| repair_json_arguments(raw_arguments))
    };
    ParsedToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: parsed.clone(),
        raw_arguments: parsed.is_none().then(|| raw_arguments.to_string()),
    }
}

fn extract_json_candidates(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    for start in 0..chars.len() {
        if chars[start] != '{' {
            continue;
        }
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escape = false;
        for end in start..chars.len() {
            let cur = chars[end];
            if in_string {
                if escape {
                    escape = false;
                } else if cur == '\\' {
                    escape = true;
                } else if cur == '"' {
                    in_string = false;
                }
                continue;
            }
            match cur {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        out.push(chars[start..=end].iter().collect::<String>());
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Port of `try_parse_text_tool_call` for plain-text tool calls.
pub fn try_parse_text_tool_call(text: &str, tool_names: &[String]) -> Option<(String, Value)> {
    if tool_names.is_empty() || text.is_empty() {
        return None;
    }
    let stripped = text.trim();
    let mut candidates = vec![stripped.to_string()];
    for caps in TEXT_FENCE_RE.captures_iter(stripped) {
        if let Some(block) = caps.get(1) {
            let b = block.as_str().trim();
            if !b.is_empty() {
                candidates.push(b.to_string());
            }
        }
    }
    candidates.extend(extract_json_candidates(stripped));
    let mut seen = HashSet::new();
    for candidate in candidates {
        if candidate.is_empty() || !seen.insert(candidate.clone()) {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&candidate) else {
            continue;
        };
        let func = obj.get("function").and_then(Value::as_object);
        let name = func
            .and_then(|f| f.get("name"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str);
        let Some(name) = name else {
            continue;
        };
        if !tool_names.iter().any(|n| n == name) {
            continue;
        }
        let raw_args = func
            .and_then(|f| f.get("arguments"))
            .or_else(|| obj.get("arguments"));
        let args = match raw_args {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                .ok()
                .filter(Value::is_object)
                .or_else(|| repair_json_arguments(s))
                .unwrap_or_else(|| json!({})),
            Some(Value::Object(o)) => Value::Object(o.clone()),
            _ => json!({}),
        };
        return Some((name.to_string(), args));
    }
    for line in stripped.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(caps) = PY_CALL_RE.captures(line) else {
            continue;
        };
        let name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if !tool_names.iter().any(|n| n == name) {
            continue;
        }
        let arg_text = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let mut map = Map::new();
        for arg in PY_ARG_RE.captures_iter(arg_text) {
            let key = arg.get(1).map(|m| m.as_str()).unwrap_or("");
            let val = arg
                .get(2)
                .or_else(|| arg.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            map.insert(key.to_string(), Value::String(val.to_string()));
        }
        return Some((name.to_string(), Value::Object(map)));
    }
    None
}

fn content_string(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

// ── Thinking cleanup ───────────────────────────────────────────

pub fn strip_thinking_tags(text: &str) -> (String, String) {
    if let Some(idx) = text.find("</think>") {
        let head = &text[..idx];
        let raw = head.trim_start();
        let thinking = raw.strip_prefix("<think").unwrap_or(raw);
        let tail = &text[idx + "</think>".len()..];
        let tail = tail.trim_start_matches(char::is_whitespace);
        let response = THINK_CLOSE_RE.replace_all(tail, "").into_owned();
        (thinking.to_string(), response)
    } else {
        (String::new(), text.to_string())
    }
}

pub fn resolve_streamed_leaked_thinking(full_text: &str) -> (String, String) {
    let (leaked, clean) = strip_thinking_tags(full_text);
    if !leaked.is_empty() && !full_text.contains("<think") {
        let cleaned = THINK_CLOSE_RE.replace_all(full_text, "").into_owned();
        return (String::new(), cleaned);
    }
    (leaked, clean)
}

pub fn strip_untagged_thinking(text: &str) -> (String, String) {
    let stripped = text.trim_start();
    if !UNTAGGED_PREFIX_RE.is_match(stripped) {
        return (String::new(), text.to_string());
    }
    if let Some(idx) = text.find("\n\n\n") {
        let thinking = &text[..idx];
        let response = &text[idx + 3..];
        if !thinking.is_empty() && !response.is_empty() {
            return (thinking.to_string(), response.to_string());
        }
    }
    if let Some(idx) = text.rfind("\n\n") {
        let thinking = &text[..idx];
        let response = &text[idx + 2..];
        if response.chars().count() > text.chars().count() * 4 / 10 {
            return (String::new(), text.to_string());
        }
        if !thinking.is_empty() && !response.is_empty() {
            return (thinking.to_string(), response.to_string());
        }
    }
    (String::new(), text.to_string())
}

pub fn join_answer_parts(parts: &[String]) -> String {
    let mut seen: HashSet<String> = HashSet::new();
    let mut merged: Vec<String> = Vec::new();
    for part in parts {
        for paragraph in PARAGRAPH_SPLIT_RE.split(part) {
            let text = paragraph.trim();
            if text.is_empty() {
                continue;
            }
            if text.chars().count() >= 8 {
                if seen.contains(text) {
                    continue;
                }
                seen.insert(text.to_string());
            } else if merged.last().map(|last| last == text).unwrap_or(false) {
                continue;
            }
            merged.push(text.to_string());
        }
    }
    while merged
        .last()
        .map(|s| RULE_ONLY_RE.is_match(s))
        .unwrap_or(false)
    {
        merged.pop();
    }
    merged.join("\n\n")
}

#[derive(Debug, Default)]
pub struct StreamingThinkFilter {
    buffer: String,
    done: bool,
    saw_think_close: bool,
}

const MAX_THINK_BUFFER: usize = 50_000;
const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

fn strip_orphan_think_close(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(idx) = rest.find(THINK_CLOSE) {
        out.push_str(&rest[..idx]);
        rest = rest[idx + THINK_CLOSE.len()..].trim_start_matches(|c: char| c.is_whitespace());
    }
    out.push_str(rest);
    out
}

impl StreamingThinkFilter {
    pub fn feed(&mut self, chunk: &str) -> (String, String) {
        if self.done {
            if chunk.contains(THINK_CLOSE) && self.saw_think_close {
                return (String::new(), strip_orphan_think_close(chunk));
            }
            return (String::new(), chunk.to_string());
        }
        self.buffer.push_str(chunk);
        if let Some(idx) = self.buffer.find(THINK_CLOSE) {
            self.done = true;
            self.saw_think_close = true;
            let head = self.buffer[..idx].to_string();
            let response = self.buffer[idx + THINK_CLOSE.len()..]
                .trim_start_matches('\n')
                .to_string();
            let stripped = head.trim_start();
            let thinking = stripped
                .strip_prefix(THINK_OPEN)
                .map(str::to_string)
                .unwrap_or(head);
            self.buffer.clear();
            return (thinking, response);
        }
        let stripped = self.buffer.trim_start();
        if !stripped.is_empty()
            && !stripped.starts_with(THINK_OPEN)
            && !THINK_OPEN.starts_with(stripped)
        {
            let text = std::mem::take(&mut self.buffer);
            self.done = true;
            return (String::new(), text);
        }
        if self.buffer.chars().count() > MAX_THINK_BUFFER {
            let text = std::mem::take(&mut self.buffer);
            self.done = true;
            return (String::new(), text);
        }
        (String::new(), String::new())
    }

    pub fn flush(&mut self) -> String {
        if self.buffer.is_empty() {
            return String::new();
        }

        std::mem::take(&mut self.buffer)
    }
}

// ── Compaction / preflight ─────────────────────────────────────

pub fn resolve_compaction_threshold(models: &Value, model: &str) -> Option<i64> {
    let entry = crate::rt::engine::litellm::config::match_models_json(models, model)?;
    entry
        .get("compaction_threshold_tokens")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|v| *v > 0)
}

/// Length of Python `json.dumps(value)` (default separators and ensure_ascii=True).
fn py_json_len(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => {
            let mut len = 2;
            for c in s.chars() {
                len += match c {
                    '"' | '\\' | '\u{08}' | '\u{0c}' | '\n' | '\r' | '\t' => 2,
                    c if (c as u32) < 0x20 => 6,
                    c if (c as u32) < 0x80 => 1,
                    c if (c as u32) <= 0xFFFF => 6,
                    _ => 12,
                };
            }
            len
        }
        Value::Array(items) => {
            2 + items.iter().map(py_json_len).sum::<usize>() + items.len().saturating_sub(1) * 2
        }
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| py_json_len(&Value::String(k.clone())) + 2 + py_json_len(v))
                .sum::<usize>()
                + map.len().saturating_sub(1) * 2
        }
    }
}

/// Python `str(m.get("content", ""))` length used by the v1 fallback estimator.
fn py_content_len(msg: &Value) -> usize {
    match msg.get("content") {
        None => 0,
        Some(Value::Null) => 4,
        Some(Value::String(s)) => s.chars().count(),
        Some(other) => py_json_len(other),
    }
}

pub fn estimate_input_tokens(messages: &[Value], tools: &[Value]) -> i64 {
    let msg_chars: usize = messages.iter().map(py_content_len).sum();
    let tool_chars = if tools.is_empty() {
        0
    } else {
        py_json_len(&Value::Array(tools.to_vec()))
    };
    ((msg_chars + tool_chars) / 2) as i64
}

/// Port of `_preflight_clamp`. Mutates the system message in place when the
/// last-resort hard truncation is needed.
pub fn preflight_clamp(
    messages: &mut [Value],
    tools: &[Value],
    llm_kwargs: &Map<String, Value>,
    ctx_window: i64,
) -> Option<Map<String, Value>> {
    let mut est_input = estimate_input_tokens(messages, tools);
    let mut available = ctx_window - est_input;
    let configured_max = llm_kwargs
        .get("max_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(8192);
    if available < configured_max {
        if available - 128 >= 256 {
            let mut out = llm_kwargs.clone();
            out.insert("max_tokens".into(), json!(available - 128));
            return Some(out);
        }
        if let Some(first) = messages.first_mut()
            && first.get("role").and_then(Value::as_str) == Some("system")
            && let Some(sys_content) = first
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string)
        {
            let excess_tokens = est_input - ctx_window + 512;
            let excess_chars = excess_tokens.saturating_mul(4);
            let min_sys_chars = 2000usize;
            let char_count = sys_content.chars().count();
            if char_count > min_sys_chars {
                let available_for_trim = char_count - min_sys_chars;
                let trim_amount = excess_chars.max(0).min(available_for_trim as i64) as usize;
                let keep = char_count - trim_amount;
                let trimmed: String = sys_content.chars().take(keep).collect();
                first["content"] = Value::String(trimmed);
                est_input = estimate_input_tokens(messages, tools);
                available = ctx_window - est_input;
                if available - 128 >= 256 {
                    let mut out = llm_kwargs.clone();
                    out.insert("max_tokens".into(), json!(available - 128));
                    return Some(out);
                }
            }
        }
        return None;
    }
    Some(llm_kwargs.clone())
}

pub struct CompactionPlan {
    pub summary_messages: Vec<Value>,
    pub compact_kwargs: Map<String, Value>,
    pub tail_start: usize,
    pub tail: Vec<Value>,
}

pub fn prepare_compaction(
    messages: &[Value],
    llm_kwargs: &Map<String, Value>,
    ctx_window: i64,
) -> Option<CompactionPlan> {
    if messages.len() <= 3 || ctx_window < COMPACT_MIN_CONTEXT_WINDOW {
        return None;
    }
    let len = messages.len();
    let mut tail_start = (len.saturating_sub(COMPACT_KEEP_RECENT_MSGS)).max(2);
    while tail_start < len
        && messages[tail_start].get("role").and_then(Value::as_str) == Some("tool")
    {
        tail_start += 1;
    }
    if tail_start.saturating_sub(2) < 2 {
        tail_start = len;
    }
    let tail: Vec<Value> = messages[tail_start..].to_vec();
    let mut history_parts: Vec<String> = Vec::new();
    for msg in &messages[2..tail_start] {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
        let content = content_string(msg);
        if role == "assistant" {
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array)
                && !calls.is_empty()
            {
                let mut summaries = Vec::new();
                for call in calls {
                    let func = call.get("function");
                    let name = func
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    let args = func
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let args: String = args
                        .chars()
                        .take(COMPACT_TOOL_ARGS_TRUNCATE_CHARS)
                        .collect();
                    summaries.push(format!("  Tool: {name}({args})"));
                }
                history_parts.push(format!("[Assistant tool calls]\n{}", summaries.join("\n")));
            }
        } else if role == "tool" {
            let truncated: String = content.chars().take(COMPACT_MSG_TRUNCATE_CHARS).collect();
            history_parts.push(format!("[Tool result] {truncated}"));
        } else if !content.is_empty() {
            let truncated: String = content.chars().take(COMPACT_MSG_TRUNCATE_CHARS).collect();
            history_parts.push(format!("[{role}] {truncated}"));
        }
    }
    let history_text = history_parts.join("\n\n");
    let compact_system = t("litellm_context.compact_system", &[]);
    let summary_messages = vec![
        json!({"role": "system", "content": compact_system}),
        json!({"role": "user", "content": history_text}),
    ];
    let mut compact_kwargs = llm_kwargs.clone();
    compact_kwargs.remove("max_tokens");
    compact_kwargs.insert(
        "max_tokens".into(),
        json!(COMPACT_MAX_SUMMARY_TOKENS.min(ctx_window / 4)),
    );
    for key in [
        "thinking",
        "think",
        "reasoning_effort",
        "enable_thinking",
        "reasoning_config",
    ] {
        compact_kwargs.remove(key);
    }
    if let Some(Value::Object(eb)) = compact_kwargs.get("extra_body").cloned() {
        let mut eb = eb;
        for key in [
            "enable_thinking",
            "chat_template_kwargs",
            "thinking",
            "reasoning_effort",
        ] {
            eb.remove(key);
        }
        if eb.is_empty() {
            compact_kwargs.remove("extra_body");
        } else {
            compact_kwargs.insert("extra_body".into(), Value::Object(eb));
        }
    }
    Some(CompactionPlan {
        summary_messages,
        compact_kwargs,
        tail_start,
        tail,
    })
}

pub fn apply_compaction(
    messages: &mut Vec<Value>,
    summary: &str,
    plan_tail_start: usize,
    _plan_tail: Vec<Value>,
) {
    let tail_start = plan_tail_start.min(messages.len());
    let tail = messages[tail_start..].to_vec();
    let prefix = t("litellm_context.compact_summary_prefix", &[]);
    let mut replacement = vec![json!({
        "role": "user",
        "content": format!("{prefix}\n{summary}"),
    })];
    replacement.extend(tail);
    messages.truncate(2);
    messages.extend(replacement);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_wrapping_and_escaping() {
        assert_eq!(
            wrap_tool_result("Read", "hello"),
            "<tool_result tool=\"Read\" trust=\"medium\">\nhello\n</tool_result>"
        );
        assert_eq!(
            wrap_tool_result("Read", "<tool_result x>hi</tool_result>"),
            "<tool_result tool=\"Read\" trust=\"medium\">\n＜tool_result x>hi＜/tool_result>\n</tool_result>"
        );
        assert_eq!(wrap_tool_result("Read", ""), "");
        assert_eq!(resolve_tool_trust("mcp__aw__send_message", None), "trusted");
        assert_eq!(
            resolve_tool_trust(
                "Bash",
                Some(&json!({"command": "animaworks-tool board read"}))
            ),
            "untrusted"
        );
        let wrapped = "<tool_result tool=\"send_message\" trust=\"trusted\">\nok\n</tool_result>";
        assert_eq!(wrap_tool_result("send_message", wrapped), wrapped);
    }

    #[test]
    fn assistant_history_serializes_calls() {
        let call = parse_tool_call("id1", "Read", r#"{"path":"a"}"#);
        let msg = assistant_message("", &[call]);
        assert_eq!(msg["content"], Value::Null);
        assert_eq!(
            msg["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"a"}"#
        );
        assert_eq!(msg["tool_calls"][0]["type"], "function");
        let bad = parse_tool_call("id2", "Bash", "{not json");
        assert!(bad.arguments.is_none());
        assert_eq!(bad.raw_arguments.as_deref(), Some("{not json"));
        assert!(invalid_arguments_content("{not json").contains("raw_arguments"));
    }

    #[test]
    fn repair_json_arguments_scans_balanced_objects() {
        let repaired =
            repair_json_arguments(r#"{"command":"docker ps -a"{"command": "docker ps -a"}"#);
        assert_eq!(repaired, Some(json!({"command": "docker ps -a"})));
    }

    #[test]
    fn text_tool_call_parsing_forms() {
        let names = vec!["Read".to_string()];
        assert_eq!(
            try_parse_text_tool_call(r#"{"name":"Read","arguments":{"path":"x"}}"#, &names),
            Some(("Read".to_string(), json!({"path": "x"})))
        );
        assert_eq!(
            try_parse_text_tool_call(
                "Reading now\n```json\n{\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"y\\\"}\"}}\n```",
                &names
            ),
            Some(("Read".to_string(), json!({"path": "y"})))
        );
    }

    #[test]
    fn thinking_filters_and_answer_join() {
        let mut filter = StreamingThinkFilter::default();
        assert_eq!(filter.feed("<think"), (String::new(), String::new()));
        assert_eq!(
            filter.feed(">why</think>"),
            ("why".to_string(), String::new())
        );
        assert_eq!(filter.feed("answer"), (String::new(), "answer".to_string()));
        assert_eq!(filter.flush(), "");
        assert_eq!(
            strip_thinking_tags("<thinka</think>b"),
            ("a".to_string(), "b".to_string())
        );
        assert_eq!(
            resolve_streamed_leaked_thinking("answer answer"),
            (String::new(), "answer answer".to_string())
        );
        let joined = join_answer_parts(&[
            "same paragraph here".to_string(),
            "same paragraph here\n\nnext".to_string(),
        ]);
        assert_eq!(joined, "same paragraph here\n\nnext");
    }

    #[test]
    fn initial_messages_adds_image_parts_for_new_user_turn() {
        let images = vec![json!({"data": "aGVsbG8=", "media_type": "image/png"})];
        let messages = initial_messages("sys", "hello", &images, &[]);
        assert_eq!(
            messages,
            vec![
                json!({"role": "system", "content": "sys"}),
                json!({"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}},
                    {"type": "text", "text": "hello"}
                ]})
            ]
        );
    }

    #[test]
    fn initial_messages_replaces_last_prior_user_with_image_parts() {
        let images = vec![json!({"data": "YWJj", "media_type": "image/jpeg"})];
        let prior = vec![
            json!({"role": "user", "content": "older"}),
            json!({"role": "assistant", "content": "ok"}),
            json!({"role": "user", "content": "current"}),
        ];
        let messages = initial_messages("sys", "ignored", &images, &prior);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1], prior[0]);
        assert_eq!(messages[2], prior[1]);
        assert_eq!(
            messages[3],
            json!({"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,YWJj"}},
                {"type": "text", "text": "current"}
            ]})
        );
    }

    #[test]
    fn initial_messages_preserves_plain_user_content_without_images() {
        let messages = initial_messages("sys", "hello", &[], &[]);
        assert_eq!(messages[1], json!({"role": "user", "content": "hello"}));
    }

    #[test]
    fn compaction_plan_and_apply() {
        let mut messages = vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"goal"}),
            json!({"role":"assistant","content":"hi"}),
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"1","type":"function","function":{"name":"Read","arguments":"{\"path\":\"a\"}"}}]}),
            json!({"role":"tool","tool_call_id":"1","content":"data"}),
            json!({"role":"user","content":"next"}),
        ];
        let mut kwargs = Map::new();
        kwargs.insert("model".into(), json!("openai/x"));
        kwargs.insert("max_tokens".into(), json!(8192));
        kwargs.insert("thinking".into(), json!(true));
        kwargs.insert(
            "extra_body".into(),
            json!({"thinking": {"type": "enabled"}}),
        );
        let plan = prepare_compaction(&messages, &kwargs, 200000).unwrap();
        assert_eq!(plan.compact_kwargs["max_tokens"], json!(4096));
        assert!(!plan.compact_kwargs.contains_key("thinking"));
        assert!(!plan.compact_kwargs.contains_key("extra_body"));
        let text = plan.summary_messages[1]["content"].as_str().unwrap();
        assert!(text.contains("[Assistant tool calls]"));
        assert!(text.contains("  Tool: Read({\"path\":\"a\"})"));
        assert!(text.contains("[Tool result] data"));
        apply_compaction(&mut messages, "SUMMARY", plan.tail_start, plan.tail);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["role"], "user");
        assert!(
            messages[2]["content"]
                .as_str()
                .unwrap()
                .starts_with("[前回の作業要約]")
        );
    }

    #[test]
    fn estimate_matches_python_json_dumps() {
        let tools = vec![json!({"name": "読む", "n": 1})];
        assert_eq!(py_json_len(&Value::Array(tools.clone())), 34);
        assert_eq!(estimate_input_tokens(&[], &tools), 17);
        let msgs = vec![json!({"role": "user", "content": "あいう"})];
        assert_eq!(estimate_input_tokens(&msgs, &[]), 1);
    }

    #[test]
    fn preflight_clamps_and_truncates_system() {
        let mut messages = vec![
            json!({"role":"system","content":"s".repeat(5000)}),
            json!({"role":"user","content":"u".repeat(1000)}),
        ];
        let mut kwargs = Map::new();
        kwargs.insert("max_tokens".into(), json!(8192));
        let out = preflight_clamp(&mut messages, &[], &kwargs, 10000).unwrap();
        let max = out["max_tokens"].as_i64().unwrap();
        assert!(max > 0 && max < 8192);
        let mut tiny = vec![
            json!({"role":"system","content":"s".repeat(10000)}),
            json!({"role":"user","content":"u".repeat(1000)}),
        ];
        let out = preflight_clamp(&mut tiny, &[], &kwargs, 1000);
        assert!(out.is_none() || tiny[0]["content"].as_str().unwrap().len() < 10000);
    }
}
