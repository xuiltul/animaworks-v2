//! Port of v1 `server/routes/vault_routes.py` helpers and the
//! `GET /api/vault/overview` route.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, Path as AxumPath, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

use crate::Shared;
use crate::auth::{self, AuthConfig, AuthUser, RequestUser};
use crate::rt::config::{
    choose_vault_key, existing_vault_value, plaintext_credential_leaves, update_config_at,
};
use crate::rt::vault::{SHARED_VAULT_SECTION, VaultManager, base_vault_key};
use crate::rt::vault_ops::{
    OnePasswordClient, STATUS_CHANGED, STATUS_NEW, VaultWriteError, apply_sync, check,
    delete_value, entries_overview, last_check_summary, load_sources, plan_sync, rollback,
    set_value,
};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/vault/overview", get(overview))
        .route("/api/vault/check", post(vault_check))
        .route("/api/vault/sync/plan", post(vault_sync_plan))
        .route("/api/vault/sync/apply", post(vault_sync_apply))
        .route("/api/vault/shared/{key}", put(vault_set_shared))
        .route("/api/vault/shared/{key}/delete", post(vault_delete_shared))
        .route(
            "/api/vault/shared/{key}/rollback",
            post(vault_rollback_shared),
        )
        .route(
            "/api/vault/hub-members/{member_id}/reissue-token",
            post(vault_reissue_hub_token),
        )
        .route("/api/vault/migrate-config", post(vault_migrate_config))
}

fn json_no_store(payload: Value, status: u16) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(payload)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn error_response(message: &str, status: u16) -> Response {
    json_no_store(json!({"error": message}), status)
}

fn normalize_locale(locale: &str) -> String {
    let lower = locale.trim().replace('_', "-").to_ascii_lowercase();
    lower.split('-').next().unwrap_or("").to_string()
}

fn message(key: &str, locale: &str) -> &'static str {
    let (ja, en, ko) = match key {
        "vault.read_forbidden" => (
            "秘密の概要を表示する権限がありません",
            "You are not allowed to view the vault overview",
            "비밀 개요를 볼 권한이 없습니다",
        ),
        "vault.write_forbidden" => (
            "秘密を書き換えるには、ログインした owner セッションとパスワードの再入力が必要です",
            "Sign in as the owner and re-enter the password to change vault values",
            "비밀 값을 변경하려면 owner 세션으로 로그인하고 암호를 다시 입력해야 합니다",
        ),
        "vault.write_setup" => (
            "セットアップが完了するまで秘密を書き換えることはできません",
            "Vault values cannot be changed until setup is complete",
            "설정이 완료될 때까지 비밀 값을 변경할 수 없습니다",
        ),
        "vault.invalid_request" => (
            "リクエストの形式または値が正しくありません",
            "The request format or values are invalid",
            "요청 형식 또는 값이 올바르지 않습니다",
        ),
        "vault.op_forbidden" => (
            "1Password の読み取りには local_trust またはログインした owner セッションが必要です",
            "Reading 1Password requires local_trust or a signed-in owner session",
            "1Password를 읽으려면 local_trust 또는 로그인한 owner 세션이 필요합니다",
        ),
        "vault.op_not_found" => (
            "1Password CLI が見つかりません: {command}",
            "1Password CLI not found: {command}",
            "1Password CLI를 찾을 수 없습니다: {command}",
        ),
        "vault.managed_store" => (
            "{name} は 1Password 管理です。1Password で変更してから `animaworks vault sync` を実行してください",
            "{name} is managed by 1Password. Change it in 1Password, then run `animaworks vault sync`",
            "{name}는 1Password에서 관리됩니다. 1Password에서 변경한 뒤 `animaworks vault sync`를 실행하세요",
        ),
        "vault.managed_delete" => (
            "{name} は 1Password 管理です。1Password 側で削除してから `animaworks vault sync` を実行してください",
            "{name} is managed by 1Password. Delete it in 1Password, then run `animaworks vault sync`",
            "{name}는 1Password에서 관리됩니다. 1Password에서 삭제한 뒤 `animaworks vault sync`를 실행하세요",
        ),
        "vault.managed_config" => (
            "{name} は 1Password 管理です。1Password で変更してから `animaworks vault sync` を実行してください",
            "{name} is managed by 1Password. Change it in 1Password, then run `animaworks vault sync`",
            "{name}는 1Password에서 관리됩니다. 1Password에서 변경한 뒤 `animaworks vault sync`를 실행하세요",
        ),
        "vault.rollback_missing" => (
            "ロールバックできる previous がありません: {name}",
            "No previous value is available to roll back: {name}",
            "롤백할 previous 값이 없습니다: {name}",
        ),
        "vault.op_error" => (
            "1Password の読み取りに失敗しました",
            "Failed to read from 1Password",
            "1Password 읽기에 실패했습니다",
        ),
        "vault.migrate_server_running" => (
            "サーバーを停止するか、設定画面の秘密タブから移してください",
            "Stop the server or migrate credentials from the Secrets tab in Settings",
            "서버를 중지하거나 설정의 비밀 탭에서 이전하세요",
        ),
        _ => ("", "", ""),
    };
    let normalized = normalize_locale(locale);
    match normalized.as_str() {
        "ja" => ja,
        "en" => en,
        "ko" => ko,
        "zh" => en,
        _ => ja,
    }
}

fn locale_for(root: &Path) -> String {
    let path = root.join("config.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return "ja".to_string();
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&text) else {
        return "ja".to_string();
    };
    object
        .get("locale")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "ja".to_string())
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

/// v1 `_session_user`: the authenticated user only for session or a verified
/// localhost session cookie.
fn session_user(
    root: &Path,
    auth_config: &AuthConfig,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
) -> Option<AuthUser> {
    let request_user = request_user?;
    if request_user.auth_via == "session" {
        return auth::find_user(auth_config, &request_user.username).cloned();
    }
    if request_user.auth_via != "localhost" {
        return None;
    }
    let token = cookie_value(headers, "session_token")?;
    if token.is_empty() {
        return None;
    }
    let ttl = auth::session_ttl_days(root).ok()?;
    let session = auth::validate_session(auth_config, &token, ttl, crate::auth_write::now_utc())
        .ok()
        .flatten()?;
    auth::find_user(auth_config, &session.username).cloned()
}

fn read_authorized(auth_config: &AuthConfig, request_user: Option<&RequestUser>) -> bool {
    if auth_config.auth_mode == "local_trust" {
        return true;
    }
    let Some(user) = request_user else {
        return false;
    };
    matches!(user.role.as_str(), "owner" | "admin")
        && matches!(user.auth_via.as_str(), "session" | "localhost")
}

fn op_read_authorized(
    root: &Path,
    auth_config: &AuthConfig,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
) -> bool {
    if auth_config.auth_mode == "local_trust" {
        return true;
    }
    session_user(root, auth_config, request_user, headers).is_some_and(|user| user.role == "owner")
}

