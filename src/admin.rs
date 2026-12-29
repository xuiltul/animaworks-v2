//! Native Rust admin API for per-Anima settings.
//!
//! Mirrors the v1 `server/routes/animas.py` admin endpoints while keeping
//! every write owner-only, validated, and atomically replaced.

use crate::Shared;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path as FsPath,
};
use uuid::Uuid;

type Out = Result<Json<Value>, (axum::http::StatusCode, Json<Value>)>;
const MAX_FILE: u64 = 4 << 20;

fn fail(
    code: axum::http::StatusCode,
    msg: impl Into<String>,
) -> (axum::http::StatusCode, Json<Value>) {
    let msg = msg.into();
    (code, Json(json!({"detail": msg})))
}
fn bad(msg: impl Into<String>) -> (axum::http::StatusCode, Json<Value>) {
    fail(axum::http::StatusCode::BAD_REQUEST, msg)
}
fn missing() -> (axum::http::StatusCode, Json<Value>) {
    fail(axum::http::StatusCode::NOT_FOUND, "Anima not found")
}
fn missing_name(name: &str) -> (axum::http::StatusCode, Json<Value>) {
    fail(
        axum::http::StatusCode::NOT_FOUND,
        format!("Anima not found: {name}"),
    )
}
fn internal() -> (axum::http::StatusCode, Json<Value>) {
    fail(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "internal error",
    )
}
fn conflict() -> (axum::http::StatusCode, Json<Value>) {
    fail(axum::http::StatusCode::CONFLICT, "invalid status.json")
}

enum Fail {
    Missing,
    Corrupt,
    Io,
}

fn animas_root(
    a: &crate::App,
) -> Result<std::path::PathBuf, (axum::http::StatusCode, Json<Value>)> {
    a.root.join("animas").canonicalize().map_err(|_| missing())
}

fn anima_dir(
    a: &crate::App,
    name: &str,
    require_identity: bool,
) -> Result<std::path::PathBuf, (axum::http::StatusCode, Json<Value>)> {
    if !crate::data::valid(name) {
        return Err(bad("Invalid anima name"));
    }
    let root = animas_root(a)?;
    let dir = root.join(name);
    if dir.is_symlink() {
        return Err(missing_name(name));
    }
    if !dir.is_dir() || dir.parent() != Some(root.as_path()) {
        return Err(missing_name(name));
    }
    if require_identity && !contains_file(&dir, "IDENTITY.md") {
        return Err(missing_name(name));
    }
    Ok(dir)
}

fn contains_file(dir: &FsPath, rel: &str) -> bool {
    let path = dir.join(rel);
    match path.canonicalize() {
        Ok(c) => c.starts_with(dir) && c.is_file(),
        Err(_) => false,
    }
}

fn read_optional(
    base: &FsPath,
    rel: &str,
) -> Result<Option<String>, (axum::http::StatusCode, Json<Value>)> {
    let path = base.join(rel);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(internal()),
    };
    let resolved = if meta.file_type().is_symlink() {
        let c = path.canonicalize().map_err(|_| internal())?;
        if !c.starts_with(base) {
            return Err(internal());
        }
        c
    } else {
        path
    };
    let meta = fs::metadata(&resolved).map_err(|_| internal())?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err(internal());
    }
    fs::read_to_string(&resolved)
        .map(Some)
        .map_err(|_| internal())
}

fn parse_json(body: &[u8]) -> Result<Value, (axum::http::StatusCode, Json<Value>)> {
    serde_json::from_slice(body).map_err(|_| bad("invalid JSON"))
}

fn lock_file(path: &FsPath) -> io::Result<File> {
    let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    let fname = path
        .file_name()
        .ok_or_else(|| io::Error::other("no name"))?;
    let lock = parent.join(format!("{}.lock", fname.to_string_lossy()));
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock)?;
    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    let rc = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(f)
}

fn atomic_write(path: &FsPath, data: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    let fname = path
        .file_name()
        .ok_or_else(|| io::Error::other("no name"))?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        fname.to_string_lossy(),
        Uuid::new_v4().simple()
    ));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> io::Result<()> {
        f.write_all(data)?;
        f.sync_all()?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        drop(f);
        fs::rename(&tmp, path)?;
        if let Ok(d) = File::open(parent) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn update_json_file<F>(path: &FsPath, missing_ok: bool, f: F) -> Result<Map<String, Value>, Fail>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let _lock = lock_file(path).map_err(|_| Fail::Io)?;
    let mut obj = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !missing_ok {
                return Err(Fail::Missing);
            }
            Map::new()
        }
        Err(_) => return Err(Fail::Io),
        Ok(m) if !m.file_type().is_file() || m.len() > MAX_FILE => return Err(Fail::Io),
        Ok(_) => {
            let text = fs::read_to_string(path).map_err(|_| Fail::Corrupt)?;
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(m)) => m,
                _ => return Err(Fail::Corrupt),
            }
        }
    };
    f(&mut obj);
    let mut text =
        serde_json::to_string_pretty(&Value::Object(obj.clone())).map_err(|_| Fail::Io)?;
    text.push('\n');
    atomic_write(path, text.as_bytes()).map_err(|_| Fail::Io)?;
    Ok(obj)
}

