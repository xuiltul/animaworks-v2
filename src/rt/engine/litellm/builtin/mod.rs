//! Native built-in tools ported from v1 `core/tooling/handler*.py`.
pub mod exec;
pub mod files;
pub mod search;
pub mod todo;
pub mod web;

use crate::data::Profile;
use crate::rt::engine::litellm::config::{Config, ModelConfig};
use crate::rt::engine::run_env::RuntimeEnvContext;
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

#[derive(Debug, Default)]
pub struct TodoState {
    pub items: Vec<TodoItem>,
}

pub struct ToolContext<'a> {
    pub anima_dir: &'a Path,
    pub data_dir: &'a Path,
    pub cwd: &'a Path,
    pub config: &'a Config,
    pub model_config: &'a ModelConfig,
    pub context_window: i64,
    pub trigger: &'a str,
    pub todo: TodoState,
    pub runtime_env: RuntimeEnvContext,
    /// Per-run request environment (`RunRequest.env`), applied on top of the
    /// process env before the workspace env, as v1's runner env does.
    pub request_env: Vec<(String, String)>,
}

impl ToolContext<'_> {
    pub fn profile(&self) -> Profile {
        let name = self
            .anima_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut profile: Profile = serde_json::from_value(serde_json::json!({
            "model": self.model_config.model,
            "name": name,
        }))
        .unwrap_or_else(|_| Profile {
            dir: PathBuf::new(),
            name: String::new(),
            model: String::new(),
            execution_mode: String::new(),
            supervisor: None,
            role: None,
            enabled: true,
            heartbeat_interval_minutes: None,
            background_model: None,
            credential: None,
            background_credential: None,
        });
        profile.dir = self.anima_dir.to_path_buf();
        profile.name = name;
        profile.model = self.model_config.model.clone();
        profile
    }

    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.anima_dir.join(path)
        }
    }

    pub fn check_file(&self, target: &Path, write: bool) -> Option<String> {
        let profile = self.profile();
        match crate::policy::file(&profile, target, write) {
            Ok(()) => None,
            Err(err) => Some(file_policy_error(target, &err.to_string())),
        }
    }
}

pub fn file_policy_error(target: &Path, reason: &str) -> String {
    let path = target.display();
    let (etype, message, context, suggestion) = match reason {
        "protected config.json" => (
            "PermissionDenied",
            "'config.json' is a protected file and cannot be modified by the anima itself"
                .to_string(),
            None,
            "",
        ),
        "protected file" => (
            "PermissionDenied",
            format!("'{path}' is a protected file and cannot be modified by the anima itself"),
            None,
            "",
        ),
        "protected directory" => (
            "PermissionDenied",
            format!(
                "'{path}/' is a protected directory and cannot be modified by the anima itself"
            ),
            None,
            "",
        ),
        "other anima" => (
            "PermissionDenied",
            format!("Access to other anima's directory is not allowed: {path}"),
            None,
            "",
        ),
        "denied root" => (
            "PermissionDenied",
            format!("'{path}' is under an explicitly denied directory"),
            None,
            "",
        ),
        "internal cache" => (
            "PermissionDenied",
            format!("Direct access to internal runtime cache is not allowed: '{path}'"),
            None,
            "",
        ),
        "readonly root" | "readonly dir" => (
            "PermissionDenied",
            format!("'{path}' is in a read-only directory (write not allowed)"),
            None,
            "",
        ),
        "outside allowed dirs" | "workspace denied" => (
            "PermissionDenied",
            format!("'{path}' is not under any allowed directory"),
            None,
            "",
        ),
        "empty path" => (
            "PermissionDenied",
            format!("Access to file is not allowed: {path}"),
            None,
            "",
        ),
        "absolute path required"
        | "ambiguous target"
        | "missing local policy"
        | "invalid config" => (
            "PermissionDenied",
            format!("Access to file is not allowed: {path}"),
            None,
            "",
        ),
        _ => (
            "PermissionDenied",
            format!("Access to file is not allowed: {path}"),
            Some(("reason", reason.to_string())),
            "",
        ),
    };
    let ctx_value = context.map(|(k, v)| (k, Value::String(v)));
    error_result(etype, &message, ctx_value, suggestion)
}

