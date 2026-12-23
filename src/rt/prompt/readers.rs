//! Filesystem readers used by the v1 prompt builder groups 1-3.
//!
//! The implementations mirror the read-only parts of `MemoryManager`,
//! `core.org.company`, `core.notification.interactive`, `core.prompt.org_context`
//! and `core.config.file_access_policy` that groups 1-3 actually call.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde_json::{Map, Value};

use super::config::Config;

/// Injectable clock used by prompt assembly (v1 `now_local()` / `datetime.now(UTC)`).
#[derive(Debug, Clone)]
pub struct Clock {
    pub now: DateTime<FixedOffset>,
    pub zone_label: String,
}

impl Clock {
    pub fn new(now: DateTime<FixedOffset>, zone_label: impl Into<String>) -> Self {
        Self {
            now,
            zone_label: zone_label.into(),
        }
    }
}

/// A parsed datetime from an interaction record, preserving naive/aware semantics.
#[derive(Debug, Clone)]
pub struct ResolvedAt {
    naive: Option<NaiveDateTime>,
    aware: Option<DateTime<FixedOffset>>,
}

impl ResolvedAt {
    pub fn parse(input: &str) -> Option<Self> {
        let s = input.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(Self {
                naive: None,
                aware: Some(dt),
            });
        }
        let with_t = s.replacen(' ', "T", 1);
        if let Ok(dt) = DateTime::parse_from_str(&with_t, "%Y-%m-%dT%H:%M:%S%.f%:z") {
            return Some(Self {
                naive: None,
                aware: Some(dt),
            });
        }
        for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
            if let Ok(dt) = NaiveDateTime::parse_from_str(&with_t, fmt) {
                return Some(Self {
                    naive: Some(dt),
                    aware: None,
                });
            }
        }
        if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d")
            && let Some(dt) = date.and_hms_opt(0, 0, 0)
        {
            return Some(Self {
                naive: Some(dt),
                aware: None,
            });
        }
        None
    }

    /// UTC instant used for age filtering and sorting (naive is treated as UTC).
    pub fn utc(&self) -> DateTime<Utc> {
        if let Some(dt) = self.aware {
            dt.with_timezone(&Utc)
        } else if let Some(dt) = self.naive {
            dt.and_utc()
        } else {
            DateTime::<Utc>::UNIX_EPOCH
        }
    }

    /// Format in the app timezone like v1 `_format_resolved_at_local`.
    pub fn format_local(&self, clock: &Clock) -> String {
        let label = &clock.zone_label;
        if let Some(dt) = self.aware {
            let local = dt.with_timezone(clock.now.offset());
            format!("{} {label}", local.format("%Y-%m-%d %H:%M"))
        } else if let Some(naive) = self.naive {
            let offset = *clock.now.offset();
            let local = naive.and_local_timezone(offset).single();
            match local {
                Some(local) => format!("{} {label}", local.format("%Y-%m-%d %H:%M")),
                None => format!("{} {label}", naive.format("%Y-%m-%d %H:%M")),
            }
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Clone)]
pub struct Resolution {
    pub ts: String,
    /// `Some(s)` for a string resolver, `None` for null/non-string.
    pub resolver: Option<String>,
    /// True when the `resolver` key was absent (v1 default `"unknown"` only in display).
    pub resolver_missing: bool,
    /// `Some(s)` for string/missing issue, `None` for null/non-string issue.
    pub issue: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedInteraction {
    pub callback_id: String,
    pub anima_name: String,
    pub category: String,
    pub decision: String,
    pub actor: String,
    pub source: String,
    pub resolved_at: ResolvedAt,
}

#[derive(Debug, Clone, Default)]
pub struct AnimaInfo {
    pub supervisor: Option<String>,
    pub speciality: Option<String>,
    pub model: Option<String>,
    pub company: Option<String>,
    pub aliases: Vec<String>,
}

impl AnimaInfo {
    fn from_config(cfg: &super::config::AnimaConfig) -> Self {
        Self {
            supervisor: cfg.supervisor.clone(),
            speciality: cfg.speciality.clone(),
            model: cfg.model.clone(),
            company: cfg.company.clone(),
            aliases: cfg.aliases.clone(),
        }
    }
}

/// Resolve a path to its canonical absolute form, with a lexical fallback when
/// the target does not exist yet (mirrors Python `Path.resolve(strict=False)`).
pub fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(resolved) = fs::canonicalize(path) {
        return resolved;
    }
    let mut current = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !current.exists() {
        let Some(name) = current.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        tail.push(name);
        if !current.pop() {
            break;
        }
    }
    let mut base = fs::canonicalize(&current).unwrap_or_else(|_| {
        if current.is_absolute() {
            current.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&current))
                .unwrap_or(current.clone())
        }
    });
    for part in tail.iter().rev() {
        base.push(part);
    }
    normalize_lexical(&base)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

