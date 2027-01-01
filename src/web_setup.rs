//! Setup wizard browser API routes (v1 `server/routes/setup.py`).
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crate::Shared;
use crate::rt::internal_api::validation::{parse_model_request, validation_body};

const PROVIDERS: &[(&str, &str, &[&str], Option<&str>)] = &[
    (
        "anthropic",
        "Anthropic",
        &["claude-opus-5-5", "claude-sonnet-5-5"],
        Some("ANTHROPIC_API_KEY"),
    ),
    (
        "openai",
        "OpenAI",
        &["openai/gpt-4.1", "openai/gpt-4.1-mini"],
        Some("OPENAI_API_KEY"),
    ),
    (
        "google",
        "Google",
        &["google/gemini-2.5-flash", "google/gemini-2.5-pro"],
        Some("GOOGLE_API_KEY"),
    ),
    (
        "cursor_agent",
        "Cursor Agent",
        &["cursor/claude-sonnet-4-6"],
        None,
    ),
    (
        "gemini_cli",
        "Gemini CLI",
        &["gemini/2.5-pro", "gemini/2.5-flash"],
        None,
    ),
    (
        "ollama",
        "Ollama (Local)",
        &[
            "ollama/qwen2.5-coder:14b",
            "ollama/deepseek-r1:8b",
            "ollama/glm4:9b",
            "ollama/gemma3:12b",
        ],
        None,
    ),
];

const LOCALES: &[&str] = &[
    "en", "ja", "zh-CN", "zh-TW", "ko", "es", "fr", "de", "pt", "it", "ru", "ar", "hi", "tr", "vi",
    "th", "id",
];
const COMPLETE_PROVIDERS: &[&str] = &[
    "claude_code",
    "codex",
    "anthropic",
    "openai",
    "google",
    "cursor_agent",
    "gemini_cli",
    "ollama",
];

/// Shared setup runtime state. Production copies the process environment once at startup;
/// tests inject an explicit map and local provider URLs without touching process-global state.
#[derive(Clone)]
pub struct SetupState {
    setup_complete: Arc<AtomicBool>,
    env: Arc<HashMap<String, String>>,
    anthropic_url: String,
    openai_url: String,
    google_url: String,
    http_timeout: Duration,
}

impl SetupState {
    pub fn new(setup_complete: bool) -> Self {
        // v1 setup.py calls these fixed provider URLs; only tests point elsewhere (`for_test`).
        let env: HashMap<String, String> = std::env::vars().collect();
        Self {
            setup_complete: Arc::new(AtomicBool::new(setup_complete)),
            env: Arc::new(env),
            anthropic_url: "https://api.anthropic.com/v1/messages".into(),
            openai_url: "https://api.openai.com/v1/models".into(),
            google_url: "https://generativelanguage.googleapis.com/v1beta/models".into(),
            http_timeout: Duration::from_secs(10),
        }
    }

    #[cfg(test)]
    pub fn for_test(
        setup_complete: bool,
        env: HashMap<String, String>,
        anthropic_url: impl Into<String>,
        openai_url: impl Into<String>,
        google_url: impl Into<String>,
        http_timeout: Duration,
    ) -> Self {
        Self {
            setup_complete: Arc::new(AtomicBool::new(setup_complete)),
            env: Arc::new(env),
            anthropic_url: anthropic_url.into(),
            openai_url: openai_url.into(),
            google_url: google_url.into(),
            http_timeout,
        }
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.setup_complete)
    }

    #[cfg(test)]
    pub fn is_complete(&self) -> bool {
        self.setup_complete.load(Ordering::SeqCst)
    }

    pub fn mark_complete(&self) {
        self.setup_complete.store(true, Ordering::SeqCst);
    }
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/setup/environment", get(environment))
        // The same facts for the settings page: /api/setup needs no sign-in, so it closes
        // once the setup is done.
        .route("/api/settings/cli-tools", get(environment))
        .route("/api/setup/detect-locale", get(detect_locale))
        .route("/api/setup/validate-key", post(validate_key))
        .route("/api/setup/codex/device-login", post(codex_device_login))
        .route("/api/setup/complete", post(complete_setup))
}

async fn request_map(request: axum::extract::Request) -> Result<Map<String, Value>, Response> {
    parse_model_request(request, |_map, _errors| {})
        .await
        .map_err(|err| (StatusCode::from_u16(err.status).unwrap(), Json(err.body)).into_response())
}