/// v1 `core/tooling/handler_base.py:128` `_error_result`.
pub fn error_result(
    error_type: &str,
    message: &str,
    context: Option<(&str, Value)>,
    suggestion: &str,
) -> String {
    let mut out = String::from("{\"status\":\"error\",\"error_type\":");
    out.push_str(&serde_json::to_string(error_type).unwrap_or_else(|_| "\"\"".into()));
    out.push_str(",\"message\":");
    out.push_str(&serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into()));
    if let Some((key, value)) = context {
        out.push_str(",\"context\":{");
        out.push_str(&serde_json::to_string(key).unwrap_or_default());
        out.push(':');
        out.push_str(&serde_json::to_string(&value).unwrap_or_else(|_| "null".into()));
        out.push('}');
    }
    if !suggestion.is_empty() {
        out.push_str(",\"suggestion\":");
        out.push_str(&serde_json::to_string(suggestion).unwrap_or_else(|_| "\"\"".into()));
    }
    out.push('}');
    out
}

pub fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn truncation_markers() -> Vec<String> {
    let mut markers = Vec::new();
    for key in [
        "handler.output_truncated",
        "handler.memory_read_page",
        "handler.memory_read_page_end",
    ] {
        let value = crate::rt::assets::t(key, &[]);
        let prefix = value.split('{').next().unwrap_or("");
        if prefix.chars().count() >= 8 && !markers.iter().any(|m| m == prefix) {
            markers.push(prefix.to_string());
        }
    }
    for literal in ["[Truncated: showing ", "[Truncated — content exceeded"] {
        if !markers.iter().any(|m| m == literal) {
            markers.push(literal.to_string());
        }
    }
    markers
}

pub fn find_truncation_marker(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    truncation_markers()
        .into_iter()
        .find(|m| text.contains(m.as_str()))
}

pub fn truncation_marker_message(marker: &str) -> String {
    crate::rt::assets::t(
        "handler.truncation_marker_rejected",
        &[("marker", marker.trim())],
    )
}

fn permissions_allow_web_search(ctx: &ToolContext<'_>) -> bool {
    let path = ctx.anima_dir.join("permissions.json");
    if let Ok(text) = fs::read_to_string(&path)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
    {
        let deny = value
            .get("external_tools")
            .and_then(|e| e.get("deny"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if deny.iter().any(|v| v.as_str() == Some("web_search")) {
            return false;
        }
    }
    true
}

/// Execute one built-in tool by name; returns the raw model-facing output.
pub async fn execute(ctx: &mut ToolContext<'_>, name: &str, args: &Value) -> Result<String> {
    match name {
        "Read" => Ok(files::read(ctx, args)),
        "Write" => Ok(files::write(ctx, args)),
        "Edit" => Ok(files::edit(ctx, args)),
        "Bash" => Ok(exec::bash(ctx, args).await),
        "Grep" => Ok(search::grep(ctx, args)),
        "Glob" => Ok(search::glob(ctx, args)),
        "WebSearch" => Ok(if permissions_allow_web_search(ctx) {
            web::web_search(ctx, args).await
        } else {
            error_result(
                "PermissionDenied",
                "Tool 'web_search' is not permitted for this anima",
                None,
                "",
            )
        }),
        "WebFetch" => Ok(web::web_fetch(ctx, args).await),
        "todo_write" => Ok(todo::todo_write(ctx, args)),
        other => Ok(error_result(
            "UnknownTool",
            &format!("Unknown tool: {other}"),
            None,
            "",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_result_preserves_field_order_and_context() {
        let out = error_result(
            "InvalidArguments",
            "pattern is required",
            Some(("match_count", json!(2))),
            "Provide a regex pattern to search for",
        );
        assert_eq!(
            out,
            r#"{"status":"error","error_type":"InvalidArguments","message":"pattern is required","context":{"match_count":2},"suggestion":"Provide a regex pattern to search for"}"#
        );
    }

    #[test]
    fn truncation_markers_cover_v1_prefixes() {
        let markers = truncation_markers();
        assert!(
            markers
                .iter()
                .any(|m| m.starts_with("[Truncated: showing "))
        );
        assert!(
            markers
                .iter()
                .any(|m| m.starts_with("[Truncated — content exceeded"))
        );
        assert!(find_truncation_marker("[Truncated: showing 20").is_some());
        assert!(find_truncation_marker("plain").is_none());
    }
}
