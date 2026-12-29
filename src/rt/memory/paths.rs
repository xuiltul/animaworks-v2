use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::rt::config::Config;
use crate::rt::state::read_status;

pub(crate) const IDENTITY_FILE: &str = "IDENTITY.md";
pub(crate) const AGENTS_FILE: &str = "AGENTS.md";
pub(crate) const BOOTSTRAP_FILE: &str = "BOOTSTRAP.md";
pub(crate) const HEARTBEAT_FILE: &str = "HEARTBEAT.md";
pub(crate) const LEGACY_IDENTITY: &str = "identity.md";
pub(crate) const LEGACY_RENAMES: &[(&str, &str)] = &[
    ("injection.md", AGENTS_FILE),
    ("heartbeat.md", HEARTBEAT_FILE),
    ("bootstrap.md", BOOTSTRAP_FILE),
];

#[derive(Debug, Clone)]
pub(crate) struct CompanyInfo {
    pub name: String,
    pub root: PathBuf,
    pub knowledge_dir: PathBuf,
    pub skills_dir: PathBuf,
}

/// Python `Path.resolve(strict=False)`: resolve symlinks in the longest existing prefix and
/// append the rest, so a file that does not exist yet under a symlinked directory (for example
/// a DATA dir behind a link, or macOS `/var` -> `/private/var`) still lands under the resolved
/// anima root, as in v1.
pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    let absolute = lexical_absolute(path);
    let mut existing = absolute.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            return rest
                .iter()
                .rev()
                .fold(canonical, |acc, part| acc.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return absolute,
        }
    }
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn read_company(anima_dir: &Path) -> Option<String> {
    if !anima_dir.is_dir() {
        return None;
    }
    let status = read_status(anima_dir);
    let raw = status.get("company")?.as_str()?;
    let company = raw.trim();
    if company.is_empty()
        || company == "."
        || company == ".."
        || Path::new(company).components().count() != 1
        || company.contains('\\')
    {
        return None;
    }
    Some(company.to_string())
}

pub(crate) fn company_resources(anima_dir: &Path, data_dir: &Path) -> Option<CompanyInfo> {
    let company = read_company(anima_dir)?;
    let companies_dir = resolve_path(&data_dir.join("companies"));
    let root = resolve_path(&companies_dir.join(&company));
    if !root.starts_with(&companies_dir) {
        return None;
    }
    Some(CompanyInfo {
        name: company,
        knowledge_dir: root.join("knowledge"),
        skills_dir: root.join("skills"),
        root,
    })
}

pub(crate) fn normalize_memory_path(
    raw: &str,
    anima_dir: &Path,
    data_dir: &Path,
) -> (String, Option<String>) {
    let original = raw;
    let mut raw = raw.trim().to_string();
    while raw.contains("//") {
        raw = raw.replace("//", "/");
    }
    if raw.ends_with('/') && raw != "/" {
        raw.pop();
    }
    while raw.starts_with("./") {
        raw = raw[2..].to_string();
    }

    if !raw.starts_with('/') && !raw.contains("..") {
        return (raw, None);
    }

    let prefix_dirs = [
        "common_knowledge/",
        "reference/",
        "common_skills/",
        "companies/",
        "external/",
    ];
    if prefix_dirs.iter().any(|p| raw.starts_with(p)) && raw.contains("..") {
        return (raw, None);
    }

    let resolved = if raw.starts_with('/') {
        resolve_path(Path::new(&raw))
    } else {
        resolve_path(&anima_dir.join(&raw))
    };
    let anima_resolved = resolve_path(anima_dir);
    let animas_dir = anima_resolved
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| anima_resolved.clone());

    if let Ok(rel) = resolved.strip_prefix(&anima_resolved) {
        let rel = rel.to_string_lossy().replace('\\', "/");
        return (rel, None);
    }
    if let Ok(rel) = resolved.strip_prefix(&animas_dir) {
        return (
            format!("../{}", rel.to_string_lossy().replace('\\', "/")),
            None,
        );
    }

    for (dir, prefix) in [
        (data_dir.join("common_knowledge"), "common_knowledge"),
        (data_dir.join("reference"), "reference"),
        (data_dir.join("common_skills"), "common_skills"),
    ] {
        let root = resolve_path(&dir);
        if let Ok(rel) = resolved.strip_prefix(&root) {
            return (
                format!("{prefix}/{}", rel.to_string_lossy().replace('\\', "/")),
                None,
            );
        }
    }

    if let Some(company) = company_resources(anima_dir, data_dir)
        && resolved.starts_with(&company.root)
    {
        let base = company
            .root
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_dir.join("companies"));
        if let Ok(rel) = resolved.strip_prefix(&base) {
            return (rel.to_string_lossy().replace('\\', "/"), None);
        }
    }

    let channels_dir = resolve_path(&data_dir.join("shared").join("channels"));
    if let Ok(_rel) = resolved.strip_prefix(&channels_dir) {
        let channel = resolved
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        return (raw.clone(), Some(channel));
    }

    let fallback = raw.trim_start_matches('/').to_string();
    let _ = original;
    (fallback, None)
}

