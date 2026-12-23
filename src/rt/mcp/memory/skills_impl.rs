//! M2 skill tools: create, curator lifecycle/report, procedure promotion and
//! `review_initiative`, ported from v1 `handler_skills.py` and
//! `handler_heartbeat.py`.
use crate::rt::assets;
use crate::rt::config::load_config;
use crate::rt::mcp::ctx::ToolCtx;
use crate::rt::mcp::memory::curator;
use crate::rt::mcp::memory::skill_creator;
use crate::rt::mcp::memory::skill_promotion;
use crate::rt::memory::initiatives::value_as_text;
use crate::rt::memory::initiatives::{self, InitiativeError};
use crate::rt::memory::ledger::{SkillChange, capture_skill_document, record_skill_change};
use crate::rt::memory::usage::{self, UsageEvent};
use crate::rt::memory::{ctx_now_iso, log_activity};
use crate::rt::skills::index::SkillIndex;
use crate::rt::state::{serialize_json, serialize_json_compact};
use anyhow::Result;
use serde_json::{Map, Value};

fn invalid_result(message: &str) -> String {
    crate::rt::mcp::memory::error_result("InvalidArguments", message, "")
}

pub(crate) fn create_skill(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let skill_name_value = args
        .get("skill_name")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let skill_name_str = match &skill_name_value {
        Value::String(s) => s.clone(),
        _ => {
            return Ok(invalid_result(&assets::t(
                "handler.skill_name_required",
                &[],
            )));
        }
    };
    let skill_name = skill_name_str.trim().to_string();
    if skill_name.is_empty() {
        return Ok(invalid_result(&assets::t(
            "handler.skill_name_required",
            &[],
        )));
    }
    if skill_name == "."
        || skill_name == ".."
        || skill_name.contains('/')
        || skill_name.contains('\\')
        || skill_name.contains("..")
    {
        return Ok(invalid_result("skill_name must be a simple directory name"));
    }
    let location_value = args
        .get("location")
        .cloned()
        .unwrap_or(Value::String("personal".into()));
    let location = match &location_value {
        Value::String(s) if s == "personal" || s == "common" => s.clone(),
        _ => return Ok(invalid_result("location must be 'personal' or 'common'")),
    };
    let description_value = args
        .get("description")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    if !crate::rt::prompt_inputs::fsutil::py_truthy(&description_value) {
        return Ok(invalid_result(&assets::t(
            "handler.description_param_required",
            &[],
        )));
    }
    let body_value = args
        .get("body")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    if !crate::rt::prompt_inputs::fsutil::py_truthy(&body_value) {
        return Ok(invalid_result(&assets::t(
            "handler.body_param_required",
            &[],
        )));
    }
    let description = value_as_text(&description_value);
    let body = value_as_text(&body_value);
    let base_dir = if location == "common" {
        ctx.data_dir.join("common_skills")
    } else {
        ctx.anima_dir.join("skills")
    };
    let skill_dir = base_dir.join(&skill_name);
    let skill_md_path = skill_dir.join("SKILL.md");
    let pointer = if location == "common" {
        format!("common_skills/{skill_name}/SKILL.md")
    } else {
        format!("skills/{skill_name}/SKILL.md")
    };
    if skill_md_path.is_file() && !ctx.state.read_paths.contains(&pointer) {
        let existing = match std::fs::read_to_string(&skill_md_path) {
            Ok(text) => text.chars().take(2000).collect::<String>(),
            Err(_) => "(could not read existing content)".to_string(),
        };
        return Ok(assets::t(
            "handler.skill_read_before_write",
            &[("path", &pointer), ("existing", &existing)],
        ));
    }
    let skill_capture = capture_skill_document(&skill_md_path, &ctx.anima_dir, &ctx.data_dir);
    let source_owner = ctx
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let result = skill_creator::create_skill_directory(
        ctx,
        &skill_name,
        &description,
        &body,
        &base_dir,
        args,
        Some(source_owner),
    )?;
    let mut output = result.output;
    if let Some(capture) = skill_capture
        && skill_md_path.is_file()
    {
        let after = std::fs::read_to_string(&skill_md_path).unwrap_or_default();
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: Some(&after),
            after_exists: true,
            actor: &ctx.anima,
            route: "create_skill",
            reason: "skill creation tool",
        })?;
    }
    if skill_md_path.exists() {
        let is_common = location == "common";
        let rel = format!(
            "{}/{skill_name}/SKILL.md",
            if is_common { "common_skills" } else { "skills" }
        );
        let source_origin = args
            .get("source_origin")
            .filter(|v| crate::rt::prompt_inputs::fsutil::py_truthy(v))
            .map(value_as_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "manual".to_string());
        let now = ctx_now_iso(ctx);
        let _ = usage::record_event(
            &ctx.anima_dir,
            UsageEvent {
                ts: &now,
                skill_name: &skill_name,
                event_type: "create",
                is_common,
                is_procedure: false,
                reference: Some(&rel),
                notes: None,
                source_origin: Some(&source_origin),
            },
        );
    }
    let scan_capture = capture_skill_document(&skill_md_path, &ctx.anima_dir, &ctx.data_dir);
    let scan_summary = skill_creator::scan_created_skill(ctx, &skill_dir)?;
    if let Some(capture) = scan_capture
        && skill_md_path.exists()
    {
        let after = std::fs::read_to_string(&skill_md_path).unwrap_or_default();
        record_skill_change(SkillChange {
            capture: &capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: Some(&after),
            after_exists: true,
            actor: &ctx.anima,
            route: "create_skill.security_scan",
            reason: "persist scanner metadata",
        })?;
    }
    if !scan_summary.is_empty() {
        output.push_str("\n\n");
        output.push_str(&scan_summary);
    }
    Ok(output)
}

