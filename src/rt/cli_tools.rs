//! Shared CLI detection helpers used by model discovery and usage relogin.
use super::cli_env::{CliEnv, CliOutput};
use std::path::PathBuf;

pub fn home_dir(env: &dyn CliEnv) -> PathBuf {
    env.home().unwrap_or_default()
}

pub fn expand_home(env: &dyn CliEnv, raw: &str) -> String {
    if raw == "~" {
        return home_dir(env).to_string_lossy().into_owned();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir(env).join(rest).to_string_lossy().into_owned();
    }
    raw.to_string()
}

fn usable_version(env: &dyn CliEnv, candidate: &str, args: &[&str]) -> bool {
    env.run(candidate, args).is_some_and(|out| out.status == 0)
}

pub fn claude_executable(env: &dyn CliEnv) -> Option<String> {
    let home = home_dir(env);
    let mut candidates: Vec<String> = Vec::new();
    if cfg!(windows) {
        if let Some(appdata) = env.env("APPDATA") {
            let npm_bin = PathBuf::from(appdata).join("npm");
            for name in ["claude.cmd", "claude.exe", "claude"] {
                let path = npm_bin.join(name);
                if path.is_file() {
                    let value = path.to_string_lossy().into_owned();
                    if !candidates.contains(&value) {
                        candidates.push(value);
                    }
                }
            }
        }
    } else {
        for path in [
            home.join(".npm-global/bin/claude"),
            PathBuf::from("/usr/local/bin/claude"),
            home.join(".local/bin/claude"),
        ] {
            if path.is_file() {
                let value = path.to_string_lossy().into_owned();
                if !candidates.contains(&value) {
                    candidates.push(value);
                }
            }
        }
    }
    if let Some(p) = env.which("claude") {
        let value = p.to_string_lossy().into_owned();
        if !candidates.contains(&value) {
            candidates.push(value);
        }
    }
    candidates
        .into_iter()
        .find(|candidate| usable_version(env, candidate, &["--version"]))
}

fn embedded_codex_candidates(home: &std::path::Path) -> Vec<String> {
    let mut raw: Vec<PathBuf> = Vec::new();
    let mut antigravity_candidates: Vec<PathBuf> = Vec::new();
    let antigravity = home.join(".antigravity").join("extensions");
    if antigravity.is_dir()
        && let Ok(entries) = std::fs::read_dir(&antigravity)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("openai.chatgpt-") {
                let candidate = entry
                    .path()
                    .join("bin")
                    .join("windows-x86_64")
                    .join("codex.exe");
                if candidate.is_file() {
                    antigravity_candidates.push(candidate);
                }
            }
        }
    }
    antigravity_candidates.sort_by(|a, b| {
        let a = a.to_string_lossy();
        let b = b.to_string_lossy();
        b.cmp(&a)
    });
    raw.extend(antigravity_candidates);
    let mut package_candidates: Vec<PathBuf> = Vec::new();
    let packages = home.join("AppData").join("Local").join("Packages");
    if packages.is_dir()
        && let Ok(entries) = std::fs::read_dir(&packages)
    {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("OpenAI.Codex_") {
                continue;
            }
            let local_cache = entry.path().join("LocalCache");
            if !local_cache.is_dir() {
                continue;
            }
            let mut stack = vec![local_cache];
            while let Some(dir) = stack.pop() {
                let Ok(items) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for item in items.flatten() {
                    let path = item.path();
                    let Ok(file_type) = item.file_type() else {
                        continue;
                    };
                    if file_type.is_dir() {
                        stack.push(path);
                    } else if file_type.is_file()
                        && path.file_name().is_some_and(|n| n == "codex.exe")
                    {
                        package_candidates.push(path);
                    }
                }
            }
        }
    }
    package_candidates.sort_by(|a, b| {
        let a = a.to_string_lossy();
        let b = b.to_string_lossy();
        b.cmp(&a)
    });
    raw.extend(package_candidates);
    raw.into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

