//! W4b write side of v1 auth: pydantic-compatible auth.json serialization, the process-wide
//! write lock, password hashing, sessions and the login/logout/users route handlers.

use argon2::password_hash::SaltString;
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path as FsPath, PathBuf},
    sync::{Mutex, MutexGuard},
};
use uuid::Uuid;

use crate::{
    Shared,
    auth::{AuthConfig, AuthUser, RequestUser, Session},
};

const MAX_SESSIONS_PER_USER: usize = 10;
const SESSION_TTL_UNLIMITED_MAX_AGE: i64 = 400 * 86_400;
static AUTH_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// The one process-wide auth write lock, matching v1's reentrant `auth_write_lock` around
/// every load-modify-save. Internal code calls `save_auth_locked` so it is not re-entered.
pub fn auth_write_lock() -> MutexGuard<'static, ()> {
    AUTH_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct TestClock {
    pub local: NaiveDateTime,
    pub utc: DateTime<Utc>,
}

#[cfg(test)]
static TEST_CLOCK: Mutex<Option<TestClock>> = Mutex::new(None);

#[cfg(test)]
static TEST_CLOCK_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) struct TestClockGuard {
    _serial: MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestClockGuard {
    fn drop(&mut self) {
        *TEST_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
pub(crate) fn install_test_clock(local: NaiveDateTime, utc: DateTime<Utc>) -> TestClockGuard {
    let serial = TEST_CLOCK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *TEST_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(TestClock { local, utc });
    TestClockGuard { _serial: serial }
}

fn now_local_dt() -> NaiveDateTime {
    #[cfg(test)]
    if let Some(clock) = *TEST_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) {
        return clock.local;
    }
    Local::now().naive_local()
}

pub(crate) fn now_utc() -> DateTime<Utc> {
    #[cfg(test)]
    if let Some(clock) = *TEST_CLOCK.lock().unwrap_or_else(|e| e.into_inner()) {
        return clock.utc;
    }
    Utc::now()
}

fn format_pydantic_naive(dt: NaiveDateTime) -> String {
    let micros = dt.and_utc().timestamp_subsec_micros();
    let fraction = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{}{fraction}", dt.format("%Y-%m-%dT%H:%M:%S"))
}

pub(crate) fn now_local_string() -> String {
    format_pydantic_naive(now_local_dt())
}

pub(crate) fn http_date(dt: DateTime<Utc>) -> String {
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn random_token(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| "random generation failed".to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn argon2() -> Argon2<'static> {
    let params = Params::new(65_536, 3, 4, Some(32)).expect("valid argon2 parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// v1 pwdlib Argon2Hasher parameters: argon2id, t=3, m=65536, p=4, 32-byte hash, 16-byte salt.
pub fn hash_password(password: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| "random generation failed".to_string())?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| format!("argon2 salt: {e}"))?;
    let hash = argon2()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| format!("argon2 hash: {e}"))?;
    Ok(hash.to_string())
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    let Ok(params) = Params::try_from(&parsed) else {
        return false;
    };
    let verifier = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    verifier
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

fn timestamp_micros(raw: &str) -> Option<i128> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(i128::from(dt.timestamp_micros()));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, format) {
            return Some(i128::from(naive.and_utc().timestamp_micros()));
        }
    }
    None
}

/// v1 `create_session`: ensure `secret_key`, evict the oldest sessions when the user is at the
/// 10-session limit, then append the new session token (64-char urlsafe base64).
pub fn create_session(config: &mut AuthConfig, username: &str) -> Result<String, String> {
    if config.secret_key.is_empty() {
        config.secret_key = random_token(32)?;
    }
    let mut existing: Vec<(String, i128)> = config
        .sessions
        .iter()
        .filter(|(_, session)| session.username == username)
        .map(|(token, session)| {
            let when = session
                .created_at
                .as_deref()
                .and_then(timestamp_micros)
                .unwrap_or(i128::MAX);
            (token.clone(), when)
        })
        .collect();
    if existing.len() >= MAX_SESSIONS_PER_USER {
        existing.sort_by_key(|(_, when)| *when);
        let excess = existing.len() - MAX_SESSIONS_PER_USER + 1;
        for (token, _) in existing.into_iter().take(excess) {
            config.sessions.shift_remove(&token);
        }
    }
    let token = random_token(48)?;
    config.sessions.insert(
        token.clone(),
        Session {
            username: username.to_string(),
            created_at: Some(now_local_string()),
        },
    );
    Ok(token)
}

pub fn revoke_session(root: &FsPath, token: &str) -> Result<(), String> {
    let _guard = auth_write_lock();
    let mut config = crate::auth::load_auth(root)?;
    if config.sessions.shift_remove(token).is_some() {
        save_auth_locked(root, &config)?;
    }
    Ok(())
}

/// v1 `validate_session` with its expired-session revoke side effect (under the write lock).
pub fn validate_session_and_revoke(
    root: &FsPath,
    config: &AuthConfig,
    token: &str,
    ttl_days: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<Session>, String> {
    if token.is_empty() || !config.sessions.contains_key(token) {
        return Ok(None);
    }
    match crate::auth::validate_session(config, token, ttl_days, now)? {
        Some(session) => Ok(Some(session.clone())),
        None => {
            revoke_session(root, token)?;
            Ok(None)
        }
    }
}

pub fn get_session_cookie_max_age(root: &FsPath) -> Result<i64, String> {
    let ttl_days = crate::auth::session_ttl_days(root)?;
    match ttl_days {
        Some(days) => days
            .checked_mul(86_400)
            .ok_or_else(|| "session TTL overflow".to_string()),
        None => Ok(SESSION_TTL_UNLIMITED_MAX_AGE),
    }
}

#[cfg(test)]
pub fn save_auth(root: &FsPath, config: &AuthConfig) -> Result<(), String> {
    let _guard = auth_write_lock();
    save_auth_locked(root, config)
}

pub fn save_auth_locked(root: &FsPath, config: &AuthConfig) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(config).map_err(|e| format!("serialize auth.json: {e}"))?;
    atomic_write(&root.join("auth.json"), &text, true)
}