pub(crate) fn is_denied(resolved: &Path, denied_roots: &[PathBuf]) -> bool {
    denied_roots.iter().any(|root| resolved.starts_with(root))
}

pub(crate) fn visible_path(path: &Path, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    let resolved = resolve_path(path);
    if is_denied(&resolved, denied_roots) {
        None
    } else {
        Some(resolved)
    }
}

/// Port of v1 `MemoryManager._glob_host_readable(directory, "*.md")`.
/// Resolves the directory and each match through the host deny boundary,
/// sorts canonical result paths (optionally reversed), and returns them.
pub(crate) fn host_readable_glob_md(
    directory: &Path,
    anima_dir: &Path,
    data_dir: &Path,
    reverse: bool,
) -> Vec<PathBuf> {
    let denied_roots = load_denied_roots(anima_dir, data_dir);
    let Some(resolved_dir) = visible_path(directory, &denied_roots) else {
        return Vec::new();
    };
    if !resolved_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&resolved_dir) else {
        return Vec::new();
    };
    let mut readable = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|n| n.ends_with(".md")) {
            continue;
        }
        let resolved = resolve_path(&entry.path());
        if !is_denied(&resolved, &denied_roots) {
            readable.push(resolved);
        }
    }
    readable.sort();
    if reverse {
        readable.reverse();
    }
    readable
}

/// Read a file through the host deny boundary. `None` means denied/missing.
fn read_visible_file(path: &Path, denied_roots: &[PathBuf]) -> Option<String> {
    let resolved = resolve_path(path);
    if is_denied(&resolved, denied_roots) {
        return None;
    }
    if !resolved.exists() {
        return None;
    }
    Some(fs::read_to_string(&resolved).unwrap_or_default())
}

