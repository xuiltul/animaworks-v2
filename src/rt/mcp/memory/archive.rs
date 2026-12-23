use super::*;

pub(super) fn handle_archive_memory_file(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let raw_rel = arg_str(args, "path");
    let (rel, _) = normalize_memory_path(&raw_rel, &ctx.anima_dir, &ctx.data_dir);
    let reason = arg_str(args, "reason");
    if rel.is_empty() {
        return Ok(error_result("InvalidArguments", "path is required", ""));
    }
    if reason.is_empty() {
        return Ok(error_result("InvalidArguments", "reason is required", ""));
    }
    if !(rel.starts_with("knowledge/")
        || rel.starts_with("procedures/")
        || rel.starts_with("state/overflow_inbox/"))
    {
        return Ok(error_result(
            "PermissionDenied",
            "Only files under knowledge/, procedures/, or state/overflow_inbox/ can be archived",
            "Specify a path like 'knowledge/old-info.md', 'procedures/old-proc.md', or 'state/overflow_inbox/msg.md'",
        ));
    }
    let target = ctx.anima_dir.join(&rel);
    let config = load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config();
    if let Some(err) =
        check_file_permission(&target, &ctx.anima_dir, &ctx.data_dir, &config, true, false)
    {
        return Ok(err);
    }
    if let Some(err) = protected_write_error(&ctx.anima_dir, &target) {
        return Ok(err);
    }
    if !target.exists() {
        return Ok(error_result(
            "FileNotFound",
            &format!("File not found: {rel}"),
            "Check the path with Glob or Grep",
        ));
    }
    if !target.is_file() {
        return Ok(error_result(
            "InvalidArguments",
            &format!("Not a file: {rel}"),
            "",
        ));
    }
    let archive_dir = ctx.anima_dir.join("archive").join("superseded");
    let expected_root = resolve_path(&ctx.anima_dir).join("archive");
    if !resolve_path(&archive_dir).starts_with(&expected_root) {
        return Ok(error_result(
            "PermissionDenied",
            "Archive destination resolves outside the protected archive directory",
            "",
        ));
    }
    if let Some(err) = check_file_permission(
        &archive_dir,
        &ctx.anima_dir,
        &ctx.data_dir,
        &config,
        true,
        true,
    ) {
        return Ok(err);
    }
    let skill_capture = capture_skill_document(&target, &ctx.anima_dir, &ctx.data_dir);
    fs::create_dir_all(&archive_dir)?;
    let mut dest = archive_dir.join(target.file_name().unwrap_or_default());
    if dest.exists() {
        let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let suffix = target
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_default();
        let mut counter = 1;
        while dest.exists() {
            dest = archive_dir.join(format!("{stem}_{counter}{suffix}"));
            counter += 1;
        }
    }
    fs::rename(&target, &dest)?;
    if let Some(capture) = &skill_capture {
        record_skill_change(SkillChange {
            capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: None,
            after_exists: false,
            actor: &ctx.anima,
            route: "archive_memory_file",
            reason: &reason,
        })?;
    }
    let mut meta = Map::new();
    meta.insert("path".into(), Value::String(rel.clone()));
    meta.insert("reason".into(), Value::String(reason.clone()));
    meta.insert("action".into(), Value::String("archive".into()));
    log_activity(
        ctx,
        "memory_write",
        &format!("archived {rel}: {reason}"),
        "",
        meta,
    )?;
    Ok(format!(
        "Archived {rel} -> archive/superseded/{} (reason: {reason})",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("")
    ))
}