fn atomic_write(path: &FsPath, text: &str, preserve_existing_mode: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    let existing_mode = if preserve_existing_mode {
        fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    } else {
        None
    };
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("auth.json");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    if let Some(existing) = existing_mode {
        // A 0600 temp file already tightens permissive existing files; preserve a stricter
        // existing mode instead of loosening it to 0600.
        let final_mode = existing & 0o600;
        if final_mode != 0o600
            && let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(final_mode))
        {
            let _ = fs::remove_file(&tmp);
            return Err(format!("chmod {}: {e}", tmp.display()));
        }
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("rename {}: {e}", path.display()));
    }
    Ok(())
}

fn create_profile_index(
    root: &FsPath,
    username: &str,
    display_name: &str,
    bio: &str,
) -> Result<(), String> {
    let dir = root.join("shared").join("users").join(username);
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let profile = dir.join("index.md");
    if !profile.exists() {
        let mut content = format!("# {display_name}\n");
        if !bio.is_empty() {
            content.push_str(&format!("\n{bio}\n"));
        }
        atomic_write(&profile, &content, false)?;
    }
    Ok(())
}

fn anima_name_exists(root: &FsPath, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let animas = root.join("animas");
    if let Ok(entries) = fs::read_dir(&animas) {
        for entry in entries.flatten() {
            if entry.file_name().to_str() == Some(name) && entry.path().is_dir() {
                return true;
            }
        }
    }
    let Ok(text) = fs::read_to_string(root.join("config.json")) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    value
        .get("animas")
        .and_then(Value::as_object)
        .is_some_and(|animas| animas.keys().any(|key| key == name))
}

fn valid_username(name: &str) -> bool {
    // Python's `re.match(r"^[a-zA-Z][a-zA-Z0-9_]{1,30}$")` matches before a single trailing
    // newline; keep that small edge case while validating the rest byte-wise (the class is ASCII).
    let candidate = name.strip_suffix('\n').unwrap_or(name);
    let bytes = candidate.as_bytes();
    if !(2..=31).contains(&bytes.len()) {
        return false;
    }
    bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies
                .split(';')
                .find_map(|cookie| cookie.trim().strip_prefix(&prefix))
        })
        .map(str::to_owned)
}

fn is_forwarded_https(req: &Request) -> bool {
    req.headers()
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https")
        || req.uri().scheme_str() == Some("https")
}

fn session_cookie_header(token: &str, max_age: i64, secure: bool) -> String {
    let mut out =
        format!("session_token={token}; HttpOnly; Max-Age={max_age}; Path=/; SameSite=lax");
    if secure {
        out.push_str("; Secure");
    }
    out
}

fn delete_cookie_header() -> String {
    format!(
        "session_token=\"\"; expires={}; Max-Age=0; Path=/; SameSite=lax",
        http_date(now_utc())
    )
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

fn internal_error() -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn response_with_cookie(status: StatusCode, body: Value, cookie: Option<String>) -> Response {
    let mut res = (status, Json(body)).into_response();
    if let Some(cookie) = cookie {
        res.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("valid cookie header"),
        );
    }
    res
}

async fn block<T>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Response>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| internal_error())
}

async fn load_auth_blocking(root: PathBuf) -> Result<AuthConfig, Response> {
    match block(move || crate::auth::load_auth(&root)).await {
        Ok(Ok(config)) => Ok(config),
        Ok(Err(_)) => Err(internal_error()),
        Err(resp) => Err(resp),
    }
}

fn detail_entry(kind: &str, loc: Value, msg: &str, input: Value, ctx: Option<Value>) -> Value {
    let mut map = Map::new();
    map.insert("type".to_string(), Value::String(kind.to_string()));
    map.insert("loc".to_string(), loc);
    map.insert("msg".to_string(), Value::String(msg.to_string()));
    map.insert("input".to_string(), input);
    if let Some(ctx) = ctx {
        map.insert("ctx".to_string(), ctx);
    }
    Value::Object(map)
}

fn loc_body(field: Option<&str>) -> Value {
    match field {
        Some(field) => Value::Array(vec![
            Value::String("body".to_string()),
            Value::String(field.to_string()),
        ]),
        None => Value::Array(vec![Value::String("body".to_string())]),
    }
}

fn detail_response(errors: Vec<Value>) -> Response {
    let mut root = Map::new();
    root.insert("detail".to_string(), Value::Array(errors));
    (StatusCode::UNPROCESSABLE_ENTITY, Json(Value::Object(root))).into_response()
}

fn missing_body_response() -> Response {
    detail_response(vec![detail_entry(
        "missing",
        loc_body(None),
        "Field required",
        Value::Null,
        None,
    )])
}

fn missing_field_entry(field: &str, input: Value) -> Value {
    detail_entry(
        "missing",
        loc_body(Some(field)),
        "Field required",
        input,
        None,
    )
}

fn string_type_entry(field: &str, input: Value) -> Value {
    detail_entry(
        "string_type",
        loc_body(Some(field)),
        "Input should be a valid string",
        input,
        None,
    )
}

fn string_length_context(key: &str, length: usize) -> Value {
    let mut ctx = Map::new();
    ctx.insert(key.to_string(), json!(length));
    Value::Object(ctx)
}

fn string_too_short_entry(field: &str, input: Value, min_length: usize) -> Value {
    let noun = if min_length == 1 {
        "character"
    } else {
        "characters"
    };
    detail_entry(
        "string_too_short",
        loc_body(Some(field)),
        &format!("String should have at least {min_length} {noun}"),
        input,
        Some(string_length_context("min_length", min_length)),
    )
}

