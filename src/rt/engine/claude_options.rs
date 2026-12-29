//! Builds the direct `claude` CLI invocation and environment from a `RunRequest`.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::Value;
use uuid::Uuid;

use super::RunRequest;
use super::claude_config::ClaudeConfig;
use super::github_identity::{identities_from_data_dir, resolve_github_token_env};
use super::run_env::{self, RuntimeEnvContext};

pub(crate) const BUILTIN_TOOLS: &str = "Bash,Read,Write,Edit,WebSearch,WebFetch,ToolSearch,Agent";
pub(crate) const PROMPT_FILE_THRESHOLD: usize = 100_000;
/// A prepared CLI invocation. Dropping it removes any temporary prompt file.
#[derive(Debug)]
pub(crate) struct ClaudeLaunch {
    pub cli: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    prompt_file: Option<PathBuf>,
    hook_state_file: Option<PathBuf>,
}

impl Drop for ClaudeLaunch {
    fn drop(&mut self) {
        if let Some(path) = self.prompt_file.take() {
            let _ = fs::remove_file(path);
        }
        if let Some(path) = self.hook_state_file.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn inherited_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        let (Some(key), Some(value)) = (key.to_str(), value.to_str()) else {
            continue;
        };
        if key == "CLAUDECODE" {
            continue;
        }
        env.insert(key.to_string(), value.to_string());
    }
    env
}

fn req_env_map(req: &RunRequest) -> BTreeMap<String, String> {
    req.env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn project_dir(req: &RunRequest, env: &BTreeMap<String, String>) -> PathBuf {
    if let Some(value) = req
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "ANIMAWORKS_PROJECT_DIR")
        .map(|(_, v)| v)
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(value);
    }
    if let Some(value) = env.get("ANIMAWORKS_PROJECT_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(value);
    }
    // v1 `PROJECT_DIR` is the v1 install, not the run's cwd.
    if let Some(project) = crate::rt::paths::v1_project_dir() {
        return project;
    }
    if !req.cwd.as_os_str().is_empty() && req.cwd.exists() {
        return req.cwd.clone();
    }
    if let Some(parent) = req.data_dir.parent().filter(|p| p.exists()) {
        return parent.to_path_buf();
    }
    req.data_dir.clone()
}

pub(crate) fn resolve_sdk_model(model: &str, auth: &str) -> String {
    if auth == "bedrock" && model.starts_with("bedrock/") {
        return model["bedrock/".len()..].to_string();
    }
    strip_provider_prefix(model).to_string()
}

fn strip_provider_prefix(model: &str) -> &str {
    let rest = model
        .strip_prefix("anthropic/")
        .or_else(|| model.strip_prefix("bedrock/"))
        .or_else(|| model.strip_prefix("vertex_ai/"));
    let Some(mut rest) = rest else {
        return model;
    };
    let bytes = rest.as_bytes();
    if bytes.len() >= 13
        && bytes[0].is_ascii_lowercase()
        && bytes[1].is_ascii_lowercase()
        && &bytes[2..13] == b".anthropic."
    {
        rest = &rest[13..];
    }
    rest
}

fn bare_model_name(model: &str) -> &str {
    let stripped = strip_provider_prefix(model);
    stripped.rsplit('/').next().unwrap_or(stripped)
}

