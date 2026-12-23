// A user's explicit cron approval is an additional gate, never an override.
use crate::data::{self, Profile};
use anyhow::{Context, Result, ensure};
use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, Mutex},
};

fn yes() -> bool {
    true
}
fn default_file_roots() -> Vec<String> {
    vec!["/".into()]
}

#[derive(Deserialize)]
pub struct Rules {
    #[serde(default = "yes")]
    pub(crate) allow_all: bool,
    #[serde(default)]
    pub(crate) allow: Vec<String>,
    #[serde(default)]
    pub(crate) deny: Vec<String>,
}
impl Default for Rules {
    fn default() -> Self {
        Self {
            allow_all: true,
            allow: vec![],
            deny: vec![],
        }
    }
}
#[derive(Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub(crate) commands: Rules,
    #[serde(default)]
    pub(crate) external_tools: Rules,
    #[serde(default = "default_file_roots")]
    pub(crate) file_roots: Vec<String>,
    #[serde(default)]
    pub(crate) file_roots_denied: Vec<String>,
    #[serde(default)]
    pub(crate) file_roots_readonly: Vec<String>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            commands: Rules::default(),
            external_tools: Rules::default(),
            file_roots: default_file_roots(),
            file_roots_denied: vec![],
            file_roots_readonly: vec![],
        }
    }
}

pub(crate) fn lexical_abs(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn resolve_depth(path: &Path, depth: u8) -> PathBuf {
    let lexical = lexical_abs(path);
    let mut cur = lexical.clone();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(&cur) {
            let mut out = canon;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        if depth < 40
            && let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
            && let Ok(target) = fs::read_link(&cur)
        {
            let base = cur.parent().unwrap_or(Path::new("/"));
            let target_abs = if target.is_absolute() {
                target
            } else {
                base.join(target)
            };
            let mut out = resolve_depth(&target_abs, depth + 1);
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cur.file_name() else { break };
        tail.push(name.to_os_string());
        if !cur.pop() {
            break;
        }
    }
    let mut out = cur;
    for part in tail.iter().rev() {
        out.push(part);
    }
    out
}
// Equivalent to Python Path.resolve(strict=False), including nonexistent tails.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    resolve_depth(path, 0)
}
pub(crate) fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}
pub(crate) fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub(crate) fn parse_permissions_json(text: &str) -> Result<Policy> {
    let raw: Value = serde_json::from_str(text)?;
    ensure!(raw["commands"].is_object(), "incomplete policy");
    if let Some(external) = raw.get("external_tools") {
        ensure!(external.is_object(), "incomplete policy");
    }
    let mut pol: Policy = serde_json::from_str(text).context("invalid permissions.json")?;
    for root in pol
        .file_roots
        .iter()
        .chain(&pol.file_roots_readonly)
        .chain(&pol.file_roots_denied)
    {
        ensure!(
            !Path::new(root)
                .components()
                .any(|c| c == Component::ParentDir),
            "ambiguous policy root"
        );
    }
    let mut denied = Vec::with_capacity(pol.file_roots_denied.len());

    for raw in &pol.file_roots_denied {
        ensure!(
            !raw.contains('*') && !raw.contains('?') && !raw.contains('['),
            "invalid denied root"
        );
        let path = Path::new(raw);
        ensure!(path.is_absolute(), "denied root must be absolute");
        denied.push(resolve(path).to_string_lossy().into_owned());
    }
    pol.file_roots_denied = denied;
    Ok(pol)
}