fn update_status<F>(dir: &FsPath, missing_ok: bool, f: F) -> Result<Map<String, Value>, Fail>
where
    F: FnOnce(&mut Map<String, Value>),
{
    update_json_file(&dir.join("status.json"), missing_ok, f)
}

fn load_config(
    a: &crate::App,
) -> Result<Map<String, Value>, (axum::http::StatusCode, Json<Value>)> {
    match read_optional(&a.root, "config.json")? {
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(fail(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "invalid config.json",
            )),
        },
        None => Ok(Map::new()),
    }
}

type HttpFailure = (axum::http::StatusCode, Json<Value>);
fn object_field<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, HttpFailure> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(fail(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("invalid config field: {key}"),
        )),
    }
}

fn credentials(
    config: &Map<String, Value>,
) -> Result<Map<String, Value>, (axum::http::StatusCode, Json<Value>)> {
    match config.get("credentials") {
        None => Ok(Map::from_iter([(
            "anthropic".to_string(),
            json!({"type": "api_key", "api_key": "", "keys": {}, "base_url": null}),
        )])),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(fail(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "invalid credentials",
        )),
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], s: &[char]) -> bool {
        if p.is_empty() {
            return s.is_empty();
        }
        match p[0] {
            '*' => go(&p[1..], s) || (!s.is_empty() && go(p, &s[1..])),
            '?' => !s.is_empty() && go(&p[1..], &s[1..]),
            '[' => {
                let mut i = 1;
                let mut neg = false;
                if i < p.len() && (p[i] == '!' || p[i] == '^') {
                    neg = true;
                    i += 1;
                }
                let mut matched = false;
                let mut first = true;
                while i < p.len() && (p[i] != ']' || first) {
                    first = false;
                    if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                        let c = s.first().copied();
                        if c.is_some_and(|c| p[i] <= c && c <= p[i + 2]) {
                            matched = true;
                        }
                        i += 3;
                    } else {
                        if s.first().copied() == Some(p[i]) {
                            matched = true;
                        }
                        i += 1;
                    }
                }
                if i < p.len() && p[i] == ']' {
                    i += 1;
                } else {
                    // Unclosed bracket is literal in fnmatch.
                    return !s.is_empty() && s[0] == '[' && go(&p[1..], &s[1..]);
                }
                !s.is_empty() && (matched != neg) && go(&p[i..], &s[1..])
            }
            c => !s.is_empty() && s[0] == c && go(&p[1..], &s[1..]),
        }
    }
    go(
        &pattern.chars().collect::<Vec<_>>(),
        &text.chars().collect::<Vec<_>>(),
    )
}

fn pattern_specificity(pattern: &str) -> (u8, std::cmp::Reverse<usize>, std::cmp::Reverse<usize>) {
    let wild = pattern.chars().any(|c| matches!(c, '*' | '?' | '['));
    if !wild {
        return (0, std::cmp::Reverse(0), std::cmp::Reverse(pattern.len()));
    }
    let prefix = pattern
        .char_indices()
        .find(|(_, c)| matches!(c, '*' | '?' | '['))
        .map(|(i, _)| i)
        .unwrap_or(pattern.len());
    (
        1,
        std::cmp::Reverse(prefix),
        std::cmp::Reverse(pattern.len()),
    )
}

fn match_table(model: &str, table: &Map<String, Value>) -> Option<String> {
    if let Some(v) = table.get(model).and_then(Value::as_str) {
        return Some(v.to_string());
    }
    let mut patterns: Vec<(&str, &str)> = table
        .iter()
        .filter_map(|(k, v)| {
            let s = v.as_str()?;
            if k.chars().any(|c| matches!(c, '*' | '?' | '[')) {
                Some((k.as_str(), s))
            } else {
                None
            }
        })
        .collect();
    patterns.sort_by_key(|(k, _)| pattern_specificity(k));
    patterns
        .into_iter()
        .find(|(p, _)| glob_match(p, model))
        .map(|(_, v)| v.to_string())
}

fn normalize_mode(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    match lower.as_str() {
        "b" | "basic" | "autonomous" | "assisted" | "a2" | "a1f" | "a1_fallback" => "A".into(),
        "a1" => "S".into(),
        _ => {
            let upper = raw.trim().to_uppercase();
            if matches!(upper.as_str(), "S" | "C" | "D" | "G" | "X" | "Y" | "A") {
                upper
            } else {
                "A".into()
            }
        }
    }
}

