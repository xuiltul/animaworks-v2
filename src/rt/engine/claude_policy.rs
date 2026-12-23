//! Mode S file-access policy ported from v1
//! `core/config/file_access_policy.py` and `_sdk_security.py`.

use crate::policy;
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

const PROTECTED_FILES: [&str; 12] = [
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

const PROMPT_FILES: [&str; 6] = [
    "identity.md",
    "soul.md",
    "agents.md",
    "injection.md",
    "heartbeat.md",
    "bootstrap.md",
];

const PROTECTED_MARKER: &str = "activity_log";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileDenyReason {
    InternalCache,
    DeniedRoot,
    GlobalPermissions,
    ProtectedFile { path: String },
    ProtectedDirectory { path: String },
    OtherAnima,
    ReadonlyDir,
    OutsideAllowedDirs,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FileAccessContext {
    pub(crate) anima_root: PathBuf,
    pub(crate) data_root: PathBuf,
    pub(crate) denied_roots: Vec<PathBuf>,
    pub(crate) file_roots: Vec<String>,
    pub(crate) file_roots_readonly: Vec<String>,
    pub(crate) write_roots: Vec<PathBuf>,
    pub(crate) subordinate_activity_dirs: Vec<PathBuf>,
    pub(crate) peer_activity_dirs: Vec<PathBuf>,
    pub(crate) subordinate_management_files: Vec<PathBuf>,
    pub(crate) subordinate_root_dirs: Vec<PathBuf>,
    pub(crate) descendant_read_files: Vec<PathBuf>,
    pub(crate) descendant_read_dirs: Vec<PathBuf>,
    pub(crate) superuser: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OrgGrants {
    pub(crate) subordinate_activity_dirs: Vec<PathBuf>,
    pub(crate) subordinate_management_files: Vec<PathBuf>,
    pub(crate) peer_activity_dirs: Vec<PathBuf>,
    pub(crate) descendant_read_files: Vec<PathBuf>,
    pub(crate) descendant_read_dirs: Vec<PathBuf>,
}

fn is_protected_relative(relative: &str) -> bool {
    PROTECTED_FILES
        .iter()
        .any(|item| item.eq_ignore_ascii_case(relative))
}

fn is_protected_path(relative: &Path) -> bool {
    // Case-insensitive comparison for APFS compatibility.
    let rendered = relative.to_string_lossy().to_lowercase();
    let parts: Vec<String> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    for item in PROTECTED_FILES {
        let lower = item.to_lowercase();
        if lower.contains('/') {
            if rendered == lower {
                return true;
            }
        } else if parts.len() == 1 && parts[0] == lower {
            return true;
        }
    }
    false
}

fn marker_in_parts(relative: &Path) -> bool {
    relative
        .components()
        .any(|part| part.as_os_str() == PROTECTED_MARKER)
}

fn evaluate_protected_write(anima_root: &Path, resolved: &Path) -> Option<FileDenyReason> {
    let relative = resolved.strip_prefix(anima_root).ok()?;
    if is_protected_path(relative) {
        return Some(FileDenyReason::ProtectedFile {
            path: relative.to_string_lossy().into_owned(),
        });
    }
    if marker_in_parts(relative) {
        return Some(FileDenyReason::ProtectedDirectory {
            path: PROTECTED_MARKER.to_string(),
        });
    }
    None
}

pub(crate) fn resolve_denied_roots(anima_dir: &Path, configured: &[String]) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = Vec::new();
    for root in configured {
        let resolved = policy::resolve(Path::new(root));
        if !merged.contains(&resolved) {
            merged.push(resolved);
        }
    }
    for root in company_denied_roots(anima_dir) {
        if !merged.contains(&root) {
            merged.push(root);
        }
    }
    merged
        .iter()
        .filter(|root| {
            !merged
                .iter()
                .any(|other| other != *root && root.starts_with(other))
        })
        .cloned()
        .collect()
}

fn status_company(anima_dir: &Path) -> Option<String> {
    let name = anima_dir.file_name()?.to_string_lossy().into_owned();
    if name.is_empty() {
        return None;
    }
    let root = anima_dir.parent()?;
    let candidate = policy::resolve(&root.join(&name));
    if candidate.parent() != Some(policy::resolve(root).as_path()) {
        return None;
    }
    if !candidate.is_dir() {
        return None;
    }
    let status_path = candidate.join("status.json");
    if !status_path.is_file() {
        return None;
    }
    let text = fs::read_to_string(status_path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let object = value.as_object()?;
    match object.get("company") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    }
}

fn company_shared_write_root(anima_dir: &Path) -> Option<PathBuf> {
    let company = status_company(anima_dir)?;
    let anima_root = policy::resolve(anima_dir);
    let data_dir = anima_root.parent()?.parent()?;
    let companies_dir = policy::resolve(&data_dir.join("companies"));
    let company_root = companies_dir.join(&company);
    if company_root.parent() != Some(companies_dir.as_path()) || policy::is_symlink(&company_root) {
        return None;
    }
    let company_root = policy::resolve(&company_root);
    if company_root.parent() != Some(companies_dir.as_path()) {
        return None;
    }
    let shared_root = company_root.join("shared");
    if policy::is_symlink(&shared_root) {
        return None;
    }
    let shared_root = policy::resolve(&shared_root);
    if shared_root.parent() != Some(company_root.as_path()) {
        return None;
    }
    Some(shared_root)
}

fn company_denied_roots(anima_dir: &Path) -> Vec<PathBuf> {
    let Some(company) = status_company(anima_dir) else {
        return Vec::new();
    };
    let anima_root = policy::resolve(anima_dir);
    let Some(data_dir) = anima_root.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let companies_dir = data_dir.join("companies");
    let Ok(entries) = fs::read_dir(&companies_dir) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    names.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut denied = Vec::new();
    for candidate in names {
        let Some(name) = candidate.file_name() else {
            continue;
        };
        if name.to_string_lossy() == company {
            continue;
        }
        if candidate.is_dir() {
            denied.push(policy::resolve(&candidate));
        }
    }
    denied
}

pub(crate) fn effective_write_roots(
    anima_dir: &Path,
    file_roots: &[String],
    task_cwd: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let anima_root = policy::resolve(anima_dir);
    let data_dir = anima_root
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow!("invalid anima dir"))?
        .to_path_buf();
    let company_shared = company_shared_write_root(anima_dir);
    let mut roots = Vec::new();
    if let Some(shared) = &company_shared {
        fs::create_dir_all(shared)?;
        roots.push(shared.clone());
    }
    for root in file_roots {
        let resolved = policy::resolve(&policy::expand_user(root));
        if resolved.starts_with(&data_dir)
            && !company_shared
                .as_ref()
                .is_some_and(|shared| resolved.starts_with(shared))
        {
            bail!("file_roots inside data dir: {}", resolved.display());
        }
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    if let Some(cwd) = task_cwd {
        let resolved = policy::resolve(&policy::expand_user(&cwd.to_string_lossy()));
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    Ok(roots)
}

pub(crate) fn shared_tool_cache_write_root(anima_dir: &Path) -> Option<PathBuf> {
    let anima_root = policy::resolve(anima_dir);
    let data_dir = anima_root.parent()?.parent()?;
    let cache_root = data_dir.join("cache");
    if policy::is_symlink(&cache_root) {
        return None;
    }
    if fs::create_dir_all(&cache_root).is_err() {
        return None;
    }
    let resolved = policy::resolve(&cache_root);
    if resolved.parent() != Some(data_dir) {
        return None;
    }
    Some(resolved)
}

pub(crate) fn resolve_mode_s_permissions(anima_dir: &Path) -> Result<policy::Policy> {
    let json_path = anima_dir.join("permissions.json");
    let json_exists = match fs::symlink_metadata(&json_path) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if json_exists {
        let text = fs::read_to_string(&json_path)?;
        let raw: Value = serde_json::from_str(&text)?;
        let object = raw
            .as_object()
            .ok_or_else(|| anyhow!("invalid permissions.json"))?;
        if let Some(commands) = object.get("commands")
            && !commands.is_object()
        {
            bail!("invalid commands");
        }
        if let Some(external) = object.get("external_tools")
            && !external.is_object()
        {
            bail!("invalid external_tools");
        }
        if let Some(tool_creation) = object.get("tool_creation")
            && !tool_creation.is_object()
        {
            bail!("invalid tool_creation");
        }
        let mut config: policy::Policy = serde_json::from_str(&text)?;
        for root in &config.file_roots_denied {
            ensure!(
                !root.contains('*') && !root.contains('?') && !root.contains('['),
                "invalid denied root"
            );
            let path = Path::new(root);
            ensure!(path.is_absolute(), "denied root must be absolute");
        }
        let normalized: Vec<String> = config
            .file_roots_denied
            .iter()
            .map(|root| {
                policy::resolve(Path::new(root))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        config.file_roots_denied = normalized;
        return Ok(config);
    }

    let md_path = anima_dir.join("permissions.md");
    if md_path.is_file() {
        return match fs::read_to_string(&md_path) {
            Ok(text) => Ok(policy::parse_permissions_md(&text)),
            Err(_) => Ok(policy::Policy::default()),
        };
    }
    Ok(policy::Policy::default())
}

fn collect_all_subordinates(anima_name: &str, animas: &[(String, Option<String>)]) -> Vec<String> {
    let mut result: HashSet<String> = HashSet::new();
    let mut queue: Vec<String> = vec![anima_name.to_string()];
    while let Some(current) = queue.pop() {
        for (sub_name, supervisor) in animas {
            if supervisor.as_deref() == Some(current.as_str()) && !result.contains(sub_name) {
                result.insert(sub_name.clone());
                queue.push(sub_name.clone());
            }
        }
    }
    let mut names: Vec<String> = result.into_iter().collect();
    names.sort();
    names
}

pub(crate) fn build_org_grants(anima_dir: &Path, data_dir: &Path) -> OrgGrants {
    let Ok(text) = fs::read_to_string(data_dir.join("config.json")) else {
        return OrgGrants::default();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return OrgGrants::default();
    };
    let Some(object) = value.as_object() else {
        return OrgGrants::default();
    };
    let Some(animas_obj) = object.get("animas").and_then(Value::as_object) else {
        return OrgGrants::default();
    };
    let mut animas: Vec<(String, Option<String>)> = Vec::new();
    for (name, cfg) in animas_obj {
        let Some(cfg_obj) = cfg.as_object() else {
            return OrgGrants::default();
        };
        let supervisor = match cfg_obj.get("supervisor") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return OrgGrants::default(),
        };
        animas.push((name.clone(), supervisor));
    }
    let anima_name = anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let animas_dir = data_dir.join("animas");
    let all_subs = collect_all_subordinates(&anima_name, &animas);
    let mut grants = OrgGrants::default();
    for sub_name in all_subs {
        let sub_dir = policy::resolve(&animas_dir.join(&sub_name));
        grants
            .subordinate_activity_dirs
            .push(sub_dir.join("activity_log"));
        for fname in [
            "cron.md",
            "HEARTBEAT.md",
            "status.json",
            "SOUL.md",
            "AGENTS.md",
        ] {
            grants
                .subordinate_management_files
                .push(sub_dir.join(fname));
        }
        for rel in [
            "IDENTITY.md",
            "SOUL.md",
            "AGENTS.md",
            "status.json",
            "state/current_state.md",
            "state/task_queue.jsonl",
        ] {
            grants.descendant_read_files.push(sub_dir.join(rel));
        }
        grants
            .descendant_read_dirs
            .push(sub_dir.join("state").join("plans"));
    }
    let my_supervisor = animas
        .iter()
        .find(|(name, _)| name == &anima_name)
        .and_then(|(_, supervisor)| supervisor.clone());
    for (peer_name, peer_sup) in &animas {
        if peer_name != &anima_name && peer_sup == &my_supervisor {
            let peer_dir = policy::resolve(&animas_dir.join(peer_name));
            grants
                .peer_activity_dirs
                .push(peer_dir.join("activity_log"));
        }
    }
    grants
}

pub(crate) fn is_debug_superuser(anima_dir: &Path) -> bool {
    let path = anima_dir.join("status.json");
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    match object.get("debug_superuser") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn build_file_context(
    anima_dir: &Path,
    data_dir: &Path,
    task_cwd: Option<&Path>,
    grants: &OrgGrants,
    superuser: bool,
    write: bool,
) -> Result<FileAccessContext> {
    let anima_root = policy::resolve(anima_dir);
    let data_root = policy::resolve(data_dir);
    if superuser {
        return Ok(FileAccessContext {
            anima_root,
            data_root,
            file_roots: vec!["/".to_string()],
            superuser: true,
            ..FileAccessContext::default()
        });
    }
    let permissions = resolve_mode_s_permissions(anima_dir)?;
    let denied_roots = resolve_denied_roots(anima_dir, &permissions.file_roots_denied);
    let write_roots = if write {
        let mut roots = effective_write_roots(anima_dir, &permissions.file_roots, task_cwd)?;
        let temp = policy::resolve(&std::env::temp_dir());
        if !roots.contains(&temp) {
            roots.push(temp);
        }
        let knowledge = policy::resolve(&data_root.join("common_knowledge"));
        if !roots.contains(&knowledge) {
            roots.push(knowledge);
        }
        let skills = policy::resolve(&data_root.join("common_skills"));
        if !roots.contains(&skills) {
            roots.push(skills);
        }
        if let Some(cache) = shared_tool_cache_write_root(anima_dir)
            && !roots.contains(&cache)
        {
            roots.push(cache);
        }
        roots
    } else {
        Vec::new()
    };
    Ok(FileAccessContext {
        anima_root,
        data_root,
        denied_roots,
        file_roots: permissions.file_roots,
        file_roots_readonly: permissions.file_roots_readonly,
        write_roots,
        subordinate_activity_dirs: grants
            .subordinate_activity_dirs
            .iter()
            .map(|p| policy::resolve(p))
            .collect(),
        subordinate_management_files: grants
            .subordinate_management_files
            .iter()
            .map(|p| policy::resolve(p))
            .collect(),
        peer_activity_dirs: grants
            .peer_activity_dirs
            .iter()
            .map(|p| policy::resolve(p))
            .collect(),
        subordinate_root_dirs: grants
            .subordinate_activity_dirs
            .iter()
            .map(|p| policy::resolve(p))
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect(),
        descendant_read_files: grants
            .descendant_read_files
            .iter()
            .map(|p| policy::resolve(p))
            .collect(),
        descendant_read_dirs: grants
            .descendant_read_dirs
            .iter()
            .map(|p| policy::resolve(p))
            .collect(),
        superuser: false,
    })
}

fn find_internal_cache_root(path: &str, anima_root: &Path) -> Option<PathBuf> {
    let requested = Path::new(path);
    let resolved = policy::resolve(requested);
    let lexical = policy::lexical_abs(requested);
    for candidate in [resolved, lexical] {
        let Ok(relative) = candidate.strip_prefix(anima_root) else {
            continue;
        };
        if let Some(Component::Normal(first)) = relative.components().next()
            && first == ".codex_home"
        {
            return Some(anima_root.join(".codex_home"));
        }
    }
    None
}

pub(crate) fn evaluate_file_access(
    path: &str,
    ctx: &FileAccessContext,
    write: bool,
) -> Option<FileDenyReason> {
    if path.is_empty() {
        return None;
    }
    let resolved = policy::resolve(Path::new(path));
    let anima_root = &ctx.anima_root;
    let data_root = &ctx.data_root;
    let root_config_path = data_root.join("config.json");
    let lexical_path = policy::lexical_abs(Path::new(path));
    if write && (resolved == root_config_path || lexical_path == root_config_path) {
        return Some(FileDenyReason::ProtectedFile {
            path: "config.json".to_string(),
        });
    }
    if write {
        let animas_root = data_root.join("animas");
        for candidate in [&resolved, &lexical_path] {
            let Ok(relative) = candidate.strip_prefix(&animas_root) else {
                continue;
            };
            let parts: Vec<&std::ffi::OsStr> =
                relative.components().map(|c| c.as_os_str()).collect();
            if parts.len() < 2 {
                continue;
            }
            let anima_relative: PathBuf = parts[1..].iter().collect();
            let rendered = anima_relative.to_string_lossy();
            if is_protected_relative(&rendered) {
                return Some(FileDenyReason::ProtectedFile {
                    path: rendered.into_owned(),
                });
            }
            if marker_in_parts(&anima_relative) {
                return Some(FileDenyReason::ProtectedDirectory {
                    path: PROTECTED_MARKER.to_string(),
                });
            }
        }
    }
    if write
        && resolved.starts_with(anima_root)
        && let Some(denial) = evaluate_protected_write(anima_root, &resolved)
    {
        return Some(denial);
    }
    if ctx.superuser {
        return None;
    }
    if !ctx.denied_roots.is_empty() && find_internal_cache_root(path, anima_root).is_some() {
        return Some(FileDenyReason::InternalCache);
    }
    if ctx
        .denied_roots
        .iter()
        .any(|root| resolved.starts_with(root))
    {
        return Some(FileDenyReason::DeniedRoot);
    }
    if write
        && resolved
            .file_name()
            .is_some_and(|name| name == "permissions.global.json")
        && resolved.starts_with(data_root)
    {
        return Some(FileDenyReason::GlobalPermissions);
    }
    if resolved.starts_with(anima_root) {
        if write && let Some(denial) = evaluate_protected_write(anima_root, &resolved) {
            return Some(denial);
        }
        return None;
    }
    if !write {
        if ctx
            .subordinate_activity_dirs
            .iter()
            .any(|dir| resolved.starts_with(dir))
        {
            return None;
        }
        if ctx
            .peer_activity_dirs
            .iter()
            .any(|dir| resolved.starts_with(dir))
        {
            return None;
        }
    }
    if ctx.subordinate_management_files.contains(&resolved) {
        return None;
    }
    if !write {
        if ctx.descendant_read_files.contains(&resolved) {
            return None;
        }
        if ctx
            .descendant_read_dirs
            .iter()
            .any(|dir| resolved.starts_with(dir))
        {
            return None;
        }
        if ctx.subordinate_root_dirs.contains(&resolved) {
            return None;
        }
    }
    let animas_root = anima_root.parent().unwrap_or(Path::new("/"));
    if resolved.starts_with(animas_root) && !resolved.starts_with(anima_root) {
        return Some(FileDenyReason::OtherAnima);
    }
    if !write {
        return None;
    }
    let readonly_roots: Vec<PathBuf> = ctx
        .file_roots_readonly
        .iter()
        .filter_map(|root| {
            let path = Path::new(root);
            path.is_absolute().then(|| policy::resolve(path))
        })
        .collect();
    if ctx
        .write_roots
        .iter()
        .any(|root| resolved.starts_with(root))
    {
        return None;
    }
    if ctx.file_roots.is_empty() {
        return Some(FileDenyReason::OutsideAllowedDirs);
    }
    if readonly_roots.iter().any(|root| resolved.starts_with(root)) {
        return Some(FileDenyReason::ReadonlyDir);
    }
    Some(FileDenyReason::OutsideAllowedDirs)
}

pub(crate) fn mode_s_file_access_error(
    file_path: &str,
    denial: Option<FileDenyReason>,
    write: bool,
) -> Option<String> {
    let denial = denial?;
    Some(match denial {
        FileDenyReason::InternalCache => {
            format!("Direct access to internal runtime cache is not allowed: '{file_path}'")
        }
        FileDenyReason::DeniedRoot => {
            format!("Access to denied directory is not allowed: {file_path}")
        }
        FileDenyReason::GlobalPermissions => {
            "permissions.global.json cannot be modified via Mode S tools".to_string()
        }
        FileDenyReason::ProtectedFile { path } => {
            let lower = path.to_lowercase();
            if PROMPT_FILES.iter().any(|name| lower.ends_with(name)) {
                format!(
                    "'{path}' is a protected file (root-owned setting); use write_memory_file with this path to update it"
                )
            } else {
                format!("'{path}' is a protected file and cannot be modified")
            }
        }
        FileDenyReason::ProtectedDirectory { path } => {
            format!("'{path}/' is a protected directory and cannot be modified")
        }
        FileDenyReason::OtherAnima => {
            format!("Access to other anima's directory is not allowed: {file_path}")
        }
        FileDenyReason::ReadonlyDir => {
            format!("Write access to read-only directory is not allowed: {file_path}")
        }
        FileDenyReason::OutsideAllowedDirs => {
            if write {
                format!("Write access outside configured file roots is not allowed: {file_path}")
            } else {
                format!("Read access outside configured file roots is not allowed: {file_path}")
            }
        }
    })
}

pub(crate) fn check_mode_s_file_access(
    file_path: &str,
    anima_dir: &Path,
    data_dir: &Path,
    write: bool,
    task_cwd: Option<&Path>,
) -> Option<String> {
    if file_path.is_empty() {
        return None;
    }
    let superuser = is_debug_superuser(anima_dir);
    let grants = if superuser {
        OrgGrants::default()
    } else {
        build_org_grants(anima_dir, data_dir)
    };
    let context = match build_file_context(anima_dir, data_dir, task_cwd, &grants, superuser, write)
    {
        Ok(context) => context,
        Err(_) => return Some("File permission check failed".to_string()),
    };
    let denial = evaluate_file_access(file_path, &context, write);
    mode_s_file_access_error(file_path, denial, write)
}