pub(crate) fn parse_permissions_md(text: &str) -> Policy {
    let file_roots = md_file_roots(text);
    let commands = md_commands(text);
    let external_tools = md_external_tools(text);
    Policy {
        commands,
        external_tools,
        file_roots,
        file_roots_denied: vec![],
        file_roots_readonly: vec![],
    }
}
fn md_file_roots(text: &str) -> Vec<String> {
    let headers = [
        "ファイル操作",
        "読める場所",
        "File Operations",
        "Readable Locations",
    ];
    let mut in_section = false;
    let mut found = false;
    let mut roots = vec![];
    for line in text.lines() {
        let stripped = line.trim();
        if headers.iter().any(|h| stripped.contains(h)) {
            in_section = true;
            found = true;
            continue;
        }
        if in_section && stripped.starts_with('#') {
            break;
        }
        if in_section && stripped.starts_with('-') {
            let item = stripped
                .trim_start_matches(['-', ' '])
                .split(':')
                .next()
                .unwrap_or("")
                .trim();
            if item.starts_with('/') {
                roots.push(item.to_string());
            }
        }
    }
    if !roots.is_empty() {
        roots
    } else if found {
        vec![]
    } else {
        default_file_roots()
    }
}
fn md_commands(text: &str) -> Rules {
    let mut deny = vec![];
    let mut in_denied = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.contains("実行できないコマンド") || stripped.contains("Denied Commands")
        {
            in_denied = true;
            continue;
        }
        if in_denied && stripped.starts_with('#') {
            break;
        }
        if in_denied && !stripped.is_empty() {
            let item = stripped.trim_start_matches(['-', '*', ' ']);
            for part in item.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    deny.push(part.to_string());
                }
            }
        }
    }
    let mut allow = vec![];
    let mut in_allowed = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.contains("コマンド実行")
            || stripped.contains("実行できるコマンド")
            || stripped.contains("Executable Commands")
            || stripped.contains("Command Execution")
        {
            in_allowed = true;
            continue;
        }
        if in_allowed && stripped.starts_with('#') {
            break;
        }
        if in_allowed && stripped.starts_with('-') {
            let item = stripped
                .trim_start_matches(['-', ' '])
                .split(':')
                .next()
                .unwrap_or("")
                .trim();
            if !item.is_empty() && !item.starts_with('/') {
                allow.push(item.to_string());
            }
        }
    }
    if !allow.is_empty() {
        Rules {
            allow_all: false,
            allow,
            deny,
        }
    } else {
        Rules {
            allow_all: true,
            allow: vec![],
            deny,
        }
    }
}
fn md_external_tools(text: &str) -> Rules {
    if !text.contains("外部ツール") && !text.contains("External Tools") {
        return Rules::default();
    }
    let mut has_all = false;
    let mut allow = vec![];
    let mut deny = vec![];
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.is_empty() {
            continue;
        }
        let cleaned = stripped.trim_start_matches(['-', '*', ' ']);
        let Some((key, value)) = cleaned.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        let lower = value.to_lowercase();
        let truthy = matches!(lower.as_str(), "ok" | "yes" | "enabled" | "true")
            || value == "全権限"
            || value.starts_with("読み取り");
        let falsy = matches!(lower.as_str(), "no" | "deny" | "disabled" | "false");
        if key.eq_ignore_ascii_case("all") && truthy {
            has_all = true;
        } else if falsy {
            deny.push(key.to_string());
        } else if truthy {
            allow.push(key.to_string());
        }
    }
    if has_all {
        Rules {
            allow_all: true,
            allow,
            deny,
        }
    } else if !allow.is_empty() {
        Rules {
            allow_all: false,
            allow,
            deny,
        }
    } else {
        Rules {
            allow_all: true,
            allow: vec![],
            deny,
        }
    }
}

/// Load the per-anima policy used to build Codex sandbox permission rules.
/// v1 Codex setup accepts `permissions.json` documents that omit the
/// `commands` block (PermissionsConfig defaults it) and do not require a
/// local policy when only a global policy exists. Route through a tolerant
/// wrapper so the stricter cron command-policy parser stays unchanged.
pub(crate) fn codex_permissions(anima_dir: &Path) -> Result<Policy> {
    let dir = resolve(anima_dir);
    let json = dir.join("permissions.json");
    let exists = match fs::symlink_metadata(&json) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !exists {
        return load_command_permissions(&dir);
    }
    ensure!(!json.is_symlink(), "policy symlink");
    let text = data::read(&dir, "permissions.json")?;
    let mut raw: Value = serde_json::from_str(&text)?;
    if let Some(obj) = raw.as_object_mut()
        && !obj.contains_key("commands")
    {
        obj.insert(
            "commands".to_string(),
            serde_json::json!({"allow_all": true, "allow": [], "deny": []}),
        );
    }
    parse_permissions_json(&raw.to_string()).context("load permissions.json for codex")
}