fn string_too_long_entry(field: &str, input: Value, max_length: usize) -> Value {
    let noun = if max_length == 1 {
        "character"
    } else {
        "characters"
    };
    detail_entry(
        "string_too_long",
        loc_body(Some(field)),
        &format!("String should have at most {max_length} {noun}"),
        input,
        Some(string_length_context("max_length", max_length)),
    )
}

fn role_entry(input: Value) -> Value {
    let mut ctx = Map::new();
    ctx.insert(
        "expected".to_string(),
        Value::String("'admin' or 'user'".to_string()),
    );
    detail_entry(
        "literal_error",
        loc_body(Some("role")),
        "Input should be 'admin' or 'user'",
        input,
        Some(Value::Object(ctx)),
    )
}

fn model_attributes_response(input: Value) -> Response {
    detail_response(vec![detail_entry(
        "model_attributes_type",
        loc_body(None),
        "Input should be a valid dictionary or object to extract fields from",
        input,
        None,
    )])
}

fn offset_from_line_col(raw: &str, line: usize, col: usize) -> usize {
    let mut char_offset = 0usize;
    for (index, text_line) in raw.split('\n').enumerate() {
        if index + 1 == line {
            return char_offset + text_line.chars().take(col.saturating_sub(1)).count();
        }
        char_offset += text_line.chars().count() + 1;
    }
    raw.chars().count()
}

fn json_invalid_response(raw: &str, err: &serde_json::Error) -> Response {
    let message = err.to_string();
    let (pos, python_msg) = if message.contains("key must be a string") {
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Expecting property name enclosed in double quotes",
        )
    } else if message.contains("EOF while parsing an object") {
        (
            raw.chars().count(),
            "Expecting property name enclosed in double quotes",
        )
    } else if message.contains("trailing characters") {
        // serde's 1-based column points at the first trailing character, matching
        // Python's `Extra data` position after converting to a 0-based char offset.
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Extra data",
        )
    } else if message.contains("EOF while parsing a string") {
        let chars: Vec<char> = raw.chars().collect();
        let mut open = None;
        let mut escaped = false;
        for (index, ch) in chars.iter().enumerate() {
            if open.is_some() {
                if escaped {
                    escaped = false;
                } else if *ch == '\\' {
                    escaped = true;
                } else if *ch == '"' {
                    open = None;
                }
            } else if *ch == '"' {
                open = Some(index);
            }
        }
        let pos = open.unwrap_or_else(|| chars.len().saturating_sub(1));
        (pos, "Unterminated string starting at")
    } else if message.contains("EOF while parsing a value") {
        // serde reports the last consumed character's 1-based column for EOF. Python
        // reports the end of whitespace after an opening delimiter, but the start of a
        // truncated literal/number token.
        let chars: Vec<char> = raw.chars().collect();
        let last_non_ws = chars.iter().rposition(|ch| !ch.is_whitespace());
        let pos = match last_non_ws {
            None => chars.len(),
            Some(last) if matches!(chars[last], '{' | '[' | ',' | ':') => chars.len(),
            Some(last) => {
                let mut start = last;
                while start > 0 {
                    let prev = chars[start - 1];
                    if prev.is_whitespace() || matches!(prev, '{' | '[' | ',' | ':' | '}' | ']') {
                        break;
                    }
                    start -= 1;
                }
                start
            }
        };
        (pos, "Expecting value")
    } else if message.contains("expected value") {
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Expecting value",
        )
    } else if message.contains("expected `:`") || message.contains("expected colon") {
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Expecting ':' delimiter",
        )
    } else if message.contains("expected `,`") || message.contains("expected comma") {
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Expecting ',' delimiter",
        )
    } else {
        (
            offset_from_line_col(raw, err.line(), err.column()),
            "Expecting value",
        )
    };
    let mut ctx = Map::new();
    ctx.insert("error".to_string(), Value::String(python_msg.to_string()));
    detail_response(vec![detail_entry(
        "json_invalid",
        Value::Array(vec![
            Value::String("body".to_string()),
            Value::Number(serde_json::Number::from(pos as u64)),
        ]),
        "JSON decode error",
        Value::Object(Map::new()),
        Some(Value::Object(ctx)),
    )])
}

fn is_json_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return false;
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || mime.ends_with("+json")
}

#[derive(Clone, Copy)]
enum Model {
    Login,
    AddUser,
    ChangePassword,
    NotificationReply,
}

#[derive(Clone, Copy)]
enum FieldKind {
    Str,
    StrLen { min: usize, max: usize },
    Role,
}

struct FieldSpec {
    name: &'static str,
    kind: FieldKind,
    default: Option<&'static str>,
}

fn model_fields(model: Model) -> &'static [FieldSpec] {
    const LOGIN: [FieldSpec; 2] = [
        FieldSpec {
            name: "username",
            kind: FieldKind::Str,
            default: None,
        },
        FieldSpec {
            name: "password",
            kind: FieldKind::Str,
            default: None,
        },
    ];
    const ADD_USER: [FieldSpec; 5] = [
        FieldSpec {
            name: "username",
            kind: FieldKind::Str,
            default: None,
        },
        FieldSpec {
            name: "display_name",
            kind: FieldKind::Str,
            default: Some(""),
        },
        FieldSpec {
            name: "password",
            kind: FieldKind::Str,
            default: None,
        },
        FieldSpec {
            name: "bio",
            kind: FieldKind::Str,
            default: Some(""),
        },
        FieldSpec {
            name: "role",
            kind: FieldKind::Role,
            default: Some("user"),
        },
    ];
    const CHANGE_PASSWORD: [FieldSpec; 2] = [
        FieldSpec {
            name: "current_password",
            kind: FieldKind::Str,
            default: None,
        },
        FieldSpec {
            name: "new_password",
            kind: FieldKind::Str,
            default: None,
        },
    ];
    const NOTIFICATION_REPLY: [FieldSpec; 2] = [
        FieldSpec {
            name: "notification_id",
            kind: FieldKind::StrLen { min: 1, max: 300 },
            default: None,
        },
        FieldSpec {
            name: "text",
            kind: FieldKind::StrLen { min: 1, max: 4000 },
            default: None,
        },
    ];
    match model {
        Model::Login => &LOGIN,
        Model::AddUser => &ADD_USER,
        Model::ChangePassword => &CHANGE_PASSWORD,
        Model::NotificationReply => &NOTIFICATION_REPLY,
    }
}

