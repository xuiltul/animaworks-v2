//! v1 `server/routes/usage_routes.py` HTTP endpoints.
use crate::Shared;
use crate::rt::cli_env::CliEnv;
use crate::rt::cli_tools::{
    claude_executable, codex_device_login_payload, is_codex_login_available,
    launch_claude_login_terminal,
};
use crate::rt::config::load_config;
use crate::rt::state::{JsonWriteOptions, atomic_write_json_opts};
use crate::rt::timeline::python_truthy;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use chrono::Utc;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(60);

type Cache = Mutex<HashMap<(String, String), (Instant, Value)>>;

fn cache() -> &'static Cache {
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn env_of(a: &Shared) -> &dyn CliEnv {
    a.cli.as_deref().unwrap_or(&crate::rt::cli_env::PROCESS_CLI)
}

fn cache_key(a: &Shared, env: &dyn CliEnv, provider: &str) -> (String, String) {
    (
        format!("{}|{}", env.cache_key(), a.root.display()),
        provider.to_string(),
    )
}

fn cached(key: &(String, String)) -> Option<Value> {
    let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    let (when, data) = guard.get(key)?;
    (when.elapsed() < CACHE_TTL).then(|| data.clone())
}

fn set_cache(key: (String, String), data: Value) {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(key, (Instant::now(), data));
}

fn clear_cache(a: &Shared, env: &dyn CliEnv, providers: &[&str]) {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    for provider in providers {
        guard.remove(&cache_key(a, env, provider));
    }
}