/// Effective canonical write roots for Codex (v1 `effective_write_roots`), including task cwd.
pub(crate) fn codex_write_roots(
    anima_dir: &Path,
    policy: &Policy,
    task_cwd: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let anima_root = resolve(anima_dir);
    let data_root = anima_root
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut roots = effective_write_roots(anima_dir, &anima_root, &data_root, policy)?;
    if let Some(cwd) = task_cwd {
        let resolved = resolve(&expand_user(&cwd.to_string_lossy()));
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    Ok(roots)
}

/// Effective canonical denied roots including other companies (v1 `resolve_effective_denied_roots`).
pub(crate) fn codex_denied_roots(anima_dir: &Path, policy: &Policy) -> Vec<PathBuf> {
    let anima_root = resolve(anima_dir);
    let data_root = anima_root
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    effective_denied_roots(anima_dir, &anima_root, &data_root, policy)
}

/// Shared external-tool cache root (v1 `shared_tool_cache_write_root`).
pub(crate) fn codex_tool_cache_root(anima_dir: &Path) -> Option<PathBuf> {
    let data_dir = resolve(anima_dir).parent()?.parent()?.to_path_buf();
    let cache_root = data_dir.join("cache");
    if is_symlink(&cache_root) {
        return None;
    }
    if fs::create_dir_all(&cache_root).is_err() {
        return None;
    }
    let resolved = resolve(&cache_root);
    if resolved.parent() != Some(data_dir.as_path()) {
        return None;
    }
    Some(resolved)
}

/// Company name from status.json (v1 `read_anima_company`).
pub(crate) fn codex_status_company(anima_dir: &Path) -> Option<String> {
    status_company(anima_dir)
}

/// Load per-anima permissions for the command policy hook without the cron
/// policy's requirement that a missing local policy next to a global file errors.
pub(crate) fn load_command_permissions(dir: &Path) -> Result<Policy> {
    let json = dir.join("permissions.json");
    let json_exists = match fs::symlink_metadata(&json) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !json_exists && !dir.join("permissions.md").try_exists()? {
        return Ok(Policy::default());
    }
    let mut profile: Profile = serde_json::from_str(r#"{"model":"hook"}"#)?;
    profile.dir = dir.to_path_buf();
    load_permissions(&profile)
}

fn load_permissions(p: &Profile) -> Result<Policy> {
    let json = p.dir.join("permissions.json");
    let exists = match fs::symlink_metadata(&json) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if exists {
        ensure!(!json.is_symlink(), "policy symlink");
        let text = data::read(&p.dir, "permissions.json")?;
        return parse_permissions_json(&text);
    }
    let md = p.dir.join("permissions.md");
    if md.try_exists()? {
        ensure!(!md.is_symlink(), "policy symlink");
        let text = data::read(&p.dir, "permissions.md")?;
        ensure!(!text.trim().is_empty(), "empty policy");
        return Ok(parse_permissions_md(&text));
    }
    ensure!(
        !p.dir
            .parent()
            .and_then(Path::parent)
            .context("root")?
            .join("permissions.global.json")
            .try_exists()?,
        "missing local policy"
    );
    Ok(Policy::default())
}

#[derive(Clone)]
struct ExternalRootConfig {
    path: String,
    enabled: bool,
}
struct ConfigInfo {
    animas: Vec<(String, Option<String>)>,
    external_roots: Vec<ExternalRootConfig>,
    enclave: bool,
}
fn default_external_roots() -> Vec<ExternalRootConfig> {
    [
        "~/.claude/skills",
        "~/.codex/skills",
        "~/.grok/skills",
        "~/.agents/skills",
    ]
    .into_iter()
    .map(|path| ExternalRootConfig {
        path: path.into(),
        enabled: true,
    })
    .collect()
}
// None means the config could not be parsed (v1 catches this and drops org grants).
fn config_info(data_root: &Path) -> Option<ConfigInfo> {
    let path = data_root.join("config.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Some(ConfigInfo {
                animas: vec![],
                external_roots: default_external_roots(),
                enclave: false,
            });
        }
        Err(_) => return None,
    };
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let mut animas = vec![];
    if let Some(value) = obj.get("animas") {
        let map = value.as_object()?;
        for (name, cfg) in map {
            let cfg = cfg.as_object()?;
            let supervisor = match cfg.get("supervisor") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return None,
            };
            animas.push((name.clone(), supervisor));
        }
    }
    let mut external_roots = default_external_roots();
    if let Some(value) = obj.get("skills") {
        let skills = value.as_object()?;
        if let Some(value) = skills.get("external_roots") {
            let mut roots = vec![];
            for item in value.as_array()? {
                let item = item.as_object()?;
                let path = item.get("path")?.as_str()?.to_string();
                let enabled = match item.get("enabled") {
                    None => true,
                    Some(Value::Bool(v)) => *v,
                    Some(_) => return None,
                };
                roots.push(ExternalRootConfig { path, enabled });
            }
            external_roots = roots;
        }
    }
    let enclave = match obj.get("enclave") {
        None | Some(Value::Null) => false,
        Some(value) => {
            let map = value.as_object()?;
            match map.get("enabled") {
                None => false,
                Some(Value::Bool(v)) => *v,
                Some(_) => return None,
            }
        }
    };
    Some(ConfigInfo {
        animas,
        external_roots,
        enclave,
    })
}