fn error_item(kind: &str, loc: Vec<Value>, msg: &str, input: Value, ctx: Option<Value>) -> Value {
    let mut item = Map::new();
    item.insert("type".into(), Value::String(kind.into()));
    item.insert("loc".into(), Value::Array(loc));
    item.insert("msg".into(), Value::String(msg.into()));
    item.insert("input".into(), input);
    if let Some(ctx) = ctx {
        item.insert("ctx".into(), ctx);
    }
    Value::Object(item)
}

fn body_loc(field: &str) -> Vec<Value> {
    vec![Value::String("body".into()), Value::String(field.into())]
}

fn missing_error(field: &str, map: &Map<String, Value>) -> Value {
    error_item(
        "missing",
        body_loc(field),
        "Field required",
        Value::Object(map.clone()),
        None,
    )
}

fn string_field(
    map: &Map<String, Value>,
    field: &str,
    default: Option<&str>,
    errors: &mut Vec<Value>,
) -> Option<String> {
    match map.get(field) {
        None => match default {
            Some(v) => Some(v.to_string()),
            None => {
                errors.push(missing_error(field, map));
                None
            }
        },
        Some(Value::String(v)) => Some(v.clone()),
        Some(other) => {
            errors.push(error_item(
                "string_type",
                body_loc(field),
                "Input should be a valid string",
                other.clone(),
                None,
            ));
            default.map(str::to_string)
        }
    }
}

fn validation_response(errors: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(validation_body(errors)),
    )
        .into_response()
}

fn json_response(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

async fn environment(State(a): State<Shared>) -> Response {
    let env = &a.setup.env;
    let claude_exe = claude_executable(&a.setup).await;
    let claude_status = match claude_exe {
        Some(exe) => claude_auth_status(&a.setup, &exe).await,
        None => ClaudeAuthStatus {
            installed: false,
            logged_in: false,
            subscription_type: None,
        },
    };
    let codex_exe = codex_executable(&a.setup).await;
    let codex_login = match &codex_exe {
        Some(exe) => codex_login_available(&a.setup, exe).await,
        None => false,
    };
    let cursor_available = find_path_executable(env, "agent").is_some()
        || find_path_executable(env, "cursor-agent").is_some()
        || find_path_executable(env, "cursor").is_some();
    let cursor_auth = cursor_agent_authenticated(env);
    let gemini_available = find_path_executable(env, "gemini").is_some();
    let gemini_auth = gemini_authenticated(env);
    let locale = crate::rt::config::load_config(&a.root)
        .map(|c| c.locale)
        .unwrap_or_else(|_| "ja".to_string());
    let providers: Vec<Value> = PROVIDERS
        .iter()
        .map(|(id, name, models, env_key)| {
            let mut p = Map::new();
            p.insert("id".into(), Value::String((*id).into()));
            p.insert("name".into(), Value::String((*name).into()));
            p.insert(
                "models".into(),
                Value::Array(models.iter().map(|m| Value::String((*m).into())).collect()),
            );
            p.insert(
                "env_key".into(),
                env_key.map_or(Value::Null, |v| Value::String(v.into())),
            );
            if *id == "openai" {
                p.insert("supports_codex_login".into(), Value::Bool(true));
            }
            Value::Object(p)
        })
        .collect();
    json_response(json!({
        "claude_code_available": claude_status.installed,
        "claude_code_authenticated": claude_status.logged_in,
        "claude_subscription_type": claude_status.subscription_type,
        "codex_cli_available": codex_exe.is_some(),
        "codex_login_available": codex_login,
        "cursor_agent_available": cursor_available,
        "cursor_agent_authenticated": cursor_auth,
        "gemini_cli_available": gemini_available,
        "gemini_authenticated": gemini_auth,
        "locale": locale,
        "providers": providers,
        "available_locales": LOCALES,
    }))
}

async fn detect_locale(State(_a): State<Shared>, headers: axum::http::HeaderMap) -> Response {
    let raw = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut parsed: Vec<(String, f64)> = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let mut pieces = part.split(';');
        let tag = pieces.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut q = 1.0_f64;
        for piece in pieces {
            let piece = piece.trim();
            if let Some(value) = piece.strip_prefix("q=") {
                q = value.parse::<f64>().unwrap_or(0.0);
            }
        }
        let normalized = normalize_locale_tag(&tag);
        parsed.push((normalized, q));
    }
    parsed.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let detected = parsed
        .iter()
        .map(|(tag, _)| tag.as_str())
        .find(|tag| LOCALES.contains(tag))
        .unwrap_or("ja")
        .to_string();
    json_response(json!({"detected": detected, "available": LOCALES}))
}

