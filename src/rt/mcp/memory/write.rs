use super::*;

fn truncation_markers() -> [&'static str; 4] {
    [
        "[出力が50KBを超えたためトランケーションしました。元のサイズ: ",
        "[ページ表示: ",
        "[Truncated: showing ",
        "[Truncated — content exceeded",
    ]
}

fn find_truncation_marker(text: &str) -> Option<&'static str> {
    truncation_markers()
        .into_iter()
        .find(|marker| text.contains(marker))
}

fn skill_format_validation(content: &str) -> String {
    if !content.starts_with("---") {
        return assets::t("handler.skill_frontmatter_required", &[]);
    }
    let (yaml_raw, body) = crate::rt::memory::frontmatter::split_frontmatter(content);
    if yaml_raw.is_empty() {
        return assets::t("handler.skill_frontmatter_required", &[]);
    }
    let (meta, _) = parse_frontmatter(content);
    let mut messages: Vec<String> = Vec::new();
    if !meta.contains_key("name") {
        messages.push(assets::t("handler.name_field_required", &[]));
    }
    if !meta.contains_key("description") {
        messages.push(assets::t("handler.description_field_required", &[]));
    }
    let desc = meta
        .get("description")
        .map(value_as_text)
        .unwrap_or_default();
    if !desc.is_empty() && (!desc.contains('「') || !desc.contains('」')) {
        messages.push(assets::t("handler.description_keyword_warning", &[]));
    }
    if body.contains("## 概要") || body.contains("## 発動条件") {
        messages.push(assets::t("handler.legacy_skill_sections", &[]));
    }
    messages.join("\n")
}

fn procedure_format_validation(content: &str) -> String {
    if !content.starts_with("---") {
        return assets::t("handler.procedure_frontmatter_recommended", &[]);
    }
    let (yaml_raw, _) = crate::rt::memory::frontmatter::split_frontmatter(content);
    if yaml_raw.is_empty() {
        return assets::t("handler.procedure_frontmatter_recommended_short", &[]);
    }
    let (meta, _) = parse_frontmatter(content);
    if !meta.contains_key("description") {
        return assets::t("handler.procedure_description_missing", &[]);
    }
    String::new()
}

fn extract_first_heading(text: &str) -> String {
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with("# ") {
            return stripped.trim_start_matches("# ").trim().to_string();
        }
    }
    String::new()
}

fn is_episode_filename(filename: &str) -> bool {
    let Some((date, rest)) = filename.split_once("_") else {
        return filename.ends_with(".md")
            && filename.len() == 13
            && NaiveDate::parse_from_str(filename.trim_end_matches(".md"), "%Y-%m-%d").is_ok();
    };
    let Some(rest) = rest.strip_suffix(".md") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    date.len() == 10 && NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
}

fn validate_episode_path(rel: &str, today: NaiveDate) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() != 2 || parts[0] != "episodes" {
        return None;
    }
    let filename = parts[1];
    if is_episode_filename(filename) {
        return None;
    }
    Some(assets::t(
        "handler.episode_filename_warning",
        &[
            ("filename", filename),
            ("date", &today.format("%Y-%m-%d").to_string()),
        ],
    ))
}

fn looks_like_case_record(content: &str) -> bool {
    let bytes = content.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'#'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - start >= 2 {
                return true;
            }
        }
    }
    for token in content.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if (7..=40).contains(&token.len())
            && token.chars().all(|c| c.is_ascii_hexdigit())
            && token.chars().any(|c| c.is_ascii_digit())
            && token.chars().any(|c| c.is_ascii_alphabetic())
        {
            return true;
        }
    }
    let mut dates = std::collections::HashSet::new();
    for word in content.split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '_')) {
        let trimmed: String = word.trim_matches('_').to_string();
        if trimmed.len() == 10
            && trimmed.as_bytes()[4] == b'-'
            && trimmed.as_bytes()[7] == b'-'
            && NaiveDate::parse_from_str(&trimmed, "%Y-%m-%d").is_ok()
        {
            dates.insert(trimmed);
        }
    }
    dates.len() >= 2
}