fn validate_fields(body: Map<String, Value>, model: Model) -> Result<Map<String, Value>, Response> {
    let input = Value::Object(body.clone());
    let mut errors = Vec::new();
    let mut out = Map::new();
    for spec in model_fields(model) {
        match body.get(spec.name) {
            Some(value) => match spec.kind {
                FieldKind::Str => {
                    if let Some(text) = value.as_str() {
                        out.insert(spec.name.to_string(), Value::String(text.to_string()));
                    } else {
                        errors.push(string_type_entry(spec.name, value.clone()));
                    }
                }
                FieldKind::StrLen { min, max } => {
                    if let Some(text) = value.as_str() {
                        let length = text.chars().count();
                        if length < min {
                            errors.push(string_too_short_entry(spec.name, value.clone(), min));
                        } else if length > max {
                            errors.push(string_too_long_entry(spec.name, value.clone(), max));
                        } else {
                            out.insert(spec.name.to_string(), Value::String(text.to_string()));
                        }
                    } else {
                        errors.push(string_type_entry(spec.name, value.clone()));
                    }
                }
                FieldKind::Role => {
                    if let Some("admin" | "user") = value.as_str() {
                        out.insert(spec.name.to_string(), value.clone());
                    } else {
                        errors.push(role_entry(value.clone()));
                    }
                }
            },
            None => match spec.default {
                Some(default) => {
                    out.insert(spec.name.to_string(), Value::String(default.to_string()));
                }
                None => errors.push(missing_field_entry(spec.name, input.clone())),
            },
        }
    }
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(detail_response(errors))
    }
}

async fn parse_model_body(req: Request, model: Model) -> Result<Map<String, Value>, Response> {
    let headers = req.headers().clone();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes: Bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    if bytes.is_empty() {
        return Err(missing_body_response());
    }
    if !is_json_content_type(content_type.as_deref()) {
        return Err(model_attributes_response(Value::String(
            String::from_utf8_lossy(&bytes).into_owned(),
        )));
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => {
            let raw = String::from_utf8_lossy(&bytes);
            return Err(json_invalid_response(&raw, &err));
        }
    };
    if value.is_null() {
        return Err(missing_body_response());
    }
    let Value::Object(object) = value else {
        return Err(model_attributes_response(value));
    };
    validate_fields(object, model)
}

/// v1 `NotificationReplyRequest`: pydantic's `notification_id` and `text` fields.
pub(crate) async fn parse_notification_reply_body(
    req: Request,
) -> Result<(String, String), Response> {
    let body = parse_model_body(req, Model::NotificationReply).await?;
    Ok((
        field_str(&body, "notification_id").to_string(),
        field_str(&body, "text").to_string(),
    ))
}

/// FastAPI body parameter typed `dict[str, Any]`: the same reading as a model body, but a
/// non-object answers pydantic's `dict_type` (checked against v1's FastAPI).
pub(crate) async fn parse_dict_body(req: Request) -> Result<Map<String, Value>, Response> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes: Bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    let dict_type = |input: Value| {
        detail_response(vec![detail_entry(
            "dict_type",
            loc_body(None),
            "Input should be a valid dictionary",
            input,
            None,
        )])
    };
    if bytes.is_empty() {
        return Err(missing_body_response());
    }
    if !is_json_content_type(content_type.as_deref()) {
        return Err(dict_type(Value::String(
            String::from_utf8_lossy(&bytes).into_owned(),
        )));
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => {
            let raw = String::from_utf8_lossy(&bytes);
            return Err(json_invalid_response(&raw, &err));
        }
    };
    match value {
        Value::Null => Err(missing_body_response()),
        Value::Object(object) => Ok(object),
        other => Err(dict_type(other)),
    }
}

fn field_str<'a>(body: &'a Map<String, Value>, name: &str) -> &'a str {
    body.get(name).and_then(Value::as_str).unwrap_or("")
}

fn user_view(user: &AuthUser) -> Value {
    let mut map = Map::new();
    map.insert("username".to_string(), Value::String(user.username.clone()));
    map.insert(
        "display_name".to_string(),
        Value::String(user.display_name.clone()),
    );
    map.insert("bio".to_string(), Value::String(user.bio.clone()));
    map.insert("role".to_string(), Value::String(user.role.clone()));
    map.insert(
        "created_at".to_string(),
        Value::String(user.created_at.clone().unwrap_or_default()),
    );
    Value::Object(map)
}

pub(crate) async fn list_users(State(a): State<Shared>) -> Response {
    let config = match load_auth_blocking(a.root.clone()).await {
        Ok(config) => config,
        Err(resp) => return resp,
    };
    let mut result = Vec::new();
    if let Some(owner) = config.owner.as_ref() {
        result.push(user_view(owner));
    }
    for user in &config.users {
        result.push(user_view(user));
    }
    (StatusCode::OK, Json(Value::Array(result))).into_response()
}

enum LoginLockOutcome {
    Success(String, i64),
    Changed,
}