fn status_company(anima_dir: &Path) -> Option<String> {
    let name = anima_dir.file_name()?.to_string_lossy().into_owned();
    if name.is_empty() {
        return None;
    }
    let root = resolve(anima_dir.parent()?);
    let candidate = resolve(&root.join(&name));
    if candidate.parent() != Some(root.as_path()) {
        return None;
    }
    let text = fs::read_to_string(candidate.join("status.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    match obj.get("company") {
        Some(Value::String(raw)) => {
            let company = raw.trim();
            if company.is_empty() {
                None
            } else {
                Some(company.to_string())
            }
        }
        _ => None,
    }
}

fn company_shared_write_root(
    anima_dir: &Path,
    anima_root: &Path,
    data_root: &Path,
) -> Option<PathBuf> {
    let company = status_company(anima_dir)?;
    let data_dir = anima_root.parent()?.parent()?;
    let companies_dir = resolve(&data_dir.join("companies"));
    let company_root = companies_dir.join(&company);
    if company_root.parent() != Some(companies_dir.as_path()) || is_symlink(&company_root) {
        return None;
    }
    let company_root = resolve(&company_root);
    if company_root.parent() != Some(companies_dir.as_path()) {
        return None;
    }
    let shared_root = company_root.join("shared");
    if is_symlink(&shared_root) {
        return None;
    }
    let shared_root = resolve(&shared_root);
    if shared_root.parent() != Some(company_root.as_path()) {
        return None;
    }
    let _ = data_root;
    Some(shared_root)
}
fn company_read_roots(anima_dir: &Path, anima_root: &Path, data_root: &Path) -> Vec<PathBuf> {
    let Some(shared_root) = company_shared_write_root(anima_dir, anima_root, data_root) else {
        return vec![];
    };
    let mut roots = vec![shared_root.clone()];
    if let Some(parent) = shared_root.parent() {
        for name in ["knowledge", "skills"] {
            let resource = parent.join(name);
            if !is_symlink(&resource) {
                roots.push(resolve(&resource));
            }
        }
    }
    roots
}
fn company_denied_roots(anima_dir: &Path, anima_root: &Path, data_root: &Path) -> Vec<PathBuf> {
    let Some(company) = status_company(anima_dir) else {
        return vec![];
    };
    let companies_dir = anima_root
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("companies"))
        .unwrap_or_else(|| data_root.join("companies"));
    let Ok(entries) = fs::read_dir(&companies_dir) else {
        return vec![];
    };
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    candidates.sort_by_key(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()));
    let mut denied = vec![];
    for candidate in candidates {
        if candidate.file_name().is_some_and(|n| n == company.as_str()) {
            continue;
        }
        if fs::metadata(&candidate).is_ok_and(|m| m.is_dir()) {
            denied.push(resolve(&candidate));
        }
    }
    denied
}
fn effective_denied_roots(
    anima_dir: &Path,
    anima_root: &Path,
    data_root: &Path,
    pol: &Policy,
) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = vec![];
    for raw in &pol.file_roots_denied {
        let root = resolve(Path::new(raw));
        if !merged.contains(&root) {
            merged.push(root);
        }
    }
    for root in company_denied_roots(anima_dir, anima_root, data_root) {
        if !merged.contains(&root) {
            merged.push(root);
        }
    }
    let roots = merged.clone();
    merged
        .into_iter()
        .filter(|root| {
            !roots
                .iter()
                .any(|other| other != root && root.starts_with(other))
        })
        .collect()
}
fn effective_write_roots(
    anima_dir: &Path,
    anima_root: &Path,
    data_root: &Path,
    pol: &Policy,
) -> Result<Vec<PathBuf>> {
    let mut roots = vec![];
    let company_shared = company_shared_write_root(anima_dir, anima_root, data_root);
    if let Some(shared) = &company_shared {
        fs::create_dir_all(shared)
            .with_context(|| format!("cannot create {}", shared.display()))?;
        roots.push(shared.clone());
    }
    for raw in &pol.file_roots {
        let resolved = resolve(&expand_user(raw));
        if resolved.starts_with(data_root)
            && !company_shared
                .as_ref()
                .is_some_and(|shared| resolved.starts_with(shared))
        {
            anyhow::bail!("file_roots inside data directory");
        }
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    Ok(roots)
}
fn absolute_roots(roots: &[String]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| Path::new(root).is_absolute())
        .map(|root| resolve(Path::new(root)))
        .collect()
}

fn has_protected_marker(path: &Path) -> bool {
    path.components()
        .any(|comp| matches!(comp, Component::Normal(name) if name == "activity_log"))
}
fn is_protected_file(path: &Path) -> bool {
    let rel = path.to_string_lossy().to_lowercase();
    matches!(
        rel.as_str(),
        "permissions.md"
            | "permissions.json"
            | "identity.md"
            | "soul.md"
            | "agents.md"
            | "bootstrap.md"
            | "injection.md"
            | "status.json"
            | "state/bm25_longterm_index.json"
            | "state/bm25_longterm_index.dirty"
    )
}

