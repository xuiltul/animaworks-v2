//! Shared memory helpers for the M1 MCP memory tools (and later M2/M3 surfaces).
pub mod conversation;
pub(crate) mod frontmatter;
pub(crate) mod initiatives;
pub(crate) mod ledger;
pub(crate) mod paths;
pub(crate) mod permissions;
pub(crate) mod state_lock;
pub(crate) mod usage;

use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::rt::activity::{ActivityFields, ActivityLogger, Clock};
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::state::{format_iso, now_local};

pub(crate) fn ctx_now(ctx: &ToolCtx) -> DateTime<FixedOffset> {
    ctx.fixed_now.unwrap_or_else(now_local)
}

pub(crate) fn ctx_now_iso(ctx: &ToolCtx) -> String {
    format_iso(&ctx_now(ctx))
}

pub(crate) fn ctx_clock(ctx: &ToolCtx) -> Clock {
    let fixed = ctx.fixed_now;
    Arc::new(move || fixed.unwrap_or_else(now_local))
}

pub(crate) fn log_activity(
    ctx: &ToolCtx,
    event_type: &str,
    summary: &str,
    content: &str,
    meta: Map<String, Value>,
) -> anyhow::Result<()> {
    let logger = ActivityLogger::with_clock_arc(ctx.anima_dir.clone(), ctx_clock(ctx));
    let fields = ActivityFields {
        content: content.to_string(),
        summary: summary.to_string(),
        from_person: String::new(),
        to_person: String::new(),
        channel: String::new(),
        tool: String::new(),
        via: String::new(),
        ctx: Some(crate::rt::activity::activity_context_from_trigger(
            &ctx.trigger,
            &ctx.session_type,
        )),
        meta,
        origin: ctx.session_origin.clone(),
        origin_chain: ctx.session_origin_chain.clone(),
        safe: false,
    };
    logger.log(event_type, fields).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn context_helpers_use_fixed_clock_and_log_activity() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        let anima = data.join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        let mut ctx = ToolCtx::from_map(BTreeMap::from([
            (
                "ANIMAWORKS_ANIMA_DIR".to_string(),
                anima.to_string_lossy().to_string(),
            ),
            (
                "ANIMAWORKS_DATA_DIR".to_string(),
                data.to_string_lossy().to_string(),
            ),
            ("ANIMAWORKS_SESSION_TYPE".to_string(), "chat".to_string()),
        ]))
        .unwrap();
        let fixed = DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap();
        ctx.fixed_now = Some(fixed);
        assert_eq!(ctx_now(&ctx), fixed);
        assert_eq!(ctx_now_iso(&ctx), "2026-01-02T03:04:05+09:00");
        assert_eq!(ctx_clock(&ctx)(), fixed);

        let mut meta = Map::new();
        meta.insert("path".into(), Value::String("knowledge/x.md".into()));
        log_activity(&ctx, "memory_write", "summary", "", meta).unwrap();
        let log = anima.join("activity_log").join("2026-01-02.jsonl");
        let text = fs::read_to_string(&log).unwrap();
        let entry: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(
            entry.get("type"),
            Some(&Value::String("memory_write".into()))
        );
        assert_eq!(entry.get("summary"), Some(&Value::String("summary".into())));
        assert_eq!(entry.get("ctx"), Some(&Value::String("chat".into())));
        assert_eq!(
            entry.get("meta").and_then(|m| m.get("path")),
            Some(&Value::String("knowledge/x.md".into()))
        );
    }
}
