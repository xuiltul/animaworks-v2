//! v1 admin MCP tools: `create_anima` and `grant_workspace_access`.
use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::board::util::py_truthy;
use crate::rt::comms::interactive::{
    ServerConfig, ServerResponse, post_server_json, response_json,
};
use crate::rt::config::{Config, config_path, load_config, update_config_at};
use crate::rt::mcp::ctx::{Handler, ToolCtx};
use crate::rt::memory::paths::resolve_path;
use crate::rt::memory::permissions::{effective_write_roots_for_anima, load_permissions};
use crate::rt::state::{UpdateJsonOptions, serialize_json, update_json};
use crate::rt::triggers::trust::ORIGIN_HUMAN;

const INTERNAL_AUTH_HEADER: &str = "X-AnimaWorks-Internal-Auth";
const HUMANS: &[&str] = &["chat", "manual", "greet:user"];

pub fn tools() -> Vec<(&'static str, Handler)> {
    vec![
        ("create_anima", handle_create_anima),
        ("grant_workspace_access", handle_grant_workspace_access),
    ]
}

fn error_result(
    error_type: &str,
    message: &str,
    context: Option<Value>,
    suggestion: &str,
) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if let Some(ctx) = context
        && py_truthy(&ctx)
    {
        map.insert("context".into(), ctx);
    }
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json(&Value::Object(map), None, false)
}

fn py_repr_value(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{s}'"),
        other => py_str_value(other),
    }
}

fn py_str_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr_value).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        py_repr_value(&Value::String(k.clone())),
                        py_repr_value(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn arg_str_or_default(args: &Value, key: &str, default: &str) -> String {
    match args.get(key) {
        Some(value) => py_str_value(value),
        None => default.to_string(),
    }
}

fn response_detail(response: &ServerResponse) -> String {
    let payload = match response_json(response) {
        Some(value) => value,
        None => {
            if !response.body.is_empty() {
                return response.body.clone();
            }
            return format!("HTTP {}", response.status);
        }
    };
    let detail = match &payload {
        Value::Object(map) => map
            .get("detail")
            .or_else(|| map.get("error"))
            .cloned()
            .unwrap_or_else(|| payload.clone()),
        _ => payload.clone(),
    };
    py_str_value(&detail)
}

fn expand_tilde(raw: &str) -> PathBuf {
    expand_home(raw, std::env::var_os("HOME").map(PathBuf::from).as_deref())
}

/// `Path(raw).expanduser()` with an explicit HOME (the server passes its env copy).
pub(crate) fn expand_home(raw: &str, home: Option<&Path>) -> PathBuf {
    if (raw == "~" || raw.starts_with("~/"))
        && let Some(home) = home
    {
        let rest = raw.strip_prefix('~').unwrap_or("");
        let mut path = home.to_path_buf();
        if !rest.is_empty() {
            path.push(rest.trim_start_matches('/'));
        }
        return path;
    }
    PathBuf::from(raw)
}

fn python_is_path_relative_to(path: &Path, base: &Path) -> bool {
    path == base || path.starts_with(base)
}

fn workspace_hash(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    let mut out = String::with_capacity(8);
    for byte in digest.iter().take(4) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn qualified_alias(alias: &str, path: &str) -> String {
    format!("{alias}#{}", workspace_hash(path))
}

fn resolve_anima_name(config: &Config, raw: &str) -> String {
    let stripped = raw.trim();
    let lower = stripped.to_lowercase();
    if config.animas.contains_key(&lower) {
        return lower;
    }
    for (canonical, cfg) in &config.animas {
        for alias in &cfg.aliases {
            let trimmed = alias.trim();
            if trimmed.to_lowercase() == lower || trimmed == stripped {
                return canonical.clone();
            }
        }
    }
    lower
}

fn is_descendant(config: &Config, caller: &str, target: &str) -> bool {
    let mut current = target.to_string();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    while !current.is_empty() && !seen.contains(&current) {
        seen.insert(current.clone());
        let Some(cfg) = config.animas.get(&current) else {
            return false;
        };
        let Some(supervisor) = cfg.supervisor.as_deref() else {
            return false;
        };
        if supervisor == caller {
            return true;
        }
        if supervisor.is_empty() {
            return false;
        }
        current = supervisor.to_string();
    }
    false
}

fn make_default_value(args: &Value) -> bool {
    match args.get("make_default") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => !matches!(
            value.trim().to_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Some(value) => py_truthy(value),
    }
}

pub(crate) fn validate_alias(alias: &str) -> bool {
    let bytes = alias.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b'-'))
}

