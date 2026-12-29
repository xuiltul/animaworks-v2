//! `write_memory_file` for the protected settings and shared folders, `heartbeat_done` and
//! `review_initiative`. Everything else in memory is read and written with the engine's own tools.
use crate::rt::assets;
use crate::rt::config::load_config;
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::memory::frontmatter::{
    parse_frontmatter, strip_content_frontmatter, validate_and_complete_frontmatter,
    write_procedure_with_meta, yaml_dump,
};
use crate::rt::memory::initiatives::{self, InitiativeError, clip, value_as_text};
use crate::rt::memory::ledger::{SkillChange, capture_skill_document, record_skill_change};
use crate::rt::memory::paths::{
    LEGACY_IDENTITY, LEGACY_RENAMES, legacy_workspace_name, normalize_memory_path,
    replace_workspace_basename, resolve_path,
};
use crate::rt::memory::permissions::{
    check_file_permission, load_permissions, protected_write_error,
};
use crate::rt::memory::state_lock::StateFileLock;
use crate::rt::memory::{ctx_now_iso, log_activity};
use crate::rt::prompt_inputs::fsutil::py_truthy;
use crate::rt::state::{
    clamp_next_wake_minutes, effective_interval_minutes, read_base_interval_from_status,
    read_status, serialize_json_compact, write_heartbeat_done,
};
use anyhow::Result;
use chrono::NaiveDate;
use serde_json::{Map, Number, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_TEXT: usize = 500;

pub fn tools() -> Vec<(&'static str, Handler)> {
    vec![
        ("write_memory_file", write_memory_file),
        ("heartbeat_done", heartbeat_done),
        ("review_initiative", review_initiative),
    ]
}

fn error_result(error_type: &str, message: &str, suggestion: &str) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json_compact(&Value::Object(map))
}

fn arg_str(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn text_arg(args: &Value, key: &str) -> String {
    clip(
        &args.get(key).map(value_as_text).unwrap_or_default(),
        MAX_TEXT,
    )
}

trait DefaultConfigExt {
    fn unwrap_or_default_config(self) -> crate::rt::config::Config;
}
impl DefaultConfigExt for Result<crate::rt::config::Config> {
    fn unwrap_or_default_config(self) -> crate::rt::config::Config {
        self.unwrap_or_default()
    }
}

mod heartbeat;
mod initiative;
pub(crate) mod skill_guard;
mod write;

pub fn write_memory_file(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    write::handle_write_memory_file(ctx, args)
}

pub fn heartbeat_done(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    heartbeat::handle_heartbeat_done(ctx, args)
}

pub fn review_initiative(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    initiative::review_initiative(ctx, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_register_all_memory_tools() {
        let names: Vec<&str> = tools().into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            vec!["write_memory_file", "heartbeat_done", "review_initiative"]
        );
    }

    #[test]
    fn result_and_text_helpers_match_v1_shapes() {
        let error = error_result("InvalidArguments", "bad", "");
        assert_eq!(
            error,
            r#"{"status": "error", "error_type": "InvalidArguments", "message": "bad"}"#
        );
        let suggestion = error_result("PermissionDenied", "bad", "fix it");
        assert!(suggestion.contains(r#""suggestion": "fix it""#));
        assert_eq!(arg_str(&json!({"x": "value", "y": 1}), "x"), "value");
        assert_eq!(arg_str(&json!({"y": 1}), "x"), "");
        assert_eq!(text_arg(&json!({"x": true}), "x"), "True");
        assert_eq!(text_arg(&json!({"x": 0}), "x"), "");
        assert_eq!(text_arg(&json!({"x": "  trimmed  "}), "x"), "trimmed");
        let long = "a".repeat(600);
        assert_eq!(text_arg(&json!({"x": long}), "x").len(), 500);
    }
}
