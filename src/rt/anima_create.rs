//! v1-compatible Anima factory and create templates.
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value};

use crate::rt::anima_templates::{
    TemplateFile, bootstrap_template, resolve_locale, role_asset, role_defaults, template_files,
};
use crate::rt::config::{config_path, load_config, resolve_local_llm_role_model};
use crate::rt::memory::permissions::{
    PermissionRuleSet, PermissionsConfig, ToolCreationPermission,
};
use crate::rt::prompt::build::parse_permissions_md;
use crate::rt::settings_store::{
    SettingsError, get_bootstrap_status, python_os_error, update_status, write_agents,
    write_identity, write_permissions, write_soul,
};

#[derive(Debug)]
pub enum CreateError {
    FileExists(String),
    Value(String),
    FileNotFound(String),
    Other(String),
}

impl CreateError {
    pub fn message(&self) -> &str {
        match self {
            Self::FileExists(s) | Self::Value(s) | Self::FileNotFound(s) | Self::Other(s) => s,
        }
    }
}

pub struct FactoryCtx<'a> {
    pub data_dir: &'a Path,
    pub locale: &'a str,
    pub process_role: &'a str,
}

impl<'a> FactoryCtx<'a> {
    pub fn from_data_dir(data_dir: &'a Path, process_role: &'a str) -> Self {
        let locale = config_locale(data_dir);
        let resolved = resolve_locale(&locale);
        Self {
            data_dir,
            locale: resolved,
            process_role,
        }
    }
}

pub fn config_locale(data_dir: &Path) -> String {
    match load_config(config_path(Some(data_dir))) {
        Ok(config) => {
            let raw = config.locale;
            if raw.trim().is_empty() {
                "ja".to_string()
            } else {
                raw
            }
        }
        Err(_) => "ja".to_string(),
    }
}

fn io_other(err: &std::io::Error, path: &Path) -> CreateError {
    CreateError::Other(python_os_error(err, path))
}

fn settings_other(err: SettingsError) -> CreateError {
    CreateError::Other(err.detail().to_string())
}

fn parse_json_object(text: &str, path: &str) -> Result<Map<String, Value>, CreateError> {
    let value: Value = serde_json::from_str(text).map_err(|e| CreateError::Value(e.to_string()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(CreateError::Value(format!(
            "Expected a JSON object in {path}"
        ))),
    }
}

fn anima_data_dir(anima_dir: &Path) -> PathBuf {
    anima_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn ensure_runtime_subdirs(anima_dir: &Path) -> Result<(), CreateError> {
    for sub in [
        "episodes",
        "knowledge",
        "procedures",
        "skills",
        "state",
        "shortterm",
        "shortterm/archive",
    ] {
        let path = anima_dir.join(sub);
        fs::create_dir_all(&path).map_err(|e| io_other(&e, &path))?;
    }
    Ok(())
}

fn init_state_files(anima_dir: &Path) -> Result<(), CreateError> {
    let state_dir = anima_dir.join("state");
    let current = state_dir.join("current_state.md");
    if !current.exists() {
        fs::write(&current, "status: idle\n").map_err(|e| io_other(&e, &current))?;
    }
    let pending = state_dir.join("pending.md");
    if !pending.exists() {
        fs::write(&pending, "").map_err(|e| io_other(&e, &pending))?;
    }
    Ok(())
}

fn template_text<'a>(files: &'a [TemplateFile], path: &str) -> Option<&'a str> {
    files.iter().find(|f| f.path == path).map(|f| f.content)
}

