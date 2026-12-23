//! v1-compatible read-only API endpoints for the browser surface.
use super::*;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path as FsPath;

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;

pub(crate) fn fail(code: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"detail": msg.into()})))
}
pub(crate) fn bad(msg: impl Into<String>) -> (StatusCode, Json<Value>) {
    fail(StatusCode::BAD_REQUEST, msg)
}
pub(crate) fn not_found(name: &str) -> (StatusCode, Json<Value>) {
    fail(StatusCode::NOT_FOUND, format!("Anima not found: {name}"))
}
fn internal() -> (StatusCode, Json<Value>) {
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

pub fn now_jst_iso() -> String {
    let offset = chrono::FixedOffset::east_opt(9 * 3600).expect("valid JST offset");
    chrono::Utc::now()
        .with_timezone(&offset)
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas", get(list))
        .route("/api/animas/{name}", get(detail))
        .route("/api/animas/{name}/summary", get(summary))
        .route("/api/animas/{name}/memory/stats", get(memory_stats))
        .route("/api/messages/{message_id}", get(stored_message))
        .route("/api/auth/login", post(crate::auth_write::login))
        .route("/api/auth/logout", post(crate::auth_write::logout))
        .route("/api/auth/me", get(auth_me))
        .route(
            "/api/users",
            get(crate::auth_write::list_users).post(crate::auth_write::add_user),
        )
        .route(
            "/api/users/{username}",
            delete(crate::auth_write::delete_user),
        )
        .route(
            "/api/users/me/password",
            put(crate::auth_write::change_password),
        )
        .route("/api/hub/info", get(hub_info))
        .route("/api/hub/members", get(hub_members))
        .route(
            "/api/hub/members/{member_id}/avatar",
            get(hub_member_avatar),
        )
        .route("/api/system/config", get(system_config))
        .route("/api/system/reload", post(crate::config_c1b::system_reload))
        .route(
            "/api/system/hot-reload/slack",
            post(crate::config_c1b::hot_reload_slack),
        )
        .route(
            "/api/system/hot-reload/credentials",
            post(crate::config_c1b::hot_reload_credentials),
        )
        .route(
            "/api/system/rewrite-runtime-refs",
            post(crate::config_c1b::rewrite_runtime_refs),
        )
        .route(
            "/api/settings/anthropic-auth",
            get(crate::config_c1b::get_anthropic_auth).put(crate::config_c1b::put_anthropic_auth),
        )
        .route(
            "/api/settings/openai-auth",
            get(crate::config_c1b::get_openai_auth).put(crate::config_c1b::put_openai_auth),
        )
        .route(
            "/api/discord/channel-members",
            get(crate::config_c1b::get_discord_channel_members),
        )
        .route(
            "/api/discord/channel-members/{channel_id}",
            put(crate::config_c1b::put_discord_channel_members),
        )
        .route(
            "/api/discord/channels",
            get(crate::config_c1b::get_discord_channels),
        )
        .route(
            "/api/system/config/value",
            put(crate::config_write::put_config_value),
        )
        .route(
            "/api/system/config/wizard",
            put(crate::config_write::put_config_wizard),
        )
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(v)) => v.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(v)) => !v.is_empty(),
        Some(Value::Array(v)) => !v.is_empty(),
        Some(Value::Object(v)) => !v.is_empty(),
    }
}

fn read_object(path: &FsPath) -> Option<Map<String, Value>> {
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.as_object().cloned()
}

fn read_text(path: &FsPath) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn file_is_defined(path: &FsPath) -> bool {
    if !path.exists() {
        return false;
    }
    let content = read_text(path);
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    !lower.contains("未定義") && !lower.contains("undefined")
}

fn bootstrap_artifact_names(dir: &FsPath) -> Vec<String> {
    ["BOOTSTRAP.md.auto_resolved", "BOOTSTRAP.md.failed"]
        .into_iter()
        .filter(|name| dir.join(name).exists())
        .map(str::to_string)
        .collect()
}

fn base_state(
    state: &str,
    mode: &str,
    reason: &str,
    completed_at: Option<Value>,
    last_error: &str,
    validation_errors: Vec<Value>,
    retry_count: i64,
) -> Value {
    json!({
        "version": 1,
        "state": state,
        "mode": mode,
        "reason": reason,
        "started_at": null,
        "completed_at": completed_at.unwrap_or(Value::Null),
        "updated_at": now_jst_iso(),
        "last_error": last_error,
        "validation_errors": validation_errors,
        "retry_count": retry_count,
    })
}

fn apply_bootstrap_flags(dir: &FsPath, mut payload: Map<String, Value>) -> Value {
    let state = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("needs_repair")
        .to_string();
    let has_bootstrap = dir.join("BOOTSTRAP.md").exists();
    let has_character_sheet = dir.join("character_sheet.md").exists();
    let has_blocking_artifact = !bootstrap_artifact_names(dir).is_empty();
    payload.insert(
        "needs_user_input".into(),
        json!(
            state == "pending_user_input"
                && has_bootstrap
                && !has_character_sheet
                && !has_blocking_artifact
        ),
    );
    payload.insert("needs_repair".into(), json!(state == "needs_repair"));
    payload.insert(
        "needs_background_bootstrap".into(),
        json!(
            has_bootstrap
                && has_character_sheet
                && !matches!(state.as_str(), "running" | "failed" | "needs_repair")
                && !has_blocking_artifact
        ),
    );
    payload.insert("needs_bootstrap".into(), json!(state != "completed"));
    Value::Object(payload)
}

