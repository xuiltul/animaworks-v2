//! v1 `core/execution/_tool_summary.py` tool argument summaries used for
//! `tool_detail` streaming chunks.
use serde_json::{Map, Value};

const GENERIC_VALUE_LIMIT: usize = 60;
const GENERIC_LIMIT: usize = 120;

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        text.chars().take(limit).collect()
    }
}

fn generic_summary(args: &Map<String, Value>) -> String {
    let mut parts = Vec::new();
    for (key, value) in args {
        let empty = match value {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            _ => false,
        };
        if empty {
            continue;
        }
        let raw = py_str(value);
        let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = if collapsed.chars().count() > GENERIC_VALUE_LIMIT {
            format!("{}…", truncate_chars(&collapsed, GENERIC_VALUE_LIMIT))
        } else {
            collapsed
        };
        parts.push(format!("{key}={text}"));
    }
    truncate_chars(&parts.join(", "), GENERIC_LIMIT)
}

fn known_summary(tool_name: &str, args: &Map<String, Value>) -> Option<String> {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| args.get(*k).and_then(Value::as_str))
            .unwrap_or("")
            .to_string()
    };
    match tool_name {
        "Bash" | "execute_command" => Some(truncate_chars(&text("command"), 120)),
        "Read" | "read_file" => Some(first(&["file_path", "path"])),
        "Write" | "Edit" | "write_file" | "edit_file" => Some(first(&["file_path", "path"])),
        "Grep" | "search_files" => {
            let pattern = text("pattern");
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            Some(format!("{pattern} in {path}"))
        }
        "Glob" | "glob_files" => Some(first(&["pattern", "glob_pattern"])),
        "Task" | "Agent" => Some(truncate_chars(&text("description"), 80)),
        "send_message" => Some(format!("→ {}", text("to"))),
        "delegate_task" => {
            let name = text("name");
            let summary = truncate_chars(
                args.get("summary")
                    .and_then(Value::as_str)
                    .or_else(|| args.get("instruction").and_then(Value::as_str))
                    .unwrap_or(""),
                60,
            );
            Some(format!("→ {name}: {summary}"))
        }
        "web_search" | "x_search" => Some(truncate_chars(&text("query"), 80)),
        "create_skill" => Some(text("skill_name")),
        "promote_procedure_to_skill" => Some(first(&["skill_name", "path"])),
        "save_memory" => Some(text("category")),
        "read_channel" | "post_channel" => Some(format!("#{}", text("channel"))),
        "manage_channel" => Some(format!("{} #{}", text("action"), text("channel"))),
        _ => None,
    }
}

/// v1 `summarize_tool_args`; an empty result means callers skip `tool_detail`.
pub fn summarize_tool_args(tool_name: &str, args: &Value) -> String {
    let object = args.as_object().cloned().unwrap_or_default();
    known_summary(tool_name, &object)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| generic_summary(&object))
}