fn write_template_root_files(
    ctx: &FactoryCtx<'_>,
    files: &[TemplateFile],
    anima_dir: &Path,
    name: &str,
    replace_name: bool,
) -> Result<(), CreateError> {
    for (file, writer) in [("IDENTITY.md", 0u8), ("SOUL.md", 1u8), ("AGENTS.md", 2u8)] {
        let Some(content) = template_text(files, file) else {
            continue;
        };
        let content = if replace_name {
            content.replace("{name}", name)
        } else {
            content.to_string()
        };
        let result = match writer {
            0 => write_identity(anima_dir, &content, ctx.data_dir, ctx.process_role),
            1 => write_soul(anima_dir, &content, ctx.data_dir, ctx.process_role),
            _ => write_agents(anima_dir, &content, ctx.data_dir, ctx.process_role),
        };
        result.map_err(settings_other)?;
    }
    if let Some(raw) = template_text(files, "permissions.json") {
        let label = anima_dir.join("permissions.json").display().to_string();
        let map = parse_json_object(raw, &label)?;
        write_permissions(anima_dir, &map, ctx.data_dir, ctx.process_role)
            .map_err(settings_other)?;
    }
    if let Some(raw) = template_text(files, "status.json") {
        let label = anima_dir.join("status.json").display().to_string();
        let status = parse_json_object(raw, &label)?;
        update_status(anima_dir, ctx.data_dir, ctx.process_role, |current| {
            for (key, value) in status {
                current.insert(key, value);
            }
        })
        .map_err(settings_other)?;
    }
    Ok(())
}

const ROOT_OWNED_TEMPLATE_FILES: &[&str] = &[
    "IDENTITY.md",
    "SOUL.md",
    "AGENTS.md",
    "permissions.json",
    "status.json",
];

fn copy_template_tree(
    ctx: &FactoryCtx<'_>,
    files: &[TemplateFile],
    anima_dir: &Path,
    name: &str,
    replace_name: bool,
) -> Result<(), CreateError> {
    if !anima_dir.exists() {
        fs::create_dir_all(anima_dir).map_err(|e| io_other(&e, anima_dir))?;
    }
    for file in files {
        if !file.path.contains('/') && ROOT_OWNED_TEMPLATE_FILES.contains(&file.path) {
            continue;
        }
        let target = anima_dir.join(file.path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| io_other(&e, parent))?;
        }
        fs::write(&target, file.content).map_err(|e| io_other(&e, &target))?;
    }
    write_template_root_files(ctx, files, anima_dir, name, replace_name)
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), CreateError> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| io_other(&e, dir))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io_other(&e, dir))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_markdown_files(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            out.push(path);
        }
    }
    Ok(())
}

fn place_bootstrap(ctx: &FactoryCtx<'_>, anima_dir: &Path) -> Result<(), CreateError> {
    let identity_path = anima_dir.join("IDENTITY.md");
    let should = if !identity_path.exists() {
        true
    } else {
        let content =
            fs::read_to_string(&identity_path).map_err(|e| io_other(&e, &identity_path))?;
        content.trim().is_empty()
            || content.contains("未定義")
            || content.to_lowercase().contains("undefined")
            || anima_dir.join("character_sheet.md").exists()
    };
    if should {
        let template = bootstrap_template(ctx.locale);
        let data_dir = anima_data_dir(anima_dir).display().to_string();
        let rendered = template.replace("{data_dir}", &data_dir);
        let path = anima_dir.join("BOOTSTRAP.md");
        fs::write(&path, rendered).map_err(|e| io_other(&e, &path))?;
    }
    let status = get_bootstrap_status(anima_dir);
    let payload: Map<String, Value> = status
        .into_iter()
        .filter(|(key, _)| !key.starts_with("needs_"))
        .collect();
    let _ = crate::api::write_bootstrap_state(anima_dir, Value::Object(payload));
    Ok(())
}

fn ensure_status_json(ctx: &FactoryCtx<'_>, anima_dir: &Path) -> Result<(), CreateError> {
    if !anima_dir.join("status.json").exists() {
        update_status(anima_dir, ctx.data_dir, ctx.process_role, |status| {
            status
                .entry("enabled".to_string())
                .or_insert(Value::Bool(true));
        })
        .map_err(settings_other)?;
    }
    Ok(())
}