struct OrgGrants {
    subordinate_activity_dirs: Vec<PathBuf>,
    peer_activity_dirs: Vec<PathBuf>,
    management_files: Vec<PathBuf>,
    subordinate_root_dirs: Vec<PathBuf>,
    descendant_activity_dirs: Vec<PathBuf>,
    descendant_read_files: Vec<PathBuf>,
    descendant_read_dirs: Vec<PathBuf>,
}
impl OrgGrants {
    fn empty() -> Self {
        Self {
            subordinate_activity_dirs: vec![],
            peer_activity_dirs: vec![],
            management_files: vec![],
            subordinate_root_dirs: vec![],
            descendant_activity_dirs: vec![],
            descendant_read_files: vec![],
            descendant_read_dirs: vec![],
        }
    }
}
fn org_grants(cfg: Option<&ConfigInfo>, anima_name: &str, animas_root: &Path) -> OrgGrants {
    let Some(cfg) = cfg else {
        return OrgGrants::empty();
    };
    let mut grants = OrgGrants::empty();
    let my_supervisor = cfg
        .animas
        .iter()
        .find(|(name, _)| name == anima_name)
        .and_then(|(_, supervisor)| supervisor.clone());
    for (name, supervisor) in &cfg.animas {
        if supervisor.as_deref() == Some(anima_name) {
            grants
                .subordinate_activity_dirs
                .push(resolve(&animas_root.join(name).join("activity_log")));
        }
    }
    for (name, supervisor) in &cfg.animas {
        if name != anima_name && *supervisor == my_supervisor {
            grants
                .peer_activity_dirs
                .push(resolve(&animas_root.join(name).join("activity_log")));
        }
    }
    let mut descendants: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    seen.insert(anima_name.to_string());
    let mut frontier = vec![anima_name.to_string()];
    while !frontier.is_empty() {
        let mut next = vec![];
        for (name, supervisor) in &cfg.animas {
            if supervisor
                .as_deref()
                .is_some_and(|s| frontier.iter().any(|p| p == s))
                && seen.insert(name.clone())
            {
                descendants.push(name.clone());
                next.push(name.clone());
            }
        }
        frontier = next;
    }
    for name in descendants {
        let desc_dir = resolve(&animas_root.join(&name));
        grants
            .management_files
            .push(resolve(&desc_dir.join("cron.md")));
        grants
            .management_files
            .push(resolve(&desc_dir.join("HEARTBEAT.md")));
        grants.subordinate_root_dirs.push(desc_dir.clone());
        grants
            .descendant_activity_dirs
            .push(resolve(&desc_dir.join("activity_log")));
        for file in [
            "state/current_state.md",
            "status.json",
            "IDENTITY.md",
            "AGENTS.md",
            "state/task_queue.jsonl",
        ] {
            grants
                .descendant_read_files
                .push(resolve(&desc_dir.join(file)));
        }
        grants
            .descendant_read_dirs
            .push(resolve(&desc_dir.join("state/plans")));
    }
    grants
}

const CORE_TOOLS: &[&str] = &[
    "aws_collector",
    "call_human",
    "chatwork",
    "discord",
    "enclave",
    "github",
    "gmail",
    "google_calendar",
    "google_sheets",
    "google_tasks",
    "image_gen",
    "local_llm",
    "meeting",
    "notion",
    "slack",
    "transcribe",
    "web_search",
    "x_search",
];
const ENCLAVE_TOOLS: &[&str] = &[
    "enclave_aws",
    "enclave_progress",
    "enclave_records",
    "enclave_sql",
];
fn core_tools(cfg: Option<&ConfigInfo>) -> Vec<&'static str> {
    let mut tools: Vec<&'static str> = CORE_TOOLS.to_vec();
    if cfg.is_some_and(|cfg| cfg.enclave) {
        tools.extend_from_slice(ENCLAVE_TOOLS);
    }
    tools
}
fn gated_key(service: &str, action: &str) -> Option<&'static str> {
    let exact = match (service, action) {
        ("chatwork", "send") | ("chatwork", "upload") => Some("chatwork_send"),
        ("discord", "send") => Some("discord_send"),
        ("discord", "channel_post") => Some("discord_channel_post"),
        ("github", "comment") => Some("github_comment"),
        ("chatwork", "reply") => Some("chatwork_send"),
        ("github", "create-issue") => Some("github_create-issue"),
        ("github", "create-pr") => Some("github_create-pr"),
        ("gmail", "draft-update") => Some("gmail_draft-update"),
        ("gmail", "send") => Some("gmail_send"),
        ("google_sheets", "append") => Some("google_sheets_append"),
        ("google_sheets", "add_tabs") => Some("google_sheets_add_tabs"),
        ("slack", "send") => Some("slack_send"),
        ("slack", "channel_post") => Some("slack_channel_post"),
        ("slack", "channel_update") => Some("slack_channel_update"),
        _ => None,
    };
    if exact.is_some() {
        return exact;
    }
    let dashed = action.replace('_', "-");
    match (service, dashed.as_str()) {
        ("github", "create-issue") => Some("github_create-issue"),
        ("github", "create-pr") => Some("github_create-pr"),
        ("gmail", "draft-update") => Some("gmail_draft-update"),
        _ => None,
    }
}