pub(crate) fn bootstrap_status(dir: &FsPath) -> Value {
    let persisted = read_object(&dir.join("state/bootstrap_state.json")).unwrap_or_default();
    let persisted_state = persisted.get("state").and_then(Value::as_str).unwrap_or("");
    let retry_count = persisted
        .get("retry_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let persisted_mode = persisted
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let as_value = |payload: Value| {
        apply_bootstrap_flags(dir, payload.as_object().cloned().unwrap_or_default())
    };

    if !dir.exists() {
        return as_value(base_state(
            "completed",
            "",
            "anima_dir_missing",
            None,
            "",
            vec![],
            retry_count,
        ));
    }

    let artifact_names = bootstrap_artifact_names(dir);
    if !artifact_names.is_empty() {
        let errors = artifact_names
            .iter()
            .map(|name| Value::String(format!("unexpected_bootstrap_artifact:{name}")))
            .collect();
        return as_value(base_state(
            "needs_repair",
            &persisted_mode,
            "bootstrap_artifact_requires_repair",
            None,
            "",
            errors,
            retry_count,
        ));
    }

    let has_bootstrap = dir.join("BOOTSTRAP.md").exists();
    let has_character_sheet = dir.join("character_sheet.md").exists();

    if matches!(persisted_state, "running" | "failed" | "needs_repair") {
        let mut base = base_state(
            persisted_state,
            &persisted_mode,
            persisted
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or(""),
            persisted.get("completed_at").cloned(),
            persisted
                .get("last_error")
                .and_then(Value::as_str)
                .unwrap_or(""),
            persisted
                .get("validation_errors")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            retry_count,
        );
        if let Some(map) = base.as_object_mut() {
            map.insert(
                "started_at".into(),
                persisted.get("started_at").cloned().unwrap_or(Value::Null),
            );
        }
        return as_value(base);
    }

    if has_bootstrap {
        if has_character_sheet {
            return as_value(base_state(
                "pending_user_input",
                "character_sheet",
                "character_sheet_background_ready",
                None,
                "",
                vec![],
                retry_count,
            ));
        }
        if persisted_state == "pending_user_input"
            && persisted.get("mode").and_then(Value::as_str) == Some("interactive")
        {
            return as_value(base_state(
                "pending_user_input",
                "interactive",
                "interactive_bootstrap_in_progress",
                None,
                "",
                vec![],
                retry_count,
            ));
        }
        if !file_is_defined(&dir.join("IDENTITY.md")) {
            return as_value(base_state(
                "pending_user_input",
                "interactive",
                "identity_undefined_without_character_sheet",
                None,
                "",
                vec![],
                retry_count,
            ));
        }
        if !file_is_defined(&dir.join("AGENTS.md")) {
            return as_value(base_state(
                "needs_repair",
                "",
                "injection_undefined_with_bootstrap",
                None,
                "",
                vec![json!("injection_undefined")],
                retry_count,
            ));
        }
        return as_value(base_state(
            "needs_repair",
            "",
            "bootstrap_file_left_after_definition",
            None,
            "",
            vec![json!("bootstrap_file_left_after_definition")],
            retry_count,
        ));
    }

    if persisted_state == "completed" {
        return as_value(base_state(
            "completed",
            &persisted_mode,
            persisted
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("completed"),
            persisted.get("completed_at").cloned(),
            "",
            vec![],
            retry_count,
        ));
    }

    if persisted_state == "pending_user_input" {
        let identity = file_is_defined(&dir.join("IDENTITY.md"));
        let injection = file_is_defined(&dir.join("AGENTS.md"));
        if identity && injection {
            return as_value(base_state(
                "completed",
                persisted
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("interactive"),
                "interactive_bootstrap_completed",
                None,
                "",
                vec![],
                retry_count,
            ));
        }
        if identity && !injection {
            return as_value(base_state(
                "needs_repair",
                persisted
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("interactive"),
                "interactive_bootstrap_incomplete",
                None,
                "",
                vec![json!("injection_undefined")],
                retry_count,
            ));
        }
        let mut errors = vec![json!("bootstrap_missing")];
        if !identity {
            errors.push(json!("identity_undefined"));
        }
        if !injection {
            errors.push(json!("injection_undefined"));
        }
        return as_value(base_state(
            "needs_repair",
            persisted
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("interactive"),
            "interactive_bootstrap_prompt_missing",
            None,
            "",
            errors,
            retry_count,
        ));
    }

    as_value(base_state(
        "completed",
        "",
        "no_bootstrap_artifacts",
        None,
        "",
        vec![],
        retry_count,
    ))
}

fn bootstrap_state_path(dir: &FsPath) -> std::path::PathBuf {
    dir.join("state").join("bootstrap_state.json")
}

/// v1 `write_bootstrap_state`: normalise version/updated_at/state, then write pretty JSON.
pub(crate) fn write_bootstrap_state(dir: &FsPath, state: Value) -> anyhow::Result<Value> {
    let mut payload = state.as_object().cloned().unwrap_or_default();
    payload.insert("version".into(), json!(1));
    payload.insert(
        "updated_at".into(),
        Value::String(crate::rt::state::now_iso()),
    );
    let state_name = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !matches!(
        state_name.as_str(),
        "pending_user_input" | "running" | "completed" | "failed" | "needs_repair"
    ) {
        payload.insert("state".into(), json!("needs_repair"));
        payload.insert("reason".into(), json!("invalid_bootstrap_state"));
    }
    let value = Value::Object(payload);
    crate::rt::state::atomic_write_json(&bootstrap_state_path(dir), &value)?;
    Ok(value)
}

fn persisted_retry_count(persisted: &Map<String, Value>) -> i64 {
    match persisted.get("retry_count") {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

fn py_truthy_value_to_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => None,
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::String(_) => None,
        Value::Array(items) if !items.is_empty() => Some(format!("{items:?}")),
        Value::Array(_) => None,
        Value::Object(map) if !map.is_empty() => Some(format!("{map:?}")),
        Value::Object(_) => None,
    }
}

fn collect_json_files(dir: &FsPath, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_json_files(&path, out),
            Ok(_) if path.extension().is_some_and(|ext| ext == "json") => out.push(path),
            _ => {}
        }
    }
}