fn has_human_origin(ctx: &ToolCtx) -> bool {
    if ctx.session_origin == ORIGIN_HUMAN {
        return true;
    }
    if ctx
        .session_origin_chain
        .iter()
        .any(|origin| origin == ORIGIN_HUMAN)
    {
        return true;
    }
    let trigger = ctx.trigger.trim();
    trigger.starts_with("message:") || HUMANS.contains(&trigger)
}

fn process_role(ctx: &ToolCtx) -> String {
    match ctx.env.get("ANIMAWORKS_PROCESS_ROLE") {
        Some(role)
            if matches!(
                role.as_str(),
                "root" | "anima" | "task_runner" | "cli" | "mcp"
            ) =>
        {
            role.clone()
        }
        _ => "cli".to_string(),
    }
}

fn settings_server_running(data_dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(data_dir.join("server.pid")) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<i32>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid, 0) };
    if result == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Why a workspace path cannot be granted. v1's MCP tool and its internal grant route check
/// the same things in the same order and word their own messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspacePathViolation {
    NotDirectory,
    FilesystemRoot,
    HomeRoot,
    ProtectedSystem,
    AnimaHome,
}

pub(crate) fn workspace_path_violation(
    workspace_path: &Path,
    home: Option<&Path>,
    animas_dir: &Path,
) -> Option<WorkspacePathViolation> {
    if !workspace_path.is_dir() {
        return Some(WorkspacePathViolation::NotDirectory);
    }
    if workspace_path == Path::new("/") {
        return Some(WorkspacePathViolation::FilesystemRoot);
    }
    if let Some(home) = home
        && workspace_path == resolve_path(home)
    {
        return Some(WorkspacePathViolation::HomeRoot);
    }
    for raw in ["/etc", "/proc", "/dev", "/sys", "/run", "/boot", "/root"] {
        let root = resolve_path(Path::new(raw));
        if workspace_path == root || workspace_path.starts_with(&root) {
            return Some(WorkspacePathViolation::ProtectedSystem);
        }
    }
    let animas_resolved = resolve_path(animas_dir);
    if workspace_path == animas_resolved || workspace_path.starts_with(&animas_resolved) {
        return Some(WorkspacePathViolation::AnimaHome);
    }
    None
}

fn path_error(ctx: &ToolCtx, workspace_path: &Path) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let violation = workspace_path_violation(
        workspace_path,
        home.as_deref(),
        &ctx.data_dir.join("animas"),
    )?;
    Some(match violation {
        WorkspacePathViolation::NotDirectory => error_result(
            "InvalidArguments",
            &format!(
                "Workspace path is not an existing directory: {}",
                workspace_path.display()
            ),
            None,
            "",
        ),
        WorkspacePathViolation::FilesystemRoot => error_result(
            "PermissionDenied",
            "grant_workspace_access cannot grant filesystem root access",
            None,
            "",
        ),
        WorkspacePathViolation::HomeRoot => error_result(
            "PermissionDenied",
            "grant_workspace_access cannot grant the home directory root",
            None,
            "",
        ),
        WorkspacePathViolation::ProtectedSystem => error_result(
            "PermissionDenied",
            &format!(
                "grant_workspace_access cannot grant protected system directory: {}",
                workspace_path.display()
            ),
            None,
            "",
        ),
        WorkspacePathViolation::AnimaHome => error_result(
            "PermissionDenied",
            "grant_workspace_access cannot grant Anima home directories as workspaces.",
            None,
            "",
        ),
    })
}

