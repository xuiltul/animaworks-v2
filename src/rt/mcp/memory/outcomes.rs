use super::*;

fn notes_arg(args: &Value) -> String {
    args.get("notes").map(value_as_text).unwrap_or_default()
}

pub(super) fn handle_report_procedure_outcome(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let rel = arg_str(args, "path");
    let success = args.get("success").map(py_truthy).unwrap_or(true);
    let notes = notes_arg(args);
    if rel.is_empty() {
        return Ok(error_result("InvalidArguments", "path is required", ""));
    }
    let target = ctx.anima_dir.join(&rel);
    if !target.exists() {
        return Ok(error_result(
            "FileNotFound",
            &format!("File not found: {rel}"),
            "Check the path (e.g. procedures/deploy.md or skills/my-skill/SKILL.md)",
        ));
    }
    if !resolve_path(&target).starts_with(resolve_path(&ctx.anima_dir)) {
        return Ok(error_result(
            "PermissionDenied",
            "Path resolves outside anima directory",
            "",
        ));
    }
    let is_skill = rel.starts_with("skills/");
    let skill_name = if is_skill {
        target
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    };
    let ts = ctx_now_iso(ctx);
    usage::record_event(
        &ctx.anima_dir,
        usage::UsageEvent {
            ts: &ts,
            skill_name: &skill_name,
            event_type: if success { "success" } else { "failure" },
            is_common: false,
            is_procedure: !is_skill,
            reference: Some(&rel),
            notes: if notes.is_empty() { None } else { Some(&notes) },
            source_origin: None,
        },
    )?;
    let label = if success {
        assets::t("handler.outcome_success", &[])
    } else {
        assets::t("handler.outcome_failure", &[])
    };
    if is_skill {
        let (s, f) = usage::stats(&ctx.anima_dir, &skill_name);
        let mut result =
            format!("Skill outcome recorded: {rel} -> {label}\n(success: {s}, failure: {f})");
        if !notes.is_empty() {
            result = format!("{result}\nnotes: {notes}");
        }
        return Ok(result);
    }
    let text = fs::read_to_string(&target)?;
    let (mut meta, body) = parse_frontmatter(&text);
    if success {
        increment_count(&mut meta, "success_count");
    } else {
        increment_count(&mut meta, "failure_count");
    }
    meta.insert("last_used".into(), Value::String(ts));
    let s = rate_or_default(&meta, "success_count", 0.0);
    let f = rate_or_default(&meta, "failure_count", 0.0);
    meta.insert("confidence".into(), confidence_value(s, f));
    meta.insert(
        "_reported_session_id".into(),
        Value::String(ctx.tool_session_id.clone()),
    );
    write_procedure_with_meta(&target, body.trim(), &meta)?;
    let s_text = meta
        .get("success_count")
        .map(value_as_text)
        .unwrap_or_else(|| "0".to_string());
    let f_text = meta
        .get("failure_count")
        .map(value_as_text)
        .unwrap_or_else(|| "0".to_string());
    let confidence = s / (s + f).max(1.0);
    let mut result = format!(
        "Procedure outcome recorded: {rel} -> {label}\nconfidence: {confidence:.2} (success: {s_text}, failure: {f_text})"
    );
    if !notes.is_empty() {
        result = format!("{result}\nnotes: {notes}");
    }
    Ok(result)
}

pub(super) fn handle_report_knowledge_outcome(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let rel = arg_str(args, "path");
    let success_value = args.get("success").cloned().unwrap_or(Value::Bool(true));
    let success = py_truthy(&success_value);
    let notes = notes_arg(args);
    if rel.is_empty() {
        return Ok(error_result("InvalidArguments", "path is required", ""));
    }
    let target = ctx.anima_dir.join(&rel);
    if !target.exists() {
        return Ok(error_result(
            "FileNotFound",
            &format!("File not found: {rel}"),
            "Check the path (e.g. knowledge/topic.md)",
        ));
    }
    if !resolve_path(&target).starts_with(resolve_path(&ctx.anima_dir)) {
        return Ok(error_result(
            "PermissionDenied",
            "Path resolves outside anima directory",
            "",
        ));
    }
    let text = fs::read_to_string(&target)?;
    let (mut meta, _) = parse_frontmatter(&text);
    if !meta.contains_key("valid_until")
        && let Some(superseded) = meta.remove("superseded_at")
    {
        meta.insert("valid_until".into(), superseded);
    }
    if success {
        increment_count(&mut meta, "success_count");
    } else {
        increment_count(&mut meta, "failure_count");
    }
    let ts = ctx_now_iso(ctx);
    meta.insert("last_used".into(), Value::String(ts));
    let s = rate_or_default(&meta, "success_count", 0.0);
    let f = rate_or_default(&meta, "failure_count", 0.0);
    meta.insert("confidence".into(), confidence_value(s, f));
    let (_, body) = parse_frontmatter(&text);
    write_knowledge_with_meta(&target, body.trim(), &meta)?;
    let label = if success {
        assets::t("handler.outcome_success", &[])
    } else {
        assets::t("handler.outcome_failure", &[])
    };
    let confidence = s / (s + f).max(1.0);
    let mut activity_meta = Map::new();
    activity_meta.insert("path".into(), Value::String(rel.clone()));
    activity_meta.insert("success".into(), success_value);
    activity_meta.insert(
        "confidence".into(),
        Value::Number(Number::from_f64(confidence).unwrap()),
    );
    activity_meta.insert(
        "notes".into(),
        Value::String(if notes.is_empty() {
            String::new()
        } else {
            notes.chars().take(200).collect()
        }),
    );
    log_activity(
        ctx,
        "knowledge_outcome",
        &format!("{label}: {rel}"),
        "",
        activity_meta,
    )?;
    let s_text = meta
        .get("success_count")
        .map(value_as_text)
        .unwrap_or_else(|| "0".to_string());
    let f_text = meta
        .get("failure_count")
        .map(value_as_text)
        .unwrap_or_else(|| "0".to_string());
    let mut result = format!(
        "Knowledge outcome recorded: {rel} -> {label}\nconfidence: {confidence:.2} (success: {s_text}, failure: {f_text})"
    );
    if !notes.is_empty() {
        result = format!("{result}\nnotes: {notes}");
    }
    Ok(result)
}
