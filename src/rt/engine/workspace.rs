//! Scratch directory and package-cache environment for engine child processes:
//! v1 `core/execution/workspace_env.py` and `core/platform/scratch.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::claude_policy;
use crate::policy;

/// v1 `_PACKAGE_CACHE_DIRS`: env name -> directory under the shared tool cache.
pub(crate) const PACKAGE_CACHE_DIRS: &[(&str, &str)] = &[
    ("UV_CACHE_DIR", "uv"),
    ("PIP_CACHE_DIR", "pip"),
    ("npm_config_cache", "npm"),
    ("npm_config_store_dir", "pnpm-store"),
    ("GRADLE_USER_HOME", "gradle"),
    ("NUGET_PACKAGES", "nuget-packages"),
    ("COMPOSER_CACHE_DIR", "composer"),
];

/// v1 `safe_scratch_component`: `[^A-Za-z0-9_.-]` -> `_`, first 64 chars, fallback for
/// empty, `.` and `..`.
pub(crate) fn safe_scratch_component(value: &str, fallback: &str) -> String {
    let out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if out.is_empty() || out == "." || out == ".." {
        fallback.to_string()
    } else {
        out
    }
}

/// The task id of a v1 attempt identity (`ANIMAWORKS_TASK_IDENTITY` JSON), if valid.
pub(crate) fn task_id_from_identity(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let id = value.get("task_id")?.as_str()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// v1 `resolve_scratch_dir`: `scratch/task-<id>` inside a task attempt, otherwise
/// `scratch/<session_type>`; refuses symlinks and creates the directory.
pub(crate) fn resolve_scratch_dir(
    anima_dir: &Path,
    session_type: &str,
    task_id: Option<&str>,
) -> Result<PathBuf> {
    let root = policy::resolve(anima_dir).join("scratch");
    let scratch_dir = match task_id.filter(|id| !id.is_empty()) {
        Some(id) => root.join(format!("task-{}", safe_scratch_component(id, "unknown"))),
        None => root.join(safe_scratch_component(session_type, "misc")),
    };
    if policy::is_symlink(&root) || policy::is_symlink(&scratch_dir) {
        anyhow::bail!(
            "Scratch directory must not be a symbolic link: {}",
            scratch_dir.display()
        );
    }
    fs::create_dir_all(&scratch_dir)
        .with_context(|| format!("create scratch directory {}", scratch_dir.display()))?;
    Ok(scratch_dir)
}

/// v1 `update_workspace_env`: set the scratch dir and point package caches at the shared
/// tool cache, or drop inherited cache variables when there is none.
pub(crate) fn apply_workspace_env(
    env: &mut BTreeMap<String, String>,
    anima_dir: &Path,
    session_type: &str,
    task_id: Option<&str>,
) -> Result<()> {
    let scratch = resolve_scratch_dir(anima_dir, session_type, task_id)?;
    env.insert(
        "ANIMAWORKS_SCRATCH_DIR".to_string(),
        scratch.to_string_lossy().into_owned(),
    );
    match claude_policy::shared_tool_cache_write_root(anima_dir) {
        Some(cache_root) => {
            for (name, directory) in PACKAGE_CACHE_DIRS {
                env.insert(
                    (*name).to_string(),
                    cache_root.join(directory).to_string_lossy().into_owned(),
                );
            }
        }
        None => {
            for (name, _) in PACKAGE_CACHE_DIRS {
                env.remove(*name);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_paths_follow_v1() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        let root = policy::resolve(&anima).join("scratch");
        assert_eq!(
            resolve_scratch_dir(&anima, "chat", None).unwrap(),
            root.join("chat")
        );
        assert_eq!(
            resolve_scratch_dir(&anima, "", None).unwrap(),
            root.join("misc")
        );
        assert_eq!(
            resolve_scratch_dir(&anima, "task", Some("t/1")).unwrap(),
            root.join("task-t_1")
        );
        assert_eq!(safe_scratch_component("..", "x"), "x");
        assert_eq!(safe_scratch_component(&"a".repeat(70), "x").len(), 64);
        assert_eq!(
            task_id_from_identity(r#"{"anima":"a","task_id":"t1","token":"k"}"#).as_deref(),
            Some("t1")
        );
        assert_eq!(task_id_from_identity("not json"), None);
    }
}