pub(crate) fn is_adaptive_model(model: &str) -> bool {
    let bare = bare_model_name(model);
    let Some(rest) = bare.strip_prefix("claude-") else {
        return false;
    };
    let Some((family, rest)) = rest.split_once('-') else {
        return false;
    };
    if !matches!(family, "opus" | "sonnet" | "fable" | "mythos" | "haiku") {
        return false;
    }
    let major_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if major_digits == 0 {
        return false;
    }
    let Ok(major) = rest[..major_digits].parse::<u32>() else {
        return false;
    };
    // v1 regex `(?:-(\d{1,2}))?(?!\d)` greedily consumes at most two minor
    // digits and ignores the optional minor when a third digit follows.
    let minor = rest[major_digits..]
        .strip_prefix('-')
        .and_then(|tail| {
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 1 || digits == 2 {
                tail[..digits].parse::<u32>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    if family == "haiku" {
        return false;
    }
    if (major, minor) >= (4, 7) {
        return true;
    }
    (major, minor) == (4, 6) && matches!(family, "opus" | "sonnet")
}

fn is_bedrock_kimi(model: &str) -> bool {
    let lower = model.to_lowercase();
    model.starts_with("bedrock/") && (lower.contains("kimi") || lower.contains("moonshot"))
}

pub(crate) fn supports_max_effort(model: &str) -> bool {
    if is_bedrock_kimi(model) {
        return false;
    }
    let bare = bare_model_name(model);
    if !bare.starts_with("claude-") {
        return true;
    }
    is_adaptive_model(model) && !bare.starts_with("claude-sonnet-4-6")
}

pub(crate) fn resolve_thinking_effort(model: &str, effort: Option<&str>) -> String {
    let resolved = effort.filter(|e| !e.is_empty()).unwrap_or("high");
    if resolved == "max" && !supports_max_effort(model) {
        return "high".to_string();
    }
    resolved.to_string()
}

fn build_sdk_path_env(
    req: &RunRequest,
    inherited: &BTreeMap<String, String>,
    project_dir: &Path,
) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let existing = req
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .or_else(|| inherited.get("PATH").map(String::as_str))
        .unwrap_or("/usr/local/bin:/usr/bin:/bin");
    let mut merged: Vec<String> = Vec::new();
    // v1 `_sdk_options.py:84-106`: anima dir, the resolved dir of the Python running v1, the v1
    // venv bin (where `animaworks` / `animaworks-tool` live), then the inherited PATH.
    // Unlike the Codex setup, v1 adds the venv bin here without checking that it exists.
    let mut candidates = vec![req.anima_dir.to_string_lossy().into_owned()];
    candidates.extend(crate::rt::paths::v1_launcher_dir_for(project_dir));
    candidates.push(
        project_dir
            .join(".venv")
            .join("bin")
            .to_string_lossy()
            .into_owned(),
    );
    for part in candidates
        .iter()
        .map(String::as_str)
        .chain(existing.split(sep))
    {
        let part = part.trim();
        if !part.is_empty() && !merged.iter().any(|m| m == part) {
            merged.push(part.to_string());
        }
    }
    merged.join(sep)
}

fn create_hook_state_file(req: &RunRequest) -> Option<PathBuf> {
    let run_dir = crate::rt::paths::run_dir_in(&req.data_dir);
    if fs::create_dir_all(&run_dir).is_err() {
        return None;
    }
    let path = run_dir.join(format!("claude-hook-{}.json", Uuid::new_v4().simple()));
    let start_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let state_value = serde_json::json!({
        "start_time": start_time,
        "hb_soft_warned": false,
    });
    if crate::rt::state::atomic_write_json(&path, &state_value).is_err() {
        return None;
    }
    Some(path)
}

/// `bash_max_output_chars` in `status.json` replaces Claude Code's own limit on Bash output.
fn bash_max_output_chars(anima_dir: &Path) -> Option<u64> {
    let text = fs::read_to_string(anima_dir.join("status.json")).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()?
        .get("bash_max_output_chars")?
        .as_u64()
        .filter(|chars| *chars > 0)
}

fn hook_soft_timeout(req: &RunRequest) -> i64 {
    crate::rt::config::load_config(Some(req.data_dir.as_path()))
        .map(|config| config.heartbeat.soft_timeout_seconds)
        .unwrap_or(300)
}

fn build_engine_env(
    req: &RunRequest,
    config: &ClaudeConfig,
    inherited: &BTreeMap<String, String>,
    runtime: &RuntimeEnvContext,
    hook_state_file: Option<&Path>,
) -> Result<BTreeMap<String, String>> {
    let mut env = inherited.clone();
    let project = project_dir(req, inherited);
    let path = build_sdk_path_env(req, inherited, &project);
    let base = [
        (
            "ANIMAWORKS_ANIMA_DIR".to_string(),
            req.anima_dir.to_string_lossy().into_owned(),
        ),
        (
            "ANIMAWORKS_PROJECT_DIR".to_string(),
            project.to_string_lossy().into_owned(),
        ),
        ("PATH".to_string(), path),
        (
            "CLAUDE_CODE_DISABLE_SKILL_IMPROVEMENT".to_string(),
            "true".to_string(),
        ),
        ("ENABLE_TOOL_SEARCH".to_string(), "false".to_string()),
        ("CLAUDECODE".to_string(), String::new()),
        ("BASH_DEFAULT_TIMEOUT_MS".to_string(), "1200000".to_string()),
        ("BASH_MAX_TIMEOUT_MS".to_string(), "1200000".to_string()),
    ];
    for (key, value) in base {
        env.insert(key, value);
    }
    if let Some(chars) = bash_max_output_chars(&req.anima_dir) {
        env.insert("BASH_MAX_OUTPUT_LENGTH".to_string(), chars.to_string());
    }
    env.insert(
        "ANIMAWORKS_DATA_DIR".to_string(),
        req.data_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "ANIMAWORKS_SERVER_URL".to_string(),
        run_env::server_url_for_request(Some(req)),
    );
    let task_id = super::workspace::task_id_from_identity(&runtime.task_identity);
    run_env::update_workspace_env_map(
        &mut env,
        &req.anima_dir,
        &runtime.session_type,
        task_id.as_deref(),
        runtime,
    )?;
    for (key, value) in runtime.to_env_pairs() {
        env.insert(key, value);
    }
    if let Some((key, value)) = runtime.internal_auth_pair() {
        env.insert(key, value);
    }
    if let Some(path) = hook_state_file {
        env.insert(
            "ANIMAWORKS_CLAUDE_HOOK_STATE_FILE".to_string(),
            path.to_string_lossy().into_owned(),
        );
    }
    env.insert(
        "ANIMAWORKS_HB_SOFT_TIMEOUT".to_string(),
        hook_soft_timeout(req).to_string(),
    );

    let auth = config.auth_mode();
    let sdk_model = resolve_sdk_model(&config.model, auth);
    apply_sdk_auth_env(&mut env, config, inherited, true, sdk_model);
    if let Some(url) = config.api_base_url.as_deref().filter(|u| !u.is_empty()) {
        env.insert("ANTHROPIC_BASE_URL".to_string(), url.to_string());
    }
    let identities = identities_from_data_dir(&req.data_dir);
    let search_path = inherited.get("PATH").cloned().or_else(|| {
        req.env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
    });
    for (key, value) in
        resolve_github_token_env(&req.anima_dir, &identities, search_path.as_deref())
    {
        env.insert(key, value);
    }
    for (key, value) in &req.env {
        env.insert(key.clone(), value.clone());
    }
    Ok(env)
}

/// Apply the Mode S auth environment (v1 `_build_env` / `_build_sdk_env`).
/// Cycle runs keep the empty `ANTHROPIC_API_KEY` marker in max mode; one-shot runs remove it.
pub(crate) fn apply_sdk_auth_env(
    env: &mut BTreeMap<String, String>,
    config: &ClaudeConfig,
    inherited: &BTreeMap<String, String>,
    insert_empty_api_key_for_max: bool,
    sdk_model: String,
) {
    let auth = config.auth_mode();
    match auth {
        "api" => {
            let key = config.resolve_api_key(inherited).unwrap_or_default();
            env.insert("ANTHROPIC_API_KEY".to_string(), key);
        }
        "bedrock" => {
            env.insert("ANTHROPIC_API_KEY".to_string(), String::new());
            env.insert("CLAUDE_CODE_USE_BEDROCK".to_string(), "1".to_string());
            env.insert("DISABLE_TELEMETRY".to_string(), "1".to_string());
            env.insert("DISABLE_ERROR_REPORTING".to_string(), "1".to_string());
            env.insert("DISABLE_AUTOUPDATER".to_string(), "1".to_string());
            env.insert(
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(),
                "1".to_string(),
            );
            env.insert(
                "ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(),
                sdk_model.clone(),
            );
            env.insert("ANTHROPIC_SMALL_FAST_MODEL".to_string(), sdk_model);
            let mut extra = config.extra_keys.clone();
            extra.extend(config.aws_keys_from_secret_from_env(
                inherited,
                extra.get("aws_secret").map(String::as_str),
            ));
            for (env_key, extra_key) in [
                ("AWS_ACCESS_KEY_ID", "aws_access_key_id"),
                ("AWS_SECRET_ACCESS_KEY", "aws_secret_access_key"),
                ("AWS_SESSION_TOKEN", "aws_session_token"),
                ("AWS_REGION", "aws_region_name"),
                ("AWS_PROFILE", "aws_profile"),
            ] {
                let value = extra
                    .get(extra_key)
                    .filter(|v| !v.is_empty())
                    .cloned()
                    .or_else(|| inherited.get(env_key).filter(|v| !v.is_empty()).cloned());
                if let Some(value) = value {
                    env.insert(env_key.to_string(), value);
                }
            }
        }
        "vertex" => {
            env.insert("ANTHROPIC_API_KEY".to_string(), String::new());
            env.insert("CLAUDE_CODE_USE_VERTEX".to_string(), "1".to_string());
            for (env_key, extra_key) in [
                ("CLOUD_ML_PROJECT_ID", "vertex_project"),
                ("CLOUD_ML_REGION", "vertex_location"),
                ("GOOGLE_APPLICATION_CREDENTIALS", "vertex_credentials"),
            ] {
                let value = config
                    .extra_keys
                    .get(extra_key)
                    .filter(|v| !v.is_empty())
                    .cloned()
                    .or_else(|| inherited.get(env_key).filter(|v| !v.is_empty()).cloned());
                if let Some(value) = value {
                    env.insert(env_key.to_string(), value);
                }
            }
        }
        _ => {
            if insert_empty_api_key_for_max {
                env.insert("ANTHROPIC_API_KEY".to_string(), String::new());
            } else {
                env.remove("ANTHROPIC_API_KEY");
            }
            if let Some(token) = config.oauth_token_from_secret_from_env(
                inherited,
                config
                    .extra_keys
                    .get("oauth_token_secret")
                    .map(String::as_str),
            ) {
                env.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), token);
            }
        }
    }
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Format like Python `json.dumps` default (", " / ": ") for argv parity.
fn python_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => json_string(s),
        Value::Array(items) => {
            let body: Vec<String> = items.iter().map(python_json).collect();
            format!("[{}]", body.join(", "))
        }
        Value::Object(map) => {
            let body: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", json_string(k), python_json(v)))
                .collect();
            format!("{{{}}}", body.join(", "))
        }
    }
}