fn normalize_locale_tag(tag: &str) -> String {
    let parts: Vec<&str> = tag.split(['-', '_']).collect();
    let primary = parts.first().copied().unwrap_or("");
    if primary == "zh" {
        let rest = parts[1..].join("-");
        if rest.contains("cn") || rest.contains("hans") || rest.contains("sg") {
            return "zh-CN".into();
        }
        if rest.contains("tw")
            || rest.contains("hant")
            || rest.contains("hk")
            || rest.contains("mo")
        {
            return "zh-TW".into();
        }
        return "zh-CN".into();
    }
    primary.to_string()
}

#[derive(Clone)]
struct ClaudeAuthStatus {
    installed: bool,
    logged_in: bool,
    subscription_type: Option<Value>,
}

async fn claude_executable(state: &SetupState) -> Option<PathBuf> {
    // Reuse the shared engine discovery helper, then verify v1's usability check.
    let lookup = |name: &str| state.env.get(name).cloned().filter(|v| !v.is_empty());
    let head = crate::rt::runtime::fallback::cli_path_for_mode_with_env(
        crate::rt::engine::Mode::S,
        &lookup,
    );
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = head {
        candidates.push(p);
    }
    if let Some(home) = home_dir(&state.env) {
        for p in [
            home.join(".npm-global/bin/claude"),
            PathBuf::from("/usr/local/bin/claude"),
            home.join(".local/bin/claude"),
        ] {
            if p.is_file() && !candidates.contains(&p) {
                candidates.push(p);
            }
        }
    }
    if let Some(p) = find_path_executable(&state.env, "claude")
        && !candidates.contains(&p)
    {
        candidates.push(p);
    }
    for candidate in candidates {
        if let Some((code, _, _)) = run_command(
            state,
            &candidate.to_string_lossy(),
            &["--version"],
            Duration::from_secs(10),
        )
        .await
            && code == 0
        {
            return Some(candidate);
        }
    }
    None
}

async fn claude_auth_status(state: &SetupState, exe: &Path) -> ClaudeAuthStatus {
    let Some((code, stdout, _stderr)) = run_command(
        state,
        &exe.to_string_lossy(),
        &["auth", "status", "--json"],
        Duration::from_secs(15),
    )
    .await
    else {
        return ClaudeAuthStatus {
            installed: true,
            logged_in: false,
            subscription_type: None,
        };
    };
    if code != 0 {
        return ClaudeAuthStatus {
            installed: true,
            logged_in: false,
            subscription_type: None,
        };
    }
    let value: Value = serde_json::from_slice(&stdout).unwrap_or(Value::Null);
    let logged_in = value.get("loggedIn").map(py_truthy).unwrap_or(false);
    let subscription = value
        .get("subscriptionType")
        .filter(|v| !v.is_null())
        .cloned();
    ClaudeAuthStatus {
        installed: true,
        logged_in,
        subscription_type: subscription,
    }
}

async fn codex_executable(state: &SetupState) -> Option<PathBuf> {
    let lookup = |name: &str| state.env.get(name).cloned().filter(|v| !v.is_empty());
    let configured = crate::rt::runtime::fallback::cli_path_for_mode_with_env(
        crate::rt::engine::Mode::C,
        &lookup,
    );
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = configured {
        candidates.push(p);
    }
    if let Some(home) = home_dir(&state.env) {
        let local = home.join(".local/bin/codex");
        if local.is_file() && !candidates.contains(&local) {
            candidates.push(local);
        }
    }
    if let Some(p) = find_path_executable(&state.env, "codex")
        && !candidates.contains(&p)
    {
        candidates.push(p);
    }
    for candidate in candidates {
        if let Some((code, _, _)) = run_command(
            state,
            &candidate.to_string_lossy(),
            &["--help"],
            Duration::from_secs(5),
        )
        .await
            && code == 0
        {
            return Some(candidate);
        }
    }
    None
}

async fn codex_login_available(state: &SetupState, exe: &Path) -> bool {
    if let Some(home) = home_dir(&state.env) {
        let auth = home.join(".codex/auth.json");
        if let Ok(text) = fs::read_to_string(&auth)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && py_truthy(&value)
        {
            return true;
        }
    }
    if let Some((code, stdout, stderr)) = run_command(
        state,
        &exe.to_string_lossy(),
        &["login", "status"],
        Duration::from_secs(10),
    )
    .await
    {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
        return code == 0 && combined.contains("Logged in");
    }
    false
}