/// v1 `_remove_bootstrap_pending_tasks`.
fn remove_bootstrap_pending_tasks(dir: &FsPath) -> anyhow::Result<()> {
    let pending = dir.join("state").join("background_tasks").join("pending");
    if !pending.exists() {
        return Ok(());
    }
    let mut files = Vec::new();
    collect_json_files(&pending, &mut files);
    for path in files {
        let data = read_object(&path).unwrap_or_default();
        let task_id = py_truthy_value_to_string(data.get("task_id"))
            .or_else(|| py_truthy_value_to_string(data.get("id")))
            .or_else(|| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().to_string())
            })
            .unwrap_or_default();
        if task_id.starts_with("bootstrap-") {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

/// v1 `_remove_contents`: clear `shortterm` children, following symlinks as files.
fn remove_contents(path: &FsPath) -> anyhow::Result<()> {
    if !path.exists() && !path.is_symlink() {
        return Ok(());
    }
    if path.is_symlink() || !path.is_dir() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        return Ok(());
    }
    for entry in fs::read_dir(path)? {
        let child = entry?.path();
        let kind = fs::symlink_metadata(&child)?.file_type();
        if kind.is_dir() {
            fs::remove_dir_all(&child)?;
        } else {
            match fs::remove_file(&child) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

/// v1 `_archive_named_file`: collision suffix is inserted before the last extension.
pub(crate) fn archive_named_file(
    dir: &FsPath,
    source: &FsPath,
    filename: &str,
) -> anyhow::Result<std::path::PathBuf> {
    let archive_dir = dir.join("state").join("bootstrap_archive");
    fs::create_dir_all(&archive_dir)?;
    let mut archive_path = archive_dir.join(filename);
    let mut counter = 1;
    while archive_path.exists() {
        let stem = archive_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        let suffix = archive_path
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default();
        archive_path = archive_dir.join(format!("{stem}-{counter}{suffix}"));
        counter += 1;
    }
    fs::rename(source, &archive_path)?;
    Ok(archive_path)
}

/// StateWriter `archive_bootstrap_file`: `bootstrap-<timestamp>.md`, collision `-N` before `.md`.
pub(crate) fn archive_bootstrap_file(
    dir: &FsPath,
    source: &FsPath,
) -> anyhow::Result<std::path::PathBuf> {
    let archive_dir = dir.join("state").join("bootstrap_archive");
    fs::create_dir_all(&archive_dir)?;
    let timestamp = crate::rt::state::now_local()
        .format("%Y%m%d_%H%M%S")
        .to_string();
    let mut archive_path = archive_dir.join(format!("bootstrap-{timestamp}.md"));
    let mut counter = 1;
    while archive_path.exists() {
        archive_path = archive_dir.join(format!("bootstrap-{timestamp}-{counter}.md"));
        counter += 1;
    }
    fs::rename(source, &archive_path)?;
    Ok(archive_path)
}

fn remove_retry_count(dir: &FsPath, retry_counts_file: Option<&FsPath>) -> anyhow::Result<()> {
    let Some(path) = retry_counts_file else {
        return Ok(());
    };
    if !path.exists() {
        return Ok(());
    }
    let mut data = read_object(path).unwrap_or_default();
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    data.shift_remove(&name);
    crate::rt::state::atomic_write_json(path, &Value::Object(data))?;
    Ok(())
}

/// v1 `repair_bootstrap_retry` (`core/anima/bootstrap_state.py` 441-472).
pub(crate) fn repair_bootstrap_retry(
    dir: &FsPath,
    retry_counts_file: Option<&FsPath>,
) -> anyhow::Result<Value> {
    let bootstrap_file = dir.join("BOOTSTRAP.md");
    let archive_dir = dir.join("state").join("bootstrap_archive");
    fs::create_dir_all(&archive_dir)?;
    let mut restored = false;
    for artifact in [
        dir.join("BOOTSTRAP.md.auto_resolved"),
        dir.join("BOOTSTRAP.md.failed"),
    ] {
        if !artifact.exists() {
            continue;
        }
        if !bootstrap_file.exists() && !restored {
            fs::rename(&artifact, &bootstrap_file)?;
            restored = true;
        } else {
            let timestamp = crate::rt::state::now_local()
                .format("%Y%m%d_%H%M%S")
                .to_string();
            let name = artifact
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            archive_named_file(dir, &artifact, &format!("{name}.{timestamp}"))?;
        }
    }

    remove_contents(&dir.join("shortterm"))?;
    fs::create_dir_all(dir.join("shortterm"))?;

    let state_dir = dir.join("state");
    if let Ok(entries) = fs::read_dir(&state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("current_session_") && name.ends_with(".json") {
                match fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }

    remove_bootstrap_pending_tasks(dir)?;
    remove_retry_count(dir, retry_counts_file)?;

    let mode = if dir.join("character_sheet.md").exists() {
        "character_sheet"
    } else {
        "interactive"
    };
    let payload = base_state(
        "pending_user_input",
        mode,
        "retry_prepared",
        None,
        "",
        vec![],
        0,
    );
    write_bootstrap_state(dir, payload)?;
    Ok(bootstrap_status(dir))
}

/// v1 `repair_bootstrap_complete` (`core/anima/bootstrap_state.py` 489-540).
pub(crate) fn repair_bootstrap_complete(
    dir: &FsPath,
    retry_counts_file: Option<&FsPath>,
) -> anyhow::Result<Value> {
    if !dir.exists() {
        let name = dir
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        return Err(anyhow::anyhow!("Anima not found: {name}"));
    }

    let mut errors = Vec::new();
    if !file_is_defined(&dir.join("IDENTITY.md")) {
        errors.push(json!("identity_undefined"));
    }
    if !file_is_defined(&dir.join("AGENTS.md")) {
        errors.push(json!("injection_undefined"));
    }
    if !errors.is_empty() {
        let persisted = read_object(&bootstrap_state_path(dir)).unwrap_or_default();
        let payload = base_state(
            "needs_repair",
            "",
            "complete_repair_requires_defined_identity",
            None,
            "",
            errors,
            persisted_retry_count(&persisted),
        );
        write_bootstrap_state(dir, payload)?;
        return Ok(bootstrap_status(dir));
    }

    let mut archived_bootstrap: Vec<Value> = Vec::new();
    let bootstrap_file = dir.join("BOOTSTRAP.md");
    if bootstrap_file.exists() {
        let path = archive_bootstrap_file(dir, &bootstrap_file)?;
        archived_bootstrap.push(Value::String(path.to_string_lossy().to_string()));
    }
    let timestamp = crate::rt::state::now_local()
        .format("%Y%m%d_%H%M%S")
        .to_string();
    for artifact in [
        dir.join("BOOTSTRAP.md.auto_resolved"),
        dir.join("BOOTSTRAP.md.failed"),
    ] {
        if artifact.exists() {
            let artifact_name = artifact
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            let path = archive_named_file(dir, &artifact, &format!("{artifact_name}.{timestamp}"))?;
            archived_bootstrap.push(Value::String(path.to_string_lossy().to_string()));
        }
    }

    let character_sheet = dir.join("character_sheet.md");
    let archived_character_sheet = if character_sheet.exists() {
        Some(
            archive_named_file(
                dir,
                &character_sheet,
                &format!("character_sheet-{timestamp}.md"),
            )?
            .to_string_lossy()
            .to_string(),
        )
    } else {
        None
    };

    remove_bootstrap_pending_tasks(dir)?;
    remove_retry_count(dir, retry_counts_file)?;

    let mut payload = base_state(
        "completed",
        "repaired",
        "completed_after_bootstrap_repair",
        Some(Value::String(crate::rt::state::now_iso())),
        "",
        vec![],
        0,
    );
    if !archived_bootstrap.is_empty()
        && let Some(map) = payload.as_object_mut()
    {
        map.insert(
            "archived_bootstrap_artifacts".into(),
            Value::Array(archived_bootstrap),
        );
    }
    if let Some(path) = archived_character_sheet
        && let Some(map) = payload.as_object_mut()
    {
        map.insert("archived_character_sheet".into(), Value::String(path));
    }
    write_bootstrap_state(dir, payload)?;
    Ok(bootstrap_status(dir))
}

pub(crate) fn process_status(dir: &FsPath) -> Value {
    let bs = bootstrap_status(dir);
    json!({
        "status": "not_found",
        "bootstrap_state": bs,
        "needs_bootstrap": bs.get("needs_bootstrap").cloned().unwrap_or(json!(false)),
        "needs_user_input": bs.get("needs_user_input").cloned().unwrap_or(json!(false)),
        "needs_repair": bs.get("needs_repair").cloned().unwrap_or(json!(false)),
        "needs_background_bootstrap": bs
            .get("needs_background_bootstrap")
            .cloned()
            .unwrap_or(json!(false)),
    })
}

/// v1 `supervisor.get_process_status(name)`: the runtime's entry when this server runs the
/// animas, else the `not_found` entry of an anima with no process (the preview).
pub(crate) fn anima_process_status(a: &App, name: &str, dir: &FsPath) -> Value {
    a.chat
        .process_status(name)
        .unwrap_or_else(|| process_status(dir))
}

fn busy_sidecar(a: &App, name: &str) -> Value {
    let path = a.root.join("run/animas").join(format!("{name}.busy.json"));
    let Some(data) = read_object(&path) else {
        return Value::Null;
    };
    if !truthy(data.get("is_busy")) {
        return Value::Null;
    }
    let lanes = data
        .get("lanes")
        .and_then(Value::as_array)
        .cloned()
        .map(Value::Array)
        .unwrap_or_else(|| json!([]));
    json!({
        "is_busy": true,
        "busy_since": data.get("busy_since").cloned().unwrap_or(Value::Null),
        "last_progress_at": data.get("last_progress_at").cloned().unwrap_or(Value::Null),
        "lanes": lanes,
    })
}

fn appearance(dir: &FsPath) -> Value {
    let path = dir.join("appearance.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Value::Null;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Value::Null;
    };
    if truthy(Some(&value)) {
        value
    } else {
        Value::Null
    }
}

fn image_color(dir: &FsPath) -> Value {
    let text = read_text(&dir.join("IDENTITY.md"));
    if text.is_empty() {
        return Value::Null;
    }
    let Ok(marker_re) = regex::Regex::new(r"(?i)(?:イメージカラー|image[_ ]?color)") else {
        return Value::Null;
    };
    let Ok(hex_re) = regex::Regex::new(r"#([0-9A-Fa-f]{6})") else {
        return Value::Null;
    };
    for line in text.lines() {
        let Some(marker) = marker_re.find(line) else {
            continue;
        };
        if let Some(color) = hex_re.find(&line[marker.end()..]) {
            return json!(color.as_str());
        }
    }
    Value::Null
}

fn host_readable_stems(
    dir: &FsPath,
    anima_dir: &FsPath,
    data_dir: &FsPath,
    reverse: bool,
) -> Vec<Value> {
    crate::rt::prompt::readers::host_readable_glob_md(dir, anima_dir, data_dir, reverse)
        .iter()
        .filter_map(|path| path.file_stem().and_then(|s| s.to_str()))
        .map(|stem| json!(stem))
        .collect()
}

async fn list(State(a): State<Shared>) -> Out {
    let enabled_names = crate::rt::paths::enabled_anima_names_in(&a.root);
    let config =
        crate::rt::config::load_config(a.root.join("config.json")).map_err(|_| internal())?;
    let mut result = Vec::new();
    for name in enabled_names {
        let dir = a.root.join("animas").join(&name);
        if !dir.join("IDENTITY.md").exists() {
            continue;
        }
        let mut model = Value::Null;
        let mut supervisor = Value::Null;
        let mut speciality = Value::Null;
        let mut role = Value::Null;
        let mut department = json!("");
        let mut title = json!("");
        let mut company = json!("");
        let mut enabled = true;
        if let Ok((resolved, _)) =
            crate::rt::config::resolve_anima_config(&config, &name, Some(&dir))
        {
            model = json!(resolved.model);
            supervisor = resolved
                .supervisor
                .map(Value::String)
                .unwrap_or(Value::Null);
            speciality = resolved
                .speciality
                .map(Value::String)
                .unwrap_or(Value::Null);
            if let Some(status) = read_object(&dir.join("status.json")) {
                role = status.get("role").cloned().unwrap_or(Value::Null);
                department = status.get("department").cloned().unwrap_or(json!(""));
                title = status.get("title").cloned().unwrap_or(json!(""));
                company = status.get("company").cloned().unwrap_or(json!(""));
                enabled = match status.get("enabled") {
                    Some(value) => truthy(Some(value)),
                    None => true,
                };
            }
        }
        // v1 `proc_status.get(key, default)` per field (server/routes/animas.py 156-170).
        let ps = anima_process_status(&a, &name, &dir);
        let field = |key: &str, default: Value| ps.get(key).cloned().unwrap_or(default);
        let subprocesses = match ps.get("subprocesses") {
            Some(value) if truthy(Some(value)) => value.clone(),
            _ => json!([]),
        };
        result.push(json!({
            "name": name,
            "status": field("status", json!("unknown")),
            "bootstrapping": field("bootstrapping", json!(false)),
            "bootstrap_state": field("bootstrap_state", json!({})),
            "needs_bootstrap": field("needs_bootstrap", json!(false)),
            "needs_user_input": field("needs_user_input", json!(false)),
            "needs_repair": field("needs_repair", json!(false)),
            "needs_background_bootstrap": field("needs_background_bootstrap", json!(false)),
            "pid": field("pid", Value::Null),
            "process_count": field("process_count", Value::Null),
            "subprocesses": subprocesses,
            "uptime_sec": field("uptime_sec", Value::Null),
            "last_busy_since": field("last_busy_since", Value::Null),
            "busy": busy_sidecar(&a, &name),
            "appearance": appearance(&dir),
            "image_color": image_color(&dir),
            "supervisor": supervisor,
            "speciality": speciality,
            "role": role,
            "model": model,
            "department": department,
            "title": title,
            "company": company,
            "enabled": enabled,
        }));
    }
    Ok(Json(Value::Array(result)))
}

async fn detail(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = a.root.join("animas").join(&name);
    if !dir.exists() {
        return Err(not_found(&name));
    }
    let identity = crate::rt::prompt::readers::read_identity(&dir, &a.root);
    let soul = crate::rt::prompt::readers::read_soul(&dir, &a.root);
    let injection = crate::rt::prompt::readers::read_injection(&dir, &a.root);
    let state = crate::rt::prompt::readers::read_current_state(&dir, &a.root);
    Ok(Json(json!({
        "status": anima_process_status(&a, &name, &dir),
        "identity": identity,
        "soul": soul,
        "injection": injection,
        "state": state,
        "knowledge_files": host_readable_stems(&dir.join("knowledge"), &dir, &a.root, false),
        "episode_files": host_readable_stems(&dir.join("episodes"), &dir, &a.root, true),
        "procedure_files": host_readable_stems(&dir.join("procedures"), &dir, &a.root, false),
    })))
}

fn validate_anima_name(name: &str) -> Result<(), (StatusCode, Json<Value>)> {
    if name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.is_empty()
        || name == "."
    {
        return Err(bad("Invalid anima name"));
    }
    Ok(())
}

async fn summary(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    validate_anima_name(&name)?;
    let animas = a.root.join("animas");
    let dir = animas.join(&name);
    if !dir.is_dir() {
        return Err(not_found(&name));
    }
    if let (Ok(canon), Ok(animas_canon)) = (dir.canonicalize(), animas.canonicalize())
        && !canon.starts_with(&animas_canon)
    {
        return Err(bad("Invalid anima path"));
    }
    let status = read_object(&dir.join("status.json")).unwrap_or_default();
    let display_name = status
        .get("display_name")
        .filter(|value| truthy(Some(value)))
        .cloned()
        .unwrap_or_else(|| json!(name));
    let model = status.get("model").cloned().unwrap_or(Value::Null);
    let role = status.get("role").cloned().unwrap_or(Value::Null);
    let enabled = match status.get("enabled") {
        Some(value) => truthy(Some(value)),
        None => true,
    };
    // v1 `proc_status.get(key, default)` per field (server/routes/animas.py 253-262).
    let ps = anima_process_status(&a, &name, &dir);
    let field = |key: &str, default: Value| ps.get(key).cloned().unwrap_or(default);
    Ok(Json(json!({
        "name": name,
        "display_name": display_name,
        "status": {
            "status": field("status", json!("unknown")),
            "bootstrapping": field("bootstrapping", json!(false)),
            "needs_bootstrap": field("needs_bootstrap", json!(false)),
            "needs_user_input": field("needs_user_input", json!(false)),
            "needs_repair": field("needs_repair", json!(false)),
            "needs_background_bootstrap": field("needs_background_bootstrap", json!(false)),
            "active_label": field("active_label", Value::Null),
        },
        "busy": busy_sidecar(&a, &name),
        "model": model,
        "role": role,
        "enabled": enabled,
    })))
}

fn dir_stats(directory: &FsPath) -> Value {
    if !directory.exists() {
        return json!({"count": 0, "total_bytes": 0});
    }
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let path = entry.path();
        // v1 `Path.glob("*.md")`: the name matches `*.md` (including `.md` itself).
        let is_md = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".md"));
        if !is_md {
            continue;
        }
        // v1 `f.stat()` follows symlinks.
        if let Ok(meta) = fs::metadata(&path) {
            count += 1;
            total_bytes += meta.len();
        }
    }
    json!({"count": count, "total_bytes": total_bytes})
}

async fn memory_stats(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = a.root.join("animas").join(&name);
    if !dir.exists() {
        return Err(not_found(&name));
    }
    Ok(Json(json!({
        "anima": name,
        "episodes": dir_stats(&dir.join("episodes")),
        "knowledge": dir_stats(&dir.join("knowledge")),
        "procedures": dir_stats(&dir.join("procedures")),
    })))
}

/// The username v1's routes see (`_request_username`, server/routes/channels.py:192-196):
/// `request.state.user.username`, or `"human"` when auth_guard left the request anonymous
/// (for example `local_trust` and whitelisted/public paths).
pub(crate) fn request_username(user: Option<&crate::auth::RequestUser>) -> String {
    user.map(|user| user.username.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("human")
        .to_string()
}

async fn auth_me(
    State(a): State<Shared>,
    request_user: Option<axum::extract::Extension<crate::auth::RequestUser>>,
) -> Out {
    let config = crate::auth::load_auth(&a.root).map_err(|_| internal())?;
    let request_user = request_user.as_deref();
    let owner_fallback = if request_user.is_none() && config.auth_mode == "local_trust" {
        config.owner.as_ref()
    } else {
        None
    };
    let out = crate::auth::auth_me_json(&config, owner_fallback, request_user).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Not authenticated"})),
        )
    })?;
    Ok(Json(Value::Object(out)))
}