fn insert_pair(vec: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = vec.iter_mut().find(|(k, _)| k == key) {
        existing.1 = value;
    } else {
        vec.push((key.to_string(), value));
    }
}

fn mcp_env_pairs(req: &RunRequest, runtime: &RuntimeEnvContext) -> Vec<(String, String)> {
    let mut pairs = run_env::build_claude_mcp_env(req, runtime);
    for (key, value) in &req.mcp.env {
        insert_pair(&mut pairs, key, value.clone());
    }
    pairs
}

fn env_object_json(pairs: &[(String, String)]) -> String {
    let body: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}: {}", json_string(k), json_string(v)))
        .collect();
    format!("{{{}}}", body.join(", "))
}

fn mcp_config_json(req: &RunRequest, config: &ClaudeConfig, runtime: &RuntimeEnvContext) -> String {
    let env = mcp_env_pairs(req, runtime);
    let args: Vec<String> = req.mcp.args.iter().map(|a| json_string(a)).collect();
    let aw = format!(
        "{{\"command\": {}, \"args\": [{}], \"env\": {}}}",
        json_string(&req.mcp.command.to_string_lossy()),
        args.join(", "),
        env_object_json(&env),
    );
    let mut entries: Vec<(String, String)> = vec![("aw".to_string(), aw)];
    for (name, value) in &config.extra_mcp_servers {
        let serialized = python_json(value);
        if let Some(existing) = entries.iter_mut().find(|(k, _)| k == name) {
            existing.1 = serialized;
        } else {
            entries.push((name.clone(), serialized));
        }
    }
    let servers: Vec<String> = entries
        .iter()
        .map(|(k, v)| format!("{}: {}", json_string(k), v))
        .collect();
    format!("{{\"mcpServers\": {{{}}}}}", servers.join(", "))
}