pub fn create_from_template(
    ctx: &FactoryCtx<'_>,
    animas_dir: &Path,
    template_name: &str,
    anima_name: Option<&str>,
) -> Result<PathBuf, CreateError> {
    let Some(files) = template_files(ctx.locale, template_name) else {
        return Err(CreateError::FileNotFound(format!(
            "Template not found: {template_name}"
        )));
    };
    let name = anima_name
        .filter(|s| !s.is_empty())
        .unwrap_or(template_name);
    let anima_dir = animas_dir.join(name);
    if anima_dir.exists() {
        return Err(CreateError::FileExists(format!(
            "Anima already exists: {name}"
        )));
    }
    let result = (|| {
        copy_template_tree(ctx, files, &anima_dir, name, false)?;
        ensure_runtime_subdirs(&anima_dir)?;
        init_state_files(&anima_dir)?;
        place_bootstrap(ctx, &anima_dir)?;
        ensure_status_json(ctx, &anima_dir)?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(anima_dir),
        Err(error) => {
            let _ = fs::remove_dir_all(&anima_dir);
            Err(error)
        }
    }
}

pub fn create_blank(
    ctx: &FactoryCtx<'_>,
    animas_dir: &Path,
    name: &str,
) -> Result<PathBuf, CreateError> {
    let anima_dir = animas_dir.join(name);
    if anima_dir.exists() {
        return Err(CreateError::FileExists(format!(
            "Anima already exists: {name}"
        )));
    }
    let result = (|| {
        if let Some(files) = template_files(ctx.locale, "_blank") {
            copy_template_tree(ctx, files, &anima_dir, name, true)?;
            let mut markdown = Vec::new();
            collect_markdown_files(&anima_dir, &mut markdown)?;
            for path in markdown {
                let content = fs::read_to_string(&path).map_err(|e| io_other(&e, &path))?;
                if !content.contains("{name}") {
                    continue;
                }
                let replaced = content.replace("{name}", name);
                let is_root_owned = path.parent() == Some(anima_dir.as_path())
                    && matches!(
                        path.file_name().and_then(|s| s.to_str()),
                        Some("IDENTITY.md" | "SOUL.md" | "AGENTS.md")
                    );
                if is_root_owned {
                    let result = match path.file_name().and_then(|s| s.to_str()) {
                        Some("IDENTITY.md") => {
                            write_identity(&anima_dir, &replaced, ctx.data_dir, ctx.process_role)
                        }
                        Some("SOUL.md") => {
                            write_soul(&anima_dir, &replaced, ctx.data_dir, ctx.process_role)
                        }
                        _ => write_agents(&anima_dir, &replaced, ctx.data_dir, ctx.process_role),
                    };
                    result.map_err(settings_other)?;
                } else {
                    fs::write(&path, replaced).map_err(|e| io_other(&e, &path))?;
                }
            }
        } else {
            fs::create_dir_all(&anima_dir).map_err(|e| io_other(&e, &anima_dir))?;
        }
        ensure_runtime_subdirs(&anima_dir)?;
        init_state_files(&anima_dir)?;
        place_bootstrap(ctx, &anima_dir)?;
        ensure_status_json(ctx, &anima_dir)?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(anima_dir),
        Err(error) => {
            let _ = fs::remove_dir_all(&anima_dir);
            Err(error)
        }
    }
}

const VALID_ROLES: &[&str] = &[
    "engineer",
    "researcher",
    "manager",
    "writer",
    "ops",
    "general",
];

fn role_defaults_path(role: &str) -> String {
    format!("templates/_shared/roles/{role}/defaults.json")
}

fn apply_role_defaults(
    ctx: &FactoryCtx<'_>,
    anima_dir: &Path,
    role: &str,
) -> Result<(), CreateError> {
    let effective = if VALID_ROLES.contains(&role) {
        role
    } else {
        "general"
    };
    if let Some(raw) = role_asset(ctx.locale, effective, "permissions.json") {
        let label = format!(
            "templates/{}/roles/{effective}/permissions.json",
            ctx.locale
        );
        let map = parse_json_object(raw, &label)?;
        write_permissions(anima_dir, &map, ctx.data_dir, ctx.process_role)
            .map_err(settings_other)?;
    }
    if let Some(content) = role_asset(ctx.locale, effective, "specialty_prompt.md") {
        let path = anima_dir.join("specialty_prompt.md");
        fs::write(&path, content).map_err(|e| io_other(&e, &path))?;
    }
    Ok(())
}

fn apply_defaults_from_sheet(
    ctx: &FactoryCtx<'_>,
    data_dir: &Path,
    anima_dir: &Path,
    md: &str,
) -> Result<(), CreateError> {
    let sheet_locale = detect_sheet_locale(md);
    let headings = headings_for(sheet_locale);
    let name = anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let basic_info = extract_section_content(md, headings[0]);
    let personality = extract_section_content(md, headings[1]);
    if basic_info.is_some() || personality.is_some() {
        let mut identity = format!(
            "# Identity: {name}\n\n## {}\n\n{}\n",
            headings[0],
            basic_info.unwrap_or_default()
        );
        let personality_text = personality.as_deref().unwrap_or("");
        let mut soul = format!("# Soul: {name}\n\n{personality_text}\n");
        if let Some(personality_text) = &personality
            && !personality_text.is_empty()
        {
            let legacy = format!("# Identity: {name}\n\n{personality_text}\n");
            let (personality_identity, split_soul) = split_legacy_identity(&legacy);
            let profile = if let Some((_, rest)) = personality_identity.split_once('\n') {
                rest.trim()
            } else {
                ""
            };
            if !profile.is_empty() {
                identity.push('\n');
                identity.push_str(profile);
                identity.push('\n');
            }
            soul = split_soul;
        }
        write_identity(anima_dir, &identity, ctx.data_dir, ctx.process_role)
            .map_err(settings_other)?;
        write_soul(anima_dir, &soul, ctx.data_dir, ctx.process_role).map_err(settings_other)?;
    }
    let role_guidelines = extract_section_content(md, headings[2]);
    if let Some(content) = role_guidelines
        && !content.is_empty()
    {
        write_agents(
            anima_dir,
            &format!("{content}\n"),
            ctx.data_dir,
            ctx.process_role,
        )
        .map_err(settings_other)?;
    }
    if let Some(permissions) = extract_section_content(md, headings[3])
        && !permissions.is_empty()
    {
        let home = data_dir.display().to_string();
        let expanded = permissions
            .replace("{name}", &name)
            .replace("{animaworks_home}", &home);
        let md_path = anima_dir.join("permissions.md");
        fs::write(&md_path, format!("{expanded}\n")).map_err(|e| io_other(&e, &md_path))?;
        let parsed = parse_permissions_md(&expanded);
        let config = PermissionsConfig {
            version: 1,
            file_roots: parsed.file_roots,
            file_roots_readonly: parsed.file_roots_readonly,
            file_roots_denied: parsed.file_roots_denied,
            commands: PermissionRuleSet {
                allow_all: parsed.commands_allow_all,
                allow: parsed.commands_allow,
                deny: parsed.commands_deny,
            },
            external_tools: PermissionRuleSet {
                allow_all: parsed.external_allow_all,
                allow: parsed.external_allow,
                deny: parsed.external_deny,
            },
            tool_creation: ToolCreationPermission {
                personal: parsed.tool_personal,
                shared: parsed.tool_shared,
            },
        };
        let dump = config.model_dump();
        let map = dump.as_object().cloned().unwrap_or_default();
        write_permissions(anima_dir, &map, ctx.data_dir, ctx.process_role)
            .map_err(settings_other)?;
        if md_path.exists() {
            let backup = anima_dir.join("permissions.md.bak");
            let _ = fs::rename(&md_path, &backup);
        }
    }
    Ok(())
}

fn create_status_json(
    ctx: &FactoryCtx<'_>,
    data_dir: &Path,
    anima_dir: &Path,
    info: &Map<String, Value>,
    supervisor_override: Option<&str>,
    role: &str,
) -> Result<(), CreateError> {
    let defaults: Map<String, Value> = role_defaults(role)
        .map(|raw| parse_json_object(raw, &role_defaults_path(role)).unwrap_or_default())
        .unwrap_or_default();
    let raw_supervisor = supervisor_override
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            info.get("supervisor")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let supervisor = if is_none_value(&raw_supervisor) {
        ""
    } else {
        raw_supervisor.as_str()
    };
    let mut status = Map::new();
    status.insert("supervisor".into(), Value::String(supervisor.to_string()));
    status.insert("role".into(), Value::String(role.to_string()));
    status.insert("enabled".into(), Value::Bool(true));
    if let Some(explicit) = info.get("exec_mode").and_then(Value::as_str)
        && !explicit.is_empty()
    {
        let lowered = explicit.trim().to_lowercase();
        if !matches!(
            lowered.as_str(),
            "autonomous" | "assisted" | "autonomous / assisted" | "{autonomous / assisted}"
        ) {
            status.insert("execution_mode".into(), Value::String(explicit.to_string()));
        }
    }
    for key in [
        "model",
        "background_model",
        "context_threshold",
        "context_absolute_ceiling",
        "task_compaction_tokens",
        "task_compaction_max",
        "max_session_age_hours",
        "conversation_history_threshold",
    ] {
        if let Some(value) = defaults.get(key) {
            status.insert(key.to_string(), value.clone());
        }
    }
    let config =
        load_config(config_path(Some(data_dir))).map_err(|e| CreateError::Other(e.to_string()))?;
    if config.anima_defaults.credential == "ollama" {
        status.insert(
            "model".into(),
            Value::String(resolve_local_llm_role_model(&config, role)),
        );
        status.insert("credential".into(), Value::String("ollama".into()));
    }
    if let Some(model) = info.get("model").and_then(Value::as_str)
        && !model.is_empty()
    {
        status.insert("model".into(), Value::String(model.to_string()));
    }
    if let Some(credential) = info.get("credential").and_then(Value::as_str)
        && !credential.is_empty()
    {
        status.insert("credential".into(), Value::String(credential.to_string()));
    }
    let speciality = info
        .get("speciality")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| info.get("役職/専門").and_then(Value::as_str))
        .unwrap_or("");
    if !speciality.is_empty() && !is_none_value(speciality) {
        status.insert("speciality".into(), Value::String(speciality.to_string()));
    }
    update_status(anima_dir, ctx.data_dir, ctx.process_role, |current| {
        for (key, value) in status {
            current.insert(key, value);
        }
    })
    .map_err(settings_other)?;
    Ok(())
}

pub fn create_from_md(
    ctx: &FactoryCtx<'_>,
    animas_dir: &Path,
    md_path: Option<&Path>,
    name: Option<&str>,
    content: Option<&str>,
    supervisor: Option<&str>,
    role: Option<&str>,
) -> Result<PathBuf, CreateError> {
    let raw_content = if let Some(content) = content {
        content.to_string()
    } else if let Some(path) = md_path {
        if !path.exists() {
            return Err(CreateError::FileNotFound(format!(
                "MD file not found: {}",
                path.display()
            )));
        }
        fs::read_to_string(path).map_err(|e| io_other(&e, path))?
    } else {
        return Err(CreateError::Value(
            "Either md_path or content must be provided".to_string(),
        ));
    };
    let normalized = normalize_sheet_headings(&raw_content);
    validate_character_sheet(&normalized)?;
    let info = parse_character_sheet_info(&normalized);
    let extracted = if name.is_none_or(str::is_empty) {
        extract_name_from_md(&normalized)
    } else {
        None
    };
    let anima_name = name
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(extracted)
        .ok_or_else(|| {
            CreateError::Value(
                "Could not extract anima name from MD file. Add a '# Character: name' heading or specify --name."
                    .to_string(),
            )
        })?;
    let anima_dir = create_blank(ctx, animas_dir, &anima_name)?;
    let resolved_role = role.filter(|s| !s.is_empty()).unwrap_or("general");
    let data_dir = anima_data_dir(&anima_dir);
    let result = (|| {
        let sheet_path = anima_dir.join("character_sheet.md");
        fs::write(&sheet_path, &normalized).map_err(|e| io_other(&e, &sheet_path))?;
        apply_defaults_from_sheet(ctx, &data_dir, &anima_dir, &normalized)?;
        apply_role_defaults(ctx, &anima_dir, resolved_role)?;
        create_status_json(ctx, &data_dir, &anima_dir, &info, supervisor, resolved_role)?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(anima_dir),
        Err(error) => {
            let _ = fs::remove_dir_all(&anima_dir);
            Err(error)
        }
    }
}

fn headings_for(locale: &str) -> [&'static str; 4] {
    match locale {
        "en" => [
            "Basic Information",
            "Personality",
            "Role & Guidelines",
            "Permissions",
        ],
        "ko" => ["기본 정보", "성격", "역할·행동 방침", "권한"],
        "zh" => ["基本信息", "性格", "角色与行动方针", "权限"],
        _ => ["基本情報", "人格", "役割・行動方針", "権限"],
    }
}

fn normalize_sheet_headings(text: &str) -> String {
    let mut out = text.to_string();
    for (alias, canonical) in [
        ("基本プロフィール", "基本情報"),
        ("性格・キャラクター", "人格"),
        ("性格", "人格"),
    ] {
        let pattern = format!(r"(?m)^(##\s+){alias}");
        let re = Regex::new(&pattern).expect("valid heading alias regex");
        out = re
            .replace_all(&out, |caps: &regex::Captures| {
                format!("{}{canonical}", &caps[1])
            })
            .into_owned();
    }
    out
}

fn detect_sheet_locale(text: &str) -> &'static str {
    if Regex::new(r"(?m)^##\s+基本情報").unwrap().is_match(text) {
        "ja"
    } else if Regex::new(r"(?m)^##\s+Basic Information")
        .unwrap()
        .is_match(text)
    {
        "en"
    } else {
        "ja"
    }
}

fn has_heading(text: &str, heading: &str) -> bool {
    let pattern = format!(r"(?m)^##\s+{}", regex::escape(heading));
    Regex::new(&pattern).unwrap().is_match(text)
}

fn validate_character_sheet(text: &str) -> Result<(), CreateError> {
    let normalized = normalize_sheet_headings(text);
    let locale = detect_sheet_locale(&normalized);
    let headings = headings_for(locale);
    let mut missing = Vec::new();
    if !has_heading(&normalized, headings[0]) {
        missing.push(headings[0].to_string());
    }
    if !has_heading(&normalized, headings[1]) && !normalized.contains("→ SOUL.md") {
        missing.push(format!("{} (or '→ SOUL.md')", headings[1]));
    }
    if !has_heading(&normalized, headings[2]) && !normalized.contains("→ AGENTS.md") {
        missing.push(format!("{} (or '→ AGENTS.md')", headings[2]));
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(CreateError::Value(format!(
        "Character sheet is missing required sections: {}. Expected headings: ## {}, ## {}, ## {}",
        missing.join(", "),
        headings[0],
        headings[1],
        headings[2]
    )))
}

fn extract_section_content(text: &str, heading: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for line in text.split_inclusive('\n') {
        let end = start + line.len();
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        lines.push((start, end, content));
        start = end;
    }
    if start < text.len() {
        lines.push((start, text.len(), &text[start..]));
    }
    let mut found: Option<usize> = None;
    for (_offset, end, line) in &lines {
        let Some(rest) = line.strip_prefix("##") else {
            continue;
        };
        let mut chars = rest.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if !first.is_whitespace() {
            continue;
        }
        let after_space = rest.trim_start();
        let Some(after_heading) = after_space.strip_prefix(heading) else {
            continue;
        };
        // Python pattern `^##\s+HEADING\s*\n` requires the heading line to end
        // after the heading (whitespace only) or continue with blank lines.
        if after_heading.chars().all(char::is_whitespace) {
            found = Some(*end);
            break;
        }
    }
    let body_start = found?;
    let body_end = lines
        .iter()
        .find(|(offset, _, line)| *offset >= body_start && is_section_start(line))
        .map(|(offset, _, _)| *offset)
        .unwrap_or(text.len());
    let body = &text[body_start..body_end];
    let body = body.trim();
    if body.is_empty() || body.starts_with('→') {
        None
    } else {
        Some(body.to_string())
    }
}

fn is_section_start(line: &str) -> bool {
    if !line.starts_with("##") {
        return false;
    }
    match line[2..].chars().next() {
        None => true,
        Some(c) => c.is_whitespace(),
    }
}

fn sheet_skip_values() -> Vec<&'static str> {
    vec![
        "項目", "設定", "---", "------", "Field", "Value", "Item", "Setting",
    ]
}

fn field_labels(locale: &str) -> Vec<(&'static str, &'static str)> {
    if locale == "en" {
        vec![
            ("Name", "name"),
            ("Supervisor", "supervisor"),
            ("Model", "model"),
            ("Execution Mode", "exec_mode"),
            ("credential", "credential"),
            ("Role/Specialty", "speciality"),
        ]
    } else {
        vec![
            ("英名", "name"),
            ("上司", "supervisor"),
            ("モデル", "model"),
            ("実行モード", "exec_mode"),
            ("credential", "credential"),
            ("役職/専門", "speciality"),
        ]
    }
}

fn parse_character_sheet_info(text: &str) -> Map<String, Value> {
    let locale = detect_sheet_locale(text);
    let headings = headings_for(locale);
    let skip = sheet_skip_values();
    let labels = field_labels(locale);
    let table_re = Regex::new(r"^\|\s*(.+?)\s*\|\s*(.+?)\s*\|").unwrap();
    let basic_re = Regex::new(&format!(r"^##\s+{}", regex::escape(headings[0]))).unwrap();
    let mut info = Map::new();
    let mut in_section = false;
    for line in text.lines() {
        if basic_re.is_match(line) {
            in_section = true;
            continue;
        }
        if in_section && line.starts_with("## ") {
            break;
        }
        if !in_section {
            continue;
        }
        let Some(caps) = table_re.captures(line) else {
            continue;
        };
        let key = caps[1].trim();
        let value = caps[2].trim();
        if skip.contains(&key) || skip.contains(&value) {
            continue;
        }
        if key.chars().all(|c| c == '-' || c == ' ') || value.chars().all(|c| c == '-' || c == ' ')
        {
            continue;
        }
        let mapped = labels
            .iter()
            .find(|(label, _)| *label == key)
            .map(|(_, key)| *key)
            .unwrap_or(key);
        info.insert(mapped.to_string(), Value::String(value.to_string()));
    }
    info
}

fn extract_name_from_md(text: &str) -> Option<String> {
    for field in ["英名", "Name"] {
        let table = format!(r"\|\s*{}\s*\|\s*(\w+)\s*\|", regex::escape(field));
        if let Ok(re) = Regex::new(&table)
            && let Some(caps) = re.captures(text)
        {
            return Some(caps[1].to_lowercase());
        }
        let fallback = format!(r"{}\s+(\w+)", regex::escape(field));
        if let Ok(re) = Regex::new(&fallback)
            && let Some(caps) = re.captures(text)
        {
            return Some(caps[1].to_lowercase());
        }
    }
    let heading = Regex::new(r"(?m)^#\s+(?:Character:\s*)?([a-zA-Z]\w*)").unwrap();
    heading.captures(text).map(|caps| caps[1].to_lowercase())
}

fn is_none_value(value: &str) -> bool {
    matches!(
        value,
        "なし" | "(なし)" | "（なし）" | "None" | "(None)" | "-" | "---" | ""
    )
}

fn title_name(title_line: &str) -> String {
    let trimmed = title_line.trim_start();
    let text = trimmed.get(2..).unwrap_or("").trim();
    if let Some((_, rest)) = text.split_once(':') {
        return rest.trim().to_string();
    }
    if text.to_lowercase().starts_with("identity") {
        return text.get(8..).unwrap_or("").trim().to_string();
    }
    String::new()
}

fn soul_title(title_line: &str) -> String {
    let newline = if title_line.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let name = title_name(title_line);
    if name.is_empty() {
        format!("# Soul{newline}")
    } else {
        format!("# Soul: {name}{newline}")
    }
}

fn is_identity_section(heading: &str) -> bool {
    let lower = heading.to_lowercase();
    [
        "基本プロフィール",
        "プロフィール",
        "外見",
        "イメージカラー",
        "AIモデル情報",
        "Profile",
        "Basic Profile",
        "Appearance",
        "Image Color",
        "AI Model",
        "기본 프로필",
        "프로필",
        "외모",
        "이미지 컬러",
        "AI 모델 정보",
    ]
    .iter()
    .any(|keyword| lower.contains(&keyword.to_lowercase()))
}

pub fn split_legacy_identity(text: &str) -> (String, String) {
    if text.is_empty() {
        return (String::new(), String::new());
    }
    let lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
    let title_index = lines
        .iter()
        .position(|line| line.trim_start().starts_with("# "));
    if let Some(index) = title_index
        && index > 0
    {
        let header = lines[..index].concat();
        if !header.trim().is_empty() {
            let (identity, soul) = split_legacy_identity(&lines[index..].concat());
            return (format!("{header}{identity}"), soul);
        }
    }
    let title_line = title_index.map(|i| lines[i].as_str()).unwrap_or("");
    let body_start = title_index.map(|i| i + 1).unwrap_or(0);
    let mut h2_indices = Vec::new();
    let mut in_fence = false;
    for (index, line) in lines.iter().enumerate() {
        let stripped = line.trim_start();
        if stripped.starts_with("```") || stripped.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && stripped.starts_with("## ") {
            h2_indices.push(index);
        }
    }
    if h2_indices.is_empty() {
        if title_index.is_none() {
            return (String::new(), text.to_string());
        }
        let identity = title_line.to_string();
        let soul_body = lines[body_start..].concat();
        let mut prefix = soul_title(title_line);
        if !soul_body.is_empty() && !soul_body.starts_with('\n') && !soul_body.starts_with("\r\n") {
            prefix.push('\n');
        }
        return (identity, format!("{prefix}{soul_body}"));
    }
    let first_heading = h2_indices[0];
    let preamble = lines[body_start..first_heading].to_vec();
    let preamble_is_blank = preamble.iter().all(|line| line.trim().is_empty());
    let newline = if title_line.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut identity_sections = Vec::new();
    let mut soul_sections = Vec::new();
    for (pos, start) in h2_indices.iter().enumerate() {
        let end = h2_indices.get(pos + 1).copied().unwrap_or(lines.len());
        let heading_line = lines[*start].trim_start();
        let heading = heading_line.get(3..).unwrap_or("").trim();
        let chunk = lines[*start..end].concat();
        if is_identity_section(heading) {
            identity_sections.push(chunk);
        } else {
            soul_sections.push(chunk);
        }
    }
    let mut identity_parts: Vec<String> = Vec::new();
    if !title_line.is_empty() {
        identity_parts.push(title_line.to_string());
    }
    if !title_line.is_empty() && preamble_is_blank {
        if !preamble.is_empty() {
            identity_parts.extend(preamble.iter().cloned());
        } else if !identity_sections.is_empty() {
            identity_parts.push(newline.to_string());
        }
    } else if !title_line.is_empty() && !identity_sections.is_empty() {
        identity_parts.push(newline.to_string());
    }
    identity_parts.extend(identity_sections.iter().cloned());
    let mut identity = identity_parts.concat();
    if title_line.is_empty() && identity_sections.is_empty() {
        identity.clear();
    }
    let mut soul_parts: Vec<String> = Vec::new();
    if !title_line.is_empty() {
        soul_parts.push(soul_title(title_line));
    }
    if !preamble.is_empty() && !preamble_is_blank {
        if !title_line.is_empty()
            && !preamble[0].is_empty()
            && !preamble[0].starts_with('\n')
            && !preamble[0].starts_with("\r\n")
        {
            soul_parts.push(newline.to_string());
        }
        soul_parts.extend(preamble.iter().cloned());
    } else if !title_line.is_empty() && !soul_sections.is_empty() {
        soul_parts.push(newline.to_string());
    }
    soul_parts.extend(soul_sections.iter().cloned());
    (identity, soul_parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_legacy_identity_splits_profile_and_personality() {
        let text = "# Identity: alice\n\n## 基本プロフィール\n\nname: alice\n\n## 人格\n\nkind\n";
        let (identity, soul) = split_legacy_identity(text);
        assert!(identity.contains("name: alice"));
        assert!(!identity.contains("kind"));
        assert!(soul.starts_with("# Soul: alice\n"));
        assert!(soul.contains("kind"));
    }
}
