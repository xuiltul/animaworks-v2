//! Codex environment, executable discovery, auth propagation, and session
//! persistence helpers (v1 `core/execution/engines/codex/setup.py`,
//! `workspace_env.py`, `session_context.py`, `session_store.py`).
use super::github_identity::{identities_from_data_dir, resolve_github_token_env};
use super::run_env::{self, RuntimeEnvContext};
use crate::policy;
use crate::rt::engine::RunRequest;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn effective_home(req: &RunRequest) -> String {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(value) = lookup_env(req, key)
            && !value.is_empty()
        {
            return value;
        }
    }
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key)
            && !value.is_empty()
        {
            return value;
        }
    }
    "/".to_string()
}

fn lookup_env(req: &RunRequest, key: &str) -> Option<String> {
    req.env
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var(key).ok())
}

fn expand_user(raw: &str, home: &str) -> PathBuf {
    if raw == "~" {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return Path::new(home).join(rest);
    }
    PathBuf::from(raw)
}

/// Find the Codex CLI executable. Explicit ANIMAWORKS_CODEX_PATH / CODEX_PATH
/// overrides are trusted once present (no `--help` probe, so fake CLIs see no
/// extra invocation).
pub(crate) fn find_codex_executable(req: &RunRequest) -> Option<PathBuf> {
    let home = effective_home(req);
    for key in ["ANIMAWORKS_CODEX_PATH", "CODEX_PATH"] {
        if let Some(raw) = lookup_env(req, key)
            && !raw.is_empty()
        {
            let candidate = if raw.starts_with('~') {
                expand_user(&raw, &home)
            } else {
                PathBuf::from(raw)
            };
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let local_bin = Path::new(&home).join(".local").join("bin").join("codex");
    if local_bin.is_file() {
        return Some(local_bin);
    }
    let path_value = lookup_env(req, "PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_value) {
        let candidate = dir.join("codex");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn default_path_env(req: &RunRequest, executable: Option<&Path>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(exe) = executable {
        let resolved = policy::resolve(exe);
        if let Some(parent) = resolved.parent() {
            parts.push(parent.to_string_lossy().into_owned());
        }
    }
    parts.extend(crate::rt::paths::v1_tool_path_parts());
    if let Some(existing) = lookup_env(req, "PATH")
        && !existing.is_empty()
    {
        parts.push(existing);
    }
    let mut deduped = Vec::new();
    for part in parts {
        if !part.is_empty() && !deduped.contains(&part) {
            deduped.push(part);
        }
    }
    deduped.join(":")
}

/// Resolve the runtime session namespace for a trigger (v1 `session_types.py`).
pub(crate) fn resolve_runtime_session_type(trigger: &str) -> &'static str {
    if trigger.is_empty()
        || trigger.starts_with("chat")
        || trigger.starts_with("message")
        || trigger.starts_with("goal:") {
        return "chat";
    }
    if trigger == "inbox" || trigger.starts_with("inbox:") {
        return "inbox";
    }
    if trigger == "heartbeat" || trigger.starts_with("heartbeat:") {
        return "heartbeat";
    }
    if trigger.starts_with("cron:") {
        return "cron";
    }
    if trigger.starts_with("task:") {
        return "task";
    }
    if matches!(trigger, "" | "manual" | "chat" | "bootstrap" | "greet:user") {
        return "chat";
    }
    "task"
}

pub(crate) fn is_persistent_codex_session(trigger: &str) -> bool {
    resolve_runtime_session_type(trigger) == "chat"
}

fn session_type_for(req: &RunRequest) -> String {
    if !req.session_type.is_empty() {
        req.session_type.clone()
    } else {
        resolve_runtime_session_type(&req.trigger).to_string()
    }
}

pub(crate) fn thread_store_path(req: &RunRequest) -> PathBuf {
    let base = req.anima_dir.join("shortterm").join(session_type_for(req));
    if req.thread_id.is_empty() || req.thread_id == "default" {
        base.join("codex_thread_id.txt")
    } else {
        base.join(&req.thread_id).join("codex_thread_id.txt")
    }
}

pub(crate) fn read_stored_thread(req: &RunRequest) -> Option<String> {
    let path = thread_store_path(req);
    let text = fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn write_stored_thread(req: &RunRequest, session_id: &str) -> Result<()> {
    let path = thread_store_path(req);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    fs::write(&path, session_id.as_bytes()).with_context(|| format!("write {}", path.display()))
}

pub(crate) fn clear_stored_thread(req: &RunRequest) -> Result<()> {
    let path = thread_store_path(req);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

pub(crate) fn propagate_auth(codex_home: &Path, home: &str) -> Result<()> {
    let default_auth = Path::new(home).join(".codex").join("auth.json");
    let target = codex_home.join("auth.json");
    if target.exists() && !target.is_symlink() {
        return Ok(());
    }
    if target.is_symlink() {
        let same = match (fs::canonicalize(&target), fs::canonicalize(&default_auth)) {
            (Ok(a), Ok(b)) => a == b,
            _ => {
                // Python `Path.resolve()` keeps a dangling symlink's target
                // path, so a link already pointing at the same (missing)
                // default auth file is left untouched.
                fs::read_link(&target)
                    .ok()
                    .map(|link| {
                        let absolute = if link.is_absolute() {
                            link
                        } else {
                            target
                                .parent()
                                .map(|parent| parent.join(&link))
                                .unwrap_or(link)
                        };
                        absolute == default_auth
                            || policy::resolve(&absolute) == policy::resolve(&default_auth)
                    })
                    .unwrap_or(false)
            }
        };
        if same {
            return Ok(());
        }
        match fs::remove_file(&target) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("remove {}", target.display())),
        }
    }
    if default_auth.is_file() {
        #[cfg(unix)]
        if std::os::unix::fs::symlink(&default_auth, &target).is_ok() {
            return Ok(());
        }
        if fs::hard_link(&default_auth, &target).is_ok() {
            return Ok(());
        }
        fs::copy(&default_auth, &target)
            .with_context(|| format!("copy {} to {}", default_auth.display(), target.display()))?;
    }
    Ok(())
}

/// Build the Codex child environment. Mirrors v1 `setup.py::_build_env`:
/// inherited process environment, engine base keys, `update_workspace_env`,
/// runtime session context, auth/credentials, and GitHub identity env.
/// `req.env` is applied last as explicit runtime overrides.
pub(crate) fn build_env(
    req: &RunRequest,
    executable: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    let codex_home = super::codex_config::codex_home(req);
    let runtime_session_type = if !req.session_type.is_empty() {
        req.session_type.clone()
    } else if !req.trigger.is_empty() {
        resolve_runtime_session_type(&req.trigger).to_string()
    } else {
        "unknown".to_string()
    };
    let runtime = RuntimeEnvContext::from_request(req).with_session_type(&runtime_session_type);
    let mut env = run_env::inherited_engine_env(req, &runtime, true);
    env_set(
        &mut env,
        "ANIMAWORKS_ANIMA_DIR",
        &req.anima_dir.to_string_lossy(),
    );
    let project = crate::rt::paths::v1_project_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").to_string());
    env_set(&mut env, "ANIMAWORKS_PROJECT_DIR", &project);
    let path = default_path_env(req, executable);
    env_set(&mut env, "PATH", &path);
    env_set(&mut env, "CODEX_HOME", &codex_home.to_string_lossy());
    env_set(&mut env, "HOME", &effective_home(req));

    let task_id = super::workspace::task_id_from_identity(&runtime.task_identity);
    run_env::update_workspace_env_vec(
        &mut env,
        &req.anima_dir,
        &runtime.session_type,
        task_id.as_deref(),
        &runtime,
    )?;
    for (key, value) in runtime.to_env_pairs() {
        env_set(&mut env, &key, &value);
    }
    if let Some((key, value)) = runtime.internal_auth_pair() {
        env_set(&mut env, &key, &value);
    }

    let settings = super::codex_config::resolve_model_settings(req)?;
    let cred = settings.credential.as_ref();
    let credential_base_url = cred.map(|c| c.base_url.as_str()).unwrap_or("");
    let direct_key = cred.map(|c| c.api_key.clone()).unwrap_or_default();
    // v1 `_resolve_api_key`: direct credential value first, then the
    // credential-derived `<NAME>_API_KEY` environment variable.
    let resolved_key = if !direct_key.is_empty() {
        Some(direct_key)
    } else {
        settings
            .credential_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .and_then(|name| lookup_env(req, &format!("{}_API_KEY", name.to_uppercase())))
            .filter(|value| !value.is_empty())
    };
    if settings.is_azure {
        if let Some(key) = resolved_key.as_deref() {
            env_set(&mut env, "AZURE_OPENAI_API_KEY", key);
        } else if let Some(existing) = lookup_env(req, "AZURE_OPENAI_API_KEY")
            && !existing.is_empty()
        {
            env_set(&mut env, "AZURE_OPENAI_API_KEY", &existing);
        }
    } else {
        if let Some(key) = resolved_key.as_deref()
            && !key.starts_with("sk-ant-")
        {
            env_set(&mut env, "OPENAI_API_KEY", key);
        }
        if !credential_base_url.is_empty() && !credential_base_url.contains(":11434") {
            env_set(&mut env, "OPENAI_BASE_URL", credential_base_url);
        }
    }
    let identities = identities_from_data_dir(&req.data_dir);
    let search_path = lookup_env(req, "PATH");
    for (key, value) in
        resolve_github_token_env(&req.anima_dir, &identities, search_path.as_deref())
    {
        env_set(&mut env, &key, &value);
    }

    for (key, value) in &req.env {
        env_set(&mut env, key, value);
    }
    Ok(env)
}
fn env_set(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, existing)) = env.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        env.push((key.to_string(), value.to_string()));
    }
}