fn require_reader(
    root: &Path,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
    locale: &str,
    onepassword: bool,
) -> Result<AuthConfig, Response> {
    let auth_config = auth::load_auth(root)
        .map_err(|_| error_response(message("vault.read_forbidden", locale), 403))?;
    let authorized = if onepassword {
        op_read_authorized(root, &auth_config, request_user, headers)
    } else {
        read_authorized(&auth_config, request_user)
    };
    if authorized {
        Ok(auth_config)
    } else {
        let key = if onepassword {
            "vault.op_forbidden"
        } else {
            "vault.read_forbidden"
        };
        Err(error_response(message(key, locale), 403))
    }
}

fn require_vault_writer(
    root: &Path,
    auth_config: &AuthConfig,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
    password: Option<&str>,
    locale: &str,
) -> Result<String, Response> {
    if !auth::setup_complete_at_startup(root) {
        return Err(error_response(message("vault.write_setup", locale), 403));
    }
    if auth_config.auth_mode == "local_trust" {
        return Ok("local_trust".to_string());
    }
    let Some(user) = session_user(root, auth_config, request_user, headers) else {
        return Err(error_response(
            message("vault.write_forbidden", locale),
            403,
        ));
    };
    if user.role != "owner" {
        return Err(error_response(
            message("vault.write_forbidden", locale),
            403,
        ));
    }
    let (Some(password), Some(hash)) = (password, user.password_hash.as_deref()) else {
        return Err(error_response(
            message("vault.write_forbidden", locale),
            403,
        ));
    };
    if !crate::auth_write::verify_password(password, hash) {
        return Err(error_response(
            message("vault.write_forbidden", locale),
            403,
        ));
    }
    Ok(format!("gui:{}", user.username))
}

fn writer_capability(
    root: &Path,
    auth_config: &AuthConfig,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
    locale: &str,
) -> Value {
    if !auth::setup_complete_at_startup(root) {
        return json!({
            "allowed": false,
            "requires_password": auth_config.auth_mode != "local_trust",
            "reason": message("vault.write_setup", locale),
        });
    }
    if auth_config.auth_mode == "local_trust" {
        return json!({
            "allowed": true,
            "requires_password": false,
            "reason": null,
        });
    }
    let user = session_user(root, auth_config, request_user, headers);
    let allowed = user.as_ref().is_some_and(|user| user.role == "owner");
    json!({
        "allowed": allowed,
        "requires_password": true,
        "reason": if allowed { Value::Null } else { Value::String(message("vault.write_forbidden", locale).to_string()) },
    })
}

fn plaintext_config(root: &Path) -> Result<Vec<Value>, String> {
    let path = root.join("config.json");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let raw: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if !raw.is_object() {
        return Ok(Vec::new());
    }
    let leaves = plaintext_credential_leaves(&raw);
    if leaves.is_empty() {
        return Ok(Vec::new());
    }

    let vault = VaultManager::new(root);
    if !vault.has_key() {
        return Ok(leaves
            .into_iter()
            .map(|(path, name, leaf, _value)| {
                json!({"path": path.join("."), "vault_key": base_vault_key(&name, &leaf)})
            })
            .collect());
    }

    let loaded = vault.load_vault();
    let shared = match loaded.get("shared").cloned() {
        Some(Value::Object(map)) => map,
        Some(_) => return Err("vault.json shared section must be an object".to_string()),
        None => Map::new(),
    };
    let mut pending: IndexMap<String, String> = IndexMap::new();
    let mut items = Vec::with_capacity(leaves.len());
    for (path, name, leaf, value) in leaves {
        let vault_key = choose_vault_key(&name, &leaf, &value, &shared, &pending, &vault);
        let current = existing_vault_value(&vault_key, &shared, &pending, &vault);
        if current.as_deref() != Some(value.as_str()) {
            if let Some(existing) = pending.get(&vault_key)
                && existing != &value
            {
                return Err(format!("Conflicting updates for vault key: {vault_key}"));
            }
            pending.insert(vault_key.clone(), value);
        }
        items.push(json!({
            "path": path.join("."),
            "vault_key": vault_key,
        }));
    }
    Ok(items)
}

fn hub_enabled(root: &Path) -> bool {
    crate::rt::config::load_config(root.join("config.json"))
        .ok()
        .and_then(|config| {
            config
                .extra
                .get("hub")
                .and_then(Value::as_object)
                .and_then(|hub| hub.get("enabled"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
}

fn overview_inner(
    root: &Path,
    auth_config: &AuthConfig,
    request_user: Option<&RequestUser>,
    headers: &HeaderMap,
    locale: &str,
    path_env: Option<&str>,
) -> Result<Value, String> {
    let sources = load_sources(root).map_err(|e| e.to_string())?;
    let client = OnePasswordClient::new(
        sources.onepassword.command.clone(),
        sources.onepassword.timeout_s,
        sources.onepassword.write_command.clone(),
    )?;
    let rows = entries_overview(root);
    let last_check = last_check_summary(root);
    let mut anima_counts: BTreeMap<String, i64> = BTreeMap::new();
    for row in &rows {
        if row.section != SHARED_VAULT_SECTION {
            *anima_counts.entry(row.section.clone()).or_insert(0) += 1;
        }
    }

    // Handoff gap: hub members (`load_members`/`last_seen`) are not ported yet.
    // With hub disabled v1 always returns an empty list.
    let _hub_enabled = hub_enabled(root);
    let hub_members: Vec<Value> = Vec::new();

    let entries: Vec<Value> = rows
        .iter()
        .filter(|row| row.section == SHARED_VAULT_SECTION)
        .map(|row| {
            json!({
                "section": row.section,
                "key": row.key,
                "owner": row.owner,
                "is_set": row.is_set,
                "updated_at": row.updated_at.clone(),
                "updated_by": row.updated_by.clone(),
                "last_synced_at": row.last_synced_at.clone(),
                "check": row.last_check.clone(),
            })
        })
        .collect();
    let anima_sections: Vec<Value> = anima_counts
        .iter()
        .map(|(section, count)| json!({"section": section, "count": count}))
        .collect();
    let command = sources
        .onepassword
        .command
        .first()
        .ok_or_else(|| "1Password command must not be empty".to_string())?;
    let last_check_at = last_check
        .as_ref()
        .map(|check| check.at.clone())
        .unwrap_or(Value::Null);

    let payload = json!({
        "onepassword": {
            "available": client.available(path_env),
            "command": command,
            "sources_count": sources.entries.len(),
            "last_check_at": last_check_at,
        },
        "entries": entries,
        "anima_sections": anima_sections,
        "hub_members": hub_members,
        "plaintext_config": plaintext_config(root)?,
        "write": writer_capability(root, auth_config, request_user, headers, locale),
    });
    Ok(payload)
}

async fn overview(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    headers: HeaderMap,
) -> Response {
    // v1 runs `load_auth`, the access check, `entries_overview` and the rest through
    // `asyncio.to_thread`: all file reads stay off the async workers.
    let root = app.root.clone();
    let path_env = app.static_config.path_env.clone();
    let request_user = user.map(|Extension(user)| user);
    let answer = tokio::task::spawn_blocking(move || {
        let locale = locale_for(&root);
        let auth_config =
            match require_reader(&root, request_user.as_ref(), &headers, &locale, false) {
                Ok(config) => config,
                Err(response) => return response,
            };
        match overview_inner(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            &locale,
            path_env.as_deref(),
        ) {
            Ok(payload) => json_no_store(payload, 200),
            Err(_) => error_response(message("vault.invalid_request", &locale), 500),
        }
    })
    .await;
    answer.unwrap_or_else(|_| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            "Internal Server Error",
        )
            .into_response()
    })
}

fn message_named(key: &str, locale: &str, placeholder: &str, value: &str) -> String {
    message(key, locale).replace(placeholder, value)
}

fn internal_server_error_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Internal Server Error",
    )
        .into_response()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

fn write_audit(
    data_dir: &Path,
    actor: &str,
    action: &str,
    section: &str,
    key: &str,
) -> std::io::Result<()> {
    fs::create_dir_all(data_dir)?;
    let record = json!({
        "at": now_iso(),
        "actor": actor,
        "action": action,
        "section": section,
        "key": key,
    });
    let mut line = serde_json::to_string(&record).map_err(std::io::Error::other)?;
    line.push('\n');
    let path = data_dir.join("vault_audit.jsonl");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

fn request_body(body: &Bytes, locale: &str) -> Result<Map<String, Value>, Response> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| error_response(message("vault.invalid_request", locale), 400))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(error_response(
            message("vault.invalid_request", locale),
            400,
        )),
    }
}