pub fn handle_create_anima(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let content_raw = args.get("character_sheet_content");
    let sheet_path_raw = args.get("character_sheet_path");
    let name = args.get("name");
    let supervisor = args.get("supervisor");
    let md_path: Option<PathBuf>;
    let content: Option<String>;

    if content_raw.is_some_and(py_truthy) {
        md_path = None;
        content = Some(py_str_value(content_raw.unwrap()));
    } else if sheet_path_raw.is_some_and(py_truthy) {
        let raw = py_str_value(sheet_path_raw.unwrap());
        let expanded = expand_tilde(&raw);
        if !expanded.is_absolute() {
            let anima_dir = ctx.anima_dir.clone();
            let resolved = resolve_path(&anima_dir.join(&expanded));
            let anima_resolved = resolve_path(&anima_dir);
            if !python_is_path_relative_to(&resolved, &anima_resolved) {
                return Ok(error_result(
                    "PermissionDenied",
                    "character_sheet_path must be within anima directory.",
                    None,
                    "",
                ));
            }
            md_path = Some(resolved);
        } else {
            md_path = Some(resolve_path(&expanded));
        }
        let md = md_path.as_ref().unwrap();
        if !md.exists() {
            return Ok(error_result(
                "FileNotFound",
                &format!("Character sheet not found: {}", md.display()),
                None,
                "Use character_sheet_content to pass content directly, or ensure the file exists",
            ));
        }
        content = match fs::read_to_string(md) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                return Err(anyhow!("{err}"));
            }
            Err(_) => None,
        };
    } else {
        return Ok(error_result(
            "MissingParameter",
            "Either character_sheet_content or character_sheet_path is required",
            None,
            "",
        ));
    }

    let mut payload = Map::new();
    payload.insert(
        "calling_anima".to_string(),
        Value::String(ctx.anima.clone()),
    );
    if let Some(text) = content {
        payload.insert("character_sheet_content".to_string(), Value::String(text));
    } else if let Some(path) = &md_path {
        payload.insert(
            "character_sheet_path".to_string(),
            Value::String(path.to_string_lossy().to_string()),
        );
    }
    if let Some(value) = name
        && py_truthy(value)
    {
        payload.insert("name".to_string(), value.clone());
    }
    if let Some(value) = supervisor
        && py_truthy(value)
    {
        payload.insert("supervisor".to_string(), value.clone());
    }

    let server = ServerConfig::from_ctx(&ctx.data_dir, &ctx.env);
    let response = match post_server_json(
        &server,
        "/api/internal/anima/create",
        &Value::Object(payload),
        60.0,
    ) {
        Ok(response) => response,
        Err(err) => {
            return Ok(error_result(
                "PermissionDenied",
                &format!("Cannot create anima: root API unreachable ({err})"),
                None,
                "",
            ));
        }
    };
    let detail = response_detail(&response);
    if response.status == 409 {
        return Ok(error_result(
            "AnimaExists",
            &detail,
            None,
            "Choose a different name",
        ));
    }
    if response.status == 422 {
        return Ok(error_result("InvalidCharacterSheet", &detail, None, ""));
    }
    if response.status >= 400 {
        return Ok(error_result(
            "PermissionDenied",
            &format!("Cannot create anima: root API failed ({detail})"),
            None,
            "",
        ));
    }

    let data = response_json(&response);
    let anima_dir_str = data
        .as_ref()
        .and_then(|value| value.as_object())
        .and_then(|map| map.get("anima_dir"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let anima_name = if anima_dir_str.is_empty() {
        name.filter(|value| py_truthy(value))
            .map(py_str_value)
            .unwrap_or_else(|| "unknown".to_string())
    } else {
        Path::new(&anima_dir_str)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "unknown".to_string())
    };
    Ok(format!(
        "Anima '{anima_name}' created successfully at {anima_dir_str}. Reload the server to activate."
    ))
}

fn offline_permissions_update(
    target_dir: &Path,
    workspace_path: &Path,
) -> Result<(bool, bool), String> {
    grant_permissions_root(
        target_dir,
        workspace_path,
        |e| e,
        |updated| {
            let path = target_dir.join("permissions.json");
            update_json(
                &path,
                &UpdateJsonOptions::new(None, true, false),
                |current| {
                    *current = updated.model_dump();
                    Ok(())
                },
            )
            .map(|_| ())
            .map_err(|err| err.to_string())
        },
    )
}

