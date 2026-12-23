use super::*;

fn int_arg(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Python `int(value)` for JSON scalars (bools count as 1/0, floats truncate).
fn memory_read_page(
    content: &str,
    offset: Option<&Value>,
    limit: Option<&Value>,
) -> Option<String> {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let total = lines.len();
    let start = int_arg(offset).unwrap_or(1).max(1) as usize;
    let mut max_lines = int_arg(limit);
    if max_lines.is_none_or(|l| l <= 0) {
        max_lines = Some(total as i64);
    }
    if total == 0 {
        return None;
    }
    if start > total {
        return Some(error_result(
            "InvalidArguments",
            &format!("offset={start} is past the end of the file ({total} lines)."),
            "",
        ));
    }
    let max_lines = max_lines.unwrap_or(0) as usize;
    let mut selected: Vec<&str> = Vec::new();
    let mut used = 0usize;
    let end_index = (start - 1 + max_lines).min(total);
    for line in &lines[start - 1..end_index] {
        let size = line.len();
        if !selected.is_empty() && used + size > PAGE_BYTES {
            break;
        }
        selected.push(line);
        used += size;
    }
    let end = start - 1 + selected.len();
    let mut body = selected.concat();
    let line_cut = used > PAGE_BYTES;
    if line_cut {
        let mut cut = PAGE_BYTES.min(body.len());
        while cut > 0 && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
    }
    if start == 1 && end == total && !line_cut {
        return None;
    }
    let footer = if end < total {
        let start_s = start.to_string();
        let end_s = end.to_string();
        let total_s = total.to_string();
        let next_s = (end + 1).to_string();
        assets::t(
            "handler.memory_read_page",
            &[
                ("start", &start_s),
                ("end", &end_s),
                ("total", &total_s),
                ("next_offset", &next_s),
            ],
        )
    } else {
        let start_s = start.to_string();
        let end_s = end.to_string();
        let total_s = total.to_string();
        assets::t(
            "handler.memory_read_page_end",
            &[("start", &start_s), ("end", &end_s), ("total", &total_s)],
        )
    };
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Some(format!("{body}\n{footer}"))
}

fn skill_block_reason(path: &Path, anima_dir: &Path) -> Option<(String, String)> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let (meta, _) = parse_frontmatter(&text);
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| skill_name_from_path(path));
    let trust = meta
        .get("trust_level")
        .and_then(Value::as_str)
        .unwrap_or("trusted")
        .trim()
        .to_string();
    if trust == "blocked" {
        return Some((name, "trust_level_blocked".to_string()));
    }
    if trust == "quarantine" {
        return Some((name, "trust_level_quarantine".to_string()));
    }
    if let Some(Value::Object(sec)) = meta.get("security")
        && sec.get("verdict").and_then(Value::as_str) == Some("dangerous")
    {
        return Some((name, "security_dangerous".to_string()));
    }
    let state_path = anima_dir.join("state").join("skill_curator.jsonl");
    if let Ok(text) = fs::read_to_string(state_path) {
        let mut state: Option<String> = None;
        for line in text.lines() {
            let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if event.get("event_type").and_then(Value::as_str) != Some("state_changed") {
                continue;
            }
            if event.get("skill_name").and_then(Value::as_str) != Some(name.as_str()) {
                continue;
            }
            if let Some(to) = event.get("to_state").and_then(Value::as_str) {
                state = Some(to.to_string());
            }
        }
        if let Some(state) = state
            && matches!(state.as_str(), "archived" | "blocked" | "deleted")
        {
            return Some((name, format!("curator_{state}")));
        }
    }
    None
}