/// Canonical deny roots (configured + other companies), nested roots removed.
pub fn load_denied_roots(anima_dir: &Path, data_dir: &Path) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = Vec::new();
    let permissions = anima_dir.join("permissions.json");
    if permissions.is_file()
        && let Ok(text) = fs::read_to_string(&permissions)
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text)
        && let Some(roots) = obj.get("file_roots_denied").and_then(Value::as_array)
    {
        for root in roots {
            let Some(raw) = root.as_str() else {
                continue;
            };
            let path = Path::new(raw);
            if !path.is_absolute() || raw.chars().any(|c| matches!(c, '*' | '?' | '[')) {
                continue;
            }
            let resolved = resolve_path(path);
            if !merged.contains(&resolved) {
                merged.push(resolved);
            }
        }
    }

    let company = read_anima_company(anima_dir);
    if let Some(company) = company {
        let companies_dir = data_dir.join("companies");
        let mut candidates: Vec<PathBuf> = match fs::read_dir(&companies_dir) {
            Ok(entries) => entries.filter_map(|e| e.ok().map(|e| e.path())).collect(),
            Err(_) => Vec::new(),
        };
        candidates.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for candidate in candidates {
            if candidate.file_name().and_then(|n| n.to_str()) == Some(company.as_str()) {
                continue;
            }
            if candidate.is_dir() {
                let resolved = resolve_path(&candidate);
                if !merged.contains(&resolved) {
                    merged.push(resolved);
                }
            }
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

/// Python-compatible `strip_frontmatter` (`core/memory/frontmatter.py`).
pub fn strip_frontmatter(text: &str) -> String {
    if !text.starts_with("---") {
        return text.to_string();
    }
    let first_newline = text.find('\n').unwrap_or(text.len());
    let rest = if first_newline < text.len() {
        &text[first_newline + 1..]
    } else {
        ""
    };
    static FM_FENCE: OnceLock<Regex> = OnceLock::new();
    let fence =
        FM_FENCE.get_or_init(|| Regex::new(r"(?m)^---\s*$").expect("static frontmatter regex"));
    let Some(matched) = fence.find(rest) else {
        return text.to_string();
    };
    let body = &rest[matched.end()..];
    if let Some(stripped) = body.strip_prefix("\n\n") {
        stripped.to_string()
    } else if let Some(stripped) = body.strip_prefix('\n') {
        stripped.to_string()
    } else {
        body.to_string()
    }
}

fn read_memory_root(anima_dir: &Path, data_dir: &Path, rel: &str) -> String {
    let denied = load_denied_roots(anima_dir, data_dir);
    read_visible_file(&anima_dir.join(rel), &denied).unwrap_or_default()
}

fn read_with_frontmatter_strip(anima_dir: &Path, data_dir: &Path, rel: &str) -> String {
    let raw = read_memory_root(anima_dir, data_dir, rel);
    if !raw.is_empty() && raw.trim_start().starts_with("---") {
        strip_frontmatter(&raw)
    } else {
        raw
    }
}

pub fn read_identity(anima_dir: &Path, data_dir: &Path) -> String {
    read_with_frontmatter_strip(anima_dir, data_dir, "IDENTITY.md")
}

pub fn read_soul(anima_dir: &Path, data_dir: &Path) -> String {
    read_with_frontmatter_strip(anima_dir, data_dir, "SOUL.md")
}

pub fn read_injection(anima_dir: &Path, data_dir: &Path) -> String {
    read_with_frontmatter_strip(anima_dir, data_dir, "AGENTS.md")
}

pub fn read_specialty_prompt(anima_dir: &Path, data_dir: &Path) -> String {
    read_memory_root(anima_dir, data_dir, "specialty_prompt.md")
}

pub fn read_bootstrap(anima_dir: &Path, data_dir: &Path) -> String {
    read_memory_root(anima_dir, data_dir, "BOOTSTRAP.md")
}

pub fn read_current_state(anima_dir: &Path, data_dir: &Path) -> String {
    let state = read_memory_root(anima_dir, data_dir, "state/current_state.md");
    if state.is_empty() {
        "status: idle".to_string()
    } else {
        state
    }
}

pub fn read_status_object(anima_dir: &Path) -> Option<Map<String, Value>> {
    let path = anima_dir.join("status.json");
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.as_object().cloned()
}

/// Read `company` from status.json with v1's directory/file/JSON guards.
pub fn read_anima_company(anima_dir: &Path) -> Option<String> {
    if !anima_dir.is_dir() {
        return None;
    }
    let status = anima_dir.join("status.json");
    if !status.is_file() {
        return None;
    }
    let text = fs::read_to_string(&status).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let obj = value.as_object()?;
    let raw = obj.get("company")?.as_str()?;
    let company = raw.trim();
    if company.is_empty() {
        None
    } else {
        Some(company.to_string())
    }
}

fn status_string_field(anima_dir: &Path, key: &str) -> Option<String> {
    let obj = read_status_object(anima_dir)?;
    let raw = obj.get(key)?.as_str()?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

pub fn read_default_workspace_alias(anima_dir: &Path) -> String {
    status_string_field(anima_dir, "default_workspace").unwrap_or_default()
}

/// Resolve the anima's default workspace via `config.json` aliases/paths.
pub fn resolve_default_workspace(anima_dir: &Path, config: &Config) -> (Option<PathBuf>, String) {
    let alias = read_default_workspace_alias(anima_dir);
    if alias.is_empty() {
        return (None, String::new());
    }
    match resolve_workspace(&alias, config) {
        Some(path) => (Some(path), alias),
        None => (None, alias),
    }
}

fn norm_alias(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn workspace_hash(path: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(path.as_bytes());
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn expand_home(path: &str) -> PathBuf {
    if path == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn resolve_registered_dir(raw: &str) -> Option<PathBuf> {
    let path = PathBuf::from(raw);
    if path.is_dir() { Some(path) } else { None }
}

fn resolve_workspace(alias_or_path: &str, config: &Config) -> Option<PathBuf> {
    if alias_or_path.trim().is_empty() {
        return None;
    }
    let registry = &config.workspaces;

    if let Some((alias_part, hash_part)) = alias_or_path.rsplit_once('#') {
        for (reg_alias, reg_path) in registry {
            if reg_alias == alias_part && workspace_hash(reg_path) == hash_part {
                if let Some(path) = resolve_registered_dir(reg_path) {
                    return Some(path);
                }
                return None;
            }
        }
    }

    if let Some(reg_path) = registry.get(alias_or_path) {
        return resolve_registered_dir(reg_path);
    }

    let needle = norm_alias(alias_or_path);
    if !needle.is_empty() {
        let matches: Vec<(&String, &String)> = registry
            .iter()
            .filter(|(reg_alias, _)| norm_alias(reg_alias) == needle)
            .collect();
        if matches.len() == 1 {
            return resolve_registered_dir(matches[0].1);
        }
        if matches.len() > 1 {
            return None;
        }
    }

    for reg_path in registry.values() {
        if workspace_hash(reg_path) == alias_or_path {
            if let Some(path) = resolve_registered_dir(reg_path) {
                return Some(path);
            }
            return None;
        }
    }

    let expanded = expand_home(alias_or_path);
    let resolved = resolve_path(&expanded);
    if resolved.is_absolute() && resolved.is_dir() {
        Some(resolved)
    } else {
        None
    }
}

/// `_read_default_workspace` from v1 builder.
pub fn read_default_workspace(anima_dir: &Path, config: &Config) -> String {
    let (resolved, alias) = resolve_default_workspace(anima_dir, config);
    if alias.is_empty() {
        return String::new();
    }
    match resolved {
        Some(path) => {
            let path_str = path.to_string_lossy();
            crate::rt::assets::t(
                "builder.default_workspace",
                &[("path", path_str.as_ref()), ("alias", alias.as_str())],
            )
        }
        None => crate::rt::assets::t(
            "builder.default_workspace_unresolved",
            &[("alias", alias.as_str())],
        ),
    }
}

fn company_vision_path(anima_dir: &Path, data_dir: &Path) -> (PathBuf, String) {
    if let Some(company) = read_anima_company(anima_dir) {
        let companies_dir = resolve_path(&data_dir.join("companies"));
        let company_dir = resolve_path(&companies_dir.join(&company));
        if company_dir.parent() == Some(companies_dir.as_path()) {
            let vision = company_dir.join("vision.md");
            if vision.is_file() {
                let reference = vision.to_string_lossy().to_string();
                return (vision, reference);
            }
        }
    }
    let legacy = data_dir.join("company").join("vision.md");
    let resolved = resolve_path(&legacy);
    let reference = resolved.to_string_lossy().to_string();
    (resolved, reference)
}

pub fn read_company_vision(anima_dir: &Path, data_dir: &Path) -> String {
    let denied = load_denied_roots(anima_dir, data_dir);
    let (path, _) = company_vision_path(anima_dir, data_dir);
    read_visible_file(&path, &denied).unwrap_or_default()
}

pub fn read_company_vision_summary(anima_dir: &Path, data_dir: &Path) -> Option<(String, String)> {
    let denied = load_denied_roots(anima_dir, data_dir);
    let (vision_path, reference_path) = company_vision_path(anima_dir, data_dir);
    if !vision_path.is_file() {
        return None;
    }
    let summary_path = vision_path.with_file_name("vision_summary.md");
    let summary = read_visible_file(&summary_path, &denied)
        .unwrap_or_default()
        .trim()
        .to_string();
    if summary.is_empty() {
        None
    } else {
        Some((summary, reference_path))
    }
}

fn isoformat_local(dt: &DateTime<FixedOffset>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    let frac = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    let offset = dt.offset().local_minus_utc();
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    let hours = abs / 3600;
    let minutes = (abs % 3600) / 60;
    let seconds = abs % 60;
    if seconds == 0 {
        format!("{base}{frac}{sign}{hours:02}:{minutes:02}")
    } else {
        format!("{base}{frac}{sign}{hours:02}:{minutes:02}:{seconds:02}")
    }
}

pub fn read_resolutions(
    anima_dir: &Path,
    data_dir: &Path,
    clock: &Clock,
    days: i64,
) -> Vec<Resolution> {
    let denied = load_denied_roots(anima_dir, data_dir);
    let path = data_dir.join("shared").join("resolutions.jsonl");
    let content = read_visible_file(&path, &denied).unwrap_or_default();
    if content.is_empty() {
        return Vec::new();
    }
    let cutoff_dt = clock.now - Duration::days(days);
    let cutoff = isoformat_local(&cutoff_dt);
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(2000);
    let mut entries: Vec<Resolution> = Vec::new();
    for line in lines[start..].iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("");
        if ts < cutoff.as_str() {
            break;
        }
        let (resolver, resolver_missing) = match obj.get("resolver") {
            None => (None, true),
            Some(Value::String(s)) => (Some(s.clone()), false),
            Some(_) => (None, false),
        };
        let issue = match obj.get("issue") {
            None => Some(String::new()),
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => None,
        };
        entries.push(Resolution {
            ts: ts.to_string(),
            resolver,
            resolver_missing,
            issue,
        });
    }
    entries.reverse();
    entries
}

fn get_company(animas_dir: &Path, anima_name: &str) -> Option<String> {
    if anima_name.is_empty() {
        return None;
    }
    let root = resolve_path(animas_dir);
    let candidate = resolve_path(&root.join(anima_name));
    if candidate.parent() != Some(root.as_path()) {
        return None;
    }
    read_anima_company(&candidate)
}

pub fn filter_resolutions_by_company(
    anima_dir: &Path,
    resolutions: Vec<Resolution>,
) -> Vec<Resolution> {
    let animas_dir = anima_dir.parent().unwrap_or(anima_dir);
    let company = read_anima_company(anima_dir);
    let mut cache: HashMap<Option<String>, Option<String>> = HashMap::new();
    let mut out = Vec::new();
    for resolution in resolutions {
        let resolver = resolution.resolver.clone();
        let resolver_key = resolver.as_deref().unwrap_or("");
        let resolved_company = if let Some(cached) = cache.get(&resolver) {
            cached.clone()
        } else {
            let computed = get_company(animas_dir, resolver_key);
            cache.insert(resolver, computed.clone());
            computed
        };
        if resolved_company == company {
            out.push(resolution);
        }
    }
    out
}

pub fn scan_all_animas(
    animas_dir: &Path,
    data_dir: &Path,
    denied_roots: &[PathBuf],
) -> BTreeMap<String, AnimaInfo> {
    let Some(resolved_animas_dir) = visible_path(animas_dir, denied_roots) else {
        return BTreeMap::new();
    };

    let config_path = resolved_animas_dir
        .parent()
        .unwrap_or(&resolved_animas_dir)
        .join("config.json");
    let loaded_config = if visible_path(&config_path, denied_roots).is_some() {
        Config::try_load(data_dir).ok()
    } else {
        None
    };
    let config_animas = loaded_config
        .as_ref()
        .map(|cfg| cfg.animas.clone())
        .unwrap_or_default();

    let mut result: BTreeMap<String, AnimaInfo> = BTreeMap::new();
    if !resolved_animas_dir.is_dir() {
        for (name, cfg) in &config_animas {
            result.insert(name.clone(), AnimaInfo::from_config(cfg));
        }
        return result;
    }

    let mut dirs: Vec<PathBuf> = match fs::read_dir(&resolved_animas_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect(),
        Err(_) => Vec::new(),
    };
    dirs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    for unresolved_dir in dirs {
        let Some(d) = visible_path(&unresolved_dir, denied_roots) else {
            continue;
        };
        let Some(name_os) = d.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().to_string();
        if !d.is_dir() || name.starts_with('.') || name.starts_with('_') || name.starts_with("tmp")
        {
            continue;
        }
        let Some(identity_path) = visible_path(&d.join("IDENTITY.md"), denied_roots) else {
            continue;
        };
        if !identity_path.is_file() {
            continue;
        }

        let mut supervisor: Option<String> = None;
        let mut speciality: Option<String> = None;
        let mut role: Option<String> = None;
        let mut model: Option<String> = None;
        let company = read_anima_company(&d);

        let mut status_has_supervisor = false;
        let mut status_has_speciality = false;
        if let Some(status_path) = visible_path(&d.join("status.json"), denied_roots)
            && status_path.exists()
            && let Ok(text) = fs::read_to_string(&status_path)
            && let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&text)
        {
            if let Some(value) = data.get("supervisor") {
                status_has_supervisor = true;
                supervisor = truthy_string(value);
            }
            if let Some(value) = data.get("speciality") {
                status_has_speciality = true;
                speciality = truthy_string(value);
            }
            role = data.get("role").and_then(truthy_string);
            model = data.get("model").and_then(truthy_string);
        }

        if let Some(cfg) = config_animas.get(&name) {
            if !status_has_supervisor && cfg.supervisor.is_some() {
                supervisor = cfg.supervisor.clone();
            }
            if !status_has_speciality && cfg.speciality.is_some() {
                speciality = cfg.speciality.clone();
            }
        }
        if speciality.as_deref().is_none_or(str::is_empty)
            && let Some(role_value) = role
            && !role_value.is_empty()
        {
            speciality = Some(role_value);
        }
        let aliases = config_animas
            .get(&name)
            .map(|cfg| cfg.aliases.clone())
            .unwrap_or_default();

        result.insert(
            name,
            AnimaInfo {
                supervisor,
                speciality,
                model,
                company,
                aliases,
            },
        );
    }

    for (name, cfg) in &config_animas {
        if result.contains_key(name) {
            continue;
        }
        let Some(config_anima_dir) = visible_path(&resolved_animas_dir.join(name), denied_roots)
        else {
            continue;
        };
        let mut info = AnimaInfo::from_config(cfg);
        info.company = read_anima_company(&config_anima_dir);
        result.insert(name.clone(), info);
    }
    result
}

fn truthy_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

pub fn filter_company_visible_animas(
    anima_dir: &Path,
    all_animas: BTreeMap<String, AnimaInfo>,
) -> BTreeMap<String, AnimaInfo> {
    let Some(company) = read_anima_company(anima_dir) else {
        return all_animas;
    };
    let mut visible: BTreeMap<String, AnimaInfo> = all_animas
        .into_iter()
        .filter(|(_, info)| {
            info.company.is_none() || info.company.as_deref() == Some(company.as_str())
        })
        .collect();
    let names: BTreeSet<String> = visible.keys().cloned().collect();
    for info in visible.values_mut() {
        if let Some(supervisor) = info.supervisor.as_deref()
            && !names.contains(supervisor)
        {
            info.supervisor = None;
        }
    }
    visible
}

pub fn related_resolution_resolvers(anima_dir: &Path, data_dir: &Path) -> BTreeSet<String> {
    let mut related = BTreeSet::new();
    let Some(anima_name_os) = anima_dir.file_name() else {
        return related;
    };
    let anima_name = anima_name_os.to_string_lossy().to_string();
    related.insert(anima_name.clone());

    let denied = load_denied_roots(anima_dir, data_dir);
    let animas_dir = anima_dir.parent().unwrap_or(anima_dir);
    let all_animas = scan_all_animas(animas_dir, data_dir, &denied);
    let visible = filter_company_visible_animas(anima_dir, all_animas);
    let Some(current) = visible.get(&anima_name) else {
        return related;
    };
    if let Some(supervisor) = current.supervisor.as_deref()
        && !supervisor.is_empty()
    {
        related.insert(supervisor.to_string());
    }
    for (name, info) in &visible {
        if info.supervisor.as_deref() == Some(anima_name.as_str()) {
            related.insert(name.clone());
        }
    }
    related
}

pub fn filter_relevant_resolutions(
    anima_dir: &Path,
    data_dir: &Path,
    resolutions: Vec<Resolution>,
) -> Vec<Resolution> {
    let related = related_resolution_resolvers(anima_dir, data_dir);
    resolutions
        .into_iter()
        .filter(|resolution| {
            resolution
                .resolver
                .as_deref()
                .map(|resolver| related.contains(resolver))
                .unwrap_or(false)
        })
        .collect()
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

struct ParsedResult {
    callback_id: String,
    decision: String,
    actor: String,
    source: String,
    resolved_at: ResolvedAt,
}

fn parse_result(blob: &Map<String, Value>) -> Option<ParsedResult> {
    let callback_id = blob.get("callback_id")?.as_str()?.to_string();
    let decision = blob.get("decision")?.as_str()?.to_string();
    let actor = blob.get("actor")?.as_str()?.to_string();
    let source = blob.get("source")?.as_str()?.to_string();
    let resolved_at_raw = blob.get("resolved_at")?.as_str()?;
    let resolved_at = ResolvedAt::parse(resolved_at_raw)?;
    Some(ParsedResult {
        callback_id,
        decision,
        actor,
        source,
        resolved_at,
    })
}

fn parse_request(blob: &Map<String, Value>) -> Option<(String, String)> {
    blob.get("callback_id")?.as_str()?;
    let anima_name = blob.get("anima_name")?.as_str()?.to_string();
    let category = blob.get("category")?.as_str()?.to_string();
    let options = blob.get("options")?.as_array()?;
    if options.iter().any(|option| !option.is_string()) {
        return None;
    }
    let created_at = blob.get("created_at")?.as_str()?;
    ResolvedAt::parse(created_at)?;
    blob.get("approval_token")?.as_str()?;
    if let Some(allowed_users) = blob.get("allowed_users")
        && !allowed_users.is_object()
    {
        return None;
    }
    if let Some(message_ts) = blob.get("message_ts")
        && !message_ts.is_object()
    {
        return None;
    }
    if let Some(metadata) = blob.get("metadata")
        && !metadata.is_object()
    {
        return None;
    }
    Some((anima_name, category))
}

/// Sync counterpart of `list_resolved_for_anima_resilient` (including age filter/sort).
pub fn list_resolved_for_anima(
    data_dir: &Path,
    anima_name: &str,
    within_hours: i64,
    clock: &Clock,
) -> Vec<ResolvedInteraction> {
    let path = data_dir.join("run").join("interaction_map.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    if text.trim().is_empty() {
        return Vec::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(entries) = root.get("entries").and_then(Value::as_object) else {
        return Vec::new();
    };

    let now_utc = clock.now.with_timezone(&Utc);
    let window_s = within_hours.max(0) as f64 * 3600.0;
    let mut out = Vec::new();

    for entry in entries.values() {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if !entry_obj.get("resolved").map(is_truthy).unwrap_or(false) {
            continue;
        }
        let Some(req_blob) = entry_obj.get("request").and_then(Value::as_object) else {
            continue;
        };
        let Some(result_blob) = entry_obj.get("result").and_then(Value::as_object) else {
            continue;
        };
        let Some((req_anima, category)) = parse_request(req_blob) else {
            continue;
        };
        let Some(result) = parse_result(result_blob) else {
            continue;
        };
        if req_anima != anima_name {
            continue;
        }
        let ra_utc = result.resolved_at.utc();
        let delta = now_utc - ra_utc;
        let mut age_s = delta
            .num_microseconds()
            .map(|micros| micros as f64 / 1_000_000.0)
            .unwrap_or_else(|| delta.num_seconds() as f64);
        if age_s < 0.0 {
            age_s = 0.0;
        }
        if age_s > window_s {
            continue;
        }
        out.push(ResolvedInteraction {
            callback_id: result.callback_id,
            anima_name: req_anima,
            category,
            decision: result.decision,
            actor: result.actor,
            source: result.source,
            resolved_at: result.resolved_at,
        });
    }
    out.sort_by_key(|item| std::cmp::Reverse(item.resolved_at.utc()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_frontmatter_like_v1() {
        let raw = "---\ntitle: x\n---\n\nBody\n";
        assert_eq!(strip_frontmatter(raw), "Body\n");
        assert_eq!(strip_frontmatter("plain"), "plain");
        assert_eq!(strip_frontmatter("---\nno close"), "---\nno close");
    }

    #[test]
    fn parses_and_formats_resolved_at() {
        let aware = ResolvedAt::parse("2026-03-14T07:00:00Z").expect("parse");
        let clock = Clock::new(
            DateTime::parse_from_rfc3339("2026-03-15T10:30:00+09:00").expect("clock"),
            "JST",
        );
        assert_eq!(aware.format_local(&clock), "2026-03-14 16:00 JST");
        let naive = ResolvedAt::parse("2026-03-14T16:00:00").expect("parse naive");
        assert_eq!(naive.format_local(&clock), "2026-03-14 16:00 JST");
    }

    #[test]
    fn isoformat_has_colon_offset_and_microseconds() {
        let dt = DateTime::parse_from_rfc3339("2026-03-08T10:30:00.123456+09:00").expect("dt");
        assert_eq!(isoformat_local(&dt), "2026-03-08T10:30:00.123456+09:00");
    }

    fn write_status(anima_dir: &Path, value: &serde_json::Value) {
        fs::create_dir_all(anima_dir).expect("anima dir");
        fs::write(
            anima_dir.join("status.json"),
            serde_json::to_string(value).expect("serialize status"),
        )
        .expect("write status");
    }

    #[test]
    fn resolves_default_workspace_alias_and_unresolved() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let anima_dir = data_dir.join("animas").join("mika");
        let ws_dir = data_dir.join("project-a");
        fs::create_dir_all(&ws_dir).expect("workspace dir");
        write_status(
            &anima_dir,
            &serde_json::json!({"default_workspace": "project-a"}),
        );

        let mut config = Config::default();
        config.workspaces.insert(
            "project-a".to_string(),
            ws_dir.to_string_lossy().to_string(),
        );

        let expected = crate::rt::assets::t(
            "builder.default_workspace",
            &[
                ("path", ws_dir.to_string_lossy().as_ref()),
                ("alias", "project-a"),
            ],
        );
        assert_eq!(read_default_workspace(&anima_dir, &config), expected);

        // Normalized alias matching is unique-only; the display alias stays verbatim.
        write_status(
            &anima_dir,
            &serde_json::json!({"default_workspace": "PROJECT A"}),
        );
        let expected_normalized = crate::rt::assets::t(
            "builder.default_workspace",
            &[
                ("path", ws_dir.to_string_lossy().as_ref()),
                ("alias", "PROJECT A"),
            ],
        );
        assert_eq!(
            read_default_workspace(&anima_dir, &config),
            expected_normalized
        );

        // alias#hash8 and hash-only resolution both find the registered entry.
        let hash = workspace_hash(&ws_dir.to_string_lossy());
        write_status(
            &anima_dir,
            &serde_json::json!({"default_workspace": format!("project-a#{hash}")}),
        );
        let expected_qualified = crate::rt::assets::t(
            "builder.default_workspace",
            &[
                ("path", ws_dir.to_string_lossy().as_ref()),
                ("alias", format!("project-a#{hash}").as_str()),
            ],
        );
        assert_eq!(
            read_default_workspace(&anima_dir, &config),
            expected_qualified
        );

        write_status(
            &anima_dir,
            &serde_json::json!({"default_workspace": "missing-alias"}),
        );
        let expected_unresolved = crate::rt::assets::t(
            "builder.default_workspace_unresolved",
            &[("alias", "missing-alias")],
        );
        assert_eq!(
            read_default_workspace(&anima_dir, &config),
            expected_unresolved
        );

        // Direct absolute directory paths resolve with canonicalization.
        write_status(
            &anima_dir,
            &serde_json::json!({"default_workspace": ws_dir.to_string_lossy()}),
        );
        let canonical_ws = resolve_path(&ws_dir);
        let expected_direct = crate::rt::assets::t(
            "builder.default_workspace",
            &[
                ("path", canonical_ws.to_string_lossy().as_ref()),
                ("alias", ws_dir.to_string_lossy().as_ref()),
            ],
        );
        assert_eq!(read_default_workspace(&anima_dir, &config), expected_direct);

        write_status(&anima_dir, &serde_json::json!({"default_workspace": "  "}));
        assert_eq!(read_default_workspace(&anima_dir, &config), "");
    }

    #[test]
    fn filters_resolutions_by_company_and_related_scope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let mika = data_dir.join("animas").join("mika");
        let taro = data_dir.join("animas").join("taro");
        let bei = data_dir.join("animas").join("bei");
        write_status(&mika, &serde_json::json!({"company": "sora"}));
        write_status(
            &taro,
            &serde_json::json!({"company": "sora", "supervisor": "mika"}),
        );
        write_status(
            &bei,
            &serde_json::json!({"company": "ku", "supervisor": "mika"}),
        );
        for dir in [&mika, &taro, &bei] {
            fs::write(dir.join("IDENTITY.md"), "hello").expect("identity");
        }

        let resolution = |resolver: Option<&str>| Resolution {
            ts: "2026-03-15T08:00:00+09:00".to_string(),
            resolver: resolver.map(str::to_string),
            resolver_missing: false,
            issue: Some("task".to_string()),
        };
        let resolutions = vec![
            resolution(Some("mika")),
            resolution(Some("taro")),
            resolution(Some("bei")),
            resolution(Some("ghost")),
            resolution(None),
        ];
        let filtered = filter_resolutions_by_company(&mika, resolutions);
        let resolvers: Vec<Option<&str>> = filtered
            .iter()
            .map(|item| item.resolver.as_deref())
            .collect();
        assert_eq!(resolvers, vec![Some("mika"), Some("taro")]);

        let related = related_resolution_resolvers(&mika, data_dir);
        assert!(related.contains("mika"));
        assert!(related.contains("taro"));
        assert!(!related.contains("bei"));
        assert!(!related.contains("ghost"));
    }

    #[test]
    fn loads_denied_roots_and_drops_nested_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let anima = data_dir.join("animas").join("mika");
        write_status(&anima, &serde_json::json!({"company": "sora"}));
        let denied_outer = data_dir.join("secret");
        let denied_nested = denied_outer.join("inner");
        fs::create_dir_all(&denied_nested).expect("denied dirs");
        fs::create_dir_all(data_dir.join("companies").join("sora")).expect("own company");
        fs::create_dir_all(data_dir.join("companies").join("ku")).expect("other company");
        fs::write(
            anima.join("permissions.json"),
            serde_json::json!({
                "file_roots_denied": [
                    denied_outer.to_string_lossy(),
                    denied_nested.to_string_lossy(),
                    "relative/path",
                    format!("{}/*", denied_outer.to_string_lossy()),
                ]
            })
            .to_string(),
        )
        .expect("permissions");

        let roots = load_denied_roots(&anima, data_dir);
        assert_eq!(
            roots,
            vec![
                resolve_path(&denied_outer),
                resolve_path(&data_dir.join("companies").join("ku")),
            ]
        );
    }

    #[test]
    fn reads_company_vision_summary_only_when_summary_is_nonempty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let anima_dir = data_dir.join("animas").join("mika");
        let company_dir = data_dir.join("companies").join("sora");
        fs::create_dir_all(&company_dir).expect("company dir");
        write_status(&anima_dir, &serde_json::json!({"company": "sora"}));
        fs::write(
            company_dir.join("vision.md"),
            "# Vision
long vision body",
        )
        .expect("vision");
        assert!(read_company_vision_summary(&anima_dir, data_dir).is_none());

        fs::write(
            company_dir.join("vision_summary.md"),
            "  short company vision summary  \n",
        )
        .expect("summary");
        let (summary, reference) =
            read_company_vision_summary(&anima_dir, data_dir).expect("summary tuple");
        assert_eq!(summary.trim(), "short company vision summary");
        let expected_path = resolve_path(&company_dir).join("vision.md");
        assert_eq!(reference, expected_path.to_string_lossy());
        assert_eq!(
            read_company_vision(&anima_dir, data_dir),
            "# Vision
long vision body"
        );
    }
}