/// Add `workspace_path` to the target's `file_roots` unless it is already writable (v1
/// grant: `load_permissions`, `effective_write_roots`, append, write). Returns
/// `(permissions_changed, permissions_unrestricted)`. `policy_error` maps a load or
/// write-charter failure (v1 `ValueError`); `write` stores the updated permissions.
pub(crate) fn grant_permissions_root<E>(
    target_dir: &Path,
    workspace_path: &Path,
    policy_error: impl Fn(String) -> E,
    write: impl FnOnce(&crate::rt::memory::permissions::PermissionsConfig) -> Result<(), E>,
) -> Result<(bool, bool), E> {
    let permissions = load_permissions(target_dir).map_err(&policy_error)?;
    let current_roots = effective_write_roots_for_anima(target_dir, &permissions.file_roots)
        .map_err(&policy_error)?;
    if permissions.file_roots == vec!["/".to_string()] {
        return Ok((false, true));
    }
    if current_roots
        .iter()
        .any(|root| workspace_path == root || workspace_path.starts_with(root))
    {
        return Ok((false, false));
    }
    effective_write_roots_for_anima(target_dir, &[workspace_path.to_string_lossy().to_string()])
        .map_err(&policy_error)?;
    let mut updated = permissions;
    updated
        .file_roots
        .push(workspace_path.to_string_lossy().to_string());
    write(&updated)?;
    Ok((true, false))
}

fn offline_status_update(target_dir: &Path, qualified: &str) -> Result<bool, String> {
    let path = target_dir.join("status.json");
    let mut changed = false;
    update_json(
        &path,
        &UpdateJsonOptions::new(None, false, true),
        |current| {
            let object = current
                .as_object_mut()
                .ok_or_else(|| anyhow!("status.json must be an object"))?;
            if object.get("default_workspace") != Some(&Value::String(qualified.to_string())) {
                object.insert(
                    "default_workspace".to_string(),
                    Value::String(qualified.to_string()),
                );
                changed = true;
            }
            Ok(())
        },
    )
    .map_err(|err| err.to_string())?;
    Ok(changed)
}

