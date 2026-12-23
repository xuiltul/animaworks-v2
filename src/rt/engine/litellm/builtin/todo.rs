//! Session TodoWrite ported from v1 `core/tooling/handler.py:288-360`.
use super::{TodoItem, ToolContext};
use serde_json::Value;

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Python `json.dumps(..., ensure_ascii=True)` string encoding.
fn json_escape(s: &str) -> String {
    let mut out = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
    out
}

pub fn todo_write(ctx: &mut ToolContext<'_>, args: &Value) -> String {
    let todos = match args.get("todos") {
        Some(Value::Array(items)) if !items.is_empty() => items.clone(),
        _ => return "{\"error\": \"todos array is required\"}".to_string(),
    };
    let merge = args.get("merge").and_then(Value::as_bool).unwrap_or(false);
    let valid_statuses = ["pending", "in_progress", "completed"];
    let mut validated: Vec<TodoItem> = Vec::new();
    for item in todos {
        if !item.is_object() {
            continue;
        }
        let id = string_field(&item, "id");
        let content = string_field(&item, "content");
        let mut status = string_field(&item, "status");
        if status.is_empty() {
            status = "pending".to_string();
        }
        if !valid_statuses.contains(&status.as_str()) {
            status = "pending".to_string();
        }
        if id.is_empty() {
            continue;
        }
        validated.push(TodoItem {
            id,
            content,
            status,
        });
    }
    if validated.is_empty() {
        return "{\"error\": \"No valid todo items provided\"}".to_string();
    }
    if merge {
        let mut merged: Vec<TodoItem> = ctx.todo.items.clone();
        for item in validated {
            if let Some(existing) = merged.iter_mut().find(|t| t.id == item.id) {
                if !item.content.is_empty() {
                    existing.content = item.content;
                }
                existing.status = item.status;
            } else {
                merged.push(item);
            }
        }
        ctx.todo.items = merged;
    } else {
        ctx.todo.items = validated;
    }
    if ctx.todo.items.len() > 20 {
        ctx.todo.items.truncate(20);
    }
    let in_progress = ctx
        .todo
        .items
        .iter()
        .filter(|t| t.status == "in_progress")
        .count();
    let warning = if in_progress > 1 {
        format!(" Warning: {in_progress} tasks in_progress (recommended: 1).")
    } else {
        String::new()
    };
    let completed = ctx
        .todo
        .items
        .iter()
        .filter(|t| t.status == "completed")
        .count();
    let total = ctx.todo.items.len();
    let progress = format!("{completed}/{total} completed");
    let lines: Vec<String> = ctx
        .todo
        .items
        .iter()
        .map(|todo| {
            let mark = match todo.status.as_str() {
                "completed" => "[x]",
                "in_progress" => "[>]",
                _ => "[ ]",
            };
            format!("{mark} {}: {}", todo.id, todo.content)
        })
        .collect();
    let message = format!("Updated todo list ({progress}).{warning}");
    format!(
        "{{\"status\": \"ok\", \"progress\": {}, \"message\": {}, \"todos\": {}}}",
        json_escape(&progress),
        json_escape(&message),
        json_escape(&lines.join("\n"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::litellm::config::{Config, ModelConfig};
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn todo_write_merges_warns_and_validates() {
        let tmp = tempdir().unwrap();
        let anima = tmp.path().join("animas/alice");
        std::fs::create_dir_all(&anima).unwrap();
        let cfg = Config::default();
        let mc = ModelConfig {
            model: "x".into(),
            ..Default::default()
        };
        let mut cx = ToolContext {
            anima_dir: &anima,
            data_dir: tmp.path(),
            cwd: &anima,
            config: &cfg,
            model_config: &mc,
            context_window: 128000,
            trigger: "test",
            todo: Default::default(),
            runtime_env: crate::rt::engine::run_env::RuntimeEnvContext::from_process_env(),
            request_env: Vec::new(),
        };
        assert_eq!(
            todo_write(&mut cx, &json!({})),
            "{\"error\": \"todos array is required\"}"
        );
        let out = todo_write(
            &mut cx,
            &json!({"todos": [
                {"id": "1", "content": "a", "status": "in_progress"},
                {"id": "2", "content": "b", "status": "in_progress"},
                {"id": "", "content": "skip"},
                {"id": "3", "content": "c", "status": "bogus"}
            ]}),
        );
        assert!(out.contains("\"status\": \"ok\""));
        assert!(out.contains("\"progress\": \"0/3 completed\""));
        assert!(out.contains("Warning: 2 tasks in_progress (recommended: 1)."));
        assert!(!out.contains("[x] 1: a"));
        let merged = todo_write(
            &mut cx,
            &json!({"merge": true, "todos": [{"id": "1", "status": "completed"}]}),
        );
        assert!(merged.contains("\"progress\": \"1/3 completed\""));
        assert!(merged.contains("[x] 1: a"));
        assert_eq!(
            todo_write(&mut cx, &json!({"todos": ["bad"]})),
            "{\"error\": \"No valid todo items provided\"}"
        );
    }
}