fn password_field(payload: &Map<String, Value>, locale: &str) -> Result<Option<String>, Response> {
    match payload.get("password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(password)) => Ok(Some(password.clone())),
        Some(_) => Err(error_response(
            message("vault.invalid_request", locale),
            400,
        )),
    }
}

fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    let first_ok = bytes[0].is_ascii_alphabetic() || bytes[0] == b'_';
    first_ok
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn validated_keys(
    payload: &Map<String, Value>,
    required: bool,
    locale: &str,
) -> Result<Option<Vec<String>>, Response> {
    let Some(raw) = payload.get("keys") else {
        if required {
            return Err(error_response(
                message("vault.invalid_request", locale),
                400,
            ));
        }
        return Ok(None);
    };
    let Some(items) = raw.as_array() else {
        return Err(error_response(
            message("vault.invalid_request", locale),
            400,
        ));
    };
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        let Some(key) = item.as_str() else {
            return Err(error_response(
                message("vault.invalid_request", locale),
                400,
            ));
        };
        if !valid_key(key) {
            return Err(error_response(
                message("vault.invalid_request", locale),
                400,
            ));
        }
        keys.push(key.to_string());
    }
    Ok(Some(keys))
}

fn client_for(
    root: &Path,
    locale: &str,
    env: std::collections::BTreeMap<String, String>,
) -> Result<(OnePasswordClient, String), Response> {
    let settings = match load_sources(root) {
        Ok(sources) => sources.onepassword,
        Err(_) => {
            return Err(error_response(
                message("vault.invalid_request", locale),
                400,
            ));
        }
    };
    let Some(command) = settings.command.first().cloned() else {
        return Err(error_response(message("vault.op_error", locale), 500));
    };
    let client = OnePasswordClient::new(
        settings.command.clone(),
        settings.timeout_s,
        settings.write_command.clone(),
    )
    .map_err(|_| error_response(message("vault.op_error", locale), 500))?
    .with_env(env);
    Ok((client, command))
}

async fn blocking_response<F>(work: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(response) => response,
        Err(_) => internal_server_error_response(),
    }
}

async fn vault_check(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let server_env = app.c1b.env();
    let path_env = app.static_config.path_env.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if let Err(response) = require_reader(&root, request_user.as_ref(), &headers, &locale, true)
        {
            return response;
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let keys = match validated_keys(&payload, false, &locale) {
            Ok(keys) => keys,
            Err(response) => return response,
        };
        let (mut client, command) = match client_for(&root, &locale, server_env.clone()) {
            Ok(client) => client,
            Err(response) => return response,
        };
        if !client.available(path_env.as_deref()) {
            return error_response(
                &message_named("vault.op_not_found", &locale, "{command}", &command),
                503,
            );
        }
        match check(&root, &mut client, keys.as_deref()) {
            Ok(results) => json_no_store(
                json!({
                    "results": results,
                    "requests": client.request_count(),
                }),
                200,
            ),
            Err(_) => error_response(message("vault.invalid_request", &locale), 400),
        }
    })
    .await
}

async fn vault_sync_plan(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let server_env = app.c1b.env();
    let path_env = app.static_config.path_env.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if let Err(response) = require_reader(&root, request_user.as_ref(), &headers, &locale, true)
        {
            return response;
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let keys = match validated_keys(&payload, false, &locale) {
            Ok(keys) => keys,
            Err(response) => return response,
        };
        let (mut client, command) = match client_for(&root, &locale, server_env.clone()) {
            Ok(client) => client,
            Err(response) => return response,
        };
        if !client.available(path_env.as_deref()) {
            return error_response(
                &message_named("vault.op_not_found", &locale, "{command}", &command),
                503,
            );
        }
        match plan_sync(&root, &mut client, keys.as_deref()) {
            Ok(plan) => {
                let error_text = message("vault.op_error", &locale);
                let items: Vec<Value> = plan
                    .iter()
                    .map(|item| {
                        json!({
                            "key": item.key.clone(),
                            "status": item.status.clone(),
                            "error": if item.error.as_ref().is_some_and(|error| !error.is_empty()) {
                                Value::String(error_text.to_string())
                            } else {
                                Value::Null
                            },
                        })
                    })
                    .collect();
                json_no_store(
                    json!({
                        "items": items,
                        "requests": client.request_count(),
                    }),
                    200,
                )
            }
            Err(_) => error_response(message("vault.invalid_request", &locale), 400),
        }
    })
    .await
}

async fn vault_sync_apply(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let server_env = app.c1b.env();
    let path_env = app.static_config.path_env.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let keys = match validated_keys(&payload, true, &locale) {
            Ok(Some(keys)) => keys,
            Ok(None) => Vec::new(),
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        let (mut client, command) = match client_for(&root, &locale, server_env.clone()) {
            Ok(client) => client,
            Err(response) => return response,
        };
        if !client.available(path_env.as_deref()) {
            return error_response(
                &message_named("vault.op_not_found", &locale, "{command}", &command),
                503,
            );
        }
        let plan = match plan_sync(&root, &mut client, Some(&keys)) {
            Ok(plan) => plan,
            Err(_) => return error_response(message("vault.invalid_request", &locale), 400),
        };
        let mut applied = Vec::new();
        for item in &plan {
            if item.status != STATUS_NEW && item.status != STATUS_CHANGED {
                continue;
            }
            let written = match apply_sync(&root, std::slice::from_ref(item), "sync") {
                Ok(written) => written,
                Err(_) => return error_response(message("vault.op_error", &locale), 500),
            };
            if !written.is_empty() {
                applied.extend(written);
                if write_audit(&root, &actor, "sync_apply", SHARED_VAULT_SECTION, &item.key)
                    .is_err()
                {
                    return error_response(message("vault.op_error", &locale), 500);
                }
            }
        }
        let skipped: Vec<String> = plan
            .iter()
            .filter(|item| !applied.contains(&item.key))
            .map(|item| item.key.clone())
            .collect();
        json_no_store(
            json!({
                "applied": applied,
                "skipped": skipped,
                "requests": client.request_count(),
            }),
            200,
        )
    })
    .await
}