fn default_mode(model: &str) -> &'static str {
    if glob_match("claude-*", model) {
        "S"
    } else if glob_match("codex/*", model) || glob_match("openai-codex/*", model) {
        "C"
    } else if glob_match("grok/*", model) {
        "X"
    } else if glob_match("agy/*", model) {
        "Y"
    } else if glob_match("cursor/*", model) {
        "D"
    } else if glob_match("gemini/*", model) {
        "G"
    } else {
        "A"
    }
}

fn models_json_table(a: &crate::App) -> Map<String, Value> {
    read_optional(&a.root, "models.json")
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .map(|m| {
            m.into_iter()
                .filter(|(_, v)| v.is_object())
                .collect::<Map<_, _>>()
        })
        .unwrap_or_default()
}

fn resolve_mode(
    a: &crate::App,
    config: &Map<String, Value>,
    model: &str,
) -> Result<String, (axum::http::StatusCode, Json<Value>)> {
    let models = models_json_table(a);
    if !models.is_empty()
        && let Some(entry) = match_table(model, &models).and_then(|_| {
            models.get(model).cloned().or_else(|| {
                let mut pats: Vec<(&str, &Value)> = models
                    .iter()
                    .filter(|(k, v)| {
                        k.chars().any(|c| matches!(c, '*' | '?' | '[')) && v.is_object()
                    })
                    .map(|(k, v)| (k.as_str(), v))
                    .collect();
                pats.sort_by_key(|(k, _)| pattern_specificity(k));
                pats.into_iter()
                    .find(|(p, _)| glob_match(p, model))
                    .map(|(_, v)| v.clone())
            })
        })
        && let Some(mode) = entry
            .get("mode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        return Ok(normalize_mode(mode));
    }
    if let Some(modes) = object_field(config, "model_modes")?
        && !modes.is_empty()
        && let Some(mode) = match_table(model, modes)
    {
        return Ok(normalize_mode(&mode));
    }
    Ok(default_mode(model).to_string())
}

fn model_family(model: &str) -> &str {
    if model.starts_with("claude-") || model == "claude" {
        "claude"
    } else {
        model.split('/').next().unwrap_or(model)
    }
}

fn family_credential(family: &str) -> Option<&'static str> {
    match family {
        "anthropic" => Some("anthropic"),
        "claude" => Some("anthropic"),
        "openai" => Some("openai"),
        "ollama" => Some("ollama"),
        "google" => Some("google"),
        "vertex_ai" => Some("vertex_ai"),
        "gemini" => Some("gemini"),
        "codex" => Some("openai"),
        "bedrock" => Some("anthropic"),
        "cursor" => Some("anthropic"),
        "grok" => Some("grok"),
        "xai" => Some("grok"),
        "agy" => Some("google"),
        "azure" => Some("azure"),
        _ => None,
    }
}

// ── handlers ───────────────────────────────────────────────────────────

async fn get_permissions(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let content = read_optional(&dir, "permissions.json")?;
    let value = match content {
        None => json!({}),
        Some(s) => serde_json::from_str::<Value>(&s).map_err(|_| {
            fail(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "invalid permissions.json",
            )
        })?,
    };
    Ok(Json(value))
}

async fn put_permissions(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    if !data.is_object() {
        return Err(bad("permissions must be a JSON object"));
    }
    crate::policy::parse_permissions_json(&data.to_string())
        .map_err(|_| bad("invalid permissions"))?;
    _ = update_json_file(&dir.join("permissions.json"), true, |m| {
        m.clear();
        if let Value::Object(obj) = data {
            m.extend(obj);
        }
    })
    .map_err(|_| internal())?;
    Ok(Json(json!({"status": "ok", "name": name})))
}

async fn put_text(a: &crate::App, name: &str, body: &[u8], file: &str, field: &str) -> Out {
    let dir = anima_dir(a, name, true)?;
    let data = parse_json(body)?;
    let content = match data {
        Value::Object(m) => match m.get("content") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(bad("content must be a string")),
        },
        _ => return Err(bad("content must be a string")),
    };
    let lock = lock_file(&dir.join(file)).map_err(|_| internal())?;
    drop(lock);
    atomic_write(&dir.join(file), content.as_bytes()).map_err(|_| internal())?;
    Ok(Json(json!({
        "status": "ok",
        "name": name,
        "field": field,
        "length": content.chars().count(),
    })))
}

async fn put_identity(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    put_text(&a, &name, &body, "IDENTITY.md", "identity").await
}

async fn put_injection(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    put_text(&a, &name, &body, "AGENTS.md", "injection").await
}

