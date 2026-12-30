//! Shared tool evidence and best-effort activity logging.
//!
//! Port of v1 `core/execution/tool_evidence.py`.
use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::state;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(string) => !string.is_empty(),
        Value::Array(array) => !array.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

fn truthy_string(value: &Value) -> String {
    match value {
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(s) => py_repr_str(s),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => {
            let inner = map
                .iter()
                .map(|(key, value)| format!("{}: {}", py_repr_str(key), py_repr(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
    }
}

/// Mask the entire logged shell call, not the input/output sent to its caller.
/// Intentionally conservative: shell composition can move a value anywhere.
/// This does not evaluate indirect calls hidden in scripts or dynamic names.
pub(crate) fn is_sensitive_shell(tool_name: &str, input: &Map<String, Value>) -> bool {
    if !matches!(tool_name, "Bash" | "execute_command") {
        return false;
    }
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    let normalized: String = command
        .replace("\\\n", "")
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    normalized
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| word == "vault")
}

pub(crate) fn summarise_tool_input(tool_name: &str, tool_input: &Map<String, Value>) -> String {
    if is_sensitive_shell(tool_name, tool_input) {
        return "[REDACTED]".to_string();
    }
    match tool_name {
        "Bash" => match tool_input.get("command") {
            Some(value) if truthy(value) => truncate_chars(&truthy_string(value), 300),
            _ => "(empty)".to_string(),
        },
        "Read" | "Write" | "Edit" => match tool_input.get("file_path") {
            Some(Value::String(path)) => path.clone(),
            Some(value) => truthy_string(value),
            None => "(no path)".to_string(),
        },
        "Grep" | "Glob" => match tool_input.get("pattern") {
            Some(Value::String(pattern)) => pattern.clone(),
            Some(value) => truthy_string(value),
            None => "(no pattern)".to_string(),
        },
        _ => truncate_chars(&py_repr(&Value::Object(tool_input.clone())), 300),
    }
}

/// Convert a raw tool-start input into the dict kept for `record_tool_call`,
/// matching v1 `cli_stream.py`: objects stay dicts, other truthy values become
/// `{"input": str(value)}`, and falsy/non-dict-empty values become `{}`.
pub(crate) fn tool_input_map(value: &Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map.clone(),
        other if truthy(other) => {
            let text = match other {
                Value::String(s) => s.clone(),
                Value::Bool(true) => "True".to_string(),
                Value::Bool(false) => "False".to_string(),
                other => py_repr(other),
            };
            let mut out = Map::new();
            out.insert("input".to_string(), Value::String(text));
            out
        }
        _ => Map::new(),
    }
}

pub(crate) fn sanitise_tool_args(tool_name: &str, tool_input: &Map<String, Value>) -> Value {
    if is_sensitive_shell(tool_name, tool_input) {
        return json!({"command": "[REDACTED]"});
    }
    match tool_name {
        "Write" => {
            let mut out = Map::new();
            for (key, value) in tool_input {
                if key != "content" {
                    out.insert(key.clone(), value.clone());
                }
            }
            if let Some(content) = tool_input.get("content") {
                let length = match content {
                    Value::String(s) => s.chars().count(),
                    Value::Array(items) => items.len(),
                    Value::Object(map) => map.len(),
                    _ => 0,
                };
                out.insert("content_length".to_string(), json!(length));
            }
            Value::Object(out)
        }
        "Edit" => {
            let mut out = Map::new();
            for (key, value) in tool_input {
                if key == "old_string" || key == "new_string" {
                    let value = match value {
                        Value::String(s) => Value::String(truncate_chars(s, 200)),
                        other => other.clone(),
                    };
                    out.insert(key.clone(), value);
                } else {
                    out.insert(key.clone(), value.clone());
                }
            }
            Value::Object(out)
        }
        _ => Value::Object(tool_input.clone()),
    }
}

/// Shared L1 tool evidence and best-effort activity recording.
pub struct ToolEvidence {
    anima_dir: Option<PathBuf>,
    thread_id: Option<String>,
    logged: HashSet<String>,
    clock: Clock,
}

/// Thread to record on a tool entry. Entries without one belong to the default thread, so
/// only a chat on another thread needs it; otherwise its steps show up under a parallel chat.
pub(crate) fn chat_thread(session_type: &str, thread_id: &str) -> Option<String> {
    (session_type == "chat" && !matches!(thread_id, "" | "default")).then(|| thread_id.to_string())
}

impl std::fmt::Debug for ToolEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolEvidence")
            .field("anima_dir", &self.anima_dir)
            .field("logged", &self.logged)
            .finish()
    }
}

impl ToolEvidence {
    pub fn new(anima_dir: Option<PathBuf>) -> Self {
        Self::with_clock(anima_dir, state::now_local)
    }