fn knowledge_frontmatter_text(
    path: &Path,
    content: &str,
    write_origin: &str,
    now_iso: &str,
) -> String {
    if content.trim_start().starts_with("---") {
        let (meta, body) = parse_frontmatter(content.trim_start());
        if !meta.is_empty() {
            let mut meta = meta;
            if path.exists()
                && let Ok(existing_text) = fs::read_to_string(path)
            {
                let (existing_meta, _) = parse_frontmatter(&existing_text);
                if let Some(created) = existing_meta.get("created_at")
                    && created.is_truthy()
                {
                    meta.entry("created_at".to_string())
                        .or_insert_with(|| created.clone());
                }
            }
            if !write_origin.is_empty() {
                meta.insert(
                    "origin".to_string(),
                    Value::String(write_origin.to_string()),
                );
            }
            validate_and_complete_frontmatter(&mut meta, Some(path));
            meta.insert("updated_at".to_string(), Value::String(now_iso.to_string()));
            let frontmatter = yaml_dump(&meta);
            return format!("---\n{frontmatter}---\n\n{}", body.trim_start());
        }
        let clean_body = strip_content_frontmatter(content.trim_start());
        let mut metadata = Map::new();
        metadata.insert(
            "confidence".into(),
            Value::Number(Number::from_f64(0.5).unwrap()),
        );
        metadata.insert("created_at".into(), Value::String(now_iso.into()));
        metadata.insert("updated_at".into(), Value::String(now_iso.into()));
        metadata.insert("source_episodes".into(), Value::from(0));
        metadata.insert("auto_consolidated".into(), Value::Bool(false));
        metadata.insert("version".into(), Value::from(1));
        if path.exists()
            && let Ok(existing_text) = fs::read_to_string(path)
        {
            let (existing_meta, _) = parse_frontmatter(&existing_text);
            if let Some(created) = existing_meta.get("created_at")
                && created.is_truthy()
            {
                metadata.insert("created_at".into(), created.clone());
            }
        }
        if !write_origin.is_empty() {
            metadata.insert("origin".into(), Value::String(write_origin.into()));
        }
        let frontmatter = yaml_dump(&metadata);
        return format!("---\n{frontmatter}---\n\n{}", clean_body.trim_start());
    }
    let mut original_created_at: Option<Value> = None;
    if path.exists()
        && let Ok(existing_text) = fs::read_to_string(path)
    {
        let (existing_meta, _) = parse_frontmatter(&existing_text);
        original_created_at = existing_meta.get("created_at").cloned();
    }
    let mut metadata = Map::new();
    metadata.insert(
        "confidence".into(),
        Value::Number(Number::from_f64(0.5).unwrap()),
    );
    metadata.insert(
        "created_at".into(),
        Value::String(
            original_created_at
                .filter(Value::is_truthy)
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| now_iso.to_string()),
        ),
    );
    metadata.insert("updated_at".into(), Value::String(now_iso.into()));
    metadata.insert("source_episodes".into(), Value::from(0));
    metadata.insert("auto_consolidated".into(), Value::Bool(false));
    metadata.insert("version".into(), Value::from(1));
    if !write_origin.is_empty() {
        metadata.insert("origin".into(), Value::String(write_origin.into()));
    }
    let clean_body = strip_content_frontmatter(content);
    let frontmatter = yaml_dump(&metadata);
    format!("---\n{frontmatter}---\n\n{clean_body}")
}

trait Truthy {
    fn is_truthy(&self) -> bool;
}
impl Truthy for Value {
    fn is_truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        }
    }
}

fn write_origin(ctx: &ToolCtx) -> String {
    let path = ctx
        .anima_dir
        .join("run")
        .join("min_trust")
        .join(&ctx.tool_session_id);
    let min_trust = fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|v| (0..=2).contains(v))
        .unwrap_or(2);
    match min_trust {
        0 => "external_web".to_string(),
        1 => "mixed".to_string(),
        _ => String::new(),
    }
}

fn append_knowledge_content(path: &Path, content: &str, origin: &str) -> Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(content.as_bytes())?;
    if origin.is_empty() {
        return Ok(());
    }
    let current_text = fs::read_to_string(path)?;
    if !current_text.starts_with("---") {
        return Ok(());
    }
    let (mut current_meta, current_body) = parse_frontmatter(&current_text);
    if current_meta.is_empty() {
        return Ok(());
    }
    let current_origin = current_meta
        .get("origin")
        .map(value_as_text)
        .unwrap_or_default();
    let trust_for = |origin: &str| -> &str {
        match origin {
            "system" | "anima" | "trusted" => "trusted",
            "human" | "consolidation" | "medium" => "medium",
            _ => "untrusted",
        }
    };
    let rank = |trust: &str| -> i32 {
        match trust {
            "trusted" => 2,
            "medium" => 1,
            _ => 0,
        }
    };
    let current_trust = trust_for(&current_origin);
    let next_trust = trust_for(origin);
    let current_rank = rank(current_trust);
    let next_rank = rank(next_trust);
    let should_downgrade = current_origin.is_empty()
        || current_rank > next_rank
        || (current_origin == "mixed" && origin == "external_web");
    if should_downgrade {
        current_meta.insert("origin".to_string(), Value::String(origin.to_string()));
        let frontmatter = yaml_dump(&current_meta);
        fs::write(
            path,
            format!("---\n{frontmatter}---\n\n{}", current_body.trim_start()),
        )?;
    }
    Ok(())
}

