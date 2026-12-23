//! v1 path helpers (`core/paths.py:48-100`) used by the runtime foundation.
use std::env;
use std::path::{Path, PathBuf};

pub const DATA_DIR_ENV: &str = "ANIMAWORKS_DATA_DIR";

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn absolute_resolved(path: PathBuf) -> PathBuf {
    // Python `Path.resolve()` resolves symlinks and existing parents without
    // requiring the final component to exist.
    if let Ok(canon) = std::fs::canonicalize(&path) {
        return canon;
    }
    let absolute = if path.is_absolute() {
        path
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    absolute
}

/// Respect `ANIMAWORKS_DATA_DIR` like v1 `get_data_dir()`.
pub fn data_dir() -> PathBuf {
    data_dir_from_env_value(env::var(DATA_DIR_ENV).ok().as_deref())
}

/// The v1 Python install (v1 `PROJECT_DIR`) whose CLIs `animaworks` / `animaworks-tool` the
/// animas call from their shells, from `ANIMAWORKS_V1_DIR`. `None` when unset or empty.
pub fn v1_project_dir() -> Option<PathBuf> {
    env::var("ANIMAWORKS_V1_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| absolute_resolved(expand_tilde(&v)))
}

/// Optional: the Python that runs v1 (v1 `sys.executable`). Unset, it is the v1 project's
/// venv `python`. the Linux host runs v1's code from a release copy (`PROJECT_DIR`, no venv) with the
/// development tree's venv Python, so the two differ there.
pub const V1_PYTHON_ENV: &str = "ANIMAWORKS_V1_PYTHON";

/// The v1 Python for `project`, given the `ANIMAWORKS_V1_PYTHON` value. The path is kept as
/// given (tilde expanded, not resolved): its directory is the venv `bin` holding the CLIs.
pub fn v1_python_for(project: &Path, override_value: Option<&str>) -> PathBuf {
    match override_value.filter(|value| !value.is_empty()) {
        Some(value) => expand_tilde(value),
        None => project.join(".venv").join("bin").join("python"),
    }
}

/// `v1_python_for` with the process's `ANIMAWORKS_V1_PYTHON` (set once by the service unit).
pub fn v1_python(project: &Path) -> PathBuf {
    v1_python_for(project, env::var(V1_PYTHON_ENV).ok().as_deref())
}

/// The PATH entries v1 puts after the engine binary's dir for child engines
/// (`core/execution/engines/codex/setup.py:200-226`): the resolved dir of the Python running
/// v1 (its venv `python`), then the v1 venv `bin` holding the CLIs.
pub fn v1_tool_path_parts() -> Vec<String> {
    v1_project_dir()
        .map(|project| v1_tool_path_parts_for(&project))
        .unwrap_or_default()
}

/// v1 `Path(sys.executable).resolve().parent` for the v1 install at `project`.
pub fn v1_launcher_dir_for(project: &Path) -> Option<String> {
    v1_launcher_dir_of(&v1_python(project))
}

/// `Path(python).resolve().parent`; `None` when the Python does not exist.
pub fn v1_launcher_dir_of(python: &Path) -> Option<String> {
    let python = std::fs::canonicalize(python).ok()?;
    Some(python.parent()?.to_string_lossy().into_owned())
}

/// `v1_tool_path_parts` for an explicit v1 project dir (venv bin only when it exists, as the
/// v1 Codex setup does).
pub fn v1_tool_path_parts_for(project: &Path) -> Vec<String> {
    let venv_bin = project.join(".venv").join("bin");
    let mut parts: Vec<String> = v1_launcher_dir_for(project).into_iter().collect();
    if venv_bin.is_dir() {
        parts.push(venv_bin.to_string_lossy().into_owned());
    }
    parts
}

/// Testable variant of `data_dir()`.
pub fn data_dir_from_env_value(value: Option<&str>) -> PathBuf {
    if let Some(value) = value.filter(|v| !v.is_empty()) {
        return absolute_resolved(expand_tilde(value));
    }
    home_dir().join(".animaworks")
}

pub fn animas_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("animas")
}
pub fn shared_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("shared")
}
pub fn company_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("company")
}
pub fn common_skills_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("common_skills")
}
pub fn common_knowledge_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("common_knowledge")
}
pub fn reference_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("reference")
}
pub fn run_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("run")
}
pub fn tmp_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp")
}
pub fn taskboard_db_path_in(data_dir: &Path) -> PathBuf {
    shared_dir_in(data_dir).join("taskboard.sqlite3")
}
pub fn external_tasks_store_path_in(data_dir: &Path) -> PathBuf {
    shared_dir_in(data_dir).join("external_tasks.json")
}
pub fn global_permissions_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join("permissions.global.json")
}