pub(crate) fn promote_procedure_to_skill(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    skill_promotion::handle_promote_procedure_to_skill(ctx, args)
}

pub(crate) fn curator_state_change(ctx: &mut ToolCtx, args: &Value, state: &str) -> Result<String> {
    let skill_name = args
        .get("skill_name")
        .map(value_as_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    let reason = args
        .get("reason")
        .map(value_as_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    if skill_name.is_empty() {
        return Ok(invalid_result("skill_name is required"));
    }
    if reason.is_empty() {
        return Ok(invalid_result("reason is required"));
    }
    let absorbed = match args.get("absorbed_into") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let t = value_as_text(v).trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        }
    };
    let auto_apply = load_config(ctx.data_dir.join("config.json"))
        .map(|c| c.consolidation.curator_auto_apply_enabled)
        .unwrap_or(false);
    let apply_change = state == "blocked" || auto_apply;
    let ts = ctx_now_iso(ctx);
    let replay = curator::replay_state(&ctx.anima_dir);
    if !apply_change {
        let latest = replay.events.iter().rev().find(|e| {
            e.skill_name == skill_name
                && (e.event_type == "state_change_proposed" || e.event_type == "state_changed")
        });
        let existing_state = latest.and_then(|e| e.to_state.clone());
        if let Some(event) = latest
            && event.event_type == "state_change_proposed"
            && existing_state.as_deref() == Some(state)
        {
            let mut map = event.to_value().as_object().cloned().unwrap_or_default();
            map.insert("applied".into(), Value::Bool(false));
            map.insert(
                "status".into(),
                Value::String("proposed_pending_approval".into()),
            );
            map.insert("duplicate".into(), Value::Bool(true));
            let message = assets::t(
                "tooling.skill_state_change_duplicate_pending_approval",
                &[("skill_name", &skill_name), ("state", state)],
            );
            map.insert("message".into(), Value::String(message));
            return Ok(serialize_json(&Value::Object(map), Some(2), false));
        }
        match curator::propose_state_change(
            &ctx.anima_dir,
            &ts,
            &skill_name,
            state,
            &reason,
            &ctx.anima,
            absorbed.clone(),
        ) {
            Ok(event) => {
                let mut map = event.to_value().as_object().cloned().unwrap_or_default();
                map.insert("applied".into(), Value::Bool(false));
                map.insert(
                    "status".into(),
                    Value::String("proposed_pending_approval".into()),
                );
                map.insert("duplicate".into(), Value::Bool(false));
                let message = assets::t(
                    "tooling.skill_state_change_proposed_pending_approval",
                    &[("skill_name", &skill_name), ("state", state)],
                );
                map.insert("message".into(), Value::String(message));
                return Ok(serialize_json(&Value::Object(map), Some(2), false));
            }
            Err(err) => return Ok(map_curator_error(&err.to_string())),
        }
    }
    match curator::change_state(
        &ctx.anima_dir,
        &ctx.data_dir.join("common_skills"),
        &ts,
        curator::StateChange {
            skill_name: &skill_name,
            to_state: state,
            reason: &reason,
            actor: &ctx.anima,
            absorbed_into: absorbed.clone(),
        },
    ) {
        Ok(event) => Ok(serialize_json(&event.to_value(), Some(2), false)),
        Err(err) => Ok(map_curator_error(&err.to_string())),
    }
}

fn map_curator_error(message: &str) -> String {
    if message.ends_with("is not a valid SkillLifecycleState")
        || message == "Blocked or dangerous skills cannot be restored to active"
    {
        crate::rt::mcp::memory::error_result("InvalidArguments", message, "")
    } else {
        crate::rt::mcp::memory::error_result("CuratorFailed", message, "")
    }
}

pub(crate) fn set_skill_lifecycle(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let state_value = args
        .get("state")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    if !crate::rt::prompt_inputs::fsutil::py_truthy(&state_value) {
        return Ok(invalid_result("state is required"));
    }
    let state = value_as_text(&state_value);
    curator_state_change(ctx, args, &state)
}

pub(crate) fn curate_skills(ctx: &mut ToolCtx, _args: &Value) -> Result<String> {
    let mut index = SkillIndex::for_anima(&ctx.anima_dir, Some(&ctx.data_dir), None);
    index.build();
    let entries = index.search("", true);
    let names: Vec<String> = entries.iter().map(|m| m.name.clone()).collect();
    let paths: Vec<std::path::PathBuf> = entries.iter().map(|m| m.path.clone()).collect();
    let report = curator::generate_report(&ctx.anima_dir, &names, &paths);
    Ok(serialize_json(&report, Some(2), false))
}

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