fn shell_quote(value: &str) -> String {
    match shlex::try_quote(value) {
        Ok(quoted) => quoted.into_owned(),
        Err(_) => format!("'{}'", value.replace('\'', "'\\''")),
    }
}

fn hook_command_mode(req: &RunRequest, post: bool) -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("animaworks-v2"));
    let global = req.data_dir.join("permissions.global.json");
    let mut parts = vec![
        shell_quote(&exe.to_string_lossy()),
        "claude-hook".to_string(),
    ];
    if post {
        parts.push("post".to_string());
    }
    parts.extend([
        "--anima-dir".to_string(),
        shell_quote(&req.anima_dir.to_string_lossy()),
        "--global-permissions".to_string(),
        shell_quote(&global.to_string_lossy()),
    ]);
    parts.join(" ")
}

pub(crate) fn hook_command(req: &RunRequest) -> String {
    hook_command_mode(req, false)
}

pub(crate) fn post_hook_command(req: &RunRequest) -> String {
    hook_command_mode(req, true)
}

pub(crate) fn settings_json(req: &RunRequest) -> String {
    let command = hook_command(req);
    let post_command = post_hook_command(req);
    let hook = format!(
        "[{{\"type\": \"command\", \"command\": {}, \"timeout\": 30}}]",
        json_string(&command)
    );
    let post_hook = format!(
        "[{{\"type\": \"command\", \"command\": {}, \"timeout\": 30}}]",
        json_string(&post_command)
    );
    format!(
        "{{\"hooks\": {{\"PreToolUse\": [{{\"matcher\": \".*\", \"hooks\": {hook}}}], \"PostToolUse\": [{{\"hooks\": {post_hook}}}]}}}}"
    )
}