fn raw_config(a: &App) -> Option<Map<String, Value>> {
    read_object(&a.root.join("config.json"))
}

fn hub_config(a: &App) -> Option<Map<String, Value>> {
    raw_config(a)?
        .get("hub")
        .and_then(Value::as_object)
        .cloned()
}

fn hub_enabled(a: &App) -> bool {
    hub_config(a)
        .and_then(|hub| hub.get("enabled").cloned())
        .is_some_and(|value| truthy(Some(&value)))
}

fn valid_board_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    name.chars().count() <= 31
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

async fn hub_info(State(a): State<Shared>) -> Out {
    let Some(hub) = hub_config(&a) else {
        return Ok(Json(json!({"enabled": false})));
    };
    if !hub.get("enabled").is_some_and(|value| truthy(Some(value))) {
        return Ok(Json(json!({"enabled": false})));
    }
    let board = hub
        .get("board")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("hub")
        .to_string();
    let mut boards = vec![board.clone()];
    let mut seen = BTreeSet::from([board.clone()]);
    if let Some(extra) = hub.get("extra_boards").and_then(Value::as_array) {
        for item in extra {
            let Some(raw) = item.as_str() else {
                continue;
            };
            let name = raw.trim();
            if name.is_empty() || seen.contains(name) || !valid_board_name(name) {
                continue;
            }
            seen.insert(name.to_string());
            boards.push(name.to_string());
        }
    }
    let company = hub
        .get("company")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let timeline_enabled = hub
        .get("timeline_enabled")
        .is_some_and(|value| truthy(Some(value)));
    Ok(Json(json!({
        "enabled": true,
        "board": board,
        "boards": boards,
        "company": company,
        "timeline_enabled": timeline_enabled,
        "unread": 0,
    })))
}