fn safe_scratch_component(value: &str, fallback: &str) -> String {
    let replaced: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let truncated: String = replaced.chars().take(64).collect();
    if truncated.is_empty() || truncated == "." || truncated == ".." {
        fallback.to_string()
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn scratch_component_rules() {
        assert_eq!(
            safe_scratch_component("chat/session!", "misc"),
            "chat_session_"
        );
        assert_eq!(safe_scratch_component("", "misc"), "misc");
        assert_eq!(safe_scratch_component("..", "misc"), "misc");
        assert_eq!(safe_scratch_component(&"a".repeat(100), "misc").len(), 64);
    }

    #[test]
    fn session_types_resolve_as_v1() {
        assert_eq!(resolve_runtime_session_type(""), "chat");
        assert_eq!(resolve_runtime_session_type("manual"), "chat");
        assert_eq!(resolve_runtime_session_type("message:x"), "chat");
        assert_eq!(resolve_runtime_session_type("inbox:rin"), "inbox");
        assert_eq!(resolve_runtime_session_type("heartbeat"), "heartbeat");
        assert_eq!(resolve_runtime_session_type("cron:x"), "cron");
        assert_eq!(resolve_runtime_session_type("task:x"), "task");
        assert_eq!(resolve_runtime_session_type("other"), "task");
    }

    fn env_request(root: &Path) -> RunRequest {
        let data = root.join("data");
        let anima_dir = data.join("animas").join("sora");
        let home = root.join("home");
        fs::create_dir_all(&anima_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(
            data.join("config.json"),
            r#"{"credentials":{"key":{"type":"api_key","api_key":"","base_url":"https://api.openai.com/v1"}}}"#,
        )
        .unwrap();
        fs::write(
            anima_dir.join("status.json"),
            r#"{"model":"codex/gpt-5","credential":"key"}"#,
        )
        .unwrap();
        RunRequest {
            effort_override: false,
            anima: "sora".into(),
            anima_dir: anima_dir.clone(),
            data_dir: data,
            mode: crate::rt::engine::Mode::C,
            model: "codex/gpt-5".into(),
            credential: Some("key".into()),
            thinking_effort: None,
            system_prompt: "system".into(),
            user_prompt: "user".into(),
            cwd: anima_dir,
            trigger: "chat".into(),
            session_type: "chat".into(),
            thread_id: "default".into(),
            resume: false,
            streaming: false,
            worker_slot: None,
            idle_timeout: Duration::from_secs(5),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: crate::rt::engine::McpLaunch {
                command: PathBuf::from("/bin/mcp"),
                args: vec![],
                env: vec![],
            },
            env: vec![
                ("HOME".into(), home.to_string_lossy().into_owned()),
                ("KEY_API_KEY".into(), "sk-fallback".into()),
                ("ANIMAWORKS_INTERNAL_AUTH".into(), "internal-secret".into()),
            ],
        }
    }

    fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn auth_propagation_symlinks_and_real_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let home = root.join("home");
        let default_auth = home.join(".codex").join("auth.json");
        fs::create_dir_all(default_auth.parent().unwrap())?;
        fs::write(&default_auth, "default-auth")?;
        let codex_home = root.join(".codex_home");
        fs::create_dir_all(&codex_home)?;
        let target = codex_home.join("auth.json");

        propagate_auth(&codex_home, home.to_str().unwrap())?;
        assert!(fs::symlink_metadata(&target)?.file_type().is_symlink());
        assert_eq!(fs::canonicalize(&target)?, fs::canonicalize(&default_auth)?);

        // Removing the default leaves the dangling symlink untouched.
        fs::remove_file(&default_auth)?;
        propagate_auth(&codex_home, home.to_str().unwrap())?;
        assert!(fs::symlink_metadata(&target)?.file_type().is_symlink());
        assert_eq!(fs::read_link(&target)?, default_auth);

        // A real target file is never replaced.
        fs::remove_file(&target)?;
        fs::write(&target, "real-auth")?;
        fs::write(&default_auth, "new-default")?;
        propagate_auth(&codex_home, home.to_str().unwrap())?;
        assert_eq!(fs::read_to_string(&target)?, "real-auth");

        // A symlink pointing elsewhere is replaced with the default auth.
        fs::remove_file(&target)?;
        let other = root.join("other-auth.json");
        fs::write(&other, "other")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, &target)?;
        propagate_auth(&codex_home, home.to_str().unwrap())?;
        assert_eq!(fs::read_link(&target)?, default_auth);
        Ok(())
    }

    #[test]
    fn build_env_applies_request_process_role_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut req = env_request(root);
        req.env
            .push(("ANIMAWORKS_PROCESS_ROLE".into(), "anima".into()));
        let fake_exe = root.join("bin").join("codex");
        fs::create_dir_all(fake_exe.parent().unwrap())?;
        let env = build_env(&req, Some(&fake_exe))?;
        assert_eq!(
            env.iter()
                .filter(|(key, _)| key == "ANIMAWORKS_PROCESS_ROLE")
                .count(),
            1
        );
        assert_eq!(env_value(&env, "ANIMAWORKS_PROCESS_ROLE"), Some("anima"));
        Ok(())
    }

    #[test]
    fn build_env_matches_v1_keys_fallbacks_and_overrides() -> Result<()> {
        // `build_env` reads ANIMAWORKS_V1_DIR; the engine env golden test swaps the whole
        // process env under this lock, so read it under the same lock.
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut req = env_request(root);
        fs::create_dir_all(req.data_dir.join("cache"))?;
        let fake_exe = root.join("bin").join("codex");
        fs::create_dir_all(fake_exe.parent().unwrap())?;
        let env = build_env(&req, Some(&fake_exe))?;
        assert_eq!(
            env_value(&env, "ANIMAWORKS_ANIMA_DIR"),
            Some(req.anima_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            env_value(&env, "ANIMAWORKS_PROJECT_DIR"),
            Some(env!("CARGO_MANIFEST_DIR"))
        );
        assert!(env_value(&env, "PATH").is_some_and(|p| p.contains("/bin")));
        assert_eq!(
            env_value(&env, "HOME"),
            Some(root.join("home").to_string_lossy().as_ref())
        );
        assert_eq!(env_value(&env, "OPENAI_API_KEY"), Some("sk-fallback"));
        assert_eq!(
            env_value(&env, "OPENAI_BASE_URL"),
            Some("https://api.openai.com/v1")
        );
        assert_eq!(
            env_value(&env, "ANIMAWORKS_INTERNAL_AUTH"),
            Some("internal-secret")
        );
        assert_eq!(env_value(&env, "ANIMAWORKS_SESSION_TYPE"), Some("chat"));
        assert_eq!(env_value(&env, "ANIMAWORKS_TRIGGER"), Some("chat"));
        assert_eq!(env_value(&env, "ANIMAWORKS_THREAD_ID"), Some("default"));
        assert_eq!(env_value(&env, "ANIMAWORKS_TASK_IDENTITY"), Some(""));
        assert_eq!(env_value(&env, "ANIMAWORKS_BOARD_REPLY_CHANNELS"), Some(""));
        assert_eq!(env_value(&env, "ANIMAWORKS_RUN_TRIGGERS"), Some("[]"));
        let request_id = env_value(&env, "ANIMAWORKS_REQUEST_ID").unwrap();
        assert_eq!(request_id.len(), 32);
        assert!(request_id.chars().all(|c| c.is_ascii_hexdigit()));
        let tool_id = env_value(&env, "ANIMAWORKS_TOOL_SESSION_ID").unwrap();
        assert_eq!(tool_id.len(), 12);
        assert!(tool_id.chars().all(|c| c.is_ascii_hexdigit()));
        let scratch = crate::policy::resolve(&req.anima_dir)
            .join("scratch")
            .join("chat");
        assert_eq!(
            env_value(&env, "ANIMAWORKS_SCRATCH_DIR"),
            Some(scratch.to_string_lossy().as_ref())
        );
        assert!(scratch.is_dir());
        let cache_root = crate::policy::resolve(&req.data_dir.join("cache"));
        assert_eq!(
            env_value(&env, "UV_CACHE_DIR"),
            Some(cache_root.join("uv").to_string_lossy().as_ref())
        );
        assert_eq!(
            env_value(&env, "COMPOSER_CACHE_DIR"),
            Some(cache_root.join("composer").to_string_lossy().as_ref())
        );

        req.env
            .push(("ANIMAWORKS_REQUEST_ID".into(), "override".into()));
        req.env
            .push(("OPENAI_API_KEY".into(), "sk-override".into()));
        let overridden = build_env(&req, Some(&fake_exe))?;
        assert_eq!(
            env_value(&overridden, "ANIMAWORKS_REQUEST_ID"),
            Some("override")
        );
        assert_eq!(
            env_value(&overridden, "OPENAI_API_KEY"),
            Some("sk-override")
        );
        Ok(())
    }

    #[test]
    fn azure_provider_and_credential_key_fallback() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut req = env_request(root);
        fs::write(
            req.data_dir.join("config.json"),
            r#"{"credentials":{"az":{
                "type":"codex_azure",
                "api_key":"",
                "base_url":"https://resource.openai.azure.com/openai/",
                "keys":{"api_version":"2024-10-21"}
            }}}"#,
        )?;
        fs::write(
            req.anima_dir.join("status.json"),
            r#"{"model":"codex/gpt-5","credential":"az"}"#,
        )?;
        req.credential = Some("az".into());
        req.env.retain(|(k, _)| k != "KEY_API_KEY");
        req.env.push(("AZ_API_KEY".into(), "sk-azure".into()));
        let settings = super::super::codex_config::resolve_model_settings(&req)?;
        assert_eq!(settings.provider, "azure");
        assert!(settings.is_azure);
        assert_eq!(
            settings.base_url.as_deref(),
            Some("https://resource.openai.azure.com/openai")
        );
        assert_eq!(settings.api_version.as_deref(), Some("2024-10-21"));
        assert_eq!(settings.env_key, "AZURE_OPENAI_API_KEY");
        let env = build_env(&req, None)?;
        assert_eq!(env_value(&env, "AZURE_OPENAI_API_KEY"), Some("sk-azure"));
        assert!(env_value(&env, "OPENAI_API_KEY").is_none());
        Ok(())
    }

    #[test]
    fn worker_slot_selects_nested_codex_home() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut req = env_request(root);
        req.worker_slot = Some(2);
        assert_eq!(
            super::super::codex_config::codex_home(&req),
            req.anima_dir.join(".codex_home").join("workers").join("2")
        );
        let env = build_env(&req, None)?;
        assert_eq!(
            env_value(&env, "CODEX_HOME"),
            Some(
                req.anima_dir
                    .join(".codex_home")
                    .join("workers")
                    .join("2")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        req.worker_slot = None;
        assert_eq!(
            super::super::codex_config::codex_home(&req),
            req.anima_dir.join(".codex_home")
        );
        Ok(())
    }
}