pub(crate) async fn login(State(a): State<Shared>, req: Request) -> Response {
    let is_https = is_forwarded_https(&req);
    let body = match parse_model_body(req, Model::Login).await {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let username = field_str(&body, "username").to_string();
    let password = field_str(&body, "password").to_string();

    let initial = match load_auth_blocking(a.root.clone()).await {
        Ok(config) => config,
        Err(resp) => return resp,
    };
    if initial.auth_mode == "local_trust" {
        return json_error(StatusCode::BAD_REQUEST, "Authentication is not enabled");
    }
    if password.chars().count() > 128 {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }
    let Some(user) = crate::auth::find_user(&initial, &username).cloned() else {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    };
    let Some(hash) = user.password_hash.clone().filter(|h| !h.is_empty()) else {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    };

    let root_for_verify = a.root.clone();
    let verify_password_value = password.clone();
    let hash_for_verify = hash.clone();
    let verified = match block(move || {
        let ok = verify_password(&verify_password_value, &hash_for_verify);
        if ok {
            run_test_hook(&root_for_verify);
        }
        ok
    })
    .await
    {
        Ok(ok) => ok,
        Err(resp) => return resp,
    };
    if !verified {
        return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
    }

    let root = a.root.clone();
    let username_lock = username.clone();
    let expected_hash = user.password_hash.clone();
    let outcome = match block(move || -> Result<LoginLockOutcome, String> {
        let _guard = auth_write_lock();
        let mut config = crate::auth::load_auth(&root)?;
        let current_name = match crate::auth::find_user(&config, &username_lock) {
            Some(current) if current.password_hash == expected_hash => current.username.clone(),
            _ => return Ok(LoginLockOutcome::Changed),
        };
        let token = create_session(&mut config, &current_name)?;
        save_auth_locked(&root, &config)?;
        let max_age = get_session_cookie_max_age(&root)?;
        Ok(LoginLockOutcome::Success(token, max_age))
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };

    let (token, max_age) = match outcome {
        LoginLockOutcome::Success(token, max_age) => (token, max_age),
        LoginLockOutcome::Changed => {
            return json_error(StatusCode::UNAUTHORIZED, "Invalid credentials");
        }
    };
    response_with_cookie(
        StatusCode::OK,
        json!({
            "username": user.username,
            "display_name": user.display_name,
            "role": user.role,
        }),
        Some(session_cookie_header(&token, max_age, is_https)),
    )
}

pub(crate) async fn logout(State(a): State<Shared>, req: Request) -> Response {
    let headers = req.headers().clone();
    let token = cookie_value(&headers, "session_token").unwrap_or_default();
    if !token.is_empty() {
        let root = a.root.clone();
        match block(move || revoke_session(&root, &token)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return internal_error(),
            Err(resp) => return resp,
        }
    }
    response_with_cookie(
        StatusCode::OK,
        json!({"status": "ok"}),
        Some(delete_cookie_header()),
    )
}

struct UserFields {
    username: String,
    display_name: String,
    password: String,
    bio: String,
    role: String,
}

enum AddLockOutcome {
    Duplicate,
    Added(AuthUser),
}

pub(crate) async fn add_user(State(a): State<Shared>, req: Request) -> Response {
    let caller = req.extensions().get::<RequestUser>().cloned();
    let body = match parse_model_body(req, Model::AddUser).await {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let fields = UserFields {
        username: field_str(&body, "username").to_string(),
        display_name: field_str(&body, "display_name").to_string(),
        password: field_str(&body, "password").to_string(),
        bio: field_str(&body, "bio").to_string(),
        role: field_str(&body, "role").to_string(),
    };

    let Some(caller) = caller else {
        return json_error(StatusCode::FORBIDDEN, "Only the owner can add users");
    };
    if caller.role != "owner" {
        return json_error(StatusCode::FORBIDDEN, "Only the owner can add users");
    }
    if !valid_username(&fields.username) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Invalid username format. Use alphanumeric and underscore, 2-31 chars, starting with a letter.",
        );
    }
    let password_len = fields.password.chars().count();
    if password_len < 4 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 4 characters",
        );
    }
    if password_len > 128 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Password must be at most 128 characters",
        );
    }

    let duplicate_username = fields.username.clone();
    let duplicate_root = a.root.clone();
    let exists = match block(move || -> Result<bool, String> {
        let config = crate::auth::load_auth(&duplicate_root)?;
        Ok(crate::auth::find_user(&config, &duplicate_username).is_some())
    })
    .await
    {
        Ok(Ok(exists)) => exists,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };
    if exists {
        return json_error(
            StatusCode::CONFLICT,
            &format!("User '{}' already exists", fields.username),
        );
    }

    let anima_root = a.root.clone();
    let anima_username = fields.username.clone();
    let anima_conflict = match block(move || anima_name_exists(&anima_root, &anima_username)).await
    {
        Ok(conflict) => conflict,
        Err(resp) => return resp,
    };
    if anima_conflict {
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!(
                "Username '{}' conflicts with an anima name",
                fields.username
            ),
        );
    }

    let display_name = if fields.display_name.is_empty() {
        fields.username.clone()
    } else {
        fields.display_name.clone()
    };
    let hash_root = a.root.clone();
    let password_for_hash = fields.password.clone();
    let password_hash = match block(move || -> Result<String, String> {
        let hash = hash_password(&password_for_hash)?;
        run_test_hook(&hash_root);
        Ok(hash)
    })
    .await
    {
        Ok(Ok(hash)) => hash,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };
    let created_at = now_local_string();

    let root = a.root.clone();
    let username = fields.username.clone();
    let bio = fields.bio.clone();
    let role = fields.role.clone();
    let display_name_for_lock = display_name.clone();
    let new_user = AuthUser {
        username: username.clone(),
        display_name: display_name_for_lock,
        bio: bio.clone(),
        password_hash: Some(password_hash),
        role: role.clone(),
        created_at: Some(created_at),
    };
    let new_user_for_lock = new_user.clone();
    let outcome = match block(move || -> Result<AddLockOutcome, String> {
        let _guard = auth_write_lock();
        let mut config = crate::auth::load_auth(&root)?;
        if crate::auth::find_user(&config, &username).is_some() {
            return Ok(AddLockOutcome::Duplicate);
        }
        config.users.push(new_user_for_lock.clone());
        if config.auth_mode == "password" {
            config.auth_mode = "multi_user".to_string();
        }
        save_auth_locked(&root, &config)?;
        Ok(AddLockOutcome::Added(new_user_for_lock))
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };

    let added = match outcome {
        AddLockOutcome::Duplicate => {
            return json_error(
                StatusCode::CONFLICT,
                &format!("User '{}' already exists", fields.username),
            );
        }
        AddLockOutcome::Added(user) => user,
    };
    if let Err(_err) = create_profile_index(&a.root, &fields.username, &display_name, &fields.bio) {
        return internal_error();
    }
    response_with_cookie(
        StatusCode::OK,
        json!({
            "status": "ok",
            "username": added.username,
            "display_name": added.display_name,
            "role": added.role,
        }),
        None,
    )
}