fn non_empty_trimmed(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn valid_member_route(value: Option<&Value>) -> Result<Option<String>, ()> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(route) = value.as_object() else {
        return Err(());
    };
    let Some(route_type) = non_empty_trimmed(route.get("type")) else {
        return Err(());
    };
    match route_type.as_str() {
        "webhook" => {
            if non_empty_trimmed(route.get("url_ref")).is_none()
                || non_empty_trimmed(route.get("key_ref")).is_none()
            {
                return Err(());
            }
        }
        "poll" => {}
        _ => return Err(()),
    }
    Ok(Some(route_type))
}

fn valid_expect_every(value: Option<&Value>) -> Result<Option<String>, ()> {
    let Some(expect) = non_empty_trimmed(value) else {
        return Ok(None);
    };
    let mut chars = expect.chars();
    let Some(first) = chars.next() else {
        return Ok(None);
    };
    if !('1'..='9').contains(&first) {
        return Err(());
    }
    let rest: Vec<char> = chars.collect();
    if rest.is_empty() {
        return Err(());
    }
    let (digits, unit) = rest.split_at(rest.len() - 1);
    if digits.iter().any(|ch| !ch.is_ascii_digit()) {
        return Err(());
    }
    if !matches!(unit[0], 'm' | 'h' | 'd') {
        return Err(());
    }
    Ok(Some(expect))
}

