//! `review_initiative` (v1 `core/tooling/handler_heartbeat.py`).
use crate::rt::assets;
use crate::rt::config::load_config;
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::memory::initiatives::{self, InitiativeError, value_as_text};
use crate::rt::memory::{ctx_now_iso, log_activity};
use crate::rt::state::serialize_json_compact;
use anyhow::Result;
use serde_json::{Map, Value};

fn descendants_of(
    animas: &indexmap::IndexMap<String, crate::rt::config::AnimaModelConfig>,
    root: &str,
) -> Vec<String> {
    let mut visited = std::collections::HashSet::new();
    visited.insert(root.to_string());
    let mut queue: std::collections::VecDeque<String> = animas
        .iter()
        .filter(|(_, cfg)| cfg.supervisor.as_deref() == Some(root))
        .map(|(name, _)| name.clone())
        .collect();
    let mut out = Vec::new();
    while let Some(current) = queue.pop_front() {
        if !visited.insert(current.clone()) {
            continue;
        }
        out.push(current.clone());
        for (name, cfg) in animas {
            if cfg.supervisor.as_deref() == Some(current.as_str()) {
                queue.push_back(name.clone());
            }
        }
    }
    out
}

pub(crate) fn review_initiative(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let text_arg = |key: &str, limit: usize| -> String {
        let raw = args
            .get(key)
            .filter(|v| crate::rt::prompt_inputs::fsutil::py_truthy(v))
            .map(value_as_text)
            .unwrap_or_default();
        crate::rt::memory::initiatives::clip(&raw, limit)
    };
    let target = text_arg("anima", 128);
    let initiative_id = text_arg("initiative_id", 80);
    let verdict_value = args.get("verdict").cloned().unwrap_or(Value::Null);
    if target.is_empty() || initiative_id.is_empty() {
        return Ok(crate::rt::mcp::memory::error_result(
            "InvalidArguments",
            "anima and initiative_id are required",
            "",
        ));
    }
    let verdict = match &verdict_value {
        Value::String(s) if matches!(s.as_str(), "accepted" | "ignored" | "rejected") => s.clone(),
        _ => {
            return Ok(crate::rt::mcp::memory::error_result(
                "InvalidArguments",
                "verdict must be one of accepted, ignored, rejected",
                "",
            ));
        }
    };
    if target == ctx.anima {
        return Ok(crate::rt::mcp::memory::error_result(
            "PermissionDenied",
            &assets::t("handler.review_initiative_self", &[]),
            "",
        ));
    }
    let config = load_config(ctx.data_dir.join("config.json")).ok();
    let subordinate_names = config
        .as_ref()
        .map(|c| descendants_of(&c.animas, &ctx.anima))
        .unwrap_or_default();
    if !subordinate_names.iter().any(|name| name == &target) {
        return Ok(crate::rt::mcp::memory::error_result(
            "PermissionDenied",
            &assets::t(
                "handler.review_initiative_not_subordinate",
                &[("anima", &target)],
            ),
            "",
        ));
    }
    let target_dir = ctx.data_dir.join("animas").join(&target);
    let note = text_arg("note", 300);
    let ts = ctx_now_iso(ctx);
    let record = match initiatives::evaluate(
        &target_dir,
        &ts,
        &initiative_id,
        &verdict,
        &note,
        "review",
        &ctx.anima,
    ) {
        Ok(record) => record,
        Err(InitiativeError::Invalid(message)) => {
            return Ok(crate::rt::mcp::memory::error_result(
                "InvalidArguments",
                &message,
                "",
            ));
        }
        Err(InitiativeError::Persistence(message)) => {
            return Ok(crate::rt::mcp::memory::error_result(
                "PersistenceFailed",
                &format!("Failed to write the initiative ledger: {message}"),
                "",
            ));
        }
    };
    let mut meta = Map::new();
    meta.insert("anima".into(), Value::String(target.clone()));
    meta.insert("initiative_id".into(), Value::String(initiative_id.clone()));
    meta.insert("verdict".into(), Value::String(verdict.clone()));
    let _ = log_activity(
        ctx,
        "initiative_reviewed",
        &format!("{target}/{initiative_id}: {verdict}"),
        "",
        meta,
    );
    let mut out = Map::new();
    out.insert("status".into(), Value::String("recorded".into()));
    out.insert("anima".into(), Value::String(target));
    out.insert("initiative_id".into(), Value::String(record.id));
    out.insert("verdict".into(), Value::String(verdict));
    Ok(serialize_json_compact(&Value::Object(out)))
}