fn archive_episode_before_write(anima_dir: &Path, episode_path: &Path, now: &str) -> Result<()> {
    if !episode_path.exists() {
        return Ok(());
    }
    let archive_dir = anima_dir.join("archive").join("episodes");
    fs::create_dir_all(&archive_dir)?;
    let timestamp = chrono::DateTime::parse_from_rfc3339(now)
        .map(|dt| dt.format("%Y%m%dT%H%M%S%z").to_string())
        .unwrap_or_else(|_| "00000000T000000+0000".to_string());
    let stem = episode_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let suffix = episode_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let mut archive_path = archive_dir.join(format!("{stem}_{timestamp}{suffix}"));
    let mut counter = 1;
    while archive_path.exists() {
        archive_path = archive_dir.join(format!("{stem}_{timestamp}_{counter}{suffix}"));
        counter += 1;
    }
    fs::copy(episode_path, &archive_path)?;
    Ok(())
}

fn similarity_hint(rel: &str, was_existing: bool, mode: &str, anima_dir: &Path) -> String {
    if !(rel.starts_with("knowledge/") && mode == "overwrite" && !was_existing) {
        return String::new();
    }
    let knowledge_dir = anima_dir.join("knowledge");
    if !knowledge_dir.is_dir() {
        return String::new();
    }
    let new_stem = Path::new(rel)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .replace('-', "_");
    let new_tokens: std::collections::HashSet<String> =
        new_stem.split('_').map(str::to_string).collect();
    let new_name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut similar: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(&knowledge_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == new_name {
                continue;
            }
            let candidate = name.replace("-", "_").replace(".md", "");
            let tokens: std::collections::HashSet<String> =
                candidate.split('_').map(str::to_string).collect();
            if new_tokens.intersection(&tokens).count() >= 2 {
                similar.push(name);
            }
        }
    }
    if similar.is_empty() {
        return String::new();
    }
    similar.sort();
    let lines = similar
        .iter()
        .take(10)
        .map(|n| format!("  - {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    assets::t("handler.similar_knowledge_hint", &[("files", &lines)])
}

fn format_write_result(
    rel: &str,
    content: &str,
    auto_frontmatter: bool,
    similar_hint: &str,
    today: NaiveDate,
) -> String {
    let mut result = format!("Written to {rel}");
    if !similar_hint.is_empty() {
        result = format!("{result}\n\n{similar_hint}");
    }
    if rel.starts_with("knowledge/") && looks_like_case_record(content) {
        result = format!(
            "{result}\n\n{}",
            assets::t("handler.case_record_episodes_hint", &[])
        );
    }
    if let Some(warning) = validate_episode_path(rel, today) {
        result = format!("{result}\n\n{warning}");
    }
    if (rel.starts_with("skills/") || rel.starts_with("common_skills/")) && rel.ends_with(".md") {
        let msg = skill_format_validation(content);
        if !msg.is_empty() {
            result = format!(
                "{result}\n\n{}",
                assets::t("handler.skill_format_validation", &[("msg", &msg)])
            );
        }
    }
    if rel.starts_with("procedures/") && rel.ends_with(".md") && !auto_frontmatter {
        let msg = procedure_format_validation(content);
        if !msg.is_empty() {
            result = format!(
                "{result}\n\n{}",
                assets::t("handler.procedure_format_validation", &[("msg", &msg)])
            );
        }
    }
    result
}

pub(super) fn handle_write_memory_file(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let raw_path = arg_str(args, "path");
    let (mut rel, channel) = normalize_memory_path(&raw_path, &ctx.anima_dir, &ctx.data_dir);
    if let Some(channel) = channel {
        let config = load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config();
        if let Some(err) = check_file_permission(
            Path::new(&raw_path),
            &ctx.anima_dir,
            &ctx.data_dir,
            &config,
            true,
            false,
        ) {
            return Ok(err);
        }
        return Ok(error_result(
            "PermissionDenied",
            &assets::t("handler.memory_channel_write_cli", &[("channel", &channel)]),
            "",
        ));
    }
    let mut redirect_note = String::new();
    if legacy_workspace_name(&rel, &[LEGACY_IDENTITY]).is_some() {
        return Ok(error_result(
            "InvalidArguments",
            &assets::t(
                "handler.identity_write_rejected",
                &[("old", LEGACY_IDENTITY)],
            ),
            "",
        ));
    }
    if let Some(legacy_name) = legacy_workspace_name(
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
    if rel.starts_with("reference/") {
        return Ok(error_result(
            "PermissionDenied",
            "reference/ is read-only. Use common_knowledge/ for shared writable documents.",
            "",
        ));
    }
    if rel.starts_with("companies/") {
        return Ok(error_result(
            "PermissionDenied",
            "Company knowledge and skills are read-only.",
            "",
        ));
    }
    if rel.starts_with("external/") {
        return Ok(error_result(
            "PermissionDenied",
            "external/ is read-only. Create new skills under skills/ or common_skills/.",
            "",
        ));
    }

    let path: PathBuf;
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
    } else {
        path = ctx.anima_dir.join(&rel);
    }

    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("overwrite")
        .to_string();
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(marker) = find_truncation_marker(&content) {
        return Ok(error_result(
            "TruncatedContent",
            &assets::t(
                "handler.truncation_marker_rejected",
                &[("marker", marker.trim())],
            ),
            "",
        ));
    }

    if !rel.starts_with("common_knowledge/") && !rel.starts_with("common_skills/") {
        let animas_root = resolve_path(&ctx.data_dir.join("animas"));
        let target_path = resolve_path(&path);
        if let Ok(target_relative) = target_path.strip_prefix(&animas_root) {
            let parts: Vec<String> = target_relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect();
            if parts.len() == 2 {
                let target_name = parts[0].as_str();
                let filename = parts[1].as_str();
                let setting = match filename {
                    "IDENTITY.md" => Some("identity"),
                    "SOUL.md" => Some("soul"),
                    "AGENTS.md" => Some("agents"),
                    _ => None,
                };
                if let Some(setting) = setting {
                    let content_arg = args.get("content");
                    if content_arg.is_none_or(|v| !v.is_string()) {
                        return Ok(error_result(
                            "InvalidArguments",
                            "content must be a string",
                            "",
                        ));
                    }
                    if mode != "overwrite" && mode != "append" {
                        return Ok(error_result(
                            "InvalidArguments",
                            "Root-owned settings support overwrite or append only",
                            "",
                        ));
                    }
                    let target_dir = ctx
                        .anima_dir
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| ctx.data_dir.join("animas"))
                        .join(target_name);
                    let filename = match setting {
                        "identity" => "IDENTITY.md",
                        "soul" => "SOUL.md",
                        _ => "AGENTS.md",
                    };
                    let mut new_content = content.clone();
                    if mode == "append" {
                        let existing =
                            fs::read_to_string(target_dir.join(filename)).unwrap_or_default();
                        new_content = format!("{existing}{new_content}");
                    }
                    fs::create_dir_all(&target_dir)?;
                    fs::write(target_dir.join(filename), new_content.as_bytes())?;
                    log_activity(
                        ctx,
                        "memory_write",
                        &format!("../{target_name}/{filename} (offline root settings)"),
                        "",
                        Map::new(),
                    )?;
                    let mut result = format!(
                        "Written to ../{target_name}/{filename} through the offline root settings store"
                    );
                    if !redirect_note.is_empty() {
                        result = format!("{result}\n\n{redirect_note}");
                    }
                    return Ok(result);
                }
            }
        }
    }

    if !rel.starts_with("common_knowledge/")
        && !rel.starts_with("common_skills/")
        && let Some(err) = protected_write_error(&ctx.anima_dir, &path)
    {
        return Ok(err);
    }
    let config = load_config(ctx.data_dir.join("config.json")).unwrap_or_default_config();
    if let Some(err) =
        check_file_permission(&path, &ctx.anima_dir, &ctx.data_dir, &config, true, false)
    {
        return Ok(err);
    }
    if rel.starts_with("tools/")
        && rel.ends_with(".py")
        && !load_permissions(&ctx.anima_dir)
            .map(|p| p.tool_creation.personal)
            .unwrap_or(false)
    {
        return Ok(error_result(
            "PermissionDenied",
            &assets::t("handler.tool_creation_denied", &[]),
            "",
        ));
    }
    let was_existing = path.exists();
    let skill_capture = capture_skill_document(&path, &ctx.anima_dir, &ctx.data_dir);
    let is_skill_doc = skill_capture.is_some();
    let rbw_skip = mode == "append"
        || !was_existing
        || rel.starts_with("episodes/")
        || rel.starts_with("state/")
        || rel.starts_with("shortterm/");
    if !rbw_skip && !ctx.state.read_paths.contains(&rel) {
        let existing = fs::read_to_string(&path)
            .map(|s| s.chars().take(2000).collect::<String>())
            .unwrap_or_else(|_| "(could not read existing content)".to_string());
        let key = if is_skill_doc {
            "handler.skill_read_before_write"
        } else {
            "handler.read_before_write"
        };
        return Ok(error_result(
            "ReadBeforeWrite",
            &assets::t(key, &[("path", &rel), ("existing", &existing)]),
            "",
        ));
    }
    let write_origin = if rel.starts_with("knowledge/") && rel.ends_with(".md") {
        write_origin(ctx)
    } else {
        String::new()
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let now_iso = ctx_now_iso(ctx);
    let mut auto_frontmatter = false;
    let scope = if rel.starts_with("knowledge/") {
        "knowledge"
    } else if rel.starts_with("procedures/") {
        "procedures"
    } else if rel.starts_with("episodes/") {
        "episodes"
    } else {
        "plain"
    };
    let state_lock = StateFileLock::new(&ctx.anima_dir);
    let _state_guard = if state_lock.is_state_file(&path) {
        Some(state_lock.acquire()?)
    } else {
        None
    };
    match scope {
        "knowledge" => {
            if mode == "overwrite" && rel.ends_with(".md") {
                let text = knowledge_frontmatter_text(&path, &content, &write_origin, &now_iso);
                fs::write(&path, text.as_bytes())?;
                auto_frontmatter = true;
            } else if mode == "append" {
                append_knowledge_content(&path, &content, &write_origin)?;
            } else {
                fs::write(&path, content.as_bytes())?;
            }
        }
        "procedures" => {
            if mode == "overwrite"
                && rel.ends_with(".md")
                && !content.trim_start().starts_with("---")
            {
                let mut metadata = Map::new();
                metadata.insert(
                    "description".into(),
                    Value::String(extract_first_heading(&content)),
                );
                metadata.insert("success_count".into(), Value::from(0));
                metadata.insert("failure_count".into(), Value::from(0));
                metadata.insert(
                    "confidence".into(),
                    Value::Number(Number::from_f64(0.5).unwrap()),
                );
                write_procedure_with_meta(&path, &content, &metadata)?;
                auto_frontmatter = true;
            } else if mode == "append" {
                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(content.as_bytes())?;
            } else {
                fs::write(&path, content.as_bytes())?;
            }
        }
        "episodes" => {
            let lock_path = path.with_file_name(format!(
                "{}.lock",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("episode")
            ));
            let _guard = crate::rt::locks::locked_path(&lock_path, true, true, true, false)?;
            if mode == "overwrite" && path.exists() {
                match archive_episode_before_write(&ctx.anima_dir, &path, &now_iso) {
                    Ok(()) => {}
                    Err(exc) => {
                        return Ok(error_result(
                            "WriteError",
                            &format!("Failed to archive existing episode before overwrite: {exc}"),
                            "",
                        ));
                    }
                }
            }
            if mode == "overwrite" {
                crate::rt::state::atomic_write_text(&path, &content, None, false)?;
            } else {
                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(content.as_bytes())?;
            }
        }
        _ => {
            if mode == "append" {
                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(content.as_bytes())?;
            } else {
                fs::write(&path, content.as_bytes())?;
            }
        }
    }

    if let Some(capture) = &skill_capture {
        let after_text = if path.is_file() {
            fs::read_to_string(&path).ok()
        } else {
            None
        };
        record_skill_change(SkillChange {
            capture,
            anima_dir: &ctx.anima_dir,
            data_dir: &ctx.data_dir,
            after_text: after_text.as_deref(),
            after_exists: path.is_file(),
            actor: &ctx.anima,
            route: "write_memory_file",
            reason: &format!("mode={mode}"),
        })?;
    }
    let mut meta = Map::new();
    meta.insert("path".into(), Value::String(rel.clone()));
    meta.insert("mode".into(), Value::String(mode.clone()));
    log_activity(ctx, "memory_write", &format!("{rel} ({mode})"), "", meta)?;
    let hint = similarity_hint(&rel, was_existing, &mode, &ctx.anima_dir);
    let today = ctx
        .fixed_now
        .map(|dt| dt.date_naive())
        .unwrap_or_else(crate::rt::state::today_local);
    let mut result = format_write_result(&rel, &content, auto_frontmatter, &hint, today);
    if !redirect_note.is_empty() {
        result = format!("{result}\n\n{redirect_note}");
    }
    Ok(result)
}