enum DeleteLockOutcome {
    NotFound,
    CannotDeleteOwner,
    Deleted,
}

pub(crate) async fn delete_user(
    State(a): State<Shared>,
    Path(username): Path<String>,
    req: Request,
) -> Response {
    let caller = req.extensions().get::<RequestUser>().cloned();
    let Some(caller) = caller else {
        return json_error(StatusCode::FORBIDDEN, "Only the owner can delete users");
    };
    if caller.role != "owner" {
        return json_error(StatusCode::FORBIDDEN, "Only the owner can delete users");
    }
    if caller.username == username {
        return json_error(StatusCode::BAD_REQUEST, "Cannot delete yourself");
    }

    let target = username.clone();
    let root = a.root.clone();
    let outcome = match block(move || -> Result<DeleteLockOutcome, String> {
        let _guard = auth_write_lock();
        let mut config = crate::auth::load_auth(&root)?;
        if crate::auth::find_user(&config, &target).is_none() {
            return Ok(DeleteLockOutcome::NotFound);
        }
        if config
            .owner
            .as_ref()
            .is_some_and(|owner| owner.username == target)
        {
            return Ok(DeleteLockOutcome::CannotDeleteOwner);
        }
        config.users.retain(|user| user.username != target);
        config
            .sessions
            .retain(|_, session| session.username != target);
        save_auth_locked(&root, &config)?;
        Ok(DeleteLockOutcome::Deleted)
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };
    match outcome {
        DeleteLockOutcome::NotFound => json_error(
            StatusCode::NOT_FOUND,
            &format!("User '{username}' not found"),
        ),
        DeleteLockOutcome::CannotDeleteOwner => {
            json_error(StatusCode::BAD_REQUEST, "Cannot delete the owner account")
        }
        DeleteLockOutcome::Deleted => response_with_cookie(
            StatusCode::OK,
            json!({"status": "ok", "deleted": username}),
            None,
        ),
    }
}

enum ChangePasswordLockOutcome {
    UserNotFound,
    HashChanged,
    Ok {
        token: Option<String>,
        max_age: Option<i64>,
    },
}

pub(crate) async fn change_password(State(a): State<Shared>, req: Request) -> Response {
    let caller_extension = req.extensions().get::<RequestUser>().cloned();
    let is_https = is_forwarded_https(&req);
    let body = match parse_model_body(req, Model::ChangePassword).await {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let current_password = field_str(&body, "current_password").to_string();
    let new_password = field_str(&body, "new_password").to_string();

    let initial = match load_auth_blocking(a.root.clone()).await {
        Ok(config) => config,
        Err(resp) => return resp,
    };
    let (caller_username, caller_hash, via_local_trust) = if let Some(caller) = caller_extension {
        let hash = crate::auth::find_user(&initial, &caller.username)
            .and_then(|user| user.password_hash.clone());
        (caller.username, hash, false)
    } else if initial.auth_mode == "local_trust" {
        let Some(owner) = initial.owner.as_ref() else {
            return json_error(StatusCode::UNAUTHORIZED, "Not authenticated");
        };
        (owner.username.clone(), owner.password_hash.clone(), true)
    } else {
        return json_error(StatusCode::UNAUTHORIZED, "Not authenticated");
    };

    if caller_hash.as_deref().is_some_and(|hash| !hash.is_empty()) && !via_local_trust {
        let hash = caller_hash.clone().unwrap_or_default();
        let password_for_verify = current_password;
        let verified = match block(move || verify_password(&password_for_verify, &hash)).await {
            Ok(verified) => verified,
            Err(resp) => return resp,
        };
        if !verified {
            return json_error(StatusCode::UNAUTHORIZED, "Current password is incorrect");
        }
    }

    let new_password_len = new_password.chars().count();
    if new_password_len < 4 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "New password must be at least 4 characters",
        );
    }
    if new_password_len > 128 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "New password must be at most 128 characters",
        );
    }

    let hash_root = a.root.clone();
    let new_password_for_hash = new_password;
    let new_hash = match block(move || -> Result<String, String> {
        let hash = hash_password(&new_password_for_hash)?;
        run_test_hook(&hash_root);
        Ok(hash)
    })
    .await
    {
        Ok(Ok(hash)) => hash,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };

    let root = a.root.clone();
    let verified_hash = caller_hash;
    let caller_for_lock = caller_username.clone();
    let new_hash_for_lock = new_hash;
    let outcome = match block(move || -> Result<ChangePasswordLockOutcome, String> {
        let _guard = auth_write_lock();
        let mut config = crate::auth::load_auth(&root)?;
        let owner_match = config
            .owner
            .as_ref()
            .is_some_and(|owner| owner.username == caller_for_lock);
        let user_exists = owner_match
            || config
                .users
                .iter()
                .any(|user| user.username == caller_for_lock);
        if !user_exists {
            return Ok(ChangePasswordLockOutcome::UserNotFound);
        }
        let stored_hash = if owner_match {
            config
                .owner
                .as_ref()
                .and_then(|owner| owner.password_hash.clone())
        } else {
            config
                .users
                .iter()
                .find(|user| user.username == caller_for_lock)
                .and_then(|user| user.password_hash.clone())
        };
        if stored_hash != verified_hash {
            return Ok(ChangePasswordLockOutcome::HashChanged);
        }
        if owner_match {
            if let Some(owner) = config.owner.as_mut() {
                owner.password_hash = Some(new_hash_for_lock);
            }
        } else if let Some(user) = config
            .users
            .iter_mut()
            .find(|user| user.username == caller_for_lock)
        {
            user.password_hash = Some(new_hash_for_lock);
        }
        config
            .sessions
            .retain(|_, session| session.username != caller_for_lock);
        let mut token = None;
        if config.auth_mode == "local_trust" {
            config.auth_mode = "password".to_string();
            token = Some(create_session(&mut config, &caller_for_lock)?);
        }
        save_auth_locked(&root, &config)?;
        let max_age = match token {
            Some(_) => Some(get_session_cookie_max_age(&root)?),
            None => None,
        };
        Ok(ChangePasswordLockOutcome::Ok { token, max_age })
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => return internal_error(),
        Err(resp) => return resp,
    };

    match outcome {
        ChangePasswordLockOutcome::UserNotFound => {
            json_error(StatusCode::NOT_FOUND, "User not found")
        }
        ChangePasswordLockOutcome::HashChanged => {
            json_error(StatusCode::UNAUTHORIZED, "Current password is incorrect")
        }
        ChangePasswordLockOutcome::Ok { token, max_age } => {
            let cookie =
                token.map(|token| session_cookie_header(&token, max_age.unwrap_or(0), is_https));
            response_with_cookie(StatusCode::OK, json!({"status": "ok"}), cookie)
        }
    }
}