fn home_dir(env: &HashMap<String, String>) -> Option<PathBuf> {
    env.get("HOME")
        .or_else(|| env.get("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn find_path_executable(env: &HashMap<String, String>, name: &str) -> Option<PathBuf> {
    let path = env.get("PATH")?;
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn cursor_agent_authenticated(env: &HashMap<String, String>) -> bool {
    let Some(home) = home_dir(env) else {
        return false;
    };
    let auth_dir = home.join(".cursor-agent");
    if !auth_dir.is_dir() {
        return false;
    }
    let primary = auth_dir.join("auth.json");
    if primary.is_file()
        && let Ok(text) = fs::read_to_string(&primary)
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && py_truthy(&value)
    {
        return true;
    }
    let Ok(entries) = fs::read_dir(&auth_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file()
            || path.file_name().and_then(|v| v.to_str()) == Some("auth.json")
            || path
                .extension()
                .and_then(|v| v.to_str())
                .map(|e| e.to_ascii_lowercase())
                != Some("json".into())
        {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && py_truthy(&value)
        {
            return true;
        }
    }
    false
}

fn gemini_authenticated(env: &HashMap<String, String>) -> bool {
    if env
        .get("GEMINI_API_KEY")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    let Some(home) = home_dir(env) else {
        return false;
    };
    let path = home.join(".gemini/oauth_creds.json");
    if !path.is_file() {
        return false;
    }
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|v| py_truthy(&v))
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

async fn run_command(
    state: &SetupState,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<(i32, Vec<u8>, Vec<u8>)> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in state.env.iter() {
        cmd.env(k, v);
    }
    let child = cmd.spawn().ok()?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Some((out.status.code().unwrap_or(-1), out.stdout, out.stderr)),
        // On timeout the child is killed by `kill_on_drop`; pipes are not joined after kill.
        _ => None,
    }
}

async fn validate_key(State(a): State<Shared>, request: axum::extract::Request) -> Response {
    let map = match request_map(request).await {
        Ok(m) => m,
        Err(res) => return res,
    };
    let mut errors = Vec::new();
    let provider = string_field(&map, "provider", None, &mut errors);
    let auth_mode =
        string_field(&map, "auth_mode", Some("api_key"), &mut errors).unwrap_or_default();
    let api_key = string_field(&map, "api_key", Some(""), &mut errors).unwrap_or_default();
    let ollama_url = string_field(&map, "ollama_url", Some(""), &mut errors).unwrap_or_default();
    if !errors.is_empty() {
        return validation_response(errors);
    }
    let provider = provider.unwrap_or_default();
    let value = match provider.as_str() {
        "claude_code" => validate_claude_login(&a.setup).await,
        "codex" => validate_codex_login(&a.setup).await,
        "anthropic" if auth_mode == "claude_code_login" => validate_claude_login(&a.setup).await,
        "anthropic" => validate_anthropic(&a.setup, &api_key).await,
        "openai" if auth_mode == "codex_login" => validate_codex_login(&a.setup).await,
        "openai" => validate_openai(&a.setup, &api_key).await,
        "google" => validate_google(&a.setup, &api_key).await,
        "ollama" => {
            let _ = ollama_url;
            json!({"valid": true, "message": "Ollama does not require an API key"})
        }
        "cursor_agent" => validate_cursor(&a.setup),
        "gemini_cli" => validate_gemini(&a.setup),
        other => json!({"valid": false, "message": format!("Unknown provider: {other}")}),
    };
    json_response(value)
}

async fn validate_claude_login(state: &SetupState) -> Value {
    let Some(exe) = claude_executable(state).await else {
        return json!({
            "valid": false,
            "code": "not_installed",
            "message": "Claude Code CLI is not installed",
        });
    };
    let status = claude_auth_status(state, &exe).await;
    if !status.logged_in {
        return json!({
            "valid": false,
            "code": "not_logged_in",
            "message": "Claude Code CLI is installed but not logged in. Run `claude` in a terminal and sign in.",
        });
    }
    json!({
        "valid": true,
        "code": "ready",
        "message": "Claude Code CLI is logged in",
        "subscription_type": status.subscription_type,
    })
}

async fn validate_codex_login(state: &SetupState) -> Value {
    let Some(exe) = codex_executable(state).await else {
        return json!({
            "valid": false,
            "code": "not_installed",
            "message": "Codex CLI is not installed",
        });
    };
    if !codex_login_available(state, &exe).await {
        return json!({
            "valid": false,
            "code": "not_logged_in",
            "message": "Codex login is not ready. Use browser login to sign in.",
        });
    }
    json!({
        "valid": true,
        "code": "ready",
        "message": "Codex login is available",
    })
}

fn validate_cursor(state: &SetupState) -> Value {
    if find_path_executable(&state.env, "agent").is_none()
        && find_path_executable(&state.env, "cursor-agent").is_none()
        && find_path_executable(&state.env, "cursor").is_none()
    {
        return json!({
            "valid": false,
            "code": "not_installed",
            "message": "Cursor Agent CLI is not installed",
        });
    }
    if !cursor_agent_authenticated(&state.env) {
        return json!({
            "valid": false,
            "code": "not_logged_in",
            "message": "Run `agent login` first",
        });
    }
    json!({
        "valid": true,
        "code": "ready",
        "message": "Cursor Agent CLI is available and authenticated",
    })
}

fn validate_gemini(state: &SetupState) -> Value {
    if find_path_executable(&state.env, "gemini").is_none() {
        return json!({
            "valid": false,
            "code": "not_installed",
            "message": "Gemini CLI is not installed",
        });
    }
    if !gemini_authenticated(&state.env) {
        return json!({
            "valid": false,
            "code": "not_logged_in",
            "message": "Run `gemini auth login` or set GEMINI_API_KEY",
        });
    }
    json!({
        "valid": true,
        "code": "ready",
        "message": "Gemini CLI is available and authenticated",
    })
}

fn http_client(state: &SetupState) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(state.http_timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn connection_error(tree: &reqwest::Error) -> String {
    // v1 `f"Connection error: {exc}"` yields an empty suffix for httpx ReadTimeout.
    let msg = if tree.is_timeout() {
        String::new()
    } else {
        tree.to_string()
    };
    format!("Connection error: {msg}")
}

async fn validate_anthropic(state: &SetupState, api_key: &str) -> Value {
    let client = http_client(state);
    let result = client
        .post(&state.anthropic_url)
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await;
    match result {
        Ok(resp) => match resp.status().as_u16() {
            200 | 201 => json!({"valid": true, "message": "API key is valid"}),
            401 => json!({"valid": false, "message": "Invalid API key"}),
            code => json!({"valid": false, "message": format!("Unexpected status: {code}")}),
        },
        Err(e) => json!({"valid": false, "message": connection_error(&e)}),
    }
}

async fn validate_openai(state: &SetupState, api_key: &str) -> Value {
    let client = http_client(state);
    let result = client
        .get(&state.openai_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await;
    match result {
        Ok(resp) => match resp.status().as_u16() {
            200 => json!({"valid": true, "message": "API key is valid"}),
            401 => json!({"valid": false, "message": "Invalid API key"}),
            code => json!({"valid": false, "message": format!("Unexpected status: {code}")}),
        },
        Err(e) => json!({"valid": false, "message": connection_error(&e)}),
    }
}

async fn validate_google(state: &SetupState, api_key: &str) -> Value {
    let client = http_client(state);
    let result = client
        .get(&state.google_url)
        .query(&[("key", api_key)])
        .send()
        .await;
    match result {
        Ok(resp) => match resp.status().as_u16() {
            200 => json!({"valid": true, "message": "API key is valid"}),
            400 | 401 | 403 => json!({"valid": false, "message": "Invalid API key"}),
            code => json!({"valid": false, "message": format!("Unexpected status: {code}")}),
        },
        Err(e) => json!({"valid": false, "message": connection_error(&e)}),
    }
}

async fn codex_device_login(State(a): State<Shared>) -> Response {
    let value = get_codex_device_login(&a.setup).await;
    json_response(value)
}

async fn get_codex_device_login(state: &SetupState) -> Value {
    let Some(exe) = codex_executable(state).await else {
        return json!({
            "ok": false,
            "already_logged_in": false,
            "message": "Codex CLI is not installed",
            "login_url": null,
            "device_code": null,
        });
    };
    if let Some((code, stdout, stderr)) = run_command(
        state,
        &exe.to_string_lossy(),
        &["login", "status"],
        Duration::from_secs(10),
    )
    .await
    {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
        if code == 0 && combined.contains("Logged in") {
            let message = combined.trim();
            return json!({
                "ok": true,
                "already_logged_in": true,
                "message": if message.is_empty() { "Logged in" } else { message },
                "login_url": null,
                "device_code": null,
            });
        }
    }
    let output = match run_command(
        state,
        &exe.to_string_lossy(),
        &["login", "--device-auth"],
        Duration::from_secs(8),
    )
    .await
    {
        Some((_code, stdout, stderr)) => format!(
            "{}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        ),
        None => String::new(),
    };
    let login_url = find_device_url(&output);
    let device_code = find_device_code(&output);
    let ok = login_url.is_some() && device_code.is_some();
    let message = if output.trim().is_empty() {
        "Failed to start Codex device login".to_string()
    } else {
        output.trim().to_string()
    };
    json!({
        "ok": ok,
        "already_logged_in": false,
        "message": message,
        "login_url": login_url,
        "device_code": device_code,
    })
}

fn find_device_url(text: &str) -> Option<String> {
    const NEEDLE: &str = "https://auth.openai.com/codex/device";
    let lower = text.to_ascii_lowercase();
    let start = lower.find(NEEDLE)?;
    Some(text[start..start + NEEDLE.len()].to_string())
}

fn find_device_code(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        let token_start = i == 0 || !is_word_byte(bytes[i - 1]);
        if !token_start {
            continue;
        }
        let mut j = i;
        while j < bytes.len() && is_word_byte(bytes[j]) {
            j += 1;
        }
        let token = &bytes[i..j];
        if token.len() == 10 && token[4] == b'-' {
            let valid = token[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && token[5..]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
            if valid {
                return Some(String::from_utf8_lossy(token).to_string());
            }
        }
    }
    None
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

async fn complete_setup(State(a): State<Shared>, request: axum::extract::Request) -> Response {
    let map = match request_map(request).await {
        Ok(m) => m,
        Err(res) => return res,
    };
    let mut errors = Vec::new();
    let locale = string_field(&map, "locale", Some("ja"), &mut errors).unwrap_or_default();
    let ollama_url = string_field(&map, "ollama_url", Some(""), &mut errors).unwrap_or_default();
    let image_style =
        string_field(&map, "image_style", Some("realistic"), &mut errors).unwrap_or_default();
    let provider = match map.get("provider") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if COMPLETE_PROVIDERS.contains(&v.as_str()) => Some(v.clone()),
        Some(other) => {
            let expected = "'claude_code', 'codex', 'anthropic', 'openai', 'google', 'cursor_agent', 'gemini_cli' or 'ollama'";
            let mut ctx = Map::new();
            ctx.insert("expected".into(), Value::String(expected.into()));
            errors.push(error_item(
                "literal_error",
                body_loc("provider"),
                &format!("Input should be {expected}"),
                other.clone(),
                Some(Value::Object(ctx)),
            ));
            None
        }
    };
    let credentials = match map.get("credentials") {
        None => Map::new(),
        Some(Value::Object(v)) => v.clone(),
        Some(other) => {
            errors.push(error_item(
                "dict_type",
                body_loc("credentials"),
                "Input should be a valid dictionary",
                other.clone(),
                None,
            ));
            Map::new()
        }
    };
    let anima = match map.get("anima") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => {
            let name = string_field(m, "name", None, &mut errors);
            name.map(|name| (name, m.clone()))
        }
        Some(other) => {
            errors.push(error_item(
                "model_attributes_type",
                body_loc("anima"),
                "Input should be a valid dictionary or object to extract fields from",
                other.clone(),
                None,
            ));
            None
        }
    };
    let user = match map.get("user") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => {
            let username = string_field(m, "username", None, &mut errors);
            let display_name =
                string_field(m, "display_name", Some(""), &mut errors).unwrap_or_default();
            let bio = string_field(m, "bio", Some(""), &mut errors).unwrap_or_default();
            username.map(|username| UserSetup {
                username,
                display_name,
                bio,
            })
        }
        Some(other) => {
            errors.push(error_item(
                "model_attributes_type",
                body_loc("user"),
                "Input should be a valid dictionary or object to extract fields from",
                other.clone(),
                None,
            ));
            None
        }
    };
    if !errors.is_empty() {
        return validation_response(errors);
    }

    let config_path = a.root.join("config.json");
    let initial_config = crate::rt::config::load_config(&a.root).unwrap_or_default();
    let resolved_provider = provider.clone().or_else(|| {
        PROVIDERS
            .iter()
            .map(|p| p.0)
            .find(|id| credentials.contains_key(*id))
            .map(str::to_string)
    });
    let existing_openai_type = initial_config
        .credentials
        .get("openai")
        .map(|c| c.r#type.clone())
        .unwrap_or_else(|| "api_key".into());
    let body_openai_codex = credentials
        .get("openai")
        .and_then(Value::as_object)
        .and_then(|m| m.get("type"))
        .and_then(Value::as_str)
        == Some("codex_login");
    let wants_codex_model = resolved_provider.as_deref() == Some("codex")
        || (resolved_provider.as_deref() == Some("openai")
            && (body_openai_codex || existing_openai_type == "codex_login"));
    let codex_model = if wants_codex_model {
        // Without the W1c-4 model discovery client available, fail exactly like v1 when
        // Codex models cannot be loaded.
        let message = if initial_config.locale == "en" {
            "Could not load available Codex models. Check your login and connection, then try again."
        } else {
            "Codexの利用可能なモデルを確認できませんでした。ログイン状態と接続を確認して、もう一度お試しください。"
        };
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": message})),
        )
            .into_response();
    } else {
        None
    };

    let mut created_anima: Option<(String, Option<String>)> = None;
    if let Some((name, _)) = &anima {
        let animas_dir = crate::rt::paths::animas_dir_in(&a.root);
        let dir = animas_dir.join(name);
        if dir.exists() {
            // v1 create_blank raises FileExistsError, which complete_setup skips.
        } else if let Err(_e) = create_blank_minimal(&animas_dir, name) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Failed to create anima"})),
            )
                .into_response();
        } else {
            let supervisor = read_anima_supervisor(&dir);
            created_anima = Some((name.clone(), supervisor));
        }
    }

    let update = crate::rt::config::update_config_at(&config_path, |config| {
        config.locale = locale;
        let mut anthropic_subscription = false;
        for (cred_name, cred_data) in &credentials {
            let Some(data) = cred_data.as_object() else {
                continue;
            };
            let cred_type = data
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("api_key")
                .to_string();
            let base_url = data
                .get("base_url")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cred_name == "anthropic" && cred_type == "claude_code_login" {
                anthropic_subscription = true;
                config.credentials.insert(
                    cred_name.clone(),
                    crate::rt::config::CredentialConfig {
                        r#type: "claude_code_login".into(),
                        api_key: String::new(),
                        keys: Default::default(),
                        base_url,
                    },
                );
            } else {
                let api_key = data
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                config.credentials.insert(
                    cred_name.clone(),
                    crate::rt::config::CredentialConfig {
                        r#type: cred_type,
                        api_key,
                        keys: Default::default(),
                        base_url,
                    },
                );
            }
        }
        if anthropic_subscription {
            config.anima_defaults.mode_s_auth = Some("max".into());
        }
        if let Some(provider) = resolved_provider.as_deref() {
            let credential_name = match provider {
                "claude_code" => "anthropic",
                "codex" => "openai",
                other => other,
            };
            if !config.credentials.contains_key(credential_name) {
                config
                    .credentials
                    .insert(credential_name.to_string(), Default::default());
            }
            let credential = config
                .credentials
                .get_mut(credential_name)
                .expect("credential inserted above");
            let mut model = provider
                .parse::<String>()
                .ok()
                .and_then(|_| {
                    PROVIDERS
                        .iter()
                        .find(|p| p.0 == provider)
                        .map(|p| p.2[0].to_string())
                })
                .unwrap_or_else(|| PROVIDERS[0].2[0].to_string());
            if provider == "claude_code" {
                credential.r#type = "claude_code_login".into();
                config.anima_defaults.mode_s_auth = Some("max".into());
                model = PROVIDERS[0].2[0].to_string();
            } else if provider == "codex" {
                credential.r#type = "codex_login".into();
                credential.api_key.clear();
                model = codex_model
                    .clone()
                    .unwrap_or_else(|| PROVIDERS[0].2[0].to_string());
            } else if provider == "openai" && credential.r#type == "codex_login" {
                model = codex_model
                    .clone()
                    .unwrap_or_else(|| PROVIDERS[0].2[0].to_string());
            } else if provider == "anthropic" {
                config.anima_defaults.mode_s_auth = Some(if anthropic_subscription {
                    "max".into()
                } else {
                    "api".into()
                });
            } else if provider == "ollama" {
                let normalized = normalize_ollama_base_url(&ollama_url);
                credential.base_url = Some(normalized);
                let default_model = config
                    .extra
                    .get("local_llm")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("default_model"))
                    .and_then(Value::as_str)
                    .unwrap_or("ollama/qwen2.5-coder:14b");
                model = model_string(default_model);
            }
            config.anima_defaults.model = model;
            config.anima_defaults.credential = credential_name.to_string();
            config.anima_defaults.execution_mode = None;
        }
        if let Some((name, supervisor)) = &created_anima {
            config.animas.insert(
                name.clone(),
                crate::rt::config::AnimaModelConfig {
                    supervisor: supervisor.clone(),
                    ..Default::default()
                },
            );
        }
        if image_style == "anime" || image_style == "realistic" {
            if let Some(image_gen) = config
                .extra
                .get_mut("image_gen")
                .and_then(Value::as_object_mut)
            {
                image_gen.insert("image_style".into(), Value::String(image_style));
            } else {
                let mut image_gen = Map::new();
                image_gen.insert("image_style".into(), Value::String(image_style));
                config
                    .extra
                    .insert("image_gen".into(), Value::Object(image_gen));
            }
        }
        config.setup_complete = true;
        Ok(())
    });
    if let Err(e) = update {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response();
    }

    a.setup.mark_complete();

    if let Some(user) = user {
        let owner = crate::auth::AuthUser {
            username: user.username.clone(),
            display_name: user.display_name.clone(),
            bio: user.bio.clone(),
            password_hash: None,
            role: "owner".into(),
            created_at: Some(crate::auth_write::now_local_string()),
        };
        let auth = crate::auth::AuthConfig {
            owner: Some(owner),
            ..Default::default()
        };
        let _guard = crate::auth_write::auth_write_lock();
        if let Err(e) = crate::auth_write::save_auth_locked(&a.root, &auth) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e}))).into_response();
        }
        let profile_dir = crate::rt::paths::shared_dir_in(&a.root)
            .join("users")
            .join(&user.username);
        if let Err(e) = fs::create_dir_all(&profile_dir) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response();
        }
        let profile_path = profile_dir.join("index.md");
        if !profile_path.exists() {
            let mut text = format!(
                "# {}\n",
                if user.display_name.is_empty() {
                    &user.username
                } else {
                    &user.display_name
                }
            );
            if !user.bio.is_empty() {
                text.push_str(&format!("\n{}\n", user.bio));
            }
            if let Err(e) =
                crate::rt::prompt_inputs::fsutil::atomic_write_text(&profile_path, &text)
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": e.to_string()})),
                )
                    .into_response();
            }
        }
    }

    json_response(json!({
        "status": "ok",
        "message": "Setup complete. Reload to access the dashboard.",
    }))
}