fn credential_file(env: &dyn CliEnv, candidates: &[String]) -> Option<PathBuf> {
    for candidate in candidates {
        let path = if let Some(name) = candidate.strip_prefix("env:") {
            let Some(value) = env.env(name) else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            PathBuf::from(value)
        } else {
            let expanded = crate::rt::cli_tools::expand_home(env, candidate);
            PathBuf::from(expanded)
        };
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn read_claude_credentials(env: &dyn CliEnv) -> Vec<(PathBuf, String, Option<String>, i64)> {
    let mut candidates = vec![
        "env:CLAUDE_CREDENTIALS_PATH".to_string(),
        "~/.claude/.credentials.json".to_string(),
    ];
    let home = crate::rt::cli_tools::home_dir(env);
    for base in [home.clone(), home.join("OneDrive")] {
        if !base.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(base) {
            for entry in entries.flatten() {
                let cred = entry.path().join(".claude").join(".credentials.json");
                if cred.is_file() {
                    candidates.push(cred.to_string_lossy().into_owned());
                }
            }
        }
    }
    if let Some(data_dir) = env.env("ANIMAWORKS_DATA_DIR")
        && !data_dir.is_empty()
        && let Some(parent) = Path::new(&data_dir).parent()
    {
        candidates.push(
            parent
                .join(".claude")
                .join(".credentials.json")
                .to_string_lossy()
                .into_owned(),
        );
    }
    let mut out = Vec::new();
    for candidate in candidates {
        let Some(path) = credential_file(env, &[candidate]) else {
            continue;
        };
        if out.iter().any(|(existing, _, _, _)| existing == &path) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let oauth = value.get("claudeAiOauth").and_then(Value::as_object);
        let Some(oauth) = oauth else {
            continue;
        };
        let Some(token) = oauth.get("accessToken").and_then(python_token_string) else {
            continue;
        };
        let refresh = oauth
            .get("refreshToken")
            .filter(|v| python_truthy(v))
            .and_then(python_token_string);
        let Some(expires) = claude_expires_value(oauth.get("expiresAt")) else {
            continue;
        };
        out.push((path, token, refresh, expires));
    }
    out
}

fn select_best_claude_credential(
    env: &dyn CliEnv,
) -> Option<(PathBuf, String, Option<String>, i64)> {
    let mut best: Option<(PathBuf, String, Option<String>, i64)> = None;
    for (path, token, refresh, expires) in read_claude_credentials(env) {
        if token.is_empty() || expires <= 0 {
            continue;
        }
        if best.as_ref().is_none_or(|b| expires > b.3) {
            best = Some((path, token, refresh, expires));
        }
    }
    best
}

const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

fn refresh_claude_token(
    env: &dyn CliEnv,
    cred_path: &Path,
    refresh_token: &str,
    now_ms: i64,
) -> Option<String> {
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_CLIENT_ID,
    })
    .to_string();
    let (status, text) = env.http_post_json(
        CLAUDE_TOKEN_URL,
        &body,
        &[
            ("Content-Type", "application/json"),
            ("User-Agent", "claude-code/1.0"),
        ],
    )?;
    if !(200..300).contains(&status) {
        return None;
    }
    let data: Value = serde_json::from_str(&text).ok()?;
    let new_access_value = data
        .get("access_token")
        .filter(|v| python_truthy(v))?
        .clone();
    let new_access = python_token_string(&new_access_value)?;
    let new_refresh_value = match data.get("refresh_token") {
        None => json!(refresh_token),
        Some(value) => value.clone(),
    };
    let expires_in = match data.get("expires_in") {
        None => Some(PyNum::Int(3600)),
        Some(value) => pynum(Some(value), PyNum::Int(3600)).ok(),
    }?;
    let expires_at = match expires_in {
        PyNum::Int(seconds) => json!(now_ms.saturating_add(seconds.saturating_mul(1000))),
        PyNum::Float(seconds) => {
            let value = now_ms as f64 + seconds * 1000.0;
            serde_json::Number::from_f64(value).map(Value::Number)?
        }
    };
    let mut cred_data = match fs::read_to_string(cred_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
    {
        Some(value) => value,
        None => json!({}),
    };
    let cred_obj = cred_data.as_object_mut()?;
    let oauth = cred_obj
        .entry("claudeAiOauth".to_string())
        .or_insert_with(|| json!({}));
    let oauth_obj = oauth.as_object_mut()?;
    oauth_obj.insert("accessToken".into(), new_access_value);
    oauth_obj.insert("refreshToken".into(), new_refresh_value);
    oauth_obj.insert("expiresAt".into(), expires_at);
    atomic_write_json_opts(cred_path, &cred_data, &JsonWriteOptions::compact()).ok()?;
    Some(new_access)
}

#[derive(Clone, Copy)]
enum PyNum {
    Int(i64),
    Float(f64),
}

impl PyNum {
    fn as_f64(self) -> f64 {
        match self {
            PyNum::Int(i) => i as f64,
            PyNum::Float(f) => f,
        }
    }
    fn to_value(self) -> Value {
        match self {
            PyNum::Int(i) => json!(i),
            PyNum::Float(f) => json!(f),
        }
    }
    fn mul100(self) -> Self {
        match self {
            PyNum::Int(i) => PyNum::Int(i.saturating_mul(100)),
            PyNum::Float(f) => PyNum::Float(f * 100.0),
        }
    }
    fn sub100(self) -> Self {
        match self {
            PyNum::Int(i) => PyNum::Int(100_i64.saturating_sub(i)),
            PyNum::Float(f) => PyNum::Float(100.0 - f),
        }
    }
    fn add(self, other: Self) -> Self {
        match (self, other) {
            (PyNum::Int(a), PyNum::Int(b)) => PyNum::Int(a.saturating_add(b)),
            (a, b) => PyNum::Float(a.as_f64() + b.as_f64()),
        }
    }
}

fn python_token_string(value: &Value) -> Option<String> {
    if !python_truthy(value) {
        return None;
    }
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

fn claude_expires_value(value: Option<&Value>) -> Option<i64> {
    match value {
        None => Some(0),
        Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                Some(i64::try_from(u).unwrap_or(i64::MAX))
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| if f > 0.0 { f.ceil() as i64 } else { f as i64 })
            }
        }
        Some(_) => None,
    }
}

fn pynum(value: Option<&Value>, default: PyNum) -> Result<PyNum, ()> {
    match value {
        None => Ok(default),
        Some(Value::Null) => Err(()),
        Some(Value::Bool(b)) => Ok(PyNum::Int(i64::from(*b))),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(PyNum::Int(i))
            } else if let Some(u) = n.as_u64() {
                Ok(PyNum::Int(i64::try_from(u).unwrap_or(i64::MAX)))
            } else {
                n.as_f64().map(PyNum::Float).ok_or(())
            }
        }
        Some(_) => Err(()),
    }
}