#[cfg(test)]
pub(crate) type TestHook = Box<dyn FnOnce(&FsPath) + Send>;

#[cfg(test)]
static TEST_HOOK: Mutex<Option<TestHook>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_hook(hook: impl FnOnce(&FsPath) + Send + 'static) {
    *TEST_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
}

fn run_test_hook(root: &FsPath) {
    #[cfg(test)]
    {
        let hook = TEST_HOOK.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(hook) = hook {
            hook(root);
        }
    }
    #[cfg(not(test))]
    {
        let _ = root;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use indexmap::IndexMap;

    const V1_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$rjoeD/kV0f/jECHE731uSg$3d9KPBGpuXgX5JLPb8tTy1eieUUlbIfgb+GszWz5oUE";

    #[test]
    fn hash_and_verify_v1_fixture_and_parameters_from_rust_hashes() {
        assert!(verify_password("member-password", V1_HASH));
        assert!(!verify_password("wrong-password", V1_HASH));
        assert!(!verify_password("member-password", "not-a-phc-hash"));

        let rust_hash = hash_password("rust-password").unwrap();
        assert!(verify_password("rust-password", &rust_hash));
        assert!(!verify_password("other-password", &rust_hash));
        let parsed = PasswordHash::new(&rust_hash).unwrap();
        assert_eq!(parsed.algorithm.as_str(), "argon2id");
        assert_eq!(parsed.version, Some(19));
        assert_eq!(parsed.params.get("m").unwrap().decimal().unwrap(), 65_536);
        assert_eq!(parsed.params.get("t").unwrap().decimal().unwrap(), 3);
        assert_eq!(parsed.params.get("p").unwrap().decimal().unwrap(), 4);
        assert_eq!(parsed.salt.unwrap().len(), 22);
        assert_eq!(rust_hash.split('$').nth(4).unwrap().len(), 22);
        assert_eq!(rust_hash.split('$').nth(5).unwrap().len(), 43);
        assert_eq!(parsed.hash.unwrap().as_bytes().len(), 32);
    }

    #[test]
    fn save_auth_writes_pydantic_json_mode_0600_without_trailing_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut sessions = IndexMap::new();
        sessions.insert(
            "token-one".to_string(),
            Session {
                username: "member".to_string(),
                created_at: Some("2026-12-20T12:00:00.123456".to_string()),
            },
        );
        sessions.insert(
            "token-two".to_string(),
            Session {
                username: "owner".to_string(),
                created_at: Some("2026-12-20T12:00:00Z".to_string()),
            },
        );
        let config = AuthConfig {
            auth_mode: "multi_user".to_string(),
            trust_localhost: true,
            owner: Some(AuthUser {
                username: "owner".to_string(),
                display_name: "Owner User".to_string(),
                bio: "owner bio".to_string(),
                password_hash: None,
                role: "owner".to_string(),
                created_at: Some("2026-12-01T00:00:00+09:00".to_string()),
            }),
            users: vec![AuthUser {
                username: "member".to_string(),
                display_name: "メンバー".to_string(),
                bio: "member bio".to_string(),
                password_hash: Some(V1_HASH.to_string()),
                role: "user".to_string(),
                created_at: Some("2026-12-01T00:00:00+09:00".to_string()),
            }],
            token_version: 1,
            sessions,
            secret_key: "secret".to_string(),
        };
        // An existing permissive file ends up 0600 after the atomic rename.
        let auth_path = root.join("auth.json");
        fs::write(&auth_path, "{}").unwrap();
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o644)).unwrap();
        save_auth(root, &config).unwrap();
        let text = fs::read_to_string(&auth_path).unwrap();
        assert_eq!(text, serde_json::to_string_pretty(&config).unwrap());
        assert!(!text.ends_with('\n'));
        assert!(text.contains("\"display_name\": \"メンバー\""));
        assert!(text.find("\"token-one\"").unwrap() < text.find("\"token-two\"").unwrap());
        let mode = auth_path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let entries: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        // A stricter existing mode is not loosened to 0600.
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o400)).unwrap();
        save_auth(root, &config).unwrap();
        let mode = auth_path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o400);
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn session_eviction_keeps_at_most_ten_and_removes_oldest() {
        let _clock = install_test_clock(
            NaiveDateTime::parse_from_str("2026-12-20T12:00:00.123456", "%Y-%m-%dT%H:%M:%S%.f")
                .unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap(),
        );
        let mut config = AuthConfig {
            auth_mode: "password".to_string(),
            ..AuthConfig::default()
        };
        for day in 1..=10 {
            config.sessions.insert(
                format!("alice-token-{day}"),
                Session {
                    username: "alice".to_string(),
                    created_at: Some(format!("2026-01-{day:02}T00:00:00")),
                },
            );
        }
        config.sessions.insert(
            "bob-token".to_string(),
            Session {
                username: "bob".to_string(),
                created_at: Some("2025-01-01T00:00:00Z".to_string()),
            },
        );
        let token = create_session(&mut config, "alice").unwrap();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(config.secret_key.len(), 43);
        assert_eq!(
            config
                .sessions
                .values()
                .filter(|s| s.username == "alice")
                .count(),
            10
        );
        assert!(!config.sessions.contains_key("alice-token-1"));
        assert!(config.sessions.contains_key("alice-token-2"));
        assert!(config.sessions.contains_key(&token));
        assert!(config.sessions.contains_key("bob-token"));
        assert_eq!(
            config.sessions.get(&token).unwrap().created_at.as_deref(),
            Some("2026-12-20T12:00:00.123456")
        );
    }

    #[test]
    fn validate_session_expired_removes_it_from_auth_json_like_v1() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config_text = serde_json::to_string_pretty(&AuthConfig {
            auth_mode: "password".to_string(),
            trust_localhost: false,
            owner: None,
            users: vec![],
            token_version: 1,
            sessions: {
                let mut sessions = IndexMap::new();
                sessions.insert(
                    "expired-token".to_string(),
                    Session {
                        username: "member".to_string(),
                        created_at: Some("2026-01-01T00:00:00Z".to_string()),
                    },
                );
                sessions.insert(
                    "fresh-token".to_string(),
                    Session {
                        username: "member".to_string(),
                        created_at: Some("2026-12-19T00:00:00Z".to_string()),
                    },
                );
                sessions
            },
            secret_key: String::new(),
        })
        .unwrap();
        fs::write(root.join("auth.json"), config_text).unwrap();
        let config = crate::auth::load_auth(root).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let fresh =
            validate_session_and_revoke(root, &config, "fresh-token", Some(90), now).unwrap();
        assert!(fresh.is_some());
        let expired =
            validate_session_and_revoke(root, &config, "expired-token", Some(90), now).unwrap();
        assert!(expired.is_none());
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
        assert!(saved["sessions"].get("expired-token").is_none());
        assert!(saved["sessions"].get("fresh-token").is_some());
        let absent =
            validate_session_and_revoke(root, &config, "missing-token", Some(90), now).unwrap();
        assert!(absent.is_none());
    }

    #[tokio::test]
    async fn write_lock_serializes_login_with_password_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        let state = tmp.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let old_hash = hash_password("old-password").unwrap();
        let new_hash = hash_password("new-password").unwrap();
        let config = AuthConfig {
            auth_mode: "password".to_string(),
            trust_localhost: false,
            owner: None,
            users: vec![AuthUser {
                username: "member".to_string(),
                display_name: "Member".to_string(),
                bio: String::new(),
                password_hash: Some(old_hash.clone()),
                role: "user".to_string(),
                created_at: Some("2026-12-01T00:00:00Z".to_string()),
            }],
            token_version: 1,
            sessions: IndexMap::new(),
            secret_key: String::new(),
        };
        save_auth(&root, &config).unwrap();
        let app: Shared = std::sync::Arc::new(crate::App {
            setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                &(root.clone()),
            )),
            root: root.clone(),
            state,
            people: std::collections::BTreeMap::new(),
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            auto: Vec::new(),
            internal_auth: std::sync::Arc::new(
                crate::rt::internal_auth::InternalAuth::from_secret([0; 32]),
            ),
            read_only: false,
            cli: None,
            now: chrono::Utc::now,
            static_config: crate::web::StaticConfig::default(),
            startup: Default::default(),
            c1b: Default::default(),
            media_proxy: Default::default(),
            system: Default::default(),
            chat: Default::default(),
            events: Default::default(),
            voice: Default::default(),
        });
        let _clock = install_test_clock(
            NaiveDateTime::parse_from_str("2026-12-20T12:00:00.123456", "%Y-%m-%dT%H:%M:%S%.f")
                .unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap(),
        );
        let (verified_tx, verified_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        set_test_hook(move |_root| {
            let _ = verified_tx.send(());
            let _ = release_rx.recv();
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/auth/login")
            .header(header::HOST, "127.0.0.1:18500")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"username":"member","password":"old-password"}"#,
            ))
            .unwrap();
        let mut login_task = tokio::spawn(login(State(app), req));
        verified_rx.await.unwrap();

        // Login has verified the old password. Another thread holds the write lock while
        // changing the stored hash (as change_password does under the same lock); release the
        // login's hook and observe that login waits for the lock.
        let writer_root = root.clone();
        let writer_hash = new_hash.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_lock_tx, release_lock_rx) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _guard = auth_write_lock();
            let mut changed = crate::auth::load_auth(&writer_root).unwrap();
            changed.users[0].password_hash = Some(writer_hash);
            save_auth_locked(&writer_root, &changed).unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_lock_rx.recv();
        });
        locked_rx.recv().unwrap();
        release_tx.send(()).unwrap();
        match tokio::time::timeout(std::time::Duration::from_millis(100), &mut login_task).await {
            Ok(Ok(resp)) => {
                panic!(
                    "login completed while write lock held with {}",
                    resp.status()
                )
            }
            Ok(Err(err)) => panic!("login task failed while write lock held: {err}"),
            Err(_) => {}
        }
        release_lock_tx.send(()).unwrap();
        writer.join().unwrap();

        let resp = login_task.await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let saved = crate::auth::load_auth(&root).unwrap();
        assert_eq!(
            saved.users[0].password_hash.as_deref(),
            Some(new_hash.as_str())
        );
        assert_ne!(
            saved.users[0].password_hash.as_deref(),
            Some(old_hash.as_str())
        );
        assert!(saved.sessions.is_empty());
    }
}