fn resolve_cli(req: &RunRequest) -> PathBuf {
    let from_req = req
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "ANIMAWORKS_CLAUDE_CLI")
        .map(|(_, v)| v.clone());
    let from_process = std::env::var("ANIMAWORKS_CLAUDE_CLI").ok();
    let value = from_req
        .or(from_process)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "claude".to_string());
    PathBuf::from(value)
}

/// Build the CLI argv, env, cwd and temporary prompt file for one attempt.
pub(crate) fn build(
    req: &RunRequest,
    config: &ClaudeConfig,
    resume: Option<&str>,
) -> Result<ClaudeLaunch> {
    let inherited = inherited_env();
    let runtime = RuntimeEnvContext::from_request(req);
    let hook_state_file = create_hook_state_file(req);
    let env_map = build_engine_env(
        req,
        config,
        &inherited,
        &runtime,
        hook_state_file.as_deref(),
    )?;
    let auth = config.auth_mode();
    let sdk_model = resolve_sdk_model(&config.model, auth);
    let cli = resolve_cli(req);
    let mut args: Vec<String> = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
    ];

    let prompt_file = if req.system_prompt.len() > PROMPT_FILE_THRESHOLD {
        let path =
            std::env::temp_dir().join(format!("aw-sysprompt-{}.txt", Uuid::new_v4().simple()));
        fs::write(&path, req.system_prompt.as_bytes())
            .with_context(|| format!("write system prompt file {}", path.display()))?;
        args.extend(["--system-prompt".to_string(), String::new()]);
        Some(path)
    } else {
        args.extend(["--system-prompt".to_string(), req.system_prompt.clone()]);
        None
    };

    if !sdk_model.is_empty() {
        args.extend(["--model".to_string(), sdk_model]);
    }
    args.extend(["--permission-prompt-tool".to_string(), "stdio".to_string()]);
    args.extend([
        "--permission-mode".to_string(),
        "bypassPermissions".to_string(),
    ]);
    if let Some(session) = resume.filter(|s| !s.is_empty()) {
        args.push(format!("--resume={session}"));
    }
    args.extend(["--settings".to_string(), settings_json(req)]);
    let mcp = mcp_config_json(req, config, &runtime);
    args.extend(["--mcp-config".to_string(), mcp]);
    args.push("--include-partial-messages".to_string());
    args.push("--replay-user-messages".to_string());
    args.push("--setting-sources=".to_string());
    args.push("--strict-mcp-config".to_string());
    args.extend(["--tools".to_string(), BUILTIN_TOOLS.to_string()]);
    if let Some(path) = &prompt_file {
        args.extend([
            "--system-prompt-file".to_string(),
            path.to_string_lossy().into_owned(),
        ]);
    }
    if req.effort_override && !is_adaptive_model(&config.model) {
        // Aliases such as `opus` are not recognised as adaptive, but the CLI accepts an effort.
        if let Some(effort) = req.thinking_effort.as_deref()
            && !config.model.contains("haiku")
        {
            args.extend(["--effort".to_string(), effort.to_string()]);
        }
    } else if is_adaptive_model(&config.model) {
        if config.thinking == Some(true) {
            args.extend(["--thinking".to_string(), "adaptive".to_string()]);
            args.extend([
                "--effort".to_string(),
                resolve_thinking_effort(&config.model, config.thinking_effort.as_deref()),
            ]);
        } else if req.effort_override
            || (config.thinking.is_none() && config.thinking_effort.is_some())
        {
            args.extend([
                "--effort".to_string(),
                resolve_thinking_effort(&config.model, config.thinking_effort.as_deref()),
            ]);
        }
    }
    args.extend(["--input-format".to_string(), "stream-json".to_string()]);

    let env: Vec<(String, String)> = env_map.into_iter().collect();
    Ok(ClaudeLaunch {
        cli,
        args,
        env,
        cwd: req.cwd.clone(),
        prompt_file,
        hook_state_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::{McpLaunch, Mode, RunRequest};
    use std::time::Duration;

    #[test]
    fn bash_output_follows_claude_code_unless_the_anima_sets_a_limit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let status = temp.path().join("status.json");
        assert_eq!(bash_max_output_chars(temp.path()), None);
        for (text, expected) in [
            (r#"{"model":"x"}"#, None),
            (r#"{"bash_max_output_chars":0}"#, None),
            (r#"{"bash_max_output_chars":10000}"#, Some(10000)),
        ] {
            fs::write(&status, text)?;
            assert_eq!(bash_max_output_chars(temp.path()), expected, "{text}");
        }
        Ok(())
    }

    #[test]
    fn build_engine_env_applies_request_process_role_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let data_dir = root.join("data");
        let anima_dir = data_dir.join("animas").join("alice");
        fs::create_dir_all(&anima_dir)?;
        let mut inherited = BTreeMap::new();
        inherited.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
        inherited.insert("HOME".to_string(), root.to_string_lossy().into_owned());
        let req = RunRequest {
            effort_override: false,
            anima: "alice".to_string(),
            anima_dir: anima_dir.clone(),
            data_dir,
            mode: Mode::S,
            model: "anthropic/claude-opus-4-6".to_string(),
            credential: None,
            thinking_effort: None,
            system_prompt: "system".to_string(),
            user_prompt: "user".to_string(),
            cwd: anima_dir,
            trigger: "chat".to_string(),
            session_type: "chat".to_string(),
            thread_id: "default".to_string(),
            resume: false,
            streaming: false,
            worker_slot: None,
            idle_timeout: Duration::from_secs(5),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: McpLaunch {
                command: PathBuf::from("/bin/mcp"),
                args: Vec::new(),
                env: Vec::new(),
            },
            env: vec![("ANIMAWORKS_PROCESS_ROLE".to_string(), "anima".to_string())],
        };
        let config = ClaudeConfig {
            model: "anthropic/claude-opus-4-6".to_string(),
            credential: None,
            mode_s_auth: Some("max".to_string()),
            api_key: None,
            api_key_env: "ANTHROPIC_API_KEY".to_string(),
            api_base_url: None,
            extra_keys: BTreeMap::new(),
            extra_mcp_servers: Vec::new(),
            thinking: None,
            thinking_effort: None,
            enclave_enabled: false,
            enclave_secrets_dir: None,
            github_identities: BTreeMap::new(),
            context_threshold: 0.5,
            context_absolute_ceiling: 0.75,
            model_context_windows: BTreeMap::new(),
        };
        let runtime = RuntimeEnvContext::from_request(&req);
        let env = build_engine_env(&req, &config, &inherited, &runtime, None)?;
        assert_eq!(
            env.iter()
                .filter(|(key, _)| *key == "ANIMAWORKS_PROCESS_ROLE")
                .count(),
            1
        );
        assert_eq!(
            env.get("ANIMAWORKS_PROCESS_ROLE").map(String::as_str),
            Some("anima")
        );

        // An effort picked in the chat reaches the CLI for aliases too, even with thinking off.
        let effort = |model: &str, picked: bool, thinking: Option<bool>| -> Result<bool> {
            let mut req = req.clone();
            req.env
                .push(("ANIMAWORKS_CLAUDE_CLI".into(), "/bin/true".into()));
            req.effort_override = picked;
            req.thinking_effort = picked.then(|| "xhigh".to_string());
            let mut config = config.clone();
            config.model = model.to_string();
            config.thinking = thinking;
            config.thinking_effort = req.thinking_effort.clone();
            let launch = build(&req, &config, None)?;
            Ok(launch
                .args
                .windows(2)
                .any(|pair| pair == ["--effort", "xhigh"]))
        };
        assert!(effort("opus", true, None)?);
        assert!(effort("claude-opus-5-5", true, Some(false))?);
        assert!(!effort("opus", false, None)?);
        assert!(!effort("claude-haiku-4-5", true, None)?);
        Ok(())
    }
}