fn raw_number_or_default(value: Option<&Value>, default: i64) -> Result<Value, ()> {
    match value {
        None => Ok(json!(default)),
        Some(Value::Null) => Err(()),
        Some(value) => {
            pynum(Some(value), PyNum::Int(default))?;
            Ok(value.clone())
        }
    }
}

fn refresh_best_claude_token(env: &dyn CliEnv) -> Option<String> {
    let (path, _token, refresh, _expires) = select_best_claude_credential(env)?;
    let refresh = refresh?;
    refresh_claude_token(env, &path, &refresh, Utc::now().timestamp_millis())
}

fn fetch_claude(a: &Shared, env: &dyn CliEnv, skip_cache: bool) -> Value {
    let key = cache_key(a, env, "claude");
    if !skip_cache && let Some(v) = cached(&key) {
        return v;
    }
    let Some((path, token, refresh, expires)) = select_best_claude_credential(env) else {
        let result = json!({"error": "no_credentials", "message": "Claude credentials not found"});
        set_cache(key, result.clone());
        return result;
    };
    let mut token = token;
    let now_ms = Utc::now().timestamp_millis();
    if expires < now_ms
        && let Some(refresh_token) = refresh.as_deref()
        && let Some(refreshed) = refresh_claude_token(env, &path, refresh_token, now_ms)
    {
        token = refreshed;
    }
    let auth = format!("Bearer {token}");
    let response = env.http_get_response(
        "https://api.anthropic.com/api/oauth/usage",
        &[
            ("Authorization", auth.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("User-Agent", "claude-code/1.0"),
        ],
    );
    let Some((status, raw_text)) = response else {
        return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
    };
    if status == 401 {
        let result =
            json!({"error": "unauthorized", "message": "Token expired — re-login to Claude Code"});
        set_cache(key, result.clone());
        return result;
    }
    if status == 429 {
        if !skip_cache && refresh_best_claude_token(env).is_some() {
            return fetch_claude(a, env, true);
        }
        return json!({"error": "rate_limited", "message": "Rate limited — retry shortly"});
    }
    if !(200..300).contains(&status) {
        let result = json!({"error": "http_error", "message": format!("HTTP {status}")});
        set_cache(key, result.clone());
        return result;
    }
    let Ok(raw) = serde_json::from_str::<Value>(&raw_text) else {
        return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
    };
    let mut result = Map::new();
    result.insert("provider".into(), json!("claude"));
    let mut ok = true;
    for (source, target, window) in [
        ("five_hour", "five_hour", 18000i64),
        ("seven_day", "seven_day", 604800i64),
    ] {
        if let Some(window_value) = raw.get(source) {
            let Some(window_obj) = window_value.as_object() else {
                ok = false;
                break;
            };
            let Ok(utilization) = raw_number_or_default(window_obj.get("utilization"), 0) else {
                ok = false;
                break;
            };
            let Ok(util_num) = pynum(window_obj.get("utilization"), PyNum::Int(0)) else {
                ok = false;
                break;
            };
            result.insert(
                target.into(),
                json!({
                    "utilization": utilization,
                    "remaining": util_num.sub100().to_value(),
                    "resets_at": window_obj.get("resets_at").cloned().unwrap_or(Value::Null),
                    "window_seconds": window,
                }),
            );
        }
    }
    if ok && let Some(capacity_value) = raw.get("additional_capacity") {
        let Some(capacity) = capacity_value.as_object() else {
            return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
        };
        let Ok(limit_num) = pynum(capacity.get("limit"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
        };
        if limit_num.as_f64() > 0.0 {
            let Ok(utilization) = raw_number_or_default(capacity.get("utilization"), 0) else {
                return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
            };
            let Ok(util_num) = pynum(capacity.get("utilization"), PyNum::Int(0)) else {
                return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
            };
            let Ok(used) = raw_number_or_default(capacity.get("used"), 0) else {
                return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
            };
            let Ok(limit) = raw_number_or_default(capacity.get("limit"), 0) else {
                return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
            };
            result.insert(
                "additional_capacity".into(),
                json!({
                    "utilization": utilization,
                    "remaining": util_num.sub100().to_value(),
                    "used_tokens": used,
                    "limit_tokens": limit,
                }),
            );
        }
    }
    if !ok {
        return json!({"error": "fetch_failed", "message": "Claude usage fetch failed"});
    }
    let value = Value::Object(result);
    set_cache(key, value.clone());
    value
}

fn decode_jwt_payload(token: Option<&str>) -> Option<Map<String, Value>> {
    let token = token?;
    let mut parts = token.split('.');
    parts.next()?;
    let payload = parts.next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('=').as_bytes())
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn read_codex_auth_data(env: &dyn CliEnv) -> (Option<PathBuf>, Option<Value>) {
    let Some(path) = credential_file(
        env,
        &[
            "env:CODEX_CREDENTIALS_PATH".to_string(),
            "~/.codex/auth.json".to_string(),
        ],
    ) else {
        return (None, None);
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return (Some(path), None);
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return (Some(path), None);
    };
    if !value.is_object() {
        return (Some(path), None);
    }
    (Some(path), Some(value))
}

fn extract_codex_client_id(auth_data: &Value) -> Option<String> {
    let tokens = auth_data.get("tokens").and_then(Value::as_object)?;
    for token_name in ["access_token", "id_token"] {
        let Some(payload) = decode_jwt_payload(tokens.get(token_name).and_then(Value::as_str))
        else {
            continue;
        };
        if let Some(client_id) = payload.get("client_id").and_then(Value::as_str)
            && !client_id.is_empty()
        {
            return Some(client_id.to_string());
        }
        match payload.get("aud") {
            Some(Value::Array(aud)) if !aud.is_empty() => {
                if let Some(first) = aud.first().and_then(Value::as_str) {
                    return Some(first.to_string());
                }
            }
            Some(Value::String(aud)) if !aud.is_empty() => {
                return Some(aud.clone());
            }
            _ => {}
        }
    }
    None
}

fn extract_codex_account_id(tokens: &Map<String, Value>) -> Option<String> {
    for token_name in ["access_token", "id_token"] {
        if let Some(payload) = decode_jwt_payload(tokens.get(token_name).and_then(Value::as_str))
            && let Some(auth_claim) = payload
                .get("https://api.openai.com/auth")
                .and_then(Value::as_object)
            && let Some(account_id) = auth_claim.get("chatgpt_account_id").and_then(Value::as_str)
            && !account_id.is_empty()
        {
            return Some(account_id.to_string());
        }
    }
    tokens
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn read_codex_credentials(env: &dyn CliEnv) -> (Option<String>, Option<String>) {
    let (_path, data) = read_codex_auth_data(env);
    let Some(data) = data else {
        return (None, None);
    };
    let Some(tokens) = data.get("tokens").and_then(Value::as_object) else {
        return (None, None);
    };
    let token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let account = extract_codex_account_id(tokens);
    (token, account)
}

fn persist_codex_auth_data(path: &Path, auth_data: &Value) -> bool {
    atomic_write_json_opts(path, auth_data, &JsonWriteOptions::default()).is_ok()
}

const OPENAI_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

fn refresh_codex_token(
    env: &dyn CliEnv,
    auth_path: &Path,
    auth_data: &mut Value,
) -> (Option<String>, Option<String>) {
    let tokens_snapshot = auth_data.get("tokens").and_then(Value::as_object);
    let refresh_token = tokens_snapshot
        .and_then(|tokens| tokens.get("refresh_token"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let client_id = extract_codex_client_id(auth_data);
    let (Some(refresh_token), Some(client_id)) = (refresh_token, client_id) else {
        return (None, None);
    };
    if client_id.is_empty() {
        return (None, None);
    }
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": client_id,
    })
    .to_string();
    let Some((status, text)) = env.http_post_json(
        OPENAI_OAUTH_TOKEN_URL,
        &body,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
    ) else {
        return (None, None);
    };
    if !(200..300).contains(&status) {
        return (None, None);
    }
    let Ok(raw) = serde_json::from_str::<Value>(&text) else {
        return (None, None);
    };
    let Some(access_token) = raw
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return (None, None);
    };
    let Some(auth_obj) = auth_data.as_object_mut() else {
        return (None, None);
    };
    if !auth_obj.get("tokens").is_some_and(Value::is_object) {
        auth_obj.insert("tokens".to_string(), json!({}));
    }
    let Some(tokens_obj) = auth_obj.get_mut("tokens").and_then(Value::as_object_mut) else {
        return (None, None);
    };
    tokens_obj.insert("access_token".into(), json!(access_token));
    if let Some(id_token) = raw.get("id_token").and_then(Value::as_str)
        && !id_token.is_empty()
    {
        tokens_obj.insert("id_token".into(), json!(id_token));
    }
    if let Some(refresh) = raw.get("refresh_token").and_then(Value::as_str)
        && !refresh.is_empty()
    {
        tokens_obj.insert("refresh_token".into(), json!(refresh));
    }
    let account_id = extract_codex_account_id(tokens_obj);
    if let Some(account) = account_id.as_deref() {
        tokens_obj.insert("account_id".into(), json!(account));
    }
    auth_obj.insert(
        "last_refresh".into(),
        json!(Utc::now().format("%Y-%m-%dT%H:%M:%S.%6fZ").to_string()),
    );
    let _ = persist_codex_auth_data(auth_path, auth_data);
    (Some(access_token), account_id)
}

fn window_label(seconds: f64) -> String {
    let hours = seconds / 3600.0;
    if hours <= 24.0 {
        format!("{hours:.0}h")
    } else {
        let days = hours / 24.0;
        if days >= 6.0 {
            "Week".to_string()
        } else {
            format!("{days:.0}d")
        }
    }
}

fn fetch_openai(a: &Shared, env: &dyn CliEnv, skip_cache: bool, allow_refresh: bool) -> Value {
    let key = cache_key(a, env, "openai");
    if !skip_cache && let Some(v) = cached(&key) {
        return v;
    }
    let (token, account_id) = read_codex_credentials(env);
    let Some(token) = token else {
        let result = json!({"error": "no_credentials", "message": "Codex credentials not found"});
        set_cache(key, result.clone());
        return result;
    };
    let auth = format!("Bearer {token}");
    let mut headers = vec![
        ("Authorization", auth.as_str()),
        ("User-Agent", "CodexBar"),
        ("Accept", "application/json"),
    ];
    if let Some(account) = account_id.as_deref() {
        headers.push(("ChatGPT-Account-Id", account));
    }
    let Some((status, raw_text)) =
        env.http_get_response("https://chatgpt.com/backend-api/wham/usage", &headers)
    else {
        return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
    };
    if status == 401 || status == 403 {
        if allow_refresh {
            let (auth_path, auth_data) = read_codex_auth_data(env);
            if let (Some(auth_path), Some(mut auth_data)) = (auth_path, auth_data)
                && refresh_codex_token(env, &auth_path, &mut auth_data)
                    .0
                    .is_some()
            {
                return fetch_openai(a, env, true, false);
            }
        }
        let result =
            json!({"error": "unauthorized", "message": "Codex token expired — re-login to Codex"});
        set_cache(key, result.clone());
        return result;
    }
    if status == 429 {
        return json!({"error": "rate_limited", "message": "Rate limited — retry shortly"});
    }
    if !(200..300).contains(&status) {
        let result = json!({"error": "http_error", "message": format!("HTTP {status}")});
        set_cache(key, result.clone());
        return result;
    }
    let Ok(raw) = serde_json::from_str::<Value>(&raw_text) else {
        return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
    };
    if !raw.is_object() {
        return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
    }
    let mut result = Map::new();
    result.insert("provider".into(), json!("openai"));
    if let Some(rate_limit_value) = raw.get("rate_limit") {
        let Some(rate_limit) = rate_limit_value.as_object() else {
            return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
        };
        for (key_name, slot) in [
            ("primary", "primary_window"),
            ("secondary", "secondary_window"),
        ] {
            let Some(window_value) = rate_limit.get(slot).filter(|value| python_truthy(value))
            else {
                continue;
            };
            let Some(win) = window_value.as_object() else {
                return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
            };
            let Ok(used_raw) = raw_number_or_default(win.get("used_percent"), 0) else {
                return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
            };
            let Ok(used_num) = pynum(win.get("used_percent"), PyNum::Int(0)) else {
                return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
            };
            let window_raw = win.get("limit_window_seconds").cloned().unwrap_or(json!(0));
            let label = if python_truthy(&window_raw) {
                let Ok(window_num) = pynum(Some(&window_raw), PyNum::Int(0)) else {
                    return json!({"error": "fetch_failed", "message": "Codex usage fetch failed"});
                };
                window_label(window_num.as_f64())
            } else {
                key_name.to_string()
            };
            result.insert(
                label,
                json!({
                    "utilization": used_raw,
                    "remaining": used_num.sub100().to_value(),
                    "resets_at": win.get("reset_at").cloned().unwrap_or(Value::Null),
                    "window_seconds": window_raw,
                }),
            );
        }
    }
    let value = Value::Object(result);
    set_cache(key, value.clone());
    value
}

fn nano_reset_at(value: Option<&Value>) -> Result<Value, ()> {
    match value {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::Number(n)) => {
            let f = n.as_f64().ok_or(())?;
            if f != 0.0 && f > 1e12 {
                Ok(json!(f / 1000.0))
            } else {
                Ok(Value::Number(n.clone()))
            }
        }
        Some(Value::Bool(b)) => Ok(json!(b)),
        Some(_) => Err(()),
    }
}

fn fetch_nanogpt(a: &Shared, env: &dyn CliEnv, skip_cache: bool) -> Value {
    let key = cache_key(a, env, "nanogpt");
    if !skip_cache && let Some(v) = cached(&key) {
        return v;
    }
    let config = load_config(Some(a.root.as_path())).unwrap_or_default();
    let api_key = config
        .credentials
        .get("nanogpt")
        .map(|c| c.api_key.clone())
        .filter(|s| !s.is_empty());
    let Some(api_key) = api_key else {
        let result = json!({"error": "no_credentials", "message": "nanoGPT credentials not found"});
        set_cache(key, result.clone());
        return result;
    };
    let auth = format!("Bearer {api_key}");
    let response = env.http_get_response(
        "https://nano-gpt.com/api/subscription/v1/usage",
        &[
            ("Authorization", auth.as_str()),
            ("Accept", "application/json"),
            ("User-Agent", "animaworks/1.0"),
        ],
    );
    let Some((status, raw_text)) = response else {
        return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
    };
    if status == 401 {
        let result = json!({"error": "unauthorized", "message": "nanoGPT API key invalid"});
        set_cache(key, result.clone());
        return result;
    }
    if status == 429 {
        return json!({"error": "rate_limited", "message": "Rate limited — retry shortly"});
    }
    if !(200..300).contains(&status) {
        let result = json!({"error": "http_error", "message": format!("HTTP {status}")});
        set_cache(key, result.clone());
        return result;
    }
    let Ok(raw) = serde_json::from_str::<Value>(&raw_text) else {
        return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
    };
    if !raw.is_object() {
        return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
    }
    let mut result = Map::new();
    result.insert("provider".into(), json!("nanogpt"));
    if let Some(daily_value) = raw.get("dailyImages")
        && python_truthy(daily_value)
        && let Some(daily) = daily_value.as_object()
    {
        let Ok(percent) = pynum(daily.get("percentUsed"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let used = percent.mul100();
        let Ok(resets_at) = nano_reset_at(daily.get("resetAt")) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(used_count_raw) = raw_number_or_default(daily.get("used"), 0) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(used_count_num) = pynum(daily.get("used"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(remaining_num) = pynum(daily.get("remaining"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        result.insert(
            "Images".into(),
            json!({
                "utilization": used.to_value(),
                "remaining": used.sub100().to_value(),
                "resets_at": resets_at,
                "window_seconds": 86400,
                "used_count": used_count_raw,
                "limit_count": used_count_num.add(remaining_num).to_value(),
            }),
        );
    }
    if let Some(weekly_value) = raw.get("weeklyInputTokens")
        && python_truthy(weekly_value)
        && let Some(weekly) = weekly_value.as_object()
    {
        let Ok(percent) = pynum(weekly.get("percentUsed"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let used = percent.mul100();
        let Ok(resets_at) = nano_reset_at(weekly.get("resetAt")) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(used_tokens_raw) = raw_number_or_default(weekly.get("used"), 0) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(used_tokens_num) = pynum(weekly.get("used"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        let Ok(remaining_num) = pynum(weekly.get("remaining"), PyNum::Int(0)) else {
            return json!({"error": "fetch_failed", "message": "nanoGPT usage fetch failed"});
        };
        result.insert(
            "Week".into(),
            json!({
                "utilization": used.to_value(),
                "remaining": used.sub100().to_value(),
                "resets_at": resets_at,
                "window_seconds": 604800,
                "used_tokens": used_tokens_raw,
                "limit_tokens": used_tokens_num.add(remaining_num).to_value(),
            }),
        );
    }
    result.insert(
        "state".into(),
        raw.get("state").cloned().unwrap_or(json!("unknown")),
    );
    let value = Value::Object(result);
    set_cache(key, value.clone());
    value
}

fn provider_has_error(payload: &Value, key: &str) -> bool {
    match payload.get(key) {
        Some(Value::Object(o)) => o.get("error").is_some_and(python_truthy),
        _ => true,
    }
}

fn load_snapshot(path: &PathBuf) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.as_object()?;
    Some(value)
}

fn merge_snapshot(mut live: Value, snapshot_path: &PathBuf) -> Value {
    let Some(snapshot) = load_snapshot(snapshot_path) else {
        return live;
    };
    if !python_truthy(&snapshot) {
        return live;
    }
    let mut used = Vec::new();
    for provider in ["claude", "openai", "nanogpt"] {
        if !provider_has_error(&live, provider) {
            continue;
        }
        let Some(snapshot_provider) = snapshot.get(provider) else {
            continue;
        };
        if !snapshot_provider.is_object()
            || snapshot_provider.get("error").is_some_and(python_truthy)
        {
            continue;
        }
        live[provider] = snapshot_provider.clone();
        used.push(provider);
    }
    if !used.is_empty() {
        live["snapshot_used"] = json!(used);
        live["snapshot_path"] = json!(snapshot_path.to_string_lossy().into_owned());
        live["snapshot_cached_at"] = snapshot.get("cached_at").cloned().unwrap_or(Value::Null);
    }
    live
}

fn save_snapshot(path: &Path, payload: &Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = atomic_write_json_opts(path, payload, &JsonWriteOptions::default());
}

pub fn query_bool(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on" | "t" | "y"
        )
    })
}

/// `GET /api/usage`.
pub async fn usage(
    State(a): State<Shared>,
    query: axum::extract::Query<HashMap<String, String>>,
) -> Response {
    let skip_cache = match crate::rt::internal_api::validation::query_bool_result(
        query.get("skip_cache").map(String::as_str),
        "skip_cache",
    ) {
        Ok(value) => value,
        Err(errors) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(crate::rt::internal_api::validation::validation_body(errors)),
            )
                .into_response();
        }
    };
    let env = env_of(&a);
    let live = json!({
        "claude": fetch_claude(&a, env, skip_cache),
        "openai": fetch_openai(&a, env, skip_cache, true),
        "nanogpt": fetch_nanogpt(&a, env, skip_cache),
        "cached_at": Utc::now().timestamp_millis() as f64 / 1000.0,
    });
    let snapshot_path = a.root.join("usage_snapshot.json");
    let mut payload = merge_snapshot(live, &snapshot_path);
    payload["snapshot_path"] = json!(snapshot_path.to_string_lossy().into_owned());
    if !skip_cache && !a.read_only {
        save_snapshot(&snapshot_path, &payload);
    }
    Json(payload).into_response()
}

fn launch_terminal(env: &dyn CliEnv, executable: &str) -> bool {
    launch_claude_login_terminal(env, executable)
}

/// `POST /api/usage/claude/relogin`.
pub async fn relogin_claude(State(a): State<Shared>) -> Response {
    let env = env_of(&a);
    clear_cache(&a, env, &["claude"]);
    let executable = claude_executable(env);
    let login_cmd = executable
        .as_ref()
        .map(|exe| format!("{exe} /login"))
        .unwrap_or_else(|| "claude login".to_string());
    let Some(executable) = executable else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "success": false,
                "message": format!("Claude Code CLI not found. Install it, then run '{login_cmd}' in CMD."),
                "manual_command": login_cmd,
            })),
        )
            .into_response();
    };
    let best = select_best_claude_credential(env);
    let Some((path, _token, refresh, expires)) = best else {
        let launched = launch_terminal(env, &executable);
        let message = if launched {
            format!("Opened a CMD window for '{login_cmd}'.")
        } else {
            format!("No Claude credentials found. Run '{login_cmd}' in CMD.")
        };
        let status = if launched {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        return (
            status,
            Json(json!({
                "success": launched,
                "message": message,
                "manual_command": login_cmd,
                "executable": executable,
                "terminal_launched": launched,
            })),
        )
            .into_response();
    };
    let now_ms = Utc::now().timestamp_millis();
    if expires > now_ms {
        let mins = (((expires - now_ms) as f64) / 1000.0 / 60.0)
            .round_ties_even()
            .max(0.0) as i64;
        let launched = launch_terminal(env, &executable);
        let message = if launched {
            format!(
                "Claude token is already fresh (expires in ~{mins} min). Opened a CMD window for '{login_cmd}' anyway so you can force re-auth manually."
            )
        } else {
            format!(
                "Claude token is already fresh (expires in ~{mins} min). If usage still fails, it is likely a provider-side rate limit rather than expired auth."
            )
        };
        return Json(json!({
            "success": true,
            "message": message,
            "file": path.to_string_lossy(),
            "executable": executable,
            "terminal_launched": launched,
            "manual_command": login_cmd,
        }))
        .into_response();
    }
    if refresh.is_none() {
        let launched = launch_terminal(env, &executable);
        let message = if launched {
            format!("Opened a CMD window for '{login_cmd}'.")
        } else {
            format!(
                "Claude token is expired and no refresh token is available. Run '{login_cmd}' in CMD."
            )
        };
        let status = if launched {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        return (
            status,
            Json(json!({
                "success": launched,
                "message": message,
                "manual_command": login_cmd,
                "file": path.to_string_lossy(),
                "executable": executable,
                "terminal_launched": launched,
            })),
        )
            .into_response();
    }
    let refresh_token = refresh.unwrap_or_default();
    let refreshed = refresh_claude_token(env, &path, &refresh_token, now_ms).is_some();
    clear_cache(&a, env, &["claude"]);
    if refreshed {
        return Json(json!({
            "success": true,
            "message": "Claude token refresh succeeded.",
            "file": path.to_string_lossy(),
            "executable": executable,
        }))
        .into_response();
    }
    let launched = launch_terminal(env, &executable);
    let message = if launched {
        format!("Claude token refresh failed, so a CMD window for '{login_cmd}' was opened.")
    } else {
        format!("Claude token refresh failed. Run '{login_cmd}' in CMD.")
    };
    let status = if launched {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(json!({
            "success": launched,
            "message": message,
            "manual_command": login_cmd,
            "executable": executable,
            "terminal_launched": launched,
        })),
    )
        .into_response()
}

/// `POST /api/usage/openai/relogin`.
pub async fn relogin_openai(State(a): State<Shared>) -> Response {
    let env = env_of(&a);
    clear_cache(&a, env, &["openai"]);
    if is_codex_login_available(env) {
        return Json(json!({
            "success": true,
            "already_logged_in": true,
            "message": "Codex login is already available",
        }))
        .into_response();
    }
    let payload = codex_device_login_payload(env);
    clear_cache(&a, env, &["openai"]);
    let ok = payload.get("ok").is_some_and(python_truthy);
    let mut out = Map::new();
    out.insert("success".into(), json!(ok));
    if let Some(obj) = payload.as_object() {
        for (k, v) in obj {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("manual_command".into(), json!("codex login"));
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (status, Json(Value::Object(out))).into_response()
}