pub fn external(p: &Profile, service: &str, action: &str, _write: bool) -> Result<()> {
    ensure!(
        p.dir.join("permissions.json").is_file() || p.dir.join("permissions.md").is_file(),
        "missing external permissions"
    );
    ensure!(
        gated_key(service, action).is_some()
            || matches!(
                (service, action),
                ("github", "issues" | "pulls" | "comments" | "runs" | "repo")
                    | ("slack", "channels")
                    | ("meeting", "join" | "board" | "chat" | "leave")
                    | ("chatwork", "me")
                    | ("chatwork", "messages")
                    | ("gmail", "unread")
                    | ("zoom", "notes")
                    | ("google_sheets", "read")
                    | ("discord", "guilds")
                    | ("google_calendar", "list")
                    | ("google_tasks", "tasklists")
            ),
        "unsupported action"
    );
    let pol = load_permissions(p)?;
    let anima_root = resolve(&p.dir);
    let data_root = anima_root
        .parent()
        .and_then(Path::parent)
        .context("data root")?;
    let cfg = config_info(data_root);
    ensure!(cfg.is_some(), "invalid config");
    let core = core_tools(cfg.as_ref());
    let r = &pol.external_tools;
    ensure!(
        !r.deny
            .iter()
            .any(|d| d == service || d == &format!("{service}_{action}")),
        "denied"
    );
    let permitted = if r.allow_all {
        core.contains(&service) || r.allow.iter().any(|a| a == service)
    } else if !r.allow.is_empty() {
        r.allow.iter().any(|a| a == service)
    } else {
        core.contains(&service)
    };
    ensure!(permitted, "not permitted");
    if let Some(key) = gated_key(service, action) {
        ensure!(
            r.allow.iter().any(|a| a == key) && !r.deny.iter().any(|d| d == key),
            "action gated"
        );
    }
    Ok(())
}