pub(crate) fn legacy_workspace_name<'a>(rel: &str, legacy_names: &[&'a str]) -> Option<&'a str> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() == 1
        && let Some(found) = legacy_names.iter().find(|name| **name == parts[0])
    {
        return Some(found);
    }
    if parts.len() == 3
        && parts[0] == ".."
        && let Some(found) = legacy_names.iter().find(|name| **name == parts[2])
    {
        return Some(found);
    }
    None
}

pub(crate) fn replace_workspace_basename(rel: &str, new_name: &str) -> String {
    match rel.rfind('/') {
        Some(index) => format!("{}/{}", &rel[..index], new_name),
        None => new_name.to_string(),
    }
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    path.to_string()
}

pub(crate) fn resolve_external_root(config: &Config, engine: &str) -> Option<PathBuf> {
    let skills = config.extra.get("skills")?.as_object()?;
    for root in skills.get("external_roots")?.as_array()? {
        let obj = root.as_object()?;
        if !obj.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        if obj.get("engine").and_then(Value::as_str) != Some(engine) {
            continue;
        }
        let path = obj.get("path").and_then(Value::as_str)?;
        return Some(resolve_path(Path::new(&expand_tilde(path))));
    }
    None
}

pub(crate) fn all_external_roots(config: &Config) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(skills) = config.extra.get("skills").and_then(Value::as_object) else {
        return out;
    };
    let Some(roots) = skills.get("external_roots").and_then(Value::as_array) else {
        return out;
    };
    for root in roots {
        let Some(obj) = root.as_object() else {
            continue;
        };
        if !obj.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            continue;
        }
        if let Some(path) = obj.get("path").and_then(Value::as_str) {
            out.push(resolve_path(Path::new(&expand_tilde(path))));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data");
        let anima = data.join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        (dir, data, anima)
    }

    #[test]
    fn resolves_company_status_and_resources() {
        let (_dir, data, anima) = layout();
        fs::write(anima.join("status.json"), r#"{"company":"acme"}"#).unwrap();
        assert_eq!(read_company(&anima), Some("acme".to_string()));
        let company_root = data.join("companies").join("acme");
        fs::create_dir_all(company_root.join("knowledge")).unwrap();
        let info = company_resources(&anima, &data).unwrap();
        assert_eq!(info.name, "acme");
        assert_eq!(info.root, resolve_path(&company_root));
        assert_eq!(info.knowledge_dir, info.root.join("knowledge"));

        for invalid in ["../x", "a/b", "", ".."] {
            fs::write(
                anima.join("status.json"),
                serde_json::json!({"company": invalid}).to_string(),
            )
            .unwrap();
            assert!(read_company(&anima).is_none());
        }
    }

    #[test]
    fn resolves_paths_and_normalizes_absolute_and_special_dirs() {
        let (_dir, data, anima) = layout();
        let bob = data.join("animas").join("bob");
        fs::create_dir_all(&bob).unwrap();
        fs::create_dir_all(data.join("common_knowledge")).unwrap();
        fs::create_dir_all(data.join("reference")).unwrap();
        fs::create_dir_all(data.join("common_skills")).unwrap();
        fs::create_dir_all(data.join("companies").join("acme").join("knowledge")).unwrap();
        fs::create_dir_all(data.join("shared").join("channels")).unwrap();
        fs::write(anima.join("status.json"), r#"{"company":"acme"}"#).unwrap();

        let missing = anima.join("missing").join("..").join("file.md");
        assert!(resolve_path(&missing).is_absolute());

        assert_eq!(
            normalize_memory_path(" ./knowledge//x.md/ ", &anima, &data),
            ("knowledge/x.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(
                &anima.join("knowledge/x.md").to_string_lossy(),
                &anima,
                &data
            ),
            ("knowledge/x.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(&bob.join("state/a.json").to_string_lossy(), &anima, &data),
            ("../bob/state/a.json".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(
                &data.join("common_knowledge/g.md").to_string_lossy(),
                &anima,
                &data
            ),
            ("common_knowledge/g.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(
                &data.join("reference/r.md").to_string_lossy(),
                &anima,
                &data
            ),
            ("reference/r.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(
                &data.join("common_skills/guide/SKILL.md").to_string_lossy(),
                &anima,
                &data
            ),
            ("common_skills/guide/SKILL.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path(
                &data
                    .join("companies/acme/knowledge/guide.md")
                    .to_string_lossy(),
                &anima,
                &data
            ),
            ("companies/acme/knowledge/guide.md".to_string(), None)
        );
        let channel = data.join("shared/channels/room.jsonl");
        assert_eq!(
            normalize_memory_path(&channel.to_string_lossy(), &anima, &data),
            (
                channel.to_string_lossy().to_string(),
                Some("room".to_string())
            )
        );
        assert_eq!(
            normalize_memory_path("companies/acme/../x.md", &anima, &data),
            ("companies/acme/../x.md".to_string(), None)
        );
        assert_eq!(
            normalize_memory_path("/outside/file.md", &anima, &data),
            ("outside/file.md".to_string(), None)
        );
    }

    #[test]
    fn workspace_rename_and_skill_predicates() {
        let legacy = ["identity.md", "injection.md"];
        assert_eq!(
            legacy_workspace_name("identity.md", &legacy),
            Some("identity.md")
        );
        assert_eq!(
            legacy_workspace_name("../alice/injection.md", &legacy),
            Some("injection.md")
        );
        assert_eq!(legacy_workspace_name("knowledge/x.md", &legacy), None);
        assert_eq!(
            replace_workspace_basename("identity.md", "IDENTITY.md"),
            "IDENTITY.md"
        );
        assert_eq!(
            replace_workspace_basename("../alice/identity.md", "IDENTITY.md"),
            "../alice/IDENTITY.md"
        );
    }

    #[test]
    fn external_roots_come_from_enabled_entries() {
        let (_dir, data, _anima) = layout();
        let ext_root = data.join("external_skill_root");
        fs::create_dir_all(&ext_root).unwrap();

        let mut config = Config::default();
        config.extra.insert(
            "skills".into(),
            json!({
                "external_roots": [
                    {"engine": "claude", "path": ext_root, "enabled": true},
                    {"engine": "off", "path": ext_root, "enabled": false}
                ]
            }),
        );
        assert_eq!(
            resolve_external_root(&config, "claude"),
            Some(resolve_path(&ext_root))
        );
        assert_eq!(resolve_external_root(&config, "off"), None);
        assert_eq!(all_external_roots(&config), vec![resolve_path(&ext_root)]);
    }
}