fn valid_member_id(id: &str) -> bool {
    let count = id.chars().count();
    if !(2..=32).contains(&count) {
        return false;
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

struct HubMember {
    id: String,
    display_name: String,
    kind: String,
    enabled: bool,
    route_type: Option<String>,
    expect_every: Option<String>,
}

fn parse_member(data: &Map<String, Value>) -> Option<HubMember> {
    let id = non_empty_trimmed(data.get("id"))?;
    if !valid_member_id(&id) {
        return None;
    }
    let display_name = non_empty_trimmed(data.get("display_name")).unwrap_or_else(|| id.clone());
    let kind = non_empty_trimmed(data.get("kind")).unwrap_or_else(|| "vendor_bot".to_string());
    let company = non_empty_trimmed(data.get("company"))?;
    let _ = company;
    let token = non_empty_trimmed(data.get("token_sha256")).unwrap_or_default();
    if !token.is_empty() && !valid_sha256(&token) {
        return None;
    }
    let route_type = valid_member_route(data.get("message_route")).ok()?;
    let expect_every = valid_expect_every(data.get("expect_every")).ok()?;
    let enabled = match data.get("enabled") {
        Some(value) => truthy(Some(value)),
        None => true,
    };
    Some(HubMember {
        id,
        display_name,
        kind,
        enabled,
        route_type,
        expect_every,
    })
}

fn member_state(shared: &FsPath, id: &str) -> Map<String, Value> {
    read_object(&shared.join("hub/state").join(format!("{id}.json"))).unwrap_or_default()
}

fn parse_iso(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(&value.replace('Z', "+00:00"))
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

fn expect_every_seconds(value: &str) -> Option<i64> {
    let amount: i64 = value[..value.len().saturating_sub(1)].parse().ok()?;
    let multiplier = match value.as_bytes().last().copied()? {
        b'm' => 60,
        b'h' => 3600,
        b'd' => 86400,
        _ => return None,
    };
    Some(amount * multiplier)
}

fn member_overdue(shared: &FsPath, member: &HubMember, path: &FsPath) -> bool {
    if !member.enabled {
        return false;
    }
    let Some(expect) = member.expect_every.as_deref() else {
        return false;
    };
    let Some(expected) = expect_every_seconds(expect) else {
        return false;
    };
    let state = member_state(shared, &member.id);
    let last_seen = state
        .get("last_seen")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let effective = if let Some(seen) = last_seen {
        seen.to_string()
    } else {
        let Ok(modified) = fs::metadata(path).and_then(|m| m.modified()) else {
            return false;
        };
        let since_epoch = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        chrono::DateTime::<chrono::Utc>::from_timestamp(
            since_epoch.as_secs() as i64,
            since_epoch.subsec_nanos(),
        )
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
    };
    let Some(seen_at) = parse_iso(&effective) else {
        return false;
    };
    (chrono::Utc::now() - seen_at).num_seconds() > expected
}

/// v1 `hub_member_avatar` (`server/routes/hub.py` 93-100): the stored PNG
/// (`core/hub/avatar.py` `avatar_path`), 404 `not_found` for a bad id, a disabled hub or no file.
async fn hub_member_avatar(
    State(a): State<Shared>,
    Path(member_id): Path<String>,
) -> axum::response::Response {
    let not_found =
        || (StatusCode::NOT_FOUND, Json(json!({"detail": "not_found"}))).into_response();
    if !valid_member_id(&member_id) || !hub_enabled(&a) {
        return not_found();
    }
    let path = a
        .root
        .join("shared")
        .join("hub")
        .join("avatars")
        .join(format!("{member_id}.png"));
    let read = tokio::task::spawn_blocking(move || {
        if path.is_file() {
            fs::read(&path).ok()
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten();
    match read {
        Some(bytes) => ([(header::CONTENT_TYPE, "image/png")], bytes).into_response(),
        None => not_found(),
    }
}

async fn hub_members(State(a): State<Shared>) -> Out {
    if !hub_enabled(&a) {
        return Ok(Json(json!([])));
    }
    let shared = a.root.join("shared");
    let directory = shared.join("hub/members");
    if !directory.is_dir() {
        return Ok(Json(json!([])));
    }
    let anima_names: BTreeSet<String> = fs::read_dir(a.root.join("animas"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    let mut files: Vec<std::path::PathBuf> = fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let mut result = Vec::new();
    for path in files {
        let Some(data) = read_object(&path) else {
            continue;
        };
        let Some(member) = parse_member(&data) else {
            continue;
        };
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if member.id != stem || member.id == "all" || member.id == "human" {
            continue;
        }
        if anima_names.contains(&member.id) {
            continue;
        }
        let avatar_path = shared
            .join("hub/avatars")
            .join(format!("{}.png", member.id));
        let avatar_url = match fs::metadata(&avatar_path) {
            Ok(meta) if meta.is_file() => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                Some(format!("/api/hub/members/{}/avatar?v={mtime}", member.id))
            }
            _ => None,
        };
        let state = member_state(&shared, &member.id);
        let last_seen = state
            .get("last_seen")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let overdue = member_overdue(&shared, &member, &path);
        result.push(json!({
            "id": member.id,
            "display_name": member.display_name,
            "kind": member.kind,
            "enabled": member.enabled,
            "avatar_url": avatar_url,
            "route_type": member.route_type,
            "expect_every": member.expect_every,
            "last_seen": last_seen,
            "overdue": overdue,
        }));
    }
    Ok(Json(Value::Array(result)))
}

fn mask_secrets(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), mask_value(key, item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(mask_secrets).collect()),
        other => other.clone(),
    }
}

fn mask_value(key: &str, value: &Value) -> Value {
    if let Value::String(text) = value {
        let lower = key.to_lowercase();
        if lower.contains("key")
            || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("password")
        {
            if text.is_empty() {
                return value.clone();
            }
            let chars: Vec<char> = text.chars().collect();
            if chars.len() > 8 {
                let start: String = chars.iter().take(3).collect();
                let end: String = chars[chars.len() - 4..].iter().collect();
                return json!(format!("{start}...{end}"));
            }
            return json!("***");
        }
    }
    match value {
        Value::Object(_) | Value::Array(_) => mask_secrets(value),
        other => other.clone(),
    }
}

async fn system_config(State(a): State<Shared>) -> Out {
    let path = a.root.join("config.json");
    if !path.exists() {
        return Err(fail(StatusCode::NOT_FOUND, "Config file not found"));
    }
    let text = fs::read_to_string(&path).map_err(|_| internal())?;
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Invalid config JSON: {e}"),
        )
    })?;
    Ok(Json(mask_secrets(&value)))
}

#[cfg(test)]
mod request_username_tests {
    use super::*;

    fn user(username: &str) -> crate::auth::RequestUser {
        crate::auth::RequestUser {
            username: username.to_string(),
            display_name: String::new(),
            bio: String::new(),
            role: "user".to_string(),
            has_password: false,
            auth_via: "session".to_string(),
        }
    }

    #[test]
    fn request_user_username_or_human_like_v1() {
        assert_eq!(request_username(None), "human");
        assert_eq!(request_username(Some(&user(""))), "human");
        assert_eq!(request_username(Some(&user("member"))), "member");
    }
}

/// v1 `GET /api/messages/{message_id}` (`server/routes/internal.py` 360-394): the stored inbox
/// message, looked up in each anima's inbox (sorted by name), `processed/` before the inbox root.
async fn stored_message(
    State(a): State<Shared>,
    Path(message_id): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Starlette routes on the decoded path, so an encoded slash never reaches v1's handler:
    // `{message_id}` does not match and the router answers its own 404.
    if message_id.contains('/') {
        return fail(StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    if message_id.contains('\\') || message_id.contains("..") {
        return bad("Invalid message_id").into_response();
    }
    let inbox_root = a.root.join("shared").join("inbox");
    let found =
        tokio::task::spawn_blocking(move || find_stored_message(&inbox_root, &message_id)).await;
    match found {
        Ok(Ok(Some(value))) => Json(value).into_response(),
        Ok(Ok(None)) => fail(StatusCode::NOT_FOUND, "Message not found").into_response(),
        // v1 lets read and JSON errors escape: Starlette answers a plain 500.
        Ok(Err(_)) | Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            "Internal Server Error",
        )
            .into_response(),
    }
}

fn find_stored_message(inbox_root: &FsPath, message_id: &str) -> anyhow::Result<Option<Value>> {
    if !inbox_root.is_dir() {
        return Ok(None);
    }
    let mut boxes: Vec<std::path::PathBuf> = fs::read_dir(inbox_root)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<_, _>>()?;
    boxes.sort();
    let filename = format!("{message_id}.json");
    for anima_inbox in boxes {
        if !anima_inbox.is_dir() {
            continue;
        }
        for candidate in [
            anima_inbox.join("processed").join(&filename),
            anima_inbox.join(&filename),
        ] {
            if candidate.is_file() {
                let text = fs::read_to_string(&candidate)?;
                return Ok(Some(serde_json::from_str(&text)?));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod stored_message_tests {
    use super::find_stored_message;

    #[test]
    fn broken_json_is_an_error_and_missing_root_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("inbox");
        assert!(find_stored_message(&root, "m").unwrap().is_none());
        std::fs::create_dir_all(root.join("alice")).unwrap();
        std::fs::write(root.join("alice").join("m.json"), "{not json").unwrap();
        assert!(find_stored_message(&root, "m").is_err());
    }
}