fn pattern(expr: &str, s: &str) -> Result<bool> {
    static CACHE: LazyLock<Mutex<HashMap<String, Regex>>> = LazyLock::new(Default::default);
    let mut c = CACHE.lock().unwrap();
    if !c.contains_key(expr) {
        if c.len() > 512 {
            c.clear()
        }
        c.insert(expr.into(), Regex::new(expr)?);
    }
    Ok(c[expr].is_match(s)?)
}
fn matches(s: &str, pattern: &str) -> Result<bool> {
    if let Some(re) = pattern.strip_prefix("re:") {
        return self::pattern(re, s);
    }
    Ok(s == pattern
        || s.starts_with(&format!("{pattern} "))
        || s.contains(&format!(" {pattern} "))
        || s.ends_with(&format!(" {pattern}")))
}
pub fn command(p: &Profile, cmd: &str) -> Result<()> {
    ensure!(!cmd.trim().is_empty(), "empty");
    if p.dir.as_os_str().is_empty() {
        anyhow::bail!("profile missing")
    }
    let root = p.dir.parent().and_then(Path::parent).context("root")?;
    if root.join("permissions.global.json").try_exists()? {
        let v: Value = serde_json::from_str(&data::read(root, "permissions.global.json")?)?;
        let obj = v.as_object().context("bad global rules")?;
        if let Some(commands) = obj.get("commands") {
            let commands = commands.as_object().context("bad global rules")?;
            if let Some(deny) = commands.get("deny") {
                for rule in deny.as_array().context("bad global rules")? {
                    let pat = rule
                        .get("pattern")
                        .and_then(Value::as_str)
                        .context("bad pattern")?;
                    ensure!(!pattern(pat, cmd)?, "global deny");
                }
            }
        }
    }
    let policy = load_permissions(p)?;
    let c = policy.commands;
    for part in cmd
        .split([';', '|', '&', '\n', '`', '(', ')'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        for d in &c.deny {
            ensure!(!matches(part, d)?, "command denied")
        }
        if !c.allow_all {
            let mut ok = false;
            for k in &c.allow {
                ok |= matches(part, k)?
            }
            ensure!(ok, "not allowed");
        }
    }
    Ok(())
}
pub fn check_work(p: &Profile, dir: &Path) -> Result<bool> {
    let json = p.dir.join("permissions.json");
    let exists = match fs::symlink_metadata(&json) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if !exists && !p.dir.join("permissions.md").is_file() {
        load_permissions(p)?;
        return Ok(false);
    }
    let pol = load_permissions(p)?;
    let dir = resolve(dir);
    for raw in pol
        .file_roots_denied
        .iter()
        .chain(pol.file_roots_readonly.iter())
    {
        let path = Path::new(raw);
        if path.is_absolute() {
            ensure!(!dir.starts_with(resolve(path)), "workspace denied")
        }
    }
    Ok(true)
}
pub fn file(p: &Profile, target: &Path, write: bool) -> Result<()> {
    ensure!(!target.as_os_str().is_empty(), "empty path");
    ensure!(target.is_absolute(), "absolute path required");
    ensure!(
        !target.components().any(|c| c == Component::ParentDir),
        "ambiguous target"
    );
    // Only a missing suffix is safe to append. Unresolvable links and permission
    // errors in existing components must not behave like a new file.
    for ancestor in target.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                ancestor.canonicalize()?;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }

    ensure!(
        p.dir.join("permissions.json").is_file() || p.dir.join("permissions.md").is_file(),
        "missing local policy"
    );
    let pol = load_permissions(p)?;
    let anima_root = resolve(&p.dir);
    let data_root = anima_root
        .parent()
        .and_then(Path::parent)
        .context("data root")?
        .to_path_buf();
    let cfg = config_info(&data_root);
    ensure!(cfg.is_some(), "invalid config");
    let anima_name = p
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let animas_root = data_root.join("animas");
    let denied_roots = effective_denied_roots(&p.dir, &anima_root, &data_root, &pol);
    let write_roots = if write {
        Some(effective_write_roots(
            &p.dir,
            &anima_root,
            &data_root,
            &pol,
        )?)
    } else {
        None
    };

    let resolved = resolve(target);
    let lexical = lexical_abs(target);
    let root_config = data_root.join("config.json");

    if write && (resolved == root_config || lexical == root_config) {
        anyhow::bail!("protected config.json");
    }
    if write {
        for candidate in [&resolved, &lexical] {
            let Ok(relative) = candidate.strip_prefix(&animas_root) else {
                continue;
            };
            if relative.components().count() < 2 {
                continue;
            }
            let anima_relative: PathBuf = relative.components().skip(1).collect();
            if is_protected_file(&anima_relative) {
                anyhow::bail!("protected file");
            }
            if has_protected_marker(&anima_relative) {
                anyhow::bail!("protected directory");
            }
        }
    }
    if write && resolved.starts_with(&anima_root) {
        let relative = resolved.strip_prefix(&anima_root).unwrap_or(Path::new(""));
        if is_protected_file(relative) {
            anyhow::bail!("protected file");
        }
        if has_protected_marker(relative) {
            anyhow::bail!("protected directory");
        }
    }
    if !denied_roots.is_empty() {
        for candidate in [&resolved, &lexical] {
            let Ok(relative) = candidate.strip_prefix(&anima_root) else {
                continue;
            };
            if relative
                .components()
                .next()
                .is_some_and(|c| matches!(c, Component::Normal(name) if name == ".codex_home"))
            {
                anyhow::bail!("internal cache");
            }
        }
    }
    if write
        && absolute_roots(&pol.file_roots_readonly)
            .iter()
            .any(|r| resolved.starts_with(r) || lexical.starts_with(r))
    {
        anyhow::bail!("readonly root")
    }
    if denied_roots
        .iter()
        .any(|root| resolved.starts_with(root) || lexical.starts_with(root))
    {
        anyhow::bail!("denied root");
    }
    if write
        && resolved
            .file_name()
            .is_some_and(|n| n == "permissions.global.json")
        && resolved.starts_with(&data_root)
    {
        anyhow::bail!("global permissions protected");
    }
    if resolved.starts_with(&anima_root) {
        if write {
            let relative = resolved.strip_prefix(&anima_root).unwrap_or(Path::new(""));
            if is_protected_file(relative) || has_protected_marker(relative) {
                anyhow::bail!("protected file");
            }
        }
        return Ok(());
    }

    let grants = org_grants(cfg.as_ref(), &anima_name, &animas_root);
    let under_any = |roots: &[PathBuf]| roots.iter().any(|root| resolved.starts_with(root));
    let equals_any = |roots: &[PathBuf]| roots.iter().any(|root| &resolved == root);
    if !write
        && (under_any(&grants.subordinate_activity_dirs)
            || under_any(&grants.descendant_activity_dirs)
            || under_any(&grants.peer_activity_dirs))
    {
        return Ok(());
    }
    if equals_any(&grants.management_files) {
        return Ok(());
    }
    if !write {
        let mut additional = vec![];
        for dir in [
            "shared",
            "common_knowledge",
            "common_skills",
            "reference",
            "company",
        ] {
            let path = data_root.join(dir);
            if path.exists() {
                additional.push(resolve(&path));
            }
        }
        additional.extend(company_read_roots(&p.dir, &anima_root, &data_root));
        if let Some(cfg) = &cfg {
            for root in &cfg.external_roots {
                if !root.enabled {
                    continue;
                }
                let path = resolve(&expand_user(&root.path));
                if path.exists() {
                    additional.push(path);
                }
            }
        }
        if equals_any(&grants.descendant_read_files)
            || under_any(&grants.descendant_read_dirs)
            || equals_any(&grants.subordinate_root_dirs)
            || under_any(&additional)
        {
            return Ok(());
        }
    }

    let boundary = anima_root.parent().context("animas root")?;
    if resolved.starts_with(boundary) && !resolved.starts_with(&anima_root) {
        anyhow::bail!("other anima");
    }

    if write {
        let write_roots = write_roots.as_deref().unwrap_or(&[]);
        if write_roots.iter().any(|root| resolved.starts_with(root)) {
            return Ok(());
        }
        if pol.file_roots.is_empty() {
            anyhow::bail!("outside allowed dirs");
        }
        if absolute_roots(&pol.file_roots_readonly)
            .iter()
            .any(|root| resolved.starts_with(root))
        {
            anyhow::bail!("readonly dir");
        }
        anyhow::bail!("outside allowed dirs");
    }
    let allowed_roots = absolute_roots(&pol.file_roots);
    if allowed_roots.iter().any(|root| resolved.starts_with(root)) {
        return Ok(());
    }
    if pol.file_roots.is_empty() {
        anyhow::bail!("outside allowed dirs");
    }
    if absolute_roots(&pol.file_roots_readonly)
        .iter()
        .any(|root| resolved.starts_with(root))
    {
        return Ok(());
    }
    anyhow::bail!("outside allowed dirs");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_and_protected_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let d = root.join("animas/example");
        fs::create_dir_all(&d)?;
        let mut p: Profile = serde_json::from_str(r#"{"model":"test","name":"example"}"#)?;
        p.dir = d.clone();
        let shared = root.join("shared");
        fs::create_dir(&shared)?;
        let permissions = d.join("permissions.json");
        let mut rules = serde_json::json!({"commands":{"allow_all":false,"allow":["printf"]},"external_tools":{"allow_all":true},"file_roots":[],"file_roots_readonly":[shared]});
        fs::write(&permissions, rules.to_string())?;
        file(&p, &d.join("notes.md"), true)?;
        file(&p, &shared.join("example"), false)?;
        assert!(file(&p, &shared.join("example"), true).is_err());
        assert!(file(&p, &d.join("IDENTITY.md"), true).is_err());
        assert!(file(&p, &root.join("config.json"), true).is_err());
        std::os::unix::fs::symlink(&shared, d.join("link"))?;
        assert!(file(&p, &d.join("link/example"), true).is_err());
        assert!(file(&p, &d.join("link/../example"), true).is_err());
        std::os::unix::fs::symlink("loop", d.join("loop"))?;
        assert!(file(&p, &d.join("loop/notes.md"), true).is_err());

        assert!(external(&p, "github", "unknown_action", true).is_err());
        command(&p, "printf test")?;
        rules["commands"]["deny"] = serde_json::json!(["printf"]);
        fs::write(&permissions, rules.to_string())?;
        assert!(command(&p, "printf test").is_err());
        fs::write(&permissions, "{}")?;
        assert!(command(&p, "printf test").is_err());
        Ok(())
    }
    #[test]
    fn layers() -> Result<()> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let d = root.join("animas/a");
        std::fs::create_dir_all(&d)?;
        let mut p: Profile = serde_json::from_str(r#"{"model":"test"}"#)?;
        p.dir = d.clone();
        std::fs::write(d.join("permissions.json"),serde_json::json!({"commands":{"allow_all":true,"deny":["stop","re:blocked"]},"external_tools":{"allow_all":true,"allow":["slack_send"],"deny":["slack_send"]},"file_roots":[root],"file_roots_denied":[d]}).to_string())?;
        assert!(command(&p, "printf ok").is_ok());
        assert!(command(&p, "printf ok && stop").is_err());
        assert!(command(&p, "blocked").is_err());
        assert!(external(&p, "slack", "send", true).is_err());
        assert!(external(&p, "github", "create-issue", true).is_err());
        external(&p, "github", "issues", false)?;
        assert!(external(&p, "google_sheets", "add_tabs", true).is_err());
        assert!(external(&p, "zoom", "notes", false).is_err());
        let mut policy: serde_json::Value =
            serde_json::from_slice(&fs::read(d.join("permissions.json"))?)?;
        policy["external_tools"]["allow"] = serde_json::json!(["google_sheets_add_tabs", "zoom"]);
        fs::write(d.join("permissions.json"), policy.to_string())?;
        external(&p, "google_sheets", "add_tabs", true)?;
        assert!(external(&p, "google_sheets", "append", true).is_err());
        external(&p, "zoom", "notes", false)?;
        assert!(external(&p, "zoom", "write", true).is_err());

        assert!(file(&p, &d.join("permissions.json"), false).is_err());
        std::fs::write(d.join("permissions.json"), "broken")?;
        assert!(command(&p, "printf ok").is_err());
        std::fs::remove_file(d.join("permissions.json"))?;
        std::fs::remove_dir(d)?;
        std::fs::remove_dir(root.join("animas"))?;
        std::fs::remove_dir(root)?;
        Ok(())
    }
}