/// The animas the v1 server starts (`server/app.py` lifespan): sorted directories under
/// `animas/` that have `IDENTITY.md` and whose `status.json` does not disable them. A missing,
/// unreadable or non-object `status.json` counts as enabled, and `enabled` is read with Python
/// truthiness (v1 `read_anima_enabled`, `core/platform/status_store.py:21-45`).
pub fn enabled_anima_names_in(data_dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(entries) = std::fs::read_dir(animas_dir_in(data_dir)) else {
        return names;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || !dir.join("IDENTITY.md").exists() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if anima_enabled(&dir) {
            names.push(name);
        }
    }
    names.sort();
    names
}

pub(crate) fn anima_enabled(anima_dir: &Path) -> bool {
    let status = std::fs::read_to_string(anima_dir.join("status.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let Some(serde_json::Value::Object(status)) = status else {
        return true;
    };
    match status.get("enabled") {
        None => true,
        Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(serde_json::Value::String(s)) => !s.is_empty(),
        Some(serde_json::Value::Array(items)) => !items.is_empty(),
        Some(serde_json::Value::Object(map)) => !map.is_empty(),
    }
}

pub fn animas_dir() -> PathBuf {
    animas_dir_in(&data_dir())
}
pub fn shared_dir() -> PathBuf {
    shared_dir_in(&data_dir())
}
pub fn taskboard_db_path() -> PathBuf {
    taskboard_db_path_in(&data_dir())
}
pub fn external_tasks_store_path() -> PathBuf {
    external_tasks_store_path_in(&data_dir())
}
pub fn company_dir() -> PathBuf {
    company_dir_in(&data_dir())
}
pub fn common_skills_dir() -> PathBuf {
    common_skills_dir_in(&data_dir())
}
pub fn common_knowledge_dir() -> PathBuf {
    common_knowledge_dir_in(&data_dir())
}
pub fn reference_dir() -> PathBuf {
    reference_dir_in(&data_dir())
}
pub fn run_dir() -> PathBuf {
    run_dir_in(&data_dir())
}
pub fn tmp_dir() -> PathBuf {
    tmp_dir_in(&data_dir())
}
pub fn global_permissions_path() -> PathBuf {
    global_permissions_path_in(&data_dir())
}

#[cfg(test)]
mod tests {
    #[test]
    fn enabled_anima_names_follow_v1_discovery() {
        let data = tempfile::tempdir().unwrap();
        let animas = data.path().join("animas");
        for (name, identity, status) in [
            ("alice", true, None),
            ("bob", true, Some(r#"{"enabled": false}"#)),
            ("carol", true, Some("not json")),
            ("dave", false, None),
            ("erin", true, Some(r#"{"enabled": 0}"#)),
            ("frank", true, Some(r#"{"enabled": "yes"}"#)),
        ] {
            let dir = animas.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if identity {
                std::fs::write(dir.join("IDENTITY.md"), "x").unwrap();
            }
            if let Some(status) = status {
                std::fs::write(dir.join("status.json"), status).unwrap();
            }
        }
        std::fs::write(animas.join("notes.txt"), "x").unwrap();
        assert_eq!(
            enabled_anima_names_in(data.path()),
            vec![
                "alice".to_string(),
                "carol".to_string(),
                "frank".to_string()
            ]
        );
    }

    #[test]
    fn v1_python_override_keeps_the_project_dir_and_moves_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        // Linux host: code in a release copy without a venv, Python from the dev tree's venv.
        let release = tmp.path().join("releases/abc");
        let dev_bin = tmp.path().join("dev/animaworks/.venv/bin");
        let real = tmp.path().join("uv/cpython-3.12/bin");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir_all(&dev_bin).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("python3.12"), "").unwrap();
        std::os::unix::fs::symlink(real.join("python3.12"), dev_bin.join("python")).unwrap();
        let python_value = dev_bin.join("python").to_string_lossy().into_owned();

        let python = v1_python_for(&release, Some(&python_value));
        assert_eq!(python, dev_bin.join("python"));
        assert_eq!(
            v1_launcher_dir_of(&python),
            Some(
                std::fs::canonicalize(&real)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        // Unset or empty: the project's own venv, as before.
        for value in [None, Some("")] {
            assert_eq!(
                v1_python_for(&release, value),
                release.join(".venv/bin/python")
            );
        }
        assert_eq!(v1_launcher_dir_of(&release.join(".venv/bin/python")), None);
    }

    #[test]
    fn v1_tool_path_parts_follow_the_v1_venv() {
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old = std::env::var("ANIMAWORKS_V1_DIR").ok();
        let tmp = tempfile::tempdir().unwrap();
        let v1 = tmp.path().join("v1");
        let real = tmp.path().join("pyhome/bin");
        std::fs::create_dir_all(v1.join(".venv/bin")).unwrap();
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("python3.12"), "").unwrap();
        std::os::unix::fs::symlink(real.join("python3.12"), v1.join(".venv/bin/python")).unwrap();
        // SAFETY: protected by TEST_ENV_LOCK.
        unsafe { std::env::set_var("ANIMAWORKS_V1_DIR", &v1) };
        let parts = v1_tool_path_parts();
        unsafe { std::env::remove_var("ANIMAWORKS_V1_DIR") };
        let empty = v1_tool_path_parts();
        if let Some(v) = old {
            unsafe { std::env::set_var("ANIMAWORKS_V1_DIR", v) };
        }
        let canon = |p: PathBuf| {
            std::fs::canonicalize(p)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(parts, vec![canon(real), canon(v1.join(".venv/bin"))]);
        assert!(empty.is_empty());
    }
    use super::*;

    #[test]
    fn explicit_data_dir_helpers_match_v1_layout() {
        let root = Path::new("/tmp/animaworks-data");
        assert_eq!(animas_dir_in(root), root.join("animas"));
        assert_eq!(shared_dir_in(root), root.join("shared"));
        assert_eq!(company_dir_in(root), root.join("company"));
        assert_eq!(common_skills_dir_in(root), root.join("common_skills"));
        assert_eq!(common_knowledge_dir_in(root), root.join("common_knowledge"));
        assert_eq!(reference_dir_in(root), root.join("reference"));
        assert_eq!(run_dir_in(root), root.join("run"));
        assert_eq!(tmp_dir_in(root), root.join("tmp"));
        assert_eq!(
            taskboard_db_path_in(root),
            root.join("shared/taskboard.sqlite3")
        );
        assert_eq!(
            external_tasks_store_path_in(root),
            root.join("shared/external_tasks.json")
        );
        assert_eq!(
            global_permissions_path_in(root),
            root.join("permissions.global.json")
        );
    }

    #[test]
    fn env_value_is_resolved_and_empty_falls_back_to_home() {
        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(
            data_dir_from_env_value(Some(dir.path().to_str().unwrap())),
            canonical
        );
        assert_eq!(
            data_dir_from_env_value(Some("")),
            home_dir().join(".animaworks")
        );
        assert_eq!(
            data_dir_from_env_value(None),
            home_dir().join(".animaworks")
        );
    }

    #[test]
    fn top_level_helpers_delegate_to_the_resolved_data_dir() {
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = data_dir();
        assert_eq!(animas_dir(), animas_dir_in(&root));
        assert_eq!(shared_dir(), shared_dir_in(&root));
        assert_eq!(company_dir(), company_dir_in(&root));
        assert_eq!(common_skills_dir(), common_skills_dir_in(&root));
        assert_eq!(common_knowledge_dir(), common_knowledge_dir_in(&root));
        assert_eq!(reference_dir(), reference_dir_in(&root));
        assert_eq!(run_dir(), run_dir_in(&root));
        assert_eq!(tmp_dir(), tmp_dir_in(&root));
        assert_eq!(taskboard_db_path(), taskboard_db_path_in(&root));
        assert_eq!(
            external_tasks_store_path(),
            external_tasks_store_path_in(&root)
        );
        assert_eq!(global_permissions_path(), global_permissions_path_in(&root));
    }
}
