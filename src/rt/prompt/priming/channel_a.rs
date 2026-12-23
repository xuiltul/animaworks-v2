//! Channel A (sender profile) plus the minimal deny-root helpers from v1
//! `core/config/file_access_policy.py` used by priming channels.

use anyhow::{Result, anyhow, bail};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::rt::paths;

/// Python `Path.resolve()` (strict=False) approximation: canonicalize when
/// possible, otherwise resolve the existing parent.
/// Python `Path.resolve(strict=False)`: resolve symlinks in the longest existing prefix and
/// append the rest unchanged (macOS temp dirs live under the `/var` -> `/private/var` link).
fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(existing) {
            return rest.iter().rev().fold(canon, |acc, part| acc.join(part));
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

/// v1 `core/config/file_access_policy.py:109` `resolve_denied_roots`.
fn resolve_denied_roots(roots: &[String]) -> Vec<PathBuf> {
    roots
        .iter()
        .map(|root| resolve_path(Path::new(root)))
        .collect()
}

/// v1 `core/config/file_access_policy.py:245` `company_denied_roots`.
fn company_denied_roots(anima_dir: &Path) -> Vec<PathBuf> {
    let animas_dir = anima_dir.parent().unwrap_or(Path::new(""));
    let anima_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if anima_name.is_empty() {
        return Vec::new();
    }
    let animas_root = resolve_path(animas_dir);
    let candidate = resolve_path(&animas_root.join(anima_name));
    if candidate.parent() != Some(animas_root.as_path()) {
        return Vec::new();
    }
    let status_path = candidate.join("status.json");
    let Ok(text) = fs::read_to_string(&status_path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let company = obj
        .get("company")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let Some(company) = company else {
        return Vec::new();
    };

    let companies_dir = anima_dir
        .parent()
        .and_then(Path::parent)
        .map(|p| p.join("companies"));
    let Some(companies_dir) = companies_dir else {
        return Vec::new();
    };
    let Ok(read_dir) = fs::read_dir(&companies_dir) else {
        return Vec::new();
    };
    let mut entries: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut denied = Vec::new();
    for candidate in entries {
        let name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == company {
            continue;
        }
        if candidate.is_dir() {
            denied.push(resolve_path(&candidate));
        }
    }
    denied
}

/// v1 `core/config/file_access_policy.py:276` `resolve_effective_denied_roots`.
fn resolve_effective_denied_roots(anima_dir: &Path, configured_roots: &[String]) -> Vec<PathBuf> {
    let mut merged: Vec<PathBuf> = Vec::new();
    for root in resolve_denied_roots(configured_roots)
        .into_iter()
        .chain(company_denied_roots(anima_dir))
    {
        if !merged.contains(&root) {
            merged.push(root);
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

/// v1 `core/config/file_access_policy.py:291` `load_denied_roots`.
/// Reads `permissions.json` (read-only); legacy `permissions.md` has no deny
/// roots, and its migration path never adds any.
pub(crate) fn load_denied_roots(anima_dir: &Path) -> Result<Vec<PathBuf>> {
    let json_path = anima_dir.join("permissions.json");
    let configured = match fs::symlink_metadata(&json_path) {
        Ok(_) => {
            let text = fs::read_to_string(&json_path)
                .map_err(|e| anyhow!("Failed to read {}: {e}", json_path.display()))?;
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| anyhow!("Failed to load permissions.json: {e}"))?;
            let Some(obj) = value.as_object() else {
                bail!("Failed to load permissions.json: expected an object");
            };
            match obj.get("file_roots_denied") {
                None => Vec::new(),
                Some(serde_json::Value::Array(items)) => {
                    let mut roots = Vec::new();
                    for item in items {
                        let Some(root) = item.as_str() else {
                            bail!("file_roots_denied entries must be absolute paths");
                        };
                        if root.contains(['*', '?', '[']) {
                            bail!("file_roots_denied does not support glob patterns: {root:?}");
                        }
                        if !Path::new(root).is_absolute() {
                            bail!("file_roots_denied entries must be absolute paths: {root:?}");
                        }
                        roots.push(root.to_string());
                    }
                    roots
                }
                Some(_) => bail!("file_roots_denied must be a list"),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(anyhow!("Failed to stat {}: {err}", json_path.display()));
        }
    };
    Ok(resolve_effective_denied_roots(anima_dir, &configured))
}

/// v1 `core/config/file_access_policy.py:301` `find_denied_root`.
pub(crate) fn find_denied_root(path: &Path, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    let resolved = resolve_path(path);
    denied_roots
        .iter()
        .find(|root| resolved.starts_with(root))
        .cloned()
}

/// Resolve a prompt source and reject explicit deny roots before use.
fn resolved_readable_path(path: &Path, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    if denied_roots.is_empty() {
        return Some(path.to_path_buf());
    }
    let resolved = resolve_path(path);
    if find_denied_root(&resolved, denied_roots).is_none() {
        Some(resolved)
    } else {
        None
    }
}

// ── Channel A: sender profile lookup ──────────────────────────────────────

fn normalize_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[^0-9A-Za-z\u{3040}-\u{30ff}\u{3400}-\u{9fff}+&'-]+")
            .expect("normalize regex is valid")
    })
}

/// v1 `core/memory/peer_profiles.py:15` `normalize_entity_key`.
fn normalize_entity_key(value: &str) -> String {
    let text = value.replace('’', "'");
    let replaced = normalize_regex().replace_all(&text, " ");
    let trimmed = replaced.trim().to_lowercase();
    trimmed
        .split_whitespace()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// v1 `core/memory/peer_profiles.py:25` `normalize_peer_name`.
fn normalize_peer_name(name: &str) -> String {
    let raw = name.trim();
    if raw.is_empty() || raw.contains('/') || raw.contains('\\') || raw.contains("..") {
        return String::new();
    }
    let normalized = normalize_entity_key(raw).replace(' ', "_");
    if normalized.is_empty() || normalized == "." || normalized == ".." {
        return String::new();
    }
    normalized
}

/// v1 `core/memory/peer_profiles.py:36` `peer_profile_path`.
pub(crate) fn peer_profile_path(anima_dir: &Path, name: &str) -> Option<PathBuf> {
    let stem = normalize_peer_name(name);
    if stem.is_empty() {
        return None;
    }
    let anima_root = resolve_path(anima_dir);
    let peers_dir = resolve_path(&anima_root.join("peers"));
    if !peers_dir.starts_with(&anima_root) {
        return None;
    }
    let profile_path = resolve_path(&peers_dir.join(format!("{stem}.md")));
    if !profile_path.starts_with(&peers_dir) {
        return None;
    }
    Some(profile_path)
}

/// v1 `core/memory/priming/channel_a.py:19` `channel_a_sender_profile`.
/// Points to permitted profiles without reading or injecting their contents.
pub fn channel_a_sender_profile(
    data_dir: &Path,
    anima_dir: &Path,
    sender_name: &str,
) -> Result<String> {
    if sender_name.is_empty()
        || Path::new(sender_name).file_name().and_then(|n| n.to_str()) != Some(sender_name)
        || sender_name == "."
        || sender_name == ".."
        || sender_name.chars().any(|c| (c as u32) < 32)
    {
        return Ok(String::new());
    }
    let shared_users_dir = resolve_path(&paths::shared_dir_in(data_dir).join("users"));
    let profile_path = resolve_path(&shared_users_dir.join(sender_name).join("index.md"));
    if !profile_path.starts_with(&shared_users_dir) {
        return Ok(String::new());
    }
    let denied_roots = load_denied_roots(anima_dir)?;
    let peer_path = peer_profile_path(anima_dir, sender_name);
    let mut found: Vec<String> = Vec::new();
    for path in [Some(profile_path), peer_path].into_iter().flatten() {
        if find_denied_root(&path, &denied_roots).is_none() && path.is_file() {
            found.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(found.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_roots_filter_nested_and_resolve_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let a_b = a.join("b");
        fs::create_dir_all(&a_b).unwrap();
        let root = resolve_effective_denied_roots(
            dir.path(),
            &[
                a.to_str().unwrap().to_string(),
                a_b.to_str().unwrap().to_string(),
            ],
        );
        assert_eq!(root, vec![resolve_path(&a)]);
        assert_eq!(
            find_denied_root(&a_b.join("f"), &root),
            Some(resolve_path(&a))
        );
    }

    #[test]
    fn load_denied_roots_reads_permissions_json() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/alpha");
        fs::create_dir_all(&anima).unwrap();
        let denied = dir.path().join("secret");
        fs::write(
            anima.join("permissions.json"),
            format!(
                "{{\"file_roots_denied\": [{}]}}",
                serde_json::json!(denied.to_str().unwrap())
            ),
        )
        .unwrap();
        let roots = load_denied_roots(&anima).unwrap();
        assert_eq!(roots, vec![resolve_path(&denied)]);
        assert!(resolved_readable_path(&denied.join("x"), &roots).is_none());
    }

    #[test]
    fn sender_profile_paths_exist_and_respect_denies() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let anima = data.join("animas/alpha");
        fs::create_dir_all(data.join("shared/users/bob")).unwrap();
        fs::write(data.join("shared/users/bob/index.md"), "x").unwrap();
        fs::create_dir_all(anima.join("peers")).unwrap();
        fs::write(anima.join("peers/bob.md"), "y").unwrap();
        let out = channel_a_sender_profile(data, &anima, "bob").unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with("shared/users/bob/index.md"));
        assert!(lines[1].ends_with("peers/bob.md"));
        assert_eq!(channel_a_sender_profile(data, &anima, "a/b").unwrap(), "");
        assert_eq!(
            channel_a_sender_profile(data, &anima, "nobody").unwrap(),
            ""
        );
    }
}