pub(super) fn handle_read_memory_file(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let raw_path = arg_str(args, "path");
    let (mut rel, channel) = normalize_memory_path(&raw_path, &ctx.anima_dir, &ctx.data_dir);
    if let Some(channel) = channel {
        if let Some(err) = check_file_permission(
            Path::new(&raw_path),
            &ctx.anima_dir,
            &ctx.data_dir,
            &load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config(),
            false,
            false,
        ) {
            return Ok(err);
        }
        return Ok(error_result(
            "PermissionDenied",
            &assets::t("handler.memory_channel_read_cli", &[("channel", &channel)]),
            "",
        ));
    }

    let mut redirect_note = String::new();
    let legacy_identity_read = legacy_workspace_name(&rel, &[LEGACY_IDENTITY]).is_some();
    if legacy_identity_read {
        rel = replace_workspace_basename(&rel, "IDENTITY.md");
    } else if let Some(legacy_name) = legacy_workspace_name(
        &rel,
        &LEGACY_RENAMES
            .iter()
            .map(|(old, _)| *old)
            .collect::<Vec<_>>(),
    ) {
        let new_name = LEGACY_RENAMES
            .iter()
            .find(|(old, _)| *old == legacy_name)
            .map(|(_, new)| *new)
            .unwrap_or(legacy_name);
        redirect_note = assets::t(
            "handler.memory_file_renamed",
            &[("old", legacy_name), ("new", new_name)],
        );
        rel = replace_workspace_basename(&rel, new_name);
    }
    if rel == "state/current_task.md" {
        rel = "state/current_state.md".to_string();
    }

    let mut ext_origin: Option<PathBuf> = None;
    let path: PathBuf;
    let resolved: PathBuf;
    if let Some(suffix) = rel.strip_prefix("common_knowledge/") {
        let root = resolve_path(&ctx.data_dir.join("common_knowledge"));
        path = resolve_path(&root.join(suffix));
        if !path.starts_with(&root) {
            return Ok(error_result(
                "PermissionDenied",
                "Path traversal detected — access denied.",
                "",
            ));
        }
        resolved = path.clone();
    } else if let Some(suffix) = rel.strip_prefix("reference/") {
        let root = resolve_path(&ctx.data_dir.join("reference"));
        path = resolve_path(&root.join(suffix));
        if !path.starts_with(&root) {
            return Ok(error_result(
                "PermissionDenied",
                "Path traversal detected — access denied.",
                "",
            ));
        }
        resolved = path.clone();
    } else if let Some(suffix) = rel.strip_prefix("common_skills/") {
        let root = resolve_path(&ctx.data_dir.join("common_skills"));
        path = resolve_path(&root.join(suffix));
        if !path.starts_with(&root) {
            return Ok(error_result(
                "PermissionDenied",
                "Path traversal detected — access denied.",
                "",
            ));
        }
        resolved = path.clone();
    } else if rel.starts_with("companies/") {
        let resources = company_resources(&ctx.anima_dir, &ctx.data_dir);
        let Some(resources) = resources else {
            return Ok(error_result(
                "PermissionDenied",
                "Company resource access is limited to your assigned company.",
                "",
            ));
        };
        let base = resources
            .root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ctx.data_dir.join("companies"));
        path = resolve_path(&base.join(&rel));
        if !path.starts_with(&resources.root) {
            return Ok(error_result(
                "PermissionDenied",
                "Company resource access is limited to your assigned company.",
                "",
            ));
        }
        resolved = path.clone();
    } else if rel.starts_with("external/") {
        let config = load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config();
        match resolve_external(&rel, &config, &ctx.data_dir) {
            ExternalResolution::Traversal => {
                return Ok(error_result(
                    "PermissionDenied",
                    "Path traversal detected — access denied.",
                    "",
                ));
            }
            ExternalResolution::NotFound => {
                path = ctx.anima_dir.join(&rel);
                resolved = resolve_path(&path);
            }
            ExternalResolution::Found { origin, path: p } => {
                ext_origin = Some(origin);
                path = p;
                resolved = path.clone();
            }
        }
    } else {
        path = ctx.anima_dir.join(&rel);
        resolved = resolve_path(&path);
        if !resolved.starts_with(resolve_path(&ctx.anima_dir)) {
            return Ok(error_result(
                "PermissionDenied",
                &assets::t("handler.memory_read_outside_cli", &[("path", &rel)]),
                "",
            ));
        }
    }

    let config = load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config();
    if let Some(err) =
        check_file_permission(&path, &ctx.anima_dir, &ctx.data_dir, &config, false, false)
    {
        return Ok(err);
    }
    let soul_path = if legacy_identity_read {
        Some(path.with_file_name(SOUL_FILE))
    } else {
        None
    };
    let exists = path.is_file();
    let soul_exists = soul_path.as_ref().is_some_and(|p| p.is_file());
    if exists || soul_exists {
        if is_skill_path(&rel)
            && let Some((name, reason)) = skill_block_reason(&path, &ctx.anima_dir)
        {
            return Ok(error_result(
                "SkillBlocked",
                &format!(
                    "Skill '{name}' is blocked (reason={reason}). Contact your supervisor if you believe this is an error."
                ),
                "",
            ));
        }
        let ts = ctx_now_iso(ctx);
        let _ = record_skill_view(&ctx.anima_dir, &rel, &ts);
        let mut content = if exists {
            fs::read_to_string(&path)?
        } else {
            String::new()
        };
        if let Some(soul_path) = &soul_path {
            let soul_content = if soul_path.is_file() {
                fs::read_to_string(soul_path)?
            } else {
                String::new()
            };
            content = [content, soul_content]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        if let Some(origin) = &ext_origin
            && rel.ends_with("SKILL.md")
        {
            content = format!("> Real directory: {}\n{content}", origin.display());
        }
        if !redirect_note.is_empty() {
            content = if content.is_empty() {
                redirect_note
            } else {
                format!("{content}\n\n{redirect_note}")
            };
        }
        if let Some(page) = memory_read_page(&content, args.get("offset"), args.get("limit")) {
            return Ok(page);
        }
        ctx.state.read_paths.insert(rel.clone());
        if soul_path.is_some() {
            ctx.state
                .read_paths
                .insert(replace_workspace_basename(&rel, SOUL_FILE));
        }
        return Ok(content);
    }

    let parent = path.parent();
    let mut hint = String::new();
    if let Some(parent) = parent
        && parent.is_dir()
    {
        let mut siblings: Vec<String> = fs::read_dir(parent)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_file())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        siblings.sort();
        siblings.truncate(20);
        if !siblings.is_empty() {
            hint = format!(
                "\nAvailable files in {}/:\n{}",
                parent.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                siblings
                    .iter()
                    .map(|name| format!("  - {name}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
    }
    let _ = resolved;
    Ok(format!("File not found: {rel}{hint}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_returns_none_when_whole_file_fits() {
        assert!(memory_read_page("line1\nline2\n", None, None).is_none());
    }

    #[test]
    fn page_offset_past_end_is_invalid_arguments() {
        let out = memory_read_page("a\nb\n", Some(&Value::from(3)), None).unwrap();
        assert!(out.contains("offset=3 is past the end of the file (2 lines)."));
    }
}