fn config_credentials_type(config: &Map<String, Value>, name: &str) -> String {
    config
        .get("credentials")
        .and_then(Value::as_object)
        .and_then(|m| m.get(name))
        .and_then(Value::as_object)
        .and_then(|m| m.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn default_credential(config: &Map<String, Value>) -> String {
    config
        .get("anima_defaults")
        .and_then(Value::as_object)
        .and_then(|m| m.get("credential"))
        .and_then(Value::as_str)
        .unwrap_or("anthropic")
        .to_string()
}

async fn put_model(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    let obj = match data {
        Value::Object(m) => m,
        _ => return Err(bad("request body must be an object")),
    };
    let raw_model = match obj.get("model") {
        None => Value::String(String::new()),
        Some(v) => v.clone(),
    };
    let raw_credential = match obj.get("credential") {
        None => Value::String(String::new()),
        Some(v) => v.clone(),
    };
    let (Value::String(raw_model), Value::String(raw_credential)) = (raw_model, raw_credential)
    else {
        return Err(bad("model and credential must be strings"));
    };
    let model = raw_model.trim().to_string();
    let credential = raw_credential.trim().to_string();
    let credential = if credential.is_empty() {
        None
    } else {
        Some(credential)
    };
    if model.is_empty() {
        return Err(bad("model is required"));
    }
    let config = load_config(&a)?;
    let creds = credentials(&config)?;
    let next_mode = resolve_mode(&a, &config, &model)?;
    let new_family = model_family(&model).to_string();
    let mut response_cred = json!("");
    let mut response_auth: Option<Value> = None;
    let mut family_changed = false;
    update_status(&dir, false, |status| {
        let old_model = status.get("model").and_then(Value::as_str).unwrap_or("");
        let changed = model_family(old_model) != new_family;
        family_changed = changed;
        status.insert("model".into(), Value::String(model.clone()));
        status.insert("execution_mode".into(), Value::String(next_mode.clone()));
        if let Some(cred) = &credential {
            status.insert("credential".into(), Value::String(cred.clone()));
        } else if changed {
            let mapped = family_credential(&new_family);
            if let Some(m) = mapped.filter(|m| creds.contains_key(*m)) {
                status.insert("credential".into(), Value::String(m.into()));
            } else {
                let default_cred = default_credential(&config);
                if !default_cred.is_empty() {
                    status.insert("credential".into(), Value::String(default_cred));
                }
            }
        }
        let next_cred = status
            .get("credential")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if next_mode == "S" && !next_cred.is_empty() {
            let ctype = config_credentials_type(&config, &next_cred);
            let auth = match ctype.as_str() {
                "claude_code_login" => Some("max".to_string()),
                "api_key" => Some("api".to_string()),
                _ => config
                    .get("anima_defaults")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("mode_s_auth"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            };
            if let Some(auth) = auth {
                status.insert("mode_s_auth".into(), Value::String(auth));
            } else {
                status.remove("mode_s_auth");
            }
        } else {
            status.remove("mode_s_auth");
        }
        if changed && credential.is_none() {
            status.remove("thinking");
            status.remove("max_tokens");
        }
        response_cred = status.get("credential").cloned().unwrap_or(json!(""));
        response_auth = status.get("mode_s_auth").cloned();
    })
    .map_err(|e| match e {
        Fail::Io | Fail::Corrupt | Fail::Missing => internal(),
    })?;
    Ok(Json(json!({
        "status": "ok",
        "name": name,
        "model": model,
        "credential": response_cred,
        "execution_mode": next_mode,
        "mode_s_auth": response_auth,
        "family_changed": family_changed,
    })))
}

fn json_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

async fn put_background_model(
    State(a): State<Shared>,
    Path(name): Path<String>,
    body: Bytes,
) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    let obj = data.as_object();
    let model_val = obj
        .and_then(|m| m.get("model"))
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let credential_val = obj.and_then(|m| m.get("credential")).cloned();
    let clear = json_truthy(obj.and_then(|m| m.get("clear")));
    let model = match model_val {
        Value::String(s) => s,
        _ => return Err(bad("model and credential must be strings")),
    };
    if credential_val
        .as_ref()
        .is_some_and(|v| !v.is_string() && !v.is_null())
    {
        return Err(bad("model and credential must be strings"));
    }
    let trimmed = model.trim().to_string();
    if !clear && trimmed.is_empty() {
        return Err(bad("model is required"));
    }
    update_status(&dir, false, |status| {
        if clear {
            status.remove("background_model");
            status.remove("background_credential");
        } else {
            status.insert("background_model".into(), Value::String(trimmed.clone()));
            if let Some(Value::String(cred)) = &credential_val {
                let cred = cred.trim();
                if cred.is_empty() {
                    status.remove("background_credential");
                } else {
                    status.insert(
                        "background_credential".into(),
                        Value::String(cred.to_string()),
                    );
                }
            }
        }
    })
    .map_err(|_| internal())?;
    Ok(Json(json!({
        "status": "ok",
        "name": name,
        "background_model": if clear { String::new() } else { trimmed },
    })))
}

/// Set or clear (`effort: null`) one model's thinking effort while the server runs.
/// The next run reads it; nothing restarts.
async fn put_model_effort(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    let model = data
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if model.is_empty() {
        return Err(bad("model is required"));
    }
    let effort = match data.get("effort") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if crate::rt::config::EFFORT_LEVELS.contains(&s.as_str()) => {
            Some(s.clone())
        }
        Some(_) => {
            return Err(bad(
                "effort must be one of minimal, low, medium, high, xhigh, max, ultra",
            ));
        }
    };
    let mut efforts = Map::new();
    update_status(&dir, false, |status| {
        if let Some(Value::Object(current)) = status.get("model_thinking_efforts") {
            efforts = current.clone();
        }
        efforts.remove(model);
        if let Some(effort) = effort {
            efforts.insert(model.to_string(), Value::String(effort));
        }
        status.insert(
            "model_thinking_efforts".into(),
            Value::Object(efforts.clone()),
        );
    })
    .map_err(|e| match e {
        Fail::Corrupt => conflict(),
        Fail::Io | Fail::Missing => internal(),
    })?;
    Ok(Json(json!({
        "status": "ok",
        "name": name,
        "model_thinking_efforts": efforts,
    })))
}

const ROLE_DEFAULTS: &[(&str, &str, f64, f64)] = &[
    ("engineer", "claude-opus-5-5", 0.80, 0.40),
    ("researcher", "claude-sonnet-5-5", 0.50, 0.30),
    ("manager", "claude-opus-5-5", 0.60, 0.30),
    ("writer", "claude-sonnet-5-5", 0.70, 0.30),
    ("ops", "ollama/glm-4.7", 0.50, 0.30),
    ("general", "claude-sonnet-5-5", 0.50, 0.30),
];

fn role_prompt(role: &str) -> &'static str {
    match role {
        "engineer" => include_str!("../templates/roles/engineer.md"),
        "researcher" => include_str!("../templates/roles/researcher.md"),
        "manager" => include_str!("../templates/roles/manager.md"),
        "writer" => include_str!("../templates/roles/writer.md"),
        "ops" => include_str!("../templates/roles/ops.md"),
        "general" => include_str!("../templates/roles/general.md"),
        _ => "",
    }
}