async fn vault_set_shared(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if key.contains('/') {
            return error_response(message("vault.invalid_request", &locale), 404);
        }
        if !valid_key(&key) {
            return error_response(message("vault.invalid_request", &locale), 400);
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let value = match payload.get("value") {
            Some(Value::String(value)) if !value.is_empty() && value.len() <= 64 * 1024 => {
                value.clone()
            }
            _ => return error_response(message("vault.invalid_request", &locale), 400),
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        match set_value(&root, SHARED_VAULT_SECTION, &key, &value, &actor) {
            Ok(()) => {
                if write_audit(&root, &actor, "set", SHARED_VAULT_SECTION, &key).is_err() {
                    return error_response(message("vault.invalid_request", &locale), 500);
                }
                json_no_store(json!({"key": key, "stored": true}), 200)
            }
            Err(VaultWriteError::Ownership(_)) => error_response(
                &message_named("vault.managed_store", &locale, "{name}", &key),
                409,
            ),
            Err(VaultWriteError::Ops(_)) => {
                error_response(message("vault.invalid_request", &locale), 400)
            }
        }
    })
    .await
}

async fn vault_delete_shared(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if key.contains('/') {
            return error_response(message("vault.invalid_request", &locale), 404);
        }
        if !valid_key(&key) {
            return error_response(message("vault.invalid_request", &locale), 400);
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        match delete_value(&root, SHARED_VAULT_SECTION, &key, &actor) {
            Ok(true) => {
                if write_audit(&root, &actor, "delete", SHARED_VAULT_SECTION, &key).is_err() {
                    return error_response(message("vault.invalid_request", &locale), 500);
                }
                json_no_store(json!({"key": key, "deleted": true}), 200)
            }
            Ok(false) => error_response(message("vault.invalid_request", &locale), 404),
            Err(VaultWriteError::Ownership(_)) => error_response(
                &message_named("vault.managed_delete", &locale, "{name}", &key),
                409,
            ),
            Err(VaultWriteError::Ops(_)) => {
                error_response(message("vault.invalid_request", &locale), 400)
            }
        }
    })
    .await
}

async fn vault_rollback_shared(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    AxumPath(key): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if key.contains('/') {
            return error_response(message("vault.invalid_request", &locale), 404);
        }
        if !valid_key(&key) {
            return error_response(message("vault.invalid_request", &locale), 400);
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        match rollback(&root, &key, &actor) {
            Ok(true) => {
                if write_audit(&root, &actor, "rollback", SHARED_VAULT_SECTION, &key).is_err() {
                    return error_response(message("vault.invalid_request", &locale), 500);
                }
                json_no_store(json!({"key": key, "rolled_back": true}), 200)
            }
            Ok(false) => error_response(
                &message_named("vault.rollback_missing", &locale, "{name}", &key),
                404,
            ),
            Err(_) => error_response(message("vault.invalid_request", &locale), 400),
        }
    })
    .await
}

async fn vault_reissue_hub_token(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    AxumPath(member_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        if member_id.contains('/') {
            return error_response(message("vault.invalid_request", &locale), 404);
        }
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let _actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        if !hub_enabled(&root) {
            return error_response(message("vault.invalid_request", &locale), 404);
        }
        // Hub members (`load_members`/`save_member`) are not ported in this
        // worktree yet; v1 wraps a hub-enabled failure in `vault.invalid_request` 500.
        error_response(message("vault.invalid_request", &locale), 500)
    })
    .await
}