    pub fn with_clock<F>(anima_dir: Option<PathBuf>, clock: F) -> Self
    where
        F: Fn() -> DateTime<FixedOffset> + Send + Sync + 'static,
    {
        Self {
            anima_dir,
            thread_id: None,
            logged: HashSet::new(),
            clock: Arc::new(clock),
        }
    }

    pub(crate) fn for_run(mut self, req: &super::RunRequest) -> Self {
        self.thread_id = chat_thread(&req.session_type, &req.thread_id);
        self
    }

    fn tag_thread(&self, meta: &mut Map<String, Value>) {
        if let Some(thread_id) = &self.thread_id {
            meta.insert("thread_id".to_string(), json!(thread_id));
        }
    }

    fn logger(&self) -> Option<ActivityLogger> {
        self.anima_dir
            .as_ref()
            .map(|dir| ActivityLogger::with_clock_arc(dir, self.clock.clone()))
    }

    /// Write a normalized `tool_use` activity entry (best-effort).
    pub fn record_tool_use(
        &self,
        tool_name: &str,
        tool_input: &Map<String, Value>,
        tool_use_id: Option<&str>,
        blocked: bool,
        block_reason: &str,
    ) {
        let Some(logger) = self.logger() else {
            return;
        };
        let mut meta = Map::new();
        meta.insert(
            "args".to_string(),
            sanitise_tool_args(tool_name, tool_input),
        );
        if let Some(id) = tool_use_id.filter(|id| !id.is_empty()) {
            meta.insert("tool_use_id".to_string(), json!(id));
        }
        if blocked {
            meta.insert("blocked".to_string(), json!(true));
            meta.insert("reason".to_string(), json!(block_reason));
        }
        self.tag_thread(&mut meta);
        let _ = logger.log(
            "tool_use",
            ActivityFields {
                content: summarise_tool_input(tool_name, tool_input),
                summary: String::new(),
                from_person: String::new(),
                to_person: String::new(),
                channel: String::new(),
                tool: tool_name.to_string(),
                via: String::new(),
                ctx: None,
                meta,
                origin: String::new(),
                origin_chain: Vec::new(),
                safe: false,
            },
        );
    }

    /// Write a normalized `tool_result` activity entry (best-effort).
    pub fn record_tool_result(
        &self,
        tool_name: &str,
        tool_use_id: &str,
        result_content: &str,
        is_error: bool,
        extra_meta: Option<&Map<String, Value>>,
    ) {
        let Some(logger) = self.logger() else {
            return;
        };
        let mut meta = Map::new();
        meta.insert("tool_use_id".to_string(), json!(tool_use_id));
        meta.insert("is_error".to_string(), json!(is_error));
        self.tag_thread(&mut meta);
        if let Some(extra) = extra_meta {
            for (key, value) in extra {
                if !meta.contains_key(key) {
                    meta.insert(key.clone(), value.clone());
                }
            }
        }
        let content = if result_content.chars().count() > 20_000 {
            result_content.chars().take(20_000).collect::<String>()
        } else {
            result_content.to_string()
        };
        let _ = logger.log(
            "tool_result",
            ActivityFields {
                content,
                summary: String::new(),
                from_person: String::new(),
                to_person: String::new(),
                channel: String::new(),
                tool: tool_name.to_string(),
                via: String::new(),
                ctx: None,
                meta,
                origin: String::new(),
                origin_chain: Vec::new(),
                safe: false,
            },
        );
    }

    pub fn record_shell_aware_result(
        &self,
        tool_name: &str,
        tool_input: &Map<String, Value>,
        tool_use_id: &str,
        result_content: &str,
        is_error: bool,
        extra_meta: Option<&Map<String, Value>>,
    ) {
        let logged = if is_sensitive_shell(tool_name, tool_input) {
            "[REDACTED]"
        } else {
            result_content
        };
        self.record_tool_result(tool_name, tool_use_id, logged, is_error, extra_meta);
    }

