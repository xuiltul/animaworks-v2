use serde_json::{Map, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::rt::config::Config;
use crate::rt::memory::paths::{CompanyInfo, all_external_roots, company_resources, resolve_path};
use crate::rt::state::serialize_json_compact;

const PROTECTED_FILES: &[&str] = &[
    "permissions.md",
    "permissions.json",
    "IDENTITY.md",
    "SOUL.md",
    "AGENTS.md",
    "BOOTSTRAP.md",
    "status.json",
    "state/bm25_longterm_index.json",
    "state/bm25_longterm_index.dirty",
    "identity.md",
    "injection.md",
    "bootstrap.md",
];
const PROTECTED_DIR_MARKERS: &[&str] = &["activity_log"];

#[derive(Debug, Clone)]
pub(crate) struct ToolCreationPermission {
    pub personal: bool,
    pub shared: bool,
}

impl Default for ToolCreationPermission {
    fn default() -> Self {
        Self {
            personal: true,
            shared: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PermissionRuleSet {
    pub allow_all: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl Default for PermissionRuleSet {
    fn default() -> Self {
        Self {
            allow_all: true,
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PermissionsConfig {
    pub version: i64,
    pub file_roots: Vec<String>,
    pub file_roots_readonly: Vec<String>,
    pub file_roots_denied: Vec<String>,
    pub commands: PermissionRuleSet,
    pub external_tools: PermissionRuleSet,
    pub tool_creation: ToolCreationPermission,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            version: 1,
            file_roots: vec!["/".to_string()],
            file_roots_readonly: Vec::new(),
            file_roots_denied: Vec::new(),
            commands: PermissionRuleSet::default(),
            external_tools: PermissionRuleSet::default(),
            tool_creation: ToolCreationPermission::default(),
        }
    }
}

impl PermissionsConfig {
    pub(crate) fn model_dump(&self) -> Value {
        let rules = |rules: &PermissionRuleSet| {
            let mut out = Map::new();
            out.insert("allow_all".to_string(), Value::Bool(rules.allow_all));
            out.insert(
                "allow".to_string(),
                Value::Array(rules.allow.iter().cloned().map(Value::String).collect()),
            );
            out.insert(
                "deny".to_string(),
                Value::Array(rules.deny.iter().cloned().map(Value::String).collect()),
            );
            Value::Object(out)
        };
        let mut map = Map::new();
        map.insert("version".to_string(), Value::Number(self.version.into()));
        map.insert(
            "file_roots".to_string(),
            Value::Array(self.file_roots.iter().cloned().map(Value::String).collect()),
        );
        map.insert(
            "file_roots_readonly".to_string(),
            Value::Array(
                self.file_roots_readonly
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        map.insert(
            "file_roots_denied".to_string(),
            Value::Array(
                self.file_roots_denied
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        map.insert("commands".to_string(), rules(&self.commands));
        map.insert("external_tools".to_string(), rules(&self.external_tools));
        let mut tool_creation = Map::new();
        tool_creation.insert(
            "personal".to_string(),
            Value::Bool(self.tool_creation.personal),
        );
        tool_creation.insert("shared".to_string(), Value::Bool(self.tool_creation.shared));
        map.insert("tool_creation".to_string(), Value::Object(tool_creation));
        Value::Object(map)
    }
}

/// Load permissions like v1 `load_permissions` (`core/config/schemas.py:1094-1140`): an
/// existing `permissions.json` is a security boundary, so a file that cannot be read, parsed or
/// validated is an error (fail closed); only `permissions.md` (read-only legacy parse) or no file
/// at all gives a policy without the JSON. The one parser is
/// `prompt::build::read_permissions`, shared with the system prompt builder so both see the
/// same policy.
pub(crate) fn load_permissions(anima_dir: &Path) -> Result<PermissionsConfig, String> {
    let parsed =
        crate::rt::prompt::build::read_permissions(anima_dir).map_err(|err| err.to_string())?;
    let version = fs::read_to_string(anima_dir.join("permissions.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("version").and_then(Value::as_i64))
        .unwrap_or(1);
    Ok(PermissionsConfig {
        version,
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
    })
}

fn error_with_details(
    error_type: &str,
    message: &str,
    context: Option<Map<String, Value>>,
    suggestion: &str,
) -> String {
    let mut map = Map::new();
    map.insert("status".into(), Value::String("error".into()));
    map.insert("error_type".into(), Value::String(error_type.into()));
    map.insert("message".into(), Value::String(message.into()));
    if let Some(ctx) = context
        && !ctx.is_empty()
    {
        map.insert("context".into(), Value::Object(ctx));
    }
    if !suggestion.is_empty() {
        map.insert("suggestion".into(), Value::String(suggestion.into()));
    }
    serialize_json_compact(&Value::Object(map))
}

pub(crate) fn path_is_relative_to(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

fn protected_relative(relative: &str) -> bool {
    let lower = relative.to_lowercase();
    PROTECTED_FILES.iter().any(|p| p.to_lowercase() == lower)
}

fn relative_parts(path: &Path, root: &Path) -> Vec<String> {
    path.strip_prefix(root)
        .map(|rel| {
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
pub(crate) struct ProtectedDecision {
    pub reason: &'static str,
    pub protected_path: String,
}

pub(crate) fn evaluate_protected_write(
    anima_dir: &Path,
    target: &Path,
) -> Option<ProtectedDecision> {
    let resolved = resolve_path(target);
    let anima_root = resolve_path(anima_dir);
    if !resolved.starts_with(&anima_root) {
        return Some(ProtectedDecision {
            reason: "outside_anima",
            protected_path: String::new(),
        });
    }
    let parts = relative_parts(&resolved, &anima_root);
    let relative = parts.join("/");
    if protected_relative(&relative) {
        return Some(ProtectedDecision {
            reason: "protected_file",
            protected_path: relative,
        });
    }
    for marker in PROTECTED_DIR_MARKERS {
        if parts.iter().any(|p| p == marker) {
            return Some(ProtectedDecision {
                reason: "protected_directory",
                protected_path: (*marker).to_string(),
            });
        }
    }
    None
}

pub(crate) fn protected_write_error(anima_dir: &Path, target: &Path) -> Option<String> {
    let decision = evaluate_protected_write(anima_dir, target)?;
    match decision.reason {
        "outside_anima" => Some(error_with_details(
            "PermissionDenied",
            "Path resolves outside anima directory",
            None,
            "",
        )),
        "protected_file" => Some(error_with_details(
            "PermissionDenied",
            &format!(
                "'{}' is a protected file and cannot be modified by the anima itself",
                decision.protected_path
            ),
            None,
            "",
        )),
        "protected_directory" => Some(error_with_details(
            "PermissionDenied",
            &format!(
                "'{}/' is a protected directory and cannot be modified by the anima itself",
                decision.protected_path
            ),
            None,
            "",
        )),
        _ => None,
    }
}

fn company_shared_write_root(
    anima_dir: &Path,
    data_dir: &Path,
    company: &CompanyInfo,
) -> Option<PathBuf> {
    // v1 core/config/file_access_policy.py:124-145: the company dir and `shared` must be
    // direct, non-symlinked children, so a symlink cannot widen this narrow write grant
    // (for example `shared` -> `credentials`).
    let _ = anima_dir;
    let companies_dir = resolve_path(&data_dir.join("companies"));
    let unresolved_company = companies_dir.join(&company.name);
    if unresolved_company.parent() != Some(companies_dir.as_path())
        || unresolved_company.is_symlink()
    {
        return None;
    }
    let company_root = resolve_path(&unresolved_company);
    if company_root.parent() != Some(companies_dir.as_path()) {
        return None;
    }
    let unresolved_shared = company_root.join("shared");
    if unresolved_shared.is_symlink() {
        return None;
    }
    let shared = resolve_path(&unresolved_shared);
    if shared.parent() != Some(company_root.as_path()) {
        return None;
    }
    Some(shared)
}

fn company_denied_roots(_anima_dir: &Path, data_dir: &Path, company: &CompanyInfo) -> Vec<PathBuf> {
    let companies_dir = resolve_path(&data_dir.join("companies"));
    let Ok(entries) = fs::read_dir(&companies_dir) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    names.sort();
    names
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) != Some(company.name.as_str()))
        .map(|p| resolve_path(&p))
        .collect()
}

fn resolve_effective_denied_roots(
    anima_dir: &Path,
    data_dir: &Path,
    configured: &[String],
    company: Option<&CompanyInfo>,
) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = Vec::new();
    for root in configured {
        let resolved = resolve_path(Path::new(root));
        if !merged.contains(&resolved) {
            merged.push(resolved);
        }
    }
    if let Some(company) = company {
        for root in company_denied_roots(anima_dir, data_dir, company) {
            if !merged.contains(&root) {
                merged.push(root);
            }
        }
    }
    let snapshot = merged.clone();
    merged
        .into_iter()
        .filter(|root| {
            !snapshot
                .iter()
                .any(|other| other != root && root.starts_with(other))
        })
        .collect()
}

fn effective_write_roots(
    data_dir: &Path,
    file_roots: &[String],
    company: Option<&CompanyInfo>,
) -> Result<Vec<PathBuf>, String> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let company_shared = company.and_then(|c| {
        let root = company_shared_write_root(Path::new(""), data_dir, c)?;
        let _ = fs::create_dir_all(&root);
        Some(root)
    });
    if let Some(root) = &company_shared {
        roots.push(root.clone());
    }
    let data_root = resolve_path(data_dir);
    for root in file_roots {
        let resolved = resolve_path(Path::new(root));
        if resolved.starts_with(&data_root)
            && !company_shared
                .as_ref()
                .is_some_and(|shared| resolved.starts_with(shared))
        {
            // v1 `FileRootsConfigError(t("config.file_roots_inside_data_dir", path=...))`.
            return Err(crate::rt::assets::t(
                "config.file_roots_inside_data_dir",
                &[("path", &resolved.display().to_string())],
            ));
        }
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    Ok(roots)
}

pub(crate) fn effective_write_roots_for_anima(
    anima_dir: &Path,
    file_roots: &[String],
) -> Result<Vec<PathBuf>, String> {
    let resolved = resolve_path(anima_dir);
    let data_dir = resolved
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| resolved.clone());
    let company = company_resources(&resolved, &data_dir);
    effective_write_roots(&data_dir, file_roots, company.as_ref())
}

fn company_read_roots(data_dir: &Path, company: &CompanyInfo) -> Vec<PathBuf> {
    let Some(shared) = company_shared_write_root(Path::new(""), data_dir, company) else {
        return Vec::new();
    };
    let mut roots = vec![shared.clone()];
    for name in ["knowledge", "skills"] {
        let resource = shared.parent().map(|p| p.join(name));
        if let Some(resource) = resource
            && !resource.is_symlink()
        {
            roots.push(resolve_path(&resource));
        }
    }
    roots
}

fn additional_read_dirs(anima_dir: &Path, data_dir: &Path, config: &Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for candidate in [
        data_dir.join("shared"),
        data_dir.join("common_knowledge"),
        data_dir.join("common_skills"),
        data_dir.join("reference"),
        data_dir.join("company"),
    ] {
        if candidate.exists() {
            dirs.push(resolve_path(&candidate));
        }
    }
    if let Some(company) = company_resources(anima_dir, data_dir) {
        dirs.extend(company_read_roots(data_dir, &company));
    }
    for root in all_external_roots(config) {
        if root.exists() {
            dirs.push(root);
        }
    }
    dirs
}

fn original_path_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn error_decision(
    path_str: &str,
    reason: &str,
    denied_root: Option<&Path>,
    internal_cache_root: Option<&Path>,
    protected_path: Option<&str>,
    readonly_root: Option<&Path>,
    allowed_dirs: &[PathBuf],
) -> String {
    match reason {
        "internal_cache" => {
            let mut ctx = Map::new();
            ctx.insert(
                "system_denied_root".into(),
                Value::String(
                    internal_cache_root
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                ),
            );
            error_with_details(
                "PermissionDenied",
                &format!(
                    "Direct access to internal runtime cache is not allowed: '{}'",
                    path_str
                ),
                Some(ctx),
                "",
            )
        }
        "denied_root" => {
            let mut ctx = Map::new();
            ctx.insert(
                "denied_root".into(),
                Value::String(
                    denied_root
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                ),
            );
            error_with_details(
                "PermissionDenied",
                &format!("'{}' is under an explicitly denied directory", path_str),
                Some(ctx),
                "",
            )
        }
        "global_permissions" => error_with_details(
            "PermissionDenied",
            "permissions.global.json is a protected system file and cannot be modified by the anima itself",
            None,
            "",
        ),
        "protected_file" => error_with_details(
            "PermissionDenied",
            &format!(
                "'{}' is a protected file and cannot be modified by the anima itself",
                protected_path.unwrap_or("")
            ),
            None,
            "",
        ),
        "protected_directory" => error_with_details(
            "PermissionDenied",
            &format!(
                "'{}/' is a protected directory and cannot be modified by the anima itself",
                protected_path.unwrap_or("")
            ),
            None,
            "",
        ),
        "other_anima" => error_with_details(
            "PermissionDenied",
            &format!(
                "Access to other anima's directory is not allowed: {}",
                path_str
            ),
            None,
            "",
        ),
        "readonly_dir" => {
            let mut ctx = Map::new();
            ctx.insert(
                "readonly_dir".into(),
                Value::String(
                    readonly_root
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default(),
                ),
            );
            error_with_details(
                "PermissionDenied",
                &format!(
                    "'{}' is in a read-only directory (write not allowed)",
                    path_str
                ),
                Some(ctx),
                "",
            )
        }
        "outside_allowed_dirs" => {
            let mut ctx = Map::new();
            let allowed: Vec<Value> = allowed_dirs
                .iter()
                .map(|p| Value::String(p.to_string_lossy().to_string()))
                .collect();
            ctx.insert("allowed_dirs".into(), Value::Array(allowed));
            error_with_details(
                "PermissionDenied",
                &format!("'{}' is not under any allowed directory", path_str),
                Some(ctx),
                "",
            )
        }
        _ => error_with_details(
            "PermissionDenied",
            &format!("Access to file is not allowed: {}", path_str),
            None,
            "",
        ),
    }
}

fn check_protected(anima_root: &Path, resolved: &Path) -> Option<(String, String)> {
    let parts = relative_parts(resolved, anima_root);
    let relative = parts.join("/");
    if protected_relative(&relative) {
        return Some(("protected_file".to_string(), relative));
    }
    for marker in PROTECTED_DIR_MARKERS {
        if parts.iter().any(|p| p == marker) {
            return Some(("protected_directory".to_string(), (*marker).to_string()));
        }
    }
    None
}

/// Port of `_check_file_permission` / `evaluate_file_access` subset used by memory tools.
pub(crate) fn check_file_permission(
    path: &Path,
    anima_dir: &Path,
    data_dir: &Path,
    config: &Config,
    write: bool,
    trusted_internal_cache_write: bool,
) -> Option<String> {
    let path_str = original_path_string(path);
    if path_str.is_empty() {
        return None;
    }
    let resolved = resolve_path(path);
    let anima_root = resolve_path(anima_dir);
    let data_root = resolve_path(data_dir);
    let lexical_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let root_config_path = data_root.join("config.json");
    if write && (resolved == root_config_path || lexical_path == root_config_path) {
        return Some(error_decision(
            &path_str,
            "protected_file",
            None,
            None,
            Some("config.json"),
            None,
            &[],
        ));
    }
    let animas_root = data_root.join("animas");
    if write {
        for candidate in [&resolved, &lexical_path] {
            if let Ok(rel) = candidate.strip_prefix(&animas_root) {
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect();
                if parts.len() < 2 {
                    continue;
                }
                let anima_relative = parts[1..].join("/");
                if let Some((reason, protected)) = check_protected(&anima_root, candidate) {
                    let _ = anima_relative;
                    return Some(error_decision(
                        &path_str,
                        &reason,
                        None,
                        None,
                        Some(&protected),
                        None,
                        &[],
                    ));
                }
                let parts2: Vec<String> = parts[1..].to_vec();
                let relative = parts2.join("/");
                if protected_relative(&relative) {
                    return Some(error_decision(
                        &path_str,
                        "protected_file",
                        None,
                        None,
                        Some(&relative),
                        None,
                        &[],
                    ));
                }
                for marker in PROTECTED_DIR_MARKERS {
                    if parts2.iter().any(|p| p == marker) {
                        return Some(error_decision(
                            &path_str,
                            "protected_directory",
                            None,
                            None,
                            Some(marker),
                            None,
                            &[],
                        ));
                    }
                }
            }
        }
        if resolved.starts_with(&anima_root)
            && let Some((reason, protected)) = check_protected(&anima_root, &resolved)
        {
            return Some(error_decision(
                &path_str,
                &reason,
                None,
                None,
                Some(&protected),
                None,
                &[],
            ));
        }
    }

    let permissions = match load_permissions(anima_dir) {
        Ok(permissions) => permissions,
        // v1 raises here and the tool call fails; refuse the access the same way.
        Err(err) => {
            return Some(error_with_details(
                "PermissionDenied",
                &format!("Tool execution failed: permissions could not be loaded ({err})"),
                None,
                "",
            ));
        }
    };
    let company = company_resources(anima_dir, data_dir);
    let denied_roots = resolve_effective_denied_roots(
        anima_dir,
        data_dir,
        &permissions.file_roots_denied,
        company.as_ref(),
    );

    if !denied_roots.is_empty() && !(write && trusted_internal_cache_write) {
        let cached = resolve_path(path);
        let lexical = lexical_path.clone();
        for candidate in [&cached, &lexical] {
            if let Ok(rel) = candidate.strip_prefix(&anima_root)
                && rel
                    .components()
                    .next()
                    .is_some_and(|c| c.as_os_str() == ".codex_home")
            {
                let root = anima_root.join(".codex_home");
                return Some(error_decision(
                    &path_str,
                    "internal_cache",
                    None,
                    Some(&root),
                    None,
                    None,
                    &[],
                ));
            }
        }
    }
    if let Some(root) = denied_roots.iter().find(|root| resolved.starts_with(root)) {
        return Some(error_decision(
            &path_str,
            "denied_root",
            Some(root),
            None,
            None,
            None,
            &[],
        ));
    }
    if write
        && resolved.file_name().and_then(|n| n.to_str()) == Some("permissions.global.json")
        && resolved.starts_with(&data_root)
    {
        return Some(error_decision(
            &path_str,
            "global_permissions",
            None,
            None,
            None,
            None,
            &[],
        ));
    }
    if resolved.starts_with(&anima_root) {
        return None;
    }

    if !write {
        let dirs = additional_read_dirs(anima_dir, data_dir, config);
        if dirs.iter().any(|dir| resolved.starts_with(dir)) {
            return None;
        }
    }

    let animas_root_resolved = resolve_path(anima_root.parent().unwrap_or(&anima_root));
    if resolved.starts_with(&animas_root_resolved) && !resolved.starts_with(&anima_root) {
        return Some(error_decision(
            &path_str,
            "other_anima",
            None,
            None,
            None,
            None,
            &[],
        ));
    }

    let readonly_roots: Vec<PathBuf> = permissions
        .file_roots_readonly
        .iter()
        .filter(|r| Path::new(r).is_absolute())
        .map(|r| resolve_path(Path::new(r)))
        .collect();

    if write {
        let write_roots =
            match effective_write_roots(data_dir, &permissions.file_roots, company.as_ref()) {
                Ok(roots) => roots,
                Err(_) => {
                    return Some(error_decision(
                        &path_str,
                        "outside_allowed_dirs",
                        None,
                        None,
                        None,
                        None,
                        &[],
                    ));
                }
            };
        if write_roots.iter().any(|root| resolved.starts_with(root)) {
            return None;
        }
        if permissions.file_roots.is_empty() {
            let allowed = if permissions.file_roots.is_empty() {
                Vec::new()
            } else {
                write_roots.clone()
            };
            return Some(error_decision(
                &path_str,
                "outside_allowed_dirs",
                None,
                None,
                None,
                None,
                &allowed,
            ));
        }
        if let Some(root) = readonly_roots
            .iter()
            .find(|root| resolved.starts_with(root))
        {
            return Some(error_decision(
                &path_str,
                "readonly_dir",
                None,
                None,
                None,
                Some(root),
                &[],
            ));
        }
        let mut allowed = write_roots;
        allowed.extend(readonly_roots);
        return Some(error_decision(
            &path_str,
            "outside_allowed_dirs",
            None,
            None,
            None,
            None,
            &allowed,
        ));
    }

    let allowed_roots: Vec<PathBuf> = permissions
        .file_roots
        .iter()
        .filter(|r| Path::new(r).is_absolute())
        .map(|r| resolve_path(Path::new(r)))
        .collect();
    if allowed_roots.iter().any(|root| resolved.starts_with(root)) {
        return None;
    }
    if permissions.file_roots.is_empty() {
        return Some(error_decision(
            &path_str,
            "outside_allowed_dirs",
            None,
            None,
            None,
            None,
            &[],
        ));
    }
    if readonly_roots.iter().any(|root| resolved.starts_with(root)) {
        return None;
    }
    let mut allowed = allowed_roots;
    allowed.extend(readonly_roots);
    Some(error_decision(
        &path_str,
        "outside_allowed_dirs",
        None,
        None,
        None,
        None,
        &allowed,
    ))
}

pub(crate) fn is_under_anima(target: &Path, anima_dir: &Path) -> bool {
    resolve_path(target).starts_with(resolve_path(anima_dir))
}

pub(crate) fn path_components_string(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
#[cfg(test)]
#[path = "permissions_tests.rs"]
mod tests;