async fn put_role(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    let dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    let obj = match data {
        Value::Object(m) => m,
        _ => return Err(bad("request body must be an object")),
    };
    let role = obj.get("role").and_then(Value::as_str);
    let Some(role) = role.filter(|r| ROLE_DEFAULTS.iter().any(|(x, _, _, _)| x == r)) else {
        return Err(bad("Invalid role"));
    };
    let status_only = json_truthy(obj.get("status_only"));
    let defaults = ROLE_DEFAULTS
        .iter()
        .find(|(r, _, _, _)| *r == role)
        .unwrap();
    let mut old_role = "-".to_string();
    update_status(&dir, true, |status| {
        old_role = match status.get("role") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => "-".into(),
        };
        status.insert("role".into(), Value::String(role.to_string()));
        if !status_only {
            status.insert("context_threshold".into(), json!(defaults.2));
            status.insert("conversation_history_threshold".into(), json!(defaults.3));
        }
    })
    .map_err(|_| conflict())?;
    if !status_only {
        let prompt = role_prompt(role);
        let _lock = lock_file(&dir.join("specialty_prompt.md")).map_err(|_| conflict())?;
        atomic_write(&dir.join("specialty_prompt.md"), prompt.as_bytes())
            .map_err(|_| conflict())?;
    }
    Ok(Json(json!({
        "status": "ok",
        "name": name,
        "old_role": old_role,
        "role": role,
        "status_only": status_only,
    })))
}

