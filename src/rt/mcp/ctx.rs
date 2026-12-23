//! Per-process context of the Rust `aw` MCP server (one process per engine run), built from
//! the same environment variables v1 passes to `core.mcp.server`
//! (`core/execution/mcp_env.py`, `core/execution/session/session_context.py:41-90`).
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Mutable state v1 keeps on its `ToolHandler` for the duration of one run
/// (`core/tooling/handler.py:114-490`): recipients already messaged, board channels posted
/// to, files read (read-before-write guard), call_human bookkeeping, todos, ...
/// Tool modules add what they need under their own keys in `extra`.
#[derive(Debug, Default)]
pub struct RunState {
    pub replied_to: BTreeSet<String>,
    pub posted_channels: BTreeSet<String>,
    pub read_paths: BTreeSet<String>,
    pub extra: Map<String, Value>,
}

#[derive(Debug)]
pub struct ToolCtx {
    pub data_dir: PathBuf,
    pub anima_dir: PathBuf,
    pub anima: String,
    pub request_id: String,
    pub session_type: String,
    pub thread_id: String,
    pub trigger: String,
    pub tool_session_id: String,
    /// `ANIMAWORKS_TASK_IDENTITY` (JSON) when the run executes a task attempt.
    pub task_identity: Option<Value>,
    /// Every `ANIMAWORKS_*` variable as received (board reply channels, run triggers, ...).
    pub env: BTreeMap<String, String>,
    pub state: RunState,
    /// Provenance carried into outgoing messages (v1 `ToolHandler._session_origin`).
    pub session_origin: String,
    pub session_origin_chain: Vec<String>,
    /// Frozen wall clock for deterministic golden tests; `None` uses `state::now_local`.
    pub fixed_now: Option<chrono::DateTime<chrono::FixedOffset>>,
}

/// A tool implementation: arguments in, text result out (v1 handlers return strings; errors
/// are rendered by the server the way v1 does).
pub type Handler = fn(&mut ToolCtx, &Value) -> Result<String>;

impl ToolCtx {
    /// Build from the process environment. `ANIMAWORKS_ANIMA_DIR` is required; the data dir
    /// is `ANIMAWORKS_DATA_DIR` or, like v1 `get_data_dir()`, `~/.animaworks`.
    pub fn from_env() -> Result<ToolCtx> {
        let env: BTreeMap<String, String> = std::env::vars()
            .filter(|(k, _)| k.starts_with("ANIMAWORKS_"))
            .collect();
        Self::from_map(env)
    }

    pub fn from_map(env: BTreeMap<String, String>) -> Result<ToolCtx> {
        let get = |k: &str| env.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
        let anima_dir = PathBuf::from(get("ANIMAWORKS_ANIMA_DIR"));
        anyhow::ensure!(
            !anima_dir.as_os_str().is_empty(),
            "ANIMAWORKS_ANIMA_DIR is not set"
        );
        let data_dir = match get("ANIMAWORKS_DATA_DIR") {
            d if !d.is_empty() => PathBuf::from(d),
            _ => PathBuf::from(std::env::var("HOME").context("HOME")?).join(".animaworks"),
        };
        let anima = anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("anima dir name")?
            .to_string();
        let or = |v: String, d: &str| if v.is_empty() { d.to_string() } else { v };
        let task_identity = match get("ANIMAWORKS_TASK_IDENTITY") {
            s if s.is_empty() => None,
            s => serde_json::from_str(&s).ok(),
        };
        Ok(ToolCtx {
            request_id: or(
                get("ANIMAWORKS_REQUEST_ID"),
                &uuid::Uuid::new_v4().simple().to_string(),
            ),
            session_type: or(get("ANIMAWORKS_SESSION_TYPE"), "unknown"),
            thread_id: or(get("ANIMAWORKS_THREAD_ID"), "default"),
            trigger: get("ANIMAWORKS_TRIGGER"),
            tool_session_id: or(
                get("ANIMAWORKS_TOOL_SESSION_ID"),
                &uuid::Uuid::new_v4().simple().to_string()[..12],
            ),
            task_identity,
            data_dir,
            anima_dir,
            anima,
            env,
            state: RunState::default(),
            session_origin: String::new(),
            session_origin_chain: Vec::new(),
            fixed_now: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_from_v1_env_names() {
        let env = BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                "/d/animas/rin".to_string(),
            ),
            ("ANIMAWORKS_DATA_DIR".to_string(), "/d".to_string()),
            ("ANIMAWORKS_TRIGGER".to_string(), "inbox:sakura".to_string()),
            ("ANIMAWORKS_SESSION_TYPE".to_string(), "inbox".to_string()),
        ]);
        let c = ToolCtx::from_map(env).unwrap();
        assert_eq!(
            (c.anima.as_str(), c.trigger.as_str()),
            ("rin", "inbox:sakura")
        );
        assert_eq!(
            (c.thread_id.as_str(), c.tool_session_id.len()),
            ("default", 12)
        );
        assert_eq!(c.data_dir, PathBuf::from("/d"));
    }
}