pub fn codex_executable(env: &dyn CliEnv) -> Option<String> {
    let home = home_dir(env);
    let mut candidates: Vec<String> = Vec::new();
    for key in ["ANIMAWORKS_CODEX_PATH", "CODEX_PATH"] {
        if let Some(value) = env.env(key) {
            let expanded = expand_home(env, &value);
            if !expanded.is_empty() && !candidates.contains(&expanded) {
                candidates.push(expanded);
            }
        }
    }
    for candidate in embedded_codex_candidates(&home) {
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    let local_bin = home
        .join(".local/bin")
        .join(if cfg!(windows) { "codex.exe" } else { "codex" });
    if local_bin.is_file() {
        let value = local_bin.to_string_lossy().into_owned();
        if !candidates.contains(&value) {
            candidates.push(value);
        }
    }
    if let Some(p) = env.which("codex") {
        let value = p.to_string_lossy().into_owned();
        if !candidates.contains(&value) {
            candidates.push(value);
        }
    }
    candidates
        .into_iter()
        .find(|candidate| usable_version(env, candidate, &["--help"]))
}

pub fn codex_auth_path(env: &dyn CliEnv) -> PathBuf {
    home_dir(env).join(".codex").join("auth.json")
}

pub fn is_codex_cli_available(env: &dyn CliEnv) -> bool {
    codex_executable(env).is_some()
}

pub fn is_codex_login_available(env: &dyn CliEnv) -> bool {
    let auth_path = codex_auth_path(env);
    if super::cli_env::parse_nonempty_json(&auth_path) {
        return true;
    }
    let Some(executable) = codex_executable(env) else {
        return false;
    };
    let Some(result) = env.run(&executable, &["login", "status"]) else {
        return false;
    };
    let combined = result.combined();
    result.status == 0 && combined.contains("Logged in")
}

pub fn codex_login_status(env: &dyn CliEnv) -> Option<String> {
    let executable = codex_executable(env)?;
    let result = env.run(&executable, &["login", "status"])?;
    let combined = result.combined();
    (result.status == 0 && combined.contains("Logged in")).then(|| combined.trim().to_string())
}

pub fn codex_device_login_payload(env: &dyn CliEnv) -> serde_json::Value {
    use serde_json::json;
    let Some(executable) = codex_executable(env) else {
        return json!({"ok": false, "message": "Codex CLI is not installed"});
    };
    if let Some(combined) = codex_login_status(env) {
        return json!({
            "ok": true,
            "already_logged_in": true,
            "message": if combined.is_empty() { "Logged in".to_string() } else { combined },
        });
    }
    let Some(result) = env.run(&executable, &["login", "--device-auth"]) else {
        return json!({
            "ok": false,
            "already_logged_in": false,
            "message": "Failed to start Codex device login",
        });
    };
    let output = result.combined();
    let trimmed = output.trim().to_string();
    let login_url = regex::Regex::new("(?i)https://auth\\.openai\\.com/codex/device")
        .ok()
        .and_then(|re| re.find(&output).map(|m| m.as_str().to_string()));
    // Device codes are shaped like ABCD-EFGHI (4-5/5 uppercase alnum).
    let device_code = regex::Regex::new(r"\b([A-Z0-9]{4}-[A-Z0-9]{5})\b")
        .ok()
        .and_then(|re| re.captures(&output).map(|cap| cap[1].to_string()));
    let ok = login_url.is_some() && device_code.is_some();
    let mut payload = json!({
        "ok": ok,
        "already_logged_in": false,
        "message": if trimmed.is_empty() {
            "Failed to start Codex device login".to_string()
        } else {
            trimmed
        },
    });
    if let Some(url) = login_url {
        payload["login_url"] = json!(url);
    }
    if let Some(code) = device_code {
        payload["device_code"] = json!(code);
    }
    payload
}

pub fn grok_executable(env: &dyn CliEnv) -> Option<String> {
    env.which("grok").map(|p| p.to_string_lossy().into_owned())
}

pub fn is_grok_authenticated(env: &dyn CliEnv) -> bool {
    let auth_path = home_dir(env).join(".grok").join("auth.json");
    super::cli_env::parse_nonempty_json(&auth_path)
}

pub fn is_agy_cli_available(env: &dyn CliEnv) -> bool {
    env.which("agy").is_some()
}

pub fn launch_claude_login_terminal(env: &dyn CliEnv, executable: &str) -> bool {
    let mut target = std::path::PathBuf::from(executable);
    if target
        .extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("cmd"))
    {
        let bare = target.with_extension("");
        if bare.exists() {
            target = bare;
        }
    }
    let command = format!(
        "set \"ANTHROPIC_API_KEY=\" && {} /login",
        target.to_string_lossy()
    );
    env.run("cmd.exe", &["/k", &command]).is_some()
}

pub fn run_output(env: &dyn CliEnv, program: &str, args: &[&str]) -> Option<CliOutput> {
    env.run(program, args)
}