async fn get_aliases(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let _dir = anima_dir(&a, &name, true)?;
    let config = load_config(&a)?;
    let aliases = object_field(&config, "animas")?
        .and_then(|m| m.get(&name))
        .and_then(Value::as_object)
        .and_then(|m| m.get("aliases"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(Json(json!({"name": name, "aliases": aliases})))
}

fn alias_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".into(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

async fn put_aliases(State(a): State<Shared>, Path(name): Path<String>, body: Bytes) -> Out {
    let _dir = anima_dir(&a, &name, true)?;
    let data = parse_json(&body)?;
    let obj = match data {
        Value::Object(m) => m,
        _ => return Err(bad("request body must be an object")),
    };
    let list = match obj.get("aliases") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err(bad("aliases must be a list")),
    };
    let aliases: Vec<String> = list
        .iter()
        .map(alias_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let path = a.root.join("config.json");
    let result = update_json_file(&path, true, |config| {
        if !config.get("animas").is_some_and(Value::is_object) {
            config.insert("animas".into(), Value::Object(Map::new()));
        }
        let animas = config
            .get_mut("animas")
            .and_then(Value::as_object_mut)
            .unwrap();
        if !animas.get(&name).is_some_and(Value::is_object) {
            animas.insert(name.clone(), Value::Object(Map::new()));
        }
        let entry = animas
            .get_mut(&name)
            .and_then(Value::as_object_mut)
            .unwrap();
        entry.insert(
            "aliases".into(),
            Value::Array(aliases.iter().cloned().map(Value::String).collect()),
        );
    });
    if result.is_err() {
        return Err(fail(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "invalid config.json",
        ));
    }
    Ok(Json(
        json!({"status": "ok", "name": name, "aliases": aliases}),
    ))
}

async fn set_enabled(a: &crate::App, name: &str, enabled: bool) -> Out {
    let dir = anima_dir(a, name, true)?;
    update_status(&dir, true, |status| {
        status.insert("enabled".into(), Value::Bool(enabled));
    })
    .map_err(|_| conflict())?;
    Ok(Json(json!({"name": name, "enabled": enabled})))
}

async fn enable(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    set_enabled(&a, &name, true).await
}

async fn disable(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    set_enabled(&a, &name, false).await
}

async fn get_config(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = anima_dir(&a, &name, false)?;
    let config_path = a.root.join("config.json");
    if config_path.is_file() {
        let config = crate::rt::config::load_config(config_path).map_err(|_| internal())?;
        if let Ok((resolved, _)) =
            crate::rt::config::resolve_anima_config(&config, &name, Some(&dir))
        {
            let cfg = serde_json::to_value(&resolved).map_err(|_| internal())?;
            let model = cfg.get("model").cloned().unwrap_or(Value::Null);
            let mode = cfg.get("execution_mode").cloned().unwrap_or(Value::Null);
            return Ok(Json(json!({
                "anima": name,
                "model": model,
                "execution_mode": mode,
                "config": cfg,
            })));
        }
    }
    let status = read_optional(&dir, "status.json")?.ok_or_else(|| missing_name(&name))?;
    let mut resolved: Map<String, Value> = serde_json::from_str(&status).map_err(|_| internal())?;
    resolved.retain(|key, _| {
        matches!(
            key.as_str(),
            "model"
                | "execution_mode"
                | "role"
                | "enabled"
                | "supervisor"
                | "max_tokens"
                | "background_model"
                | "context_threshold"
                | "conversation_history_threshold"
                | "heartbeat_interval_minutes"
                | "thinking"
                | "mode_s_auth"
        )
    });

    let model = resolved.get("model").cloned().unwrap_or(Value::Null);
    let mode = resolved
        .get("execution_mode")
        .cloned()
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "anima": name,
        "model": model,
        "execution_mode": mode,
        "config": Value::Object(resolved),
    })))
}

async fn get_cron(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = anima_dir(&a, &name, false)?;
    let content = read_optional(&dir, "cron.md")?.unwrap_or_default();
    Ok(Json(json!({"content": content})))
}

async fn get_heartbeat(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = anima_dir(&a, &name, false)?;
    let content = read_optional(&dir, "HEARTBEAT.md")?.unwrap_or_default();
    Ok(Json(json!({"content": content})))
}

async fn get_state(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = anima_dir(&a, &name, false)?;
    let content = read_optional(&dir, "state/current_state.md")?.unwrap_or_default();
    Ok(Json(
        json!({"state": if content.is_empty() { "status: idle" } else { content.as_str() }}),
    ))
}

/// Enable/disable for the preview server. Runtime mode mounts `runtime_control` instead.
pub fn enable_routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/enable", post(enable))
        .route("/api/animas/{name}/disable", post(disable))
}