    /// Write one tool-use/result pair, suppressing duplicate completions.
    pub fn record_tool_call(
        &mut self,
        tool_name: &str,
        tool_input: &Map<String, Value>,
        tool_use_id: &str,
        result_content: &str,
        is_error: bool,
        extra_meta: Option<&Map<String, Value>>,
    ) {
        let key = if tool_use_id.is_empty() {
            format!("unknown:{tool_name}")
        } else {
            tool_use_id.to_string()
        };
        if self.logged.contains(&key) {
            return;
        }
        self.logged.insert(key);
        self.record_tool_use(tool_name, tool_input, Some(tool_use_id), false, "");
        self.record_shell_aware_result(
            tool_name,
            tool_input,
            tool_use_id,
            result_content,
            is_error,
            extra_meta,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Timelike};
    use serde_json::json;

    fn fixed_clock() -> impl Fn() -> DateTime<FixedOffset> + Send + Sync + 'static {
        let fixed = FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
            .unwrap()
            .with_nanosecond(123_456_000)
            .unwrap();
        move || fixed
    }

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn bash_vault_activity_masks_synthetic_values_only() {
        let value = "synthetic-vault-value-123";
        let commands = [
            "animaworks-tool vault get EXAMPLE".to_string(),
            format!("animaworks-tool vault store EXAMPLE {value}"),
            "true && animaworks-tool vault get EXAMPLE; true".to_string(),
            "animaworks-tool vault get EXAMPLE | cat".to_string(),
            "x=$(animaworks-tool vault get EXAMPLE); printf %s \"$x\"".to_string(),
            format!("x={value}; animaworks-tool vault store EXAMPLE \"$x\""),
            "animaworks vault get EXAMPLE".to_string(),
            "animaworks-tool \"vault\" get EXAMPLE".to_string(),
            "animaworks-tool va\\ult get EXAMPLE".to_string(),
            "animaworks-tool va\\\nult get EXAMPLE".to_string(),
            format!(
                "true; {}animaworks-tool vault get EXAMPLE",
                " ".repeat(2000)
            ),
        ];
        for command in commands {
            let dir = tempfile::tempdir().unwrap();
            let anima = dir.path().join("animas/alice");
            let mut evidence = ToolEvidence::with_clock(Some(anima.clone()), fixed_clock());
            let args = map(json!({"command": command, "description": value}));
            let original = args.clone();
            evidence.record_tool_call("Bash", &args, "synthetic", value, false, None);
            let log = std::fs::read_to_string(anima.join("activity_log/2026-01-02.jsonl")).unwrap();
            assert!(!log.contains(value));
            let entries: Vec<Value> = log
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0]["content"], "[REDACTED]");
            assert_eq!(entries[0]["meta"]["args"], json!({"command": "[REDACTED]"}));
            assert_eq!(entries[1]["content"], "[REDACTED]");
            assert_eq!(args, original);
            assert_eq!(value, "synthetic-vault-value-123");
        }
    }

    #[test]
    fn only_a_chat_outside_the_default_thread_is_tagged() {
        assert_eq!(chat_thread("chat", "side"), Some("side".to_string()));
        assert_eq!(chat_thread("chat", "default"), None);
        assert_eq!(chat_thread("chat", ""), None);
        assert_eq!(chat_thread("task", "side"), None);
    }

    #[test]
    fn golden_replays_v1_activity_log_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/alice");
        let mut evidence = ToolEvidence::with_clock(Some(anima.clone()), fixed_clock());

        evidence.record_tool_use(
            "Bash",
            &map(json!({"command": "ls -la"})),
            Some("u-bash"),
            false,
            "",
        );
        evidence.record_tool_use(
            "Read",
            &map(json!({"file_path": "/etc/hosts"})),
            Some("u-read"),
            false,
            "",
        );
        evidence.record_tool_use(
            "Write",
            &map(json!({"file_path": "out.txt", "content": "hello world"})),
            Some("u-write"),
            false,
            "",
        );
        evidence.record_tool_use(
            "Edit",
            &map(json!({
                "file_path": "out.txt",
                "old_string": "a".repeat(250),
                "new_string": "b".repeat(250)
            })),
            Some("u-edit"),
            false,
            "",
        );
        evidence.record_tool_use(
            "Grep",
            &map(json!({"pattern": "TODO", "path": "src"})),
            Some("u-grep"),
            false,
            "",
        );
        evidence.record_tool_use(
            "weird_tool",
            &map(json!({"z": 1, "a": [true, null]})),
            Some("u-unknown"),
            false,
            "",
        );
        evidence.record_tool_use(
            "Bash",
            &map(json!({"command": "rm -rf /"})),
            Some("u-blocked"),
            true,
            "policy",
        );
        evidence.record_tool_result("Read", "u-read", &"x".repeat(20_005), false, None);
        evidence.record_tool_result(
            "Bash",
            "u-bash",
            "error text",
            true,
            Some(&map(json!({"is_error": false, "exit_code": 7}))),
        );
        evidence.record_tool_call(
            "Bash",
            &map(json!({"command": "pwd"})),
            "u-call",
            "/tmp",
            false,
            None,
        );
        evidence.record_tool_call(
            "Bash",
            &map(json!({"command": "pwd"})),
            "u-call",
            "/tmp",
            false,
            None,
        );
        evidence.record_tool_call("NoIdTool", &map(json!({"a": 1})), "", "no id", false, None);

        let actual = std::fs::read_to_string(anima.join("activity_log/2026-01-02.jsonl")).unwrap();
        let expected =
            include_str!("../../../tests/fixtures/rt/tool_evidence/activity_log/2026-01-02.jsonl");
        assert_eq!(actual, expected);
    }
}