pub fn handle_grant_workspace_access(ctx: &mut ToolCtx, args: &Value) -> Result<String> {
    let alias = arg_str_or_default(args, "alias", "").trim().to_string();
    let raw_path = arg_str_or_default(args, "path", "").trim().to_string();
    let target_raw = match args.get("target_anima") {
        None => String::new(),
        Some(value) if py_truthy(value) => py_str_value(value),
        Some(_) => String::new(),
    }
    .trim()
    .to_string();
    let make_default = make_default_value(args);

    if !validate_alias(&alias) {
        return Ok(error_result(
            "InvalidArguments",
            "alias must be 1-64 characters and contain only letters, numbers, dot, underscore, or dash.",
            None,
            "",
        ));
    }
    if raw_path.is_empty() {
        return Ok(error_result(
            "InvalidArguments",
            "path is required",
            None,
            "",
        ));
    }
    if !has_human_origin(ctx) {
        let mut context = Map::new();
        context.insert(
            "origin".to_string(),
            Value::String(ctx.session_origin.clone()),
        );
        context.insert("trigger".to_string(), Value::String(ctx.trigger.clone()));
        return Ok(error_result(
            "PermissionDenied",
            "grant_workspace_access requires an explicit human-origin instruction.",
            Some(Value::Object(context)),
            "",
        ));
    }

    let config_path_value = config_path(Some(&ctx.data_dir));
    let config = match load_config(&config_path_value) {
        Ok(config) => config,
        Err(err) => {
            return Ok(error_result(
                "ConfigError",
                &format!("Failed to load global config: {err}"),
                None,
                "",
            ));
        }
    };

    let caller_cfg = config.animas.get(&ctx.anima);
    if caller_cfg.is_none() || caller_cfg.is_some_and(|cfg| cfg.supervisor.is_some()) {
        let mut context = Map::new();
        context.insert("caller".to_string(), Value::String(ctx.anima.clone()));
        return Ok(error_result(
            "PermissionDenied",
            "Only top-level Animas can grant workspace access.",
            Some(Value::Object(context)),
            "",
        ));
    }

    let target_name = if target_raw.is_empty() {
        ctx.anima.clone()
    } else {
        resolve_anima_name(&config, &target_raw)
    };
    if !config.animas.contains_key(&target_name) {
        return Ok(error_result(
            "AnimaNotFound",
            &format!("Target Anima not found: {target_name}"),
            None,
            "",
        ));
    }
    if target_name != ctx.anima && !is_descendant(&config, &ctx.anima, &target_name) {
        let mut context = Map::new();
        context.insert("caller".to_string(), Value::String(ctx.anima.clone()));
        context.insert(
            "target_anima".to_string(),
            Value::String(target_name.clone()),
        );
        return Ok(error_result(
            "PermissionDenied",
            "Top-level Animas can grant workspace access only to themselves or descendants.",
            Some(Value::Object(context)),
            "",
        ));
    }

    let workspace_path = resolve_path(&expand_tilde(&raw_path));
    let animas_dir = resolve_path(&ctx.data_dir.join("animas"));
    if let Some(error) = path_error(ctx, &workspace_path) {
        return Ok(error);
    }

    let target_dir = resolve_path(&animas_dir.join(&target_name));
    if !target_dir.is_dir() {
        return Ok(error_result(
            "AnimaNotFound",
            &format!("Target Anima directory not found: {}", target_dir.display()),
            None,
            "",
        ));
    }

    let role = process_role(ctx);
    if role == "root" || (role == "cli" && !settings_server_running(&ctx.data_dir)) {
        let workspace_str = workspace_path.to_string_lossy().to_string();
        if let Err(err) = update_config_at(&config_path_value, |current| {
            current
                .workspaces
                .insert(alias.clone(), workspace_str.clone());
            Ok(())
        }) {
            return Ok(error_result(
                "FileWriteError",
                &format!("Failed to update workspace settings: {err}"),
                None,
                "",
            ));
        }
        let qualified = qualified_alias(&alias, &workspace_str);
        let (permissions_changed, permissions_unrestricted) =
            match offline_permissions_update(&target_dir, &workspace_path) {
                Ok(values) => values,
                Err(err) => {
                    return Ok(error_result(
                        "FileWriteError",
                        &format!("Failed to update workspace settings: {err}"),
                        None,
                        "",
                    ));
                }
            };
        let default_changed = if make_default {
            match offline_status_update(&target_dir, &qualified) {
                Ok(changed) => changed,
                Err(err) => {
                    return Ok(error_result(
                        "FileWriteError",
                        &format!("Failed to update workspace settings: {err}"),
                        None,
                        "",
                    ));
                }
            }
        } else {
            false
        };
        let mut result = Map::new();
        result.insert("status".to_string(), Value::String("ok".to_string()));
        result.insert("qualified_alias".to_string(), Value::String(qualified));
        result.insert("alias".to_string(), Value::String(alias));
        result.insert("path".to_string(), Value::String(workspace_str));
        result.insert("target_anima".to_string(), Value::String(target_name));
        result.insert("global_workspace_registered".to_string(), Value::Bool(true));
        result.insert(
            "permissions_changed".to_string(),
            Value::Bool(permissions_changed),
        );
        result.insert(
            "permissions_unrestricted".to_string(),
            Value::Bool(permissions_unrestricted),
        );
        result.insert(
            "default_workspace_changed".to_string(),
            Value::Bool(default_changed),
        );
        result.insert("effective_next_codex_run".to_string(), Value::Bool(true));
        return Ok(serialize_json(&Value::Object(result), Some(2), false));
    }

    let mut payload = Map::new();
    payload.insert("alias".to_string(), Value::String(alias.clone()));
    payload.insert(
        "path".to_string(),
        Value::String(workspace_path.to_string_lossy().to_string()),
    );
    payload.insert("target_anima".to_string(), Value::String(target_name));
    payload.insert("caller_anima".to_string(), Value::String(ctx.anima.clone()));
    payload.insert("make_default".to_string(), Value::Bool(make_default));
    payload.insert(
        "human_origin".to_string(),
        Value::Bool(has_human_origin(ctx)),
    );

    let server = ServerConfig::from_ctx(&ctx.data_dir, &ctx.env);
    let response = match post_server_json(
        &server,
        "/api/internal/workspace/grant",
        &Value::Object(payload),
        30.0,
    ) {
        Ok(response) => response,
        Err(err) => {
            return Ok(error_result(
                "HostAPIError",
                &format!("Failed to update workspace settings through root API: {err}"),
                None,
                "",
            ));
        }
    };
    if response.status >= 400 {
        let error_type = match response.status {
            400 => "InvalidArguments",
            403 => "PermissionDenied",
            404 => "AnimaNotFound",
            409 => "ConfigError",
            _ => "HostAPIError",
        };
        return Ok(error_result(
            error_type,
            &response_detail(&response),
            None,
            "",
        ));
    }
    let result = response_json(&response).ok_or_else(|| {
        anyhow!(
            "Invalid workspace grant response: invalid JSON {}",
            response.body
        )
    })?;
    Ok(serialize_json(&result, Some(2), false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_validation_matches_v1() {
        assert!(validate_alias("a"));
        assert!(validate_alias("My_alias-1.2"));
        assert!(!validate_alias(""));
        assert!(!validate_alias("-bad"));
        assert!(!validate_alias("has space"));
        assert!(validate_alias(&"a".repeat(64)));
        assert!(!validate_alias(&"a".repeat(65)));
    }

    #[test]
    fn workspace_hash_matches_v1_qualified_alias() {
        assert_eq!(qualified_alias("proj", "/tmp/example"), "proj#f33aa924");
    }

    #[test]
    fn grant_workspace_access_uses_tool_role_for_write_path() {
        use serde_json::json;
        use std::collections::BTreeMap;

        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap().join("data");
        let workspace = data.join("external/granted");
        fs::create_dir_all(data.join("animas/alice")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&json!({
                "animas": {"alice": {}},
                "workspaces": {},
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            data.join("animas/alice/permissions.json"),
            r#"{"version":1,"file_roots":["/"]}"#,
        )
        .unwrap();
        fs::write(data.join("animas/alice/status.json"), "{}\n").unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);

        let make_ctx = |role: &str| {
            let env = BTreeMap::from([
                (
                    "ANIMAWORKS_ANIMA_DIR".to_string(),
                    data.join("animas/alice").to_string_lossy().to_string(),
                ),
                (
                    "ANIMAWORKS_DATA_DIR".to_string(),
                    data.to_string_lossy().to_string(),
                ),
                ("ANIMAWORKS_TRIGGER".to_string(), "chat".to_string()),
                ("ANIMAWORKS_PROCESS_ROLE".to_string(), role.to_string()),
                ("ANIMAWORKS_SERVER_URL".to_string(), closed_url.clone()),
            ]);
            ToolCtx::from_map(env).unwrap()
        };
        let read_config = || -> Value {
            serde_json::from_str(&fs::read_to_string(data.join("config.json")).unwrap()).unwrap()
        };

        let mut anima_ctx = make_ctx("anima");
        let anima_result = handle_grant_workspace_access(
            &mut anima_ctx,
            &json!({"alias": "proj", "path": workspace}),
        )
        .unwrap();
        let anima_value: Value = serde_json::from_str(&anima_result).unwrap();
        assert_eq!(anima_value["status"], json!("error"));
        assert_eq!(anima_value["error_type"], json!("HostAPIError"));
        assert!(anima_result.contains("through root API"));
        assert!(
            !read_config()["workspaces"]
                .as_object()
                .unwrap()
                .contains_key("proj")
        );

        let mut root_ctx = make_ctx("root");
        let root_result = handle_grant_workspace_access(
            &mut root_ctx,
            &json!({"alias": "proj", "path": workspace}),
        )
        .unwrap();
        let root_value: Value = serde_json::from_str(&root_result).unwrap();
        assert_eq!(root_value["status"], json!("ok"), "{root_result}");
        assert_eq!(
            read_config()["workspaces"]["proj"],
            json!(workspace.to_string_lossy())
        );
    }
}