/// Read-only current-state document for the preview server. Runtime mode mounts its own
/// handler in `runtime_control::router` instead.
pub fn state_routes() -> Router<Shared> {
    Router::new().route("/api/animas/{name}/state", get(get_state))
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/api/animas/{name}/permissions",
            get(get_permissions).put(put_permissions),
        )
        .route(
            "/api/animas/{name}/identity",
            axum::routing::put(put_identity),
        )
        .route(
            "/api/animas/{name}/injection",
            axum::routing::put(put_injection),
        )
        .route(
            "/api/animas/{name}/aliases",
            get(get_aliases).put(put_aliases),
        )
        .route("/api/animas/{name}/model", axum::routing::put(put_model))
        .route(
            "/api/animas/{name}/background-model",
            axum::routing::put(put_background_model),
        )
        .route(
            "/api/animas/{name}/model-effort",
            axum::routing::put(put_model_effort),
        )
        .route("/api/animas/{name}/role", axum::routing::put(put_role))
        .route("/api/animas/{name}/config", get(get_config))
        .route("/api/animas/{name}/cron", get(get_cron))
        .route("/api/animas/{name}/heartbeat", get(get_heartbeat))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use axum::http::StatusCode;
    use std::sync::{Arc, Mutex};

    fn app() -> Shared {
        let base = std::env::temp_dir().join(format!("aw-admin-test-{}", Uuid::new_v4().simple()));
        let root = base.join("root");
        let state = base.join("state");
        fs::create_dir_all(root.join("animas/alice/state")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(root.join("animas/alice/IDENTITY.md"), "# Alice\n").unwrap();
        fs::write(
            root.join("animas/alice/status.json"),
            r#"{"model":"gpt-4","credential":"openai"}"#,
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        Arc::new(App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(&root)),
            root,
            state,
            people: Default::default(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: vec![],
            internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret([0; 32])),
            read_only: false,
            chat: Default::default(),
            events: Default::default(),
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            voice: Default::default(),
            system: Default::default(),
        })
    }

    fn body(v: Value) -> Bytes {
        Bytes::from(v.to_string())
    }

    #[tokio::test]
    async fn permissions_identity_injection_and_aliases_are_atomic() {
        let a = app();
        let p = put_permissions(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"commands": {"allow_all": true},"external_tools":{"allow_all":false}})),
        )
        .await
        .unwrap();
        assert_eq!(p.0["status"], "ok");
        let got = get_permissions(State(a.clone()), Path("alice".into()))
            .await
            .unwrap();
        assert_eq!(got.0["commands"]["allow_all"], true);
        let meta = fs::metadata(a.root.join("animas/alice/permissions.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let id = put_identity(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"content": "日本語"})),
        )
        .await
        .unwrap();
        assert_eq!(id.0["length"], 3);
        assert_eq!(
            fs::read_to_string(a.root.join("animas/alice/IDENTITY.md")).unwrap(),
            "日本語"
        );

        let _ = put_injection(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"content": "rules"})),
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(a.root.join("animas/alice/AGENTS.md")).unwrap(),
            "rules"
        );

        let _ = put_aliases(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"aliases": [" foo ", 123, "", null]})),
        )
        .await
        .unwrap();
        let aliases = get_aliases(State(a.clone()), Path("alice".into()))
            .await
            .unwrap();
        assert_eq!(aliases.0["aliases"], json!(["foo", "123", "None"]));
        let cfg: Value =
            serde_json::from_str(&fs::read_to_string(a.root.join("config.json")).unwrap()).unwrap();
        assert_eq!(
            cfg["animas"]["alice"]["aliases"],
            json!(["foo", "123", "None"])
        );
    }

    #[tokio::test]
    async fn model_and_background_model_update_status() {
        let a = app();
        fs::write(
            a.root.join("config.json"),
            r#"{"credentials":{"anthropic":{"type":"claude_code_login"}},"animas":{"alice":{"aliases":["a"]}}}"#,
        )
        .unwrap();
        fs::write(
            a.root.join("animas/alice/status.json"),
            r#"{"model":"gpt-4","credential":"openai","thinking":true}"#,
        )
        .unwrap();
        let r = put_model(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"model": "claude-sonnet-4-6"})),
        )
        .await
        .unwrap();
        assert_eq!(r.0["execution_mode"], "S");
        assert_eq!(r.0["mode_s_auth"], "max");
        assert_eq!(r.0["family_changed"], true);
        let st: Value = serde_json::from_str(
            &fs::read_to_string(a.root.join("animas/alice/status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(st["model"], "claude-sonnet-4-6");
        assert_eq!(st["credential"], "anthropic");
        assert_eq!(st["mode_s_auth"], "max");
        assert!(st.get("thinking").is_none());
        let cfg: Value =
            serde_json::from_str(&fs::read_to_string(a.root.join("config.json")).unwrap()).unwrap();
        assert_eq!(cfg["animas"]["alice"]["aliases"], json!(["a"]));

        let b = put_background_model(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"model": "ollama/glm-4.7", "credential": "ollama"})),
        )
        .await
        .unwrap();
        assert_eq!(b.0["background_model"], "ollama/glm-4.7");
        let st: Value = serde_json::from_str(
            &fs::read_to_string(a.root.join("animas/alice/status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(st["background_model"], "ollama/glm-4.7");
        assert_eq!(st["background_credential"], "ollama");
        let _ = put_background_model(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"clear": true})),
        )
        .await
        .unwrap();
        let st: Value = serde_json::from_str(
            &fs::read_to_string(a.root.join("animas/alice/status.json")).unwrap(),
        )
        .unwrap();
        assert!(st.get("background_model").is_none());
        assert!(st.get("background_credential").is_none());
    }

    #[tokio::test]
    async fn model_effort_is_set_validated_and_cleared() {
        let a = app();
        let path = a.root.join("animas/alice/status.json");
        fs::write(&path, r#"{"model":"claude-opus-5-6","role":"writer"}"#).unwrap();
        let put = |v: Value| put_model_effort(State(a.clone()), Path("alice".into()), body(v));
        let read =
            || -> Value { serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap() };

        let r = put(json!({"model": " claude-* ", "effort": "medium"}))
            .await
            .unwrap();
        assert_eq!(r.0["model_thinking_efforts"], json!({"claude-*": "medium"}));
        let _ = put(json!({"model": "codex/*", "effort": "low"}))
            .await
            .unwrap();
        assert_eq!(
            read()["model_thinking_efforts"],
            json!({"claude-*": "medium", "codex/*": "low"})
        );
        assert_eq!(read()["role"], "writer");

        for wrong in [
            json!({"model": "claude-*", "effort": "huge"}),
            json!({"model": "claude-*", "effort": 3}),
            json!({"model": "", "effort": "low"}),
            json!([]),
        ] {
            assert_eq!(put(wrong).await.unwrap_err().0, StatusCode::BAD_REQUEST);
        }
        let _ = put(json!({"model": "claude-*", "effort": null}))
            .await
            .unwrap();
        assert_eq!(read()["model_thinking_efforts"], json!({"codex/*": "low"}));
    }

    #[tokio::test]
    async fn role_enable_disable_and_reads() {
        let a = app();
        let r = put_role(
            State(a.clone()),
            Path("alice".into()),
            body(json!({"role": "engineer"})),
        )
        .await
        .unwrap();
        assert_eq!(r.0["role"], "engineer");
        assert_eq!(r.0["old_role"], "-");
        let st: Value = serde_json::from_str(
            &fs::read_to_string(a.root.join("animas/alice/status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(st["model"], "gpt-4");
        assert_eq!(st["context_threshold"], 0.80);
        assert!(!a.root.join("animas/alice/permissions.json").exists());
        assert!(a.root.join("animas/alice/specialty_prompt.md").is_file());

        let en = enable(State(a.clone()), Path("alice".into()))
            .await
            .unwrap();
        assert_eq!(en.0["enabled"], true);
        let dis = disable(State(a.clone()), Path("alice".into()))
            .await
            .unwrap();
        assert_eq!(dis.0["enabled"], false);
        assert_eq!(
            get_cron(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["content"],
            ""
        );
        assert_eq!(
            get_heartbeat(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["content"],
            ""
        );
        assert_eq!(
            get_state(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["state"],
            "status: idle"
        );
        fs::write(a.root.join("animas/alice/cron.md"), "cron").unwrap();
        fs::write(a.root.join("animas/alice/HEARTBEAT.md"), "hb").unwrap();
        fs::write(
            a.root.join("animas/alice/state/current_state.md"),
            "working",
        )
        .unwrap();
        assert_eq!(
            get_cron(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["content"],
            "cron"
        );
        assert_eq!(
            get_heartbeat(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["content"],
            "hb"
        );
        assert_eq!(
            get_state(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["state"],
            "working"
        );
        let cfg = get_config(State(a.clone()), Path("alice".into()))
            .await
            .unwrap();
        assert_eq!(cfg.0["anima"], "alice");
        assert_eq!(cfg.0["model"], "gpt-4");
    }

    #[tokio::test]
    async fn rejects_invalid_input_and_corrupt_status() {
        let a = app();
        assert_eq!(
            put_permissions(State(a.clone()), Path("alice".into()), body(json!([])))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put_model(
                State(a.clone()),
                Path("alice".into()),
                body(json!({"model": 1}))
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put_role(
                State(a.clone()),
                Path("alice".into()),
                body(json!({"role": "bogus"}))
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put_background_model(
                State(a.clone()),
                Path("alice".into()),
                body(json!({"model": "x", "credential": 2}))
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        fs::write(a.root.join("animas/alice/status.json"), "{broken").unwrap();
        assert_eq!(
            enable(State(a.clone()), Path("alice".into()))
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            fs::read_to_string(a.root.join("animas/alice/status.json")).unwrap(),
            "{broken"
        );
        assert_eq!(
            put_model(
                State(a.clone()),
                Path("alice".into()),
                body(json!({"model": "gpt"}))
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn missing_and_invalid_names() {
        let a = app();
        assert_eq!(
            get_cron(State(a.clone()), Path("bob".into()))
                .await
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_cron(State(a.clone()), Path("../x".into()))
                .await
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get_config(State(a.clone()), Path("alice".into()))
                .await
                .unwrap()
                .0["execution_mode"],
            Value::Null
        );
    }
}