async fn vault_migrate_config(
    State(app): State<Shared>,
    user: Option<Extension<RequestUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let root = app.root.clone();
    let role_env = app.c1b.env().get("ANIMAWORKS_PROCESS_ROLE").cloned();
    let request_user = user.map(|Extension(user)| user);
    blocking_response(move || {
        let locale = locale_for(&root);
        let payload = match request_body(&body, &locale) {
            Ok(payload) => payload,
            Err(response) => return response,
        };
        let password = match password_field(&payload, &locale) {
            Ok(password) => password,
            Err(response) => return response,
        };
        let auth_config = match auth::load_auth(&root) {
            Ok(config) => config,
            Err(_) => return error_response(message("vault.write_forbidden", &locale), 403),
        };
        let actor = match require_vault_writer(
            &root,
            &auth_config,
            request_user.as_ref(),
            &headers,
            password.as_deref(),
            &locale,
        ) {
            Ok(actor) => actor,
            Err(response) => return response,
        };
        let config_path = root.join("config.json");
        let before = match plaintext_config(&root) {
            Ok(items) => items,
            Err(_) => return error_response(message("vault.invalid_request", &locale), 500),
        };
        // v1 `get_process_role()` reads the server's inherited ANIMAWORKS_PROCESS_ROLE.
        let role = role_env.unwrap_or_else(|| "cli".to_string());
        if let Err(error) = crate::rt::settings_store::assert_settings_write_allowed(
            Some(&config_path),
            &root,
            &role,
        ) {
            let status = if matches!(error, crate::rt::settings_store::SettingsError::Os(_)) {
                409
            } else {
                500
            };
            let key = if status == 409 {
                "vault.migrate_server_running"
            } else {
                "vault.invalid_request"
            };
            return error_response(message(key, &locale), status);
        }
        if let Ok(sources) = load_sources(&root) {
            let managed: BTreeSet<String> = sources.entries.keys().cloned().collect();
            let touches_managed = before.iter().any(|item| {
                item.get("vault_key")
                    .and_then(Value::as_str)
                    .is_some_and(|key| managed.contains(key))
            });
            if touches_managed {
                return error_response(message("vault.invalid_request", &locale), 500);
            }
        }
        if let Err(error) = update_config_at(&config_path, |_| Ok(())) {
            let permission_denied = error.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
            });
            if permission_denied {
                return error_response(message("vault.migrate_server_running", &locale), 409);
            }
            return error_response(message("vault.invalid_request", &locale), 500);
        }
        let after = match plaintext_config(&root) {
            Ok(items) => items,
            Err(_) => return error_response(message("vault.invalid_request", &locale), 500),
        };
        let remaining: BTreeSet<(String, String)> = after
            .iter()
            .filter_map(|item| {
                Some((
                    item.get("path")?.as_str()?.to_string(),
                    item.get("vault_key")?.as_str()?.to_string(),
                ))
            })
            .collect();
        let moved: Vec<Value> = before
            .into_iter()
            .filter(|item| {
                let pair = (
                    item.get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    item.get("vault_key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
                !remaining.contains(&pair)
            })
            .collect();
        if write_audit(&root, &actor, "migrate_config", "config", "credentials").is_err() {
            return error_response(message("vault.invalid_request", &locale), 500);
        }
        json_no_store(json!({"moved": moved}), 200)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn messages_follow_v1_locale_fallbacks() {
        assert_eq!(
            message("vault.read_forbidden", "ja"),
            "秘密の概要を表示する権限がありません"
        );
        assert_eq!(
            message("vault.read_forbidden", "en-US"),
            "You are not allowed to view the vault overview"
        );
        assert_eq!(
            message("vault.read_forbidden", "ko"),
            "비밀 개요를 볼 권한이 없습니다"
        );
        assert_eq!(
            message("vault.invalid_request", "zh"),
            "The request format or values are invalid"
        );
        assert_eq!(
            message("vault.invalid_request", "unknown"),
            "リクエストの形式または値が正しくありません"
        );
    }

    #[test]
    fn plaintext_config_reports_paths_and_vault_keys_without_values() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.json"),
            serde_json::to_string_pretty(&json!({
                "credentials": {
                    "anthropic": {
                        "type": "api_key",
                        "api_key": "made-up-anthropic",
                        "keys": {"not_sensitive": "made-up-shown"},
                        "base_url": null
                    },
                    "openai": {
                        "type": "api_key",
                        "api_key": "",
                        "keys": {"api_token": "made-up-token"},
                        "base_url": null
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let items = plaintext_config(&root).unwrap();
        assert_eq!(
            items,
            vec![
                json!({"path": "credentials.anthropic.api_key", "vault_key": "ANTHROPIC_API_KEY"}),
                json!({"path": "credentials.openai.keys.api_token", "vault_key": "OPENAI_API_TOKEN"}),
            ]
        );
        let serialized = serde_json::to_string(&items).unwrap();
        assert!(!serialized.contains("made-up"));

        let vault = VaultManager::new(&root);
        assert!(vault.generate_key().unwrap());
        vault
            .store("shared", "ANTHROPIC_API_KEY", "made-up-existing")
            .unwrap();
        let items = plaintext_config(&root).unwrap();
        assert_eq!(
            items,
            vec![
                json!({"path": "credentials.anthropic.api_key", "vault_key": "CONFIG_ANTHROPIC_API_KEY"}),
                json!({"path": "credentials.openai.keys.api_token", "vault_key": "OPENAI_API_TOKEN"}),
            ]
        );

        fs::write(root.join("config.json"), "{broken").unwrap();
        assert!(plaintext_config(&root).is_err());
        fs::remove_file(root.join("config.json")).unwrap();
        assert!(plaintext_config(&root).unwrap().is_empty());
    }

    #[test]
    fn writer_capability_matches_setup_and_auth_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("config.json"), r#"{"setup_complete": true}"#).unwrap();
        let auth_config = AuthConfig {
            auth_mode: "local_trust".to_string(),
            ..AuthConfig::default()
        };
        let headers = HeaderMap::new();
        assert_eq!(
            writer_capability(root, &auth_config, None, &headers, "ja"),
            json!({"allowed": true, "requires_password": false, "reason": null})
        );

        let auth_config = AuthConfig {
            auth_mode: "password".to_string(),
            owner: Some(AuthUser {
                username: "owner".to_string(),
                display_name: "Owner".to_string(),
                bio: String::new(),
                password_hash: None,
                role: "owner".to_string(),
                created_at: None,
            }),
            ..AuthConfig::default()
        };
        let user = RequestUser {
            username: "owner".to_string(),
            display_name: "Owner".to_string(),
            bio: String::new(),
            role: "owner".to_string(),
            has_password: false,
            auth_via: "session".to_string(),
        };
        let allowed = writer_capability(root, &auth_config, Some(&user), &headers, "ja");
        assert_eq!(allowed["allowed"], json!(true));
        assert_eq!(allowed["requires_password"], json!(true));
        assert!(allowed["reason"].is_null());
        assert!(read_authorized(&auth_config, Some(&user)));

        let admin = RequestUser {
            role: "admin".to_string(),
            ..user.clone()
        };
        assert!(read_authorized(&auth_config, Some(&admin)));
        let member = RequestUser {
            role: "user".to_string(),
            ..user
        };
        assert!(!read_authorized(&auth_config, Some(&member)));
        assert!(!read_authorized(&auth_config, None));
    }

    fn copy_tree(source: &Path, target: &Path) {
        fs::create_dir_all(target).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let dest = target.join(entry.file_name());
            if path.is_dir() {
                copy_tree(&path, &dest);
            } else {
                fs::copy(&path, &dest).unwrap();
            }
        }
    }

    fn spawn_live_python(data: &Path) -> std::process::Child {
        let mut child = std::process::Command::new("/usr/bin/python3")
            .args([
                "-c",
                "import sys,time; sys.stdout.write('ready'); sys.stdout.flush(); time.sleep(30)",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        {
            use std::io::Read as _;
            let mut ready = [0u8; 5];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .unwrap();
            assert_eq!(&ready, b"ready");
        }
        fs::write(data.join("server.pid"), format!("{}\n", child.id())).unwrap();
        child
    }

    struct RouteFixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        state: PathBuf,
    }

    impl RouteFixture {
        fn new(auth_mode: &str, trust_localhost: bool) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let seed =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_vault/seed");
            let work = base.join("work");
            let root = base.join("data");
            let state = base.join("state");
            fs::create_dir_all(&work).unwrap();
            copy_tree(&seed.join("data"), &root);
            fs::create_dir_all(root.join("animas")).unwrap();
            fs::create_dir_all(root.join("shared")).unwrap();
            fs::copy(seed.join("fake_op.py"), work.join("fake_op")).unwrap();
            fs::set_permissions(work.join("fake_op"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::copy(seed.join("op_values.json"), work.join("op_values.json")).unwrap();

            let base_auth: Value =
                serde_json::from_str(&fs::read_to_string(seed.join("data/auth.json")).unwrap())
                    .unwrap();
            let mut auth = base_auth;
            auth["auth_mode"] = json!(auth_mode);
            auth["trust_localhost"] = json!(trust_localhost);
            fs::write(
                root.join("auth.json"),
                serde_json::to_string_pretty(&auth).unwrap() + "\n",
            )
            .unwrap();

            let sources_template: Value = serde_json::from_str(
                &fs::read_to_string(seed.join("data/vault_sources.json")).unwrap(),
            )
            .unwrap();
            let mut sources = sources_template;
            sources["onepassword"]["command"] = json!([work.join("fake_op").to_string_lossy()]);
            fs::write(
                root.join("vault_sources.json"),
                serde_json::to_string_pretty(&sources).unwrap() + "\n",
            )
            .unwrap();
            fs::create_dir_all(&state).unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                _tmp: tmp,
                root,
                state,
            }
        }

        fn write_config(&self, mutate: impl FnOnce(&mut Value)) {
            let mut config: Value =
                serde_json::from_str(&fs::read_to_string(self.root.join("config.json")).unwrap())
                    .unwrap();
            mutate(&mut config);
            fs::write(
                self.root.join("config.json"),
                serde_json::to_string_pretty(&config).unwrap() + "\n",
            )
            .unwrap();
        }

        fn app(&self, path_env: Option<String>) -> Arc<crate::App> {
            Arc::new(crate::App {
                c1b: Default::default(),
                cli: None,
                media_proxy: Default::default(),
                setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                    &self.root,
                )),
                system: Default::default(),
                voice: Default::default(),
                root: self.root.clone(),
                state: self.state.clone(),
                people: BTreeMap::new(),
                db: std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
                auto: vec![],
                internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret(
                    [0; 32],
                )),
                read_only: false,
                chat: Default::default(),
                events: Default::default(),
                now: chrono::Utc::now,
                static_config: crate::web::StaticConfig::default().with_path_env(path_env),
                startup: Default::default(),
            })
        }

        fn router(&self, path_env: Option<String>) -> Router {
            let (browser, _private) = crate::web::routers(self.app(path_env), 18500, Router::new());
            browser
        }

        fn vault(&self) -> VaultManager {
            VaultManager::new(&self.root)
        }
    }

    fn snapshot_route_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                (
                    path.file_name().unwrap().to_string_lossy().to_string(),
                    fs::read(&path).unwrap(),
                )
            })
            .collect()
    }

    async fn call_route(
        router: &Router,
        method: &str,
        uri: &str,
        body: Option<&[u8]>,
        token: Option<&str>,
        client_ip: &str,
    ) -> (u16, String, String) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:50002");
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("session_token={token}"));
        }
        let body = body
            .map(|bytes| axum::body::Body::from(bytes.to_vec()))
            .unwrap_or_else(axum::body::Body::empty);
        let mut req = builder.body(body).unwrap();
        let addr: std::net::SocketAddr = format!("{client_ip}:50002").parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        let resp = router.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    }

    fn normalize_golden_text(
        text: &str,
        work: &Path,
        iso: &regex::Regex,
        enc: &regex::Regex,
    ) -> String {
        let replaced = text.replace(&work.to_string_lossy().to_string(), "<WORK>");
        let replaced = iso.replace_all(&replaced, "<TS>").into_owned();
        enc.replace_all(&replaced, "\"<ENC>\"").into_owned()
    }

    fn snapshot_golden_files(
        data: &Path,
        work: &Path,
        iso: &regex::Regex,
        enc: &regex::Regex,
    ) -> BTreeMap<String, String> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(data).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();
        let mut files = BTreeMap::new();
        for path in paths {
            let rel = path
                .strip_prefix(data)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let value = if rel == "server.pid" {
                "<PID>".to_string()
            } else {
                normalize_golden_text(&fs::read_to_string(&path).unwrap(), work, iso, enc)
            };
            files.insert(rel, value);
        }
        files
    }

    fn build_golden_request(
        case: &Value,
        method: &str,
        path: &str,
        include_body: bool,
        ip: std::net::IpAddr,
        port: u16,
    ) -> axum::http::Request<axum::body::Body> {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, case["host"].as_str().unwrap());
        if let Some(token) = case["session_token"].as_str() {
            req = req.header(header::COOKIE, format!("session_token={token}"));
        }
        let mut body = axum::body::Body::empty();
        if include_body {
            if let Some(json_body) = case.get("json_body") {
                let bytes = serde_json::to_vec(json_body).unwrap();
                body = axum::body::Body::from(bytes);
                if case.get("request_content_type").is_none() {
                    req = req.header(header::CONTENT_TYPE, "application/json");
                }
            } else if let Some(raw_body) = case.get("raw_body").and_then(Value::as_str) {
                body = axum::body::Body::from(raw_body.as_bytes().to_vec());
            }
            if let Some(content_type) = case.get("request_content_type").and_then(Value::as_str) {
                req = req.header(header::CONTENT_TYPE, content_type);
            }
        }
        let mut req = req.body(body).unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                ip, port,
            )));
        req
    }

    #[tokio::test]
    async fn golden_web_vault_overview() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/web_vault");
        let golden: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("golden.json")).unwrap())
                .unwrap();
        let seed_rel = golden["seed"].as_str().unwrap();
        assert_eq!(seed_rel, "tests/fixtures/rt/web_vault/seed");
        let seed = fixture.join("seed");

        let base_auth: Value =
            serde_json::from_str(&fs::read_to_string(seed.join("data/auth.json")).unwrap())
                .unwrap();
        let sources_template: Value = serde_json::from_str(
            &fs::read_to_string(seed.join("data/vault_sources.json")).unwrap(),
        )
        .unwrap();
        let iso = regex::Regex::new(
            r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})",
        )
        .unwrap();
        let enc = regex::Regex::new(r#""[A-Za-z0-9+/]{60,}={0,2}""#).unwrap();

        let mut failures = Vec::new();
        for (index, case) in golden["cases"].as_array().unwrap().iter().enumerate() {
            let id = case["id"].as_str().unwrap();
            let work = base.join(format!("case-{index:03}"));
            let data = work.join("data");
            fs::create_dir_all(&work).unwrap();
            copy_tree(&seed.join("data"), &data);
            fs::create_dir_all(data.join("animas")).unwrap();
            fs::create_dir_all(data.join("shared")).unwrap();
            fs::copy(seed.join("fake_op.py"), work.join("fake_op")).unwrap();
            fs::set_permissions(work.join("fake_op"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::copy(seed.join("op_values.json"), work.join("op_values.json")).unwrap();

            let mut auth = base_auth.clone();
            auth["auth_mode"] = case["auth_mode"].clone();
            auth["trust_localhost"] = case["trust_localhost"].clone();
            fs::write(
                data.join("auth.json"),
                serde_json::to_string_pretty(&auth).unwrap() + "\n",
            )
            .unwrap();

            let mut sources = sources_template.clone();
            let command = match case["op"].as_str().unwrap() {
                "available" => work.join("fake_op"),
                "unavailable" => work.join("missing_op"),
                other => panic!("unknown op mode: {other}"),
            };
            sources["onepassword"]["command"] = json!([command.to_string_lossy()]);
            fs::write(
                data.join("vault_sources.json"),
                serde_json::to_string_pretty(&sources).unwrap() + "\n",
            )
            .unwrap();
            if case.get("corrupt_config").and_then(Value::as_bool) == Some(true) {
                fs::write(data.join("config.json"), "{broken").unwrap();
            }
            let mut server_child = if case.get("server_pid").and_then(Value::as_bool) == Some(true)
            {
                Some(spawn_live_python(&data))
            } else {
                None
            };

            let state = work.join("state");
            fs::create_dir_all(&state).unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
            let app = Arc::new(crate::App {
                c1b: Default::default(),
                cli: None,
                media_proxy: Default::default(),
                setup: crate::web_setup::SetupState::new(crate::auth::setup_complete_at_startup(
                    &data,
                )),
                system: Default::default(),
                voice: Default::default(),
                root: data.clone(),
                state,
                people: BTreeMap::new(),
                db: std::sync::Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
                auto: vec![],
                internal_auth: Arc::new(crate::rt::internal_auth::InternalAuth::from_secret(
                    [0; 32],
                )),
                read_only: false,
                chat: Default::default(),
                events: Default::default(),
                now: chrono::Utc::now,
                static_config: crate::web::StaticConfig::default(),
                startup: Default::default(),
            });
            let (browser, _private) = crate::web::routers(app, 18500, Router::new());

            let client = case["client"].as_array().unwrap();
            let ip: std::net::IpAddr = client[0].as_str().unwrap().parse().unwrap();
            let port = client[1].as_u64().unwrap() as u16;
            let method = case["method"].as_str().unwrap();
            let path = case["path"].as_str().unwrap();
            let req = build_golden_request(case, method, path, true, ip, port);
            let resp = browser.clone().oneshot(req).await.unwrap();
            let status = resp.status().as_u16();
            let expected_status = case["status"].as_u64().unwrap() as u16;
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let cache_control = resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let raw = String::from_utf8(body.to_vec()).unwrap();
            let normalized = normalize_golden_text(&raw, &work, &iso, &enc);
            let expected_body = case["body_text"].as_str().unwrap();
            if status != expected_status
                || content_type != case["content_type"].as_str().unwrap()
                || cache_control != case["cache_control"].as_str().unwrap()
                || normalized != expected_body
            {
                failures.push(format!(
                    "{id}: status {status} (expected {expected_status}), content-type {content_type:?}, cache-control {cache_control:?}, body {normalized:?} (expected {expected_body:?})"
                ));
            }

            if method != "GET" {
                let rb_req =
                    build_golden_request(case, "GET", "/api/vault/overview", false, ip, port);
                let rb_resp = browser.clone().oneshot(rb_req).await.unwrap();
                let rb_status = rb_resp.status().as_u16();
                let rb_content_type = rb_resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let rb_cache_control = rb_resp
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let rb_body = axum::body::to_bytes(rb_resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let rb_raw = String::from_utf8(rb_body.to_vec()).unwrap();
                let rb_normalized = normalize_golden_text(&rb_raw, &work, &iso, &enc);
                if rb_status != case["readback_status"].as_u64().unwrap() as u16
                    || rb_content_type != case["readback_content_type"].as_str().unwrap()
                    || rb_cache_control != case["readback_cache_control"].as_str().unwrap()
                    || rb_normalized != case["readback_body_text"].as_str().unwrap()
                {
                    failures.push(format!(
                        "{id} readback: status {rb_status}, content-type {rb_content_type:?}, cache-control {rb_cache_control:?}, body {rb_normalized:?} (expected {:?})",
                        case["readback_body_text"].as_str().unwrap()
                    ));
                }
            }

            let actual_files = snapshot_golden_files(&data, &work, &iso, &enc);
            if let Some(child) = server_child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let expected_files: BTreeMap<String, String> = case["files"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_string()))
                .collect();
            if actual_files != expected_files {
                let mut keys = BTreeSet::new();
                keys.extend(actual_files.keys().cloned());
                keys.extend(expected_files.keys().cloned());
                for key in keys {
                    match (expected_files.get(&key), actual_files.get(&key)) {
                        (Some(expected), Some(actual)) if expected == actual => {}
                        (expected, actual) => {
                            let expected_text = expected.map(String::as_str).unwrap_or("<missing>");
                            let actual_text = actual.map(String::as_str).unwrap_or("<missing>");
                            let first_diff = expected_text
                                .bytes()
                                .zip(actual_text.bytes())
                                .position(|(a, b)| a != b);
                            let around =
                                first_diff.unwrap_or(expected_text.len().min(actual_text.len()));
                            let snippet = |text: &str| {
                                let start = text
                                    .char_indices()
                                    .map(|(i, _)| i)
                                    .rfind(|i| *i <= around)
                                    .unwrap_or(0);
                                let end = text[start..]
                                    .char_indices()
                                    .map(|(i, _)| start + i)
                                    .find(|i| *i >= around + 200)
                                    .unwrap_or(text.len());
                                text[start..end].to_string()
                            };
                            failures.push(format!(
                                "{id} file {key} mismatch (expected {} bytes, actual {} bytes, first diff at {}): expected …{}… actual …{}…",
                                expected_text.len(), actual_text.len(), around, snippet(expected_text), snippet(actual_text)
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "v1 golden mismatches:\n{}",
            failures.join("\n")
        );
    }

    #[tokio::test]
    async fn encoded_slash_paths_answer_404_before_body_validation() {
        let fixture = RouteFixture::new("local_trust", true);
        let router = fixture.router(None);
        let bad = b"{broken";
        for (method, uri) in [
            ("PUT", "/api/vault/shared/A%2FB"),
            ("POST", "/api/vault/shared/A%2FB/delete"),
            ("POST", "/api/vault/shared/A%2FB/rollback"),
            ("POST", "/api/vault/hub-members/A%2FB/reissue-token"),
        ] {
            let (status, content_type, body) =
                call_route(&router, method, uri, Some(bad), None, "127.0.0.1").await;
            assert_eq!(status, 404, "{method} {uri}: {body}");
            assert_eq!(content_type, "application/json");
            assert_eq!(
                body, r#"{"error":"リクエストの形式または値が正しくありません"}"#,
                "{method} {uri}"
            );
        }
    }

    #[tokio::test]
    async fn writer_authorization_checks_setup_role_session_and_password() {
        let fixture = RouteFixture::new("password", true);
        let auth_config = auth::load_auth(&fixture.root).unwrap();
        let owner = RequestUser::from_auth_user(auth_config.owner.as_ref().unwrap(), "session");
        let headers = HeaderMap::new();

        let actor = require_vault_writer(
            &fixture.root,
            &auth_config,
            Some(&owner),
            &headers,
            Some("member-password"),
            "ja",
        )
        .unwrap();
        assert_eq!(actor, "gui:owner");

        let denied = require_vault_writer(
            &fixture.root,
            &auth_config,
            Some(&owner),
            &headers,
            Some("wrong-password"),
            "ja",
        )
        .unwrap_err();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        let no_password = require_vault_writer(
            &fixture.root,
            &auth_config,
            Some(&owner),
            &headers,
            None,
            "ja",
        )
        .unwrap_err();
        assert_eq!(no_password.status(), StatusCode::FORBIDDEN);

        let no_session = require_vault_writer(
            &fixture.root,
            &auth_config,
            None,
            &headers,
            Some("member-password"),
            "ja",
        )
        .unwrap_err();
        assert_eq!(no_session.status(), StatusCode::FORBIDDEN);

        let mut admin_config = auth_config.clone();
        admin_config.owner.as_mut().unwrap().role = "admin".to_string();
        let admin_denied = require_vault_writer(
            &fixture.root,
            &admin_config,
            Some(&owner),
            &headers,
            Some("member-password"),
            "ja",
        )
        .unwrap_err();
        assert_eq!(admin_denied.status(), StatusCode::FORBIDDEN);

        let mut user_config = auth_config.clone();
        let mut member_user = auth_config.owner.as_ref().unwrap().clone();
        member_user.username = "made-up-user".to_string();
        member_user.role = "user".to_string();
        user_config.users.push(member_user);
        let member = RequestUser::from_auth_user(&user_config.users[0], "session");
        let member_denied = require_vault_writer(
            &fixture.root,
            &user_config,
            Some(&member),
            &headers,
            Some("member-password"),
            "ja",
        )
        .unwrap_err();
        assert_eq!(member_denied.status(), StatusCode::FORBIDDEN);

        let local_auth = AuthConfig {
            auth_mode: "local_trust".to_string(),
            ..auth_config.clone()
        };
        let local_actor =
            require_vault_writer(&fixture.root, &local_auth, None, &headers, None, "ja").unwrap();
        assert_eq!(local_actor, "local_trust");

        fixture.write_config(|config| config["setup_complete"] = json!(false));
        let setup_denied = require_vault_writer(
            &fixture.root,
            &auth_config,
            Some(&owner),
            &headers,
            Some("member-password"),
            "ja",
        )
        .unwrap_err();
        assert_eq!(setup_denied.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(setup_denied.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(body.to_vec()).unwrap(),
            r#"{"error":"セットアップが完了するまで秘密を書き換えることはできません"}"#
        );
    }

    #[tokio::test]
    async fn set_shared_checks_utf8_byte_limit_and_audit_mode() {
        let fixture = RouteFixture::new("local_trust", true);
        let router = fixture.router(None);
        let audit = fixture.root.join("vault_audit.jsonl");
        fs::write(&audit, "{\"at\":\"old\"}\n").unwrap();
        fs::set_permissions(&audit, fs::Permissions::from_mode(0o644)).unwrap();

        let exact = "a".repeat(64 * 1024);
        let body = serde_json::to_vec(&json!({"value": exact})).unwrap();
        let (status, _, response) = call_route(
            &router,
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            Some(&body),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 200, "{response}");
        assert_eq!(response, r#"{"key":"LOCAL_SET","stored":true}"#);
        assert_eq!(
            fixture.vault().get("shared", "LOCAL_SET").as_deref(),
            Some(exact.as_str())
        );
        assert_eq!(
            fs::metadata(&audit).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let audit_text = fs::read_to_string(&audit).unwrap();
        let lines: Vec<&str> = audit_text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "{\"at\":\"old\"}");
        let record: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(record["actor"], "local_trust");
        assert_eq!(record["action"], "set");
        assert_eq!(record["section"], "shared");
        assert_eq!(record["key"], "LOCAL_SET");
        assert!(record["at"].is_string());
        assert!(audit_text.ends_with('\n'));

        let too_long = "a".repeat(64 * 1024 + 1);
        let body = serde_json::to_vec(&json!({"value": too_long})).unwrap();
        let (status, _, response) = call_route(
            &router,
            "PUT",
            "/api/vault/shared/LOCAL_BIG",
            Some(&body),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 400, "{response}");
        assert_eq!(
            response,
            r#"{"error":"リクエストの形式または値が正しくありません"}"#
        );
        assert!(fixture.vault().get("shared", "LOCAL_BIG").is_none());
        assert_eq!(fs::read_to_string(&audit).unwrap().lines().count(), 2);

        let utf8_ok = "あ".repeat(21845);
        assert_eq!(utf8_ok.len(), 65535);
        let body = serde_json::to_vec(&json!({"value": utf8_ok})).unwrap();
        let (status, _, response) = call_route(
            &router,
            "PUT",
            "/api/vault/shared/LOCAL_UTF8",
            Some(&body),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 200, "{response}");
        assert_eq!(
            fixture.vault().get("shared", "LOCAL_UTF8").as_deref(),
            Some(utf8_ok.as_str())
        );

        let utf8_long = "あ".repeat(21846);
        assert_eq!(utf8_long.len(), 65538);
        let body = serde_json::to_vec(&json!({"value": utf8_long})).unwrap();
        let (status, _, _) = call_route(
            &router,
            "PUT",
            "/api/vault/shared/LOCAL_UTF8_BIG",
            Some(&body),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 400);
        assert!(fixture.vault().get("shared", "LOCAL_UTF8_BIG").is_none());
    }

    #[tokio::test]
    async fn preview_routes_and_overview_do_not_write_data_files() {
        let fixture = RouteFixture::new("local_trust", true);
        let router = fixture.router(None);
        let before = snapshot_route_files(&fixture.root);

        let (status, _, body) = call_route(
            &router,
            "GET",
            "/api/vault/overview",
            None,
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(snapshot_route_files(&fixture.root), before);
        assert!(!fixture.root.join("vault_audit.jsonl").exists());

        let (status, _, body) = call_route(
            &router,
            "POST",
            "/api/vault/sync/plan",
            Some(b"{}"),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(snapshot_route_files(&fixture.root), before);
        assert!(!fixture.root.join("vault_audit.jsonl").exists());
    }

    #[tokio::test]
    async fn hub_reissue_uses_hub_flag_and_returns_documented_enabled_placeholder() {
        let fixture = RouteFixture::new("local_trust", true);
        fixture.write_config(|config| config["hub"]["enabled"] = json!(false));
        let router = fixture.router(None);
        let (status, _, body) = call_route(
            &router,
            "POST",
            "/api/vault/hub-members/made-up-member/reissue-token",
            Some(b"{}"),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(
            body,
            r#"{"error":"リクエストの形式または値が正しくありません"}"#
        );

        fixture.write_config(|config| config["hub"]["enabled"] = json!(true));
        let (status, _, body) = call_route(
            &router,
            "POST",
            "/api/vault/hub-members/made-up-member/reissue-token",
            Some(b"{}"),
            None,
            "127.0.0.1",
        )
        .await;
        assert_eq!(status, 500, "{body}");
        assert_eq!(
            body,
            r#"{"error":"リクエストの形式または値が正しくありません"}"#
        );
        assert!(!fixture.root.join("vault_audit.jsonl").exists());
    }

    #[tokio::test]
    async fn migrate_config_running_server_returns_409_without_writing() {
        let fixture = RouteFixture::new("local_trust", true);
        let router = fixture.router(None);
        let mut child = spawn_live_python(&fixture.root);
        let before = snapshot_route_files(&fixture.root);
        let (status, _, body) = call_route(
            &router,
            "POST",
            "/api/vault/migrate-config",
            Some(b"{}"),
            None,
            "127.0.0.1",
        )
        .await;
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(status, 409, "{body}");
        assert_eq!(
            body,
            r#"{"error":"サーバーを停止するか、設定画面の秘密タブから移してください"}"#
        );
        assert_eq!(snapshot_route_files(&fixture.root), before);
        assert!(!fixture.root.join("vault_audit.jsonl").exists());
    }
}