struct UserSetup {
    username: String,
    display_name: String,
    bio: String,
}

fn normalize_ollama_base_url(raw: &str) -> String {
    const DEFAULT: &str = "http://127.0.0.1:11434";
    let trimmed = raw.trim();
    let mut url = if trimmed.is_empty() {
        DEFAULT.to_string()
    } else {
        trimmed.to_string()
    };
    while url.ends_with('/') {
        url.pop();
    }
    if let Some(stripped) = url.strip_suffix("/v1") {
        url = stripped.to_string();
    }
    url
}

fn model_string(raw: &str) -> String {
    raw.to_string()
}

fn create_blank_minimal(animas_dir: &Path, name: &str) -> std::io::Result<()> {
    let dir = animas_dir.join(name);
    if dir.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "anima exists",
        ));
    }
    fs::create_dir_all(dir.join("skills"))?;
    fs::create_dir_all(dir.join("state"))?;
    let identity = format!("# {name}\n\n| 項目 | 設定 |\n|---|---|\n| 上司 | なし |\n");
    fs::write(dir.join("IDENTITY.md"), identity)?;
    let status = json!({
        "model": null,
        "credential": "",
        "role": "general",
        "enabled": true,
        "supervisor": null,
    });
    fs::write(
        dir.join("status.json"),
        serde_json::to_string_pretty(&status).unwrap_or_default() + "\n",
    )?;
    Ok(())
}

fn read_anima_supervisor(dir: &Path) -> Option<String> {
    let status = dir.join("status.json");
    if let Ok(text) = fs::read_to_string(&status)
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text)
        && let Some(raw) = map.get("supervisor").and_then(Value::as_str)
        && let Some(resolved) = resolve_supervisor_name(raw)
    {
        return Some(resolved);
    }
    let identity = dir.join("IDENTITY.md");
    if let Ok(text) = fs::read_to_string(identity) {
        for line in text.lines() {
            let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
            if cells.len() >= 2 && cells[0] == "上司" {
                return resolve_supervisor_name(cells[1]);
            }
        }
    }
    None
}

fn resolve_supervisor_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || matches!(
            raw,
            "なし" | "(なし)" | "（なし）" | "None" | "(None)" | "-" | "---"
        )
    {
        return None;
    }
    if let Some(start) = raw.find(['(', '（'])
        && let Some(end) = raw[start + 1..].find([')', '）'])
    {
        let name = &raw[start + 1..start + 1 + end];
        if is_ascii_name(name) {
            return Some(name.to_ascii_lowercase());
        }
    }
    is_ascii_name(raw).then(|| raw.to_ascii_lowercase())
}

fn is_ascii_name(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
