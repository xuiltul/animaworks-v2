//! Root-owned settings writers and bootstrap/icon helpers.
//! Ports v1 `core/anima/settings_store.py`, `core/platform/process_role.py`,
//! `core/config/model_config.py` (status model updates),
//! `core/anima/bootstrap_state.py` (`get_bootstrap_status`), and
//! `core/integrations/_anima_icon_url.py` (persistence).
use crate::rt::config::{
    Config, config_path, load_config, resolve_execution_mode_in, update_config_at,
};
use crate::rt::locks::{locked_path, sibling_lock_path};
use crate::rt::runtime::fallback::infer_mode_s_auth;
use crate::rt::runtime::supervisor::server_pid::is_server_running;
use crate::rt::state::{
    JsonWriteOptions, UpdateJsonOptions, atomic_write_json_opts, atomic_write_text, now_iso,
    python_json_error, serialize_json_compact,
};
use serde_json::{Map, Value};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const PROCESS_ROLE_ENV: &str = "ANIMAWORKS_PROCESS_ROLE";
pub const IDENTITY_FILE: &str = "IDENTITY.md";
pub const SOUL_FILE: &str = "SOUL.md";
pub const AGENTS_FILE: &str = "AGENTS.md";
pub const BOOTSTRAP_FILE: &str = "BOOTSTRAP.md";
pub const ICON_URL_TEMPLATE_ENV_KEY: &str = "ICON_URL_TEMPLATE";
pub const ICON_URL_TEMPLATE_CONFIG_KEY: &str = "icon_url_template";
pub const ICON_PATH_TEMPLATE_CONFIG_KEY: &str = "icon_path_template";
pub const DEFAULT_INTERNAL_ICON_PATH_TEMPLATE: &str = "/api/animas/{name}/assets/icon.png";
pub const DEFAULT_INTERNAL_ICON_PATH_TEMPLATE_REALISTIC: &str =
    "/api/animas/{name}/assets/icon_realistic.png";

/// Error carrying the Python exception category used by route error mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    /// `ValueError` (not JSONDecodeError).
    Value(String),
    /// `json.JSONDecodeError` (subclass of ValueError / OSError).
    Json(String),
    /// `FileNotFoundError` (subclass of OSError).
    NotFound(String),
    /// `OSError` / `PermissionError` / `IsADirectoryError` / ...
    Os(String),
    /// Any other exception.
    Other(String),
}

impl SettingsError {
    pub fn detail(&self) -> &str {
        match self {
            Self::Value(s) | Self::Json(s) | Self::NotFound(s) | Self::Os(s) | Self::Other(s) => s,
        }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.detail())
    }
}

impl std::error::Error for SettingsError {}

/// v1 `os.path.abspath` (lexical normalization, no symlink resolution).
fn lexical_abspath(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Port of v1 `core.platform.process_role.assert_settings_write_allowed`.
pub fn assert_settings_write_allowed(
    path: Option<&Path>,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    if role != "root" && role != "cli" {
        return Err(SettingsError::Os(format!(
            "Process role '{role}' cannot write root-owned settings"
        )));
    }
    if role == "cli" {
        let data_dir = if let Some(path) = path {
            let target = lexical_abspath(path);
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name == "config.json" {
                target.parent().map(Path::to_path_buf).unwrap_or_default()
            } else if [
                "status.json",
                IDENTITY_FILE,
                SOUL_FILE,
                AGENTS_FILE,
                "permissions.json",
            ]
            .contains(&name)
            {
                let anima_dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
                if anima_dir
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("animas")
                {
                    anima_dir
                        .parent()
                        .and_then(|p| p.parent())
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| fallback_data_dir.to_path_buf())
                } else {
                    fallback_data_dir.to_path_buf()
                }
            } else {
                fallback_data_dir.to_path_buf()
            }
        } else {
            fallback_data_dir.to_path_buf()
        };
        if is_server_running(&data_dir) {
            return Err(SettingsError::Os(
                "CLI cannot write root-owned settings while the server is running".to_string(),
            ));
        }
    }
    Ok(())
}

pub fn settings_server_running(data_dir: &Path) -> bool {
    is_server_running(data_dir)
}

fn python_os_message(err: &std::io::Error, path: &Path) -> String {
    let display = path.display();
    let message = match err.raw_os_error() {
        Some(2) => "[Errno 2] No such file or directory".to_string(),
        Some(13) => "[Errno 13] Permission denied".to_string(),
        Some(17) => "[Errno 17] File exists".to_string(),
        Some(20) => "[Errno 20] Not a directory".to_string(),
        Some(21) => "[Errno 21] Is a directory".to_string(),
        Some(30) => "[Errno 30] Read-only file system".to_string(),
        Some(5) => "[Errno 5] Input/output error".to_string(),
        Some(code) => format!("[Errno {code}] {err}"),
        None => err.to_string(),
    };
    format!("{message}: '{display}'")
}

pub fn python_os_error(err: &std::io::Error, path: &Path) -> String {
    python_os_message(err, path)
}

fn io_error_in(err: &anyhow::Error, path: &Path) -> Option<SettingsError> {
    err.chain()
        .find_map(|source| source.downcast_ref::<std::io::Error>())
        .map(|io| SettingsError::Os(python_os_message(io, path)))
}

fn classify_update_json_error(err: anyhow::Error, path: &Path) -> SettingsError {
    let text = err.to_string();
    if text.contains("Expected a JSON object in") {
        return SettingsError::Value(text);
    }
    if let Some(source) = err
        .chain()
        .find_map(|source| source.downcast_ref::<serde_json::Error>())
    {
        return SettingsError::Json(python_json_error(source, ""));
    }
    if let Some(error) = io_error_in(&err, path) {
        return error;
    }
    SettingsError::Other(text)
}

fn locked_update_json<F>(
    path: &Path,
    options: &UpdateJsonOptions,
    callback: F,
) -> Result<Map<String, Value>, SettingsError>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).map_err(|e| SettingsError::Os(python_os_message(&e, parent)))?;
    }
    let lock_path = sibling_lock_path(path);
    let _guard = locked_path(&lock_path, true, true, true, false)
        .map_err(|e| classify_update_json_error(e, path))?;
    let existed = path.exists();
    let mut current = if existed {
        let mut text = String::new();
        fs::File::open(path)
            .and_then(|mut file| file.read_to_string(&mut text))
            .map_err(|e| SettingsError::Os(python_os_message(&e, path)))?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| SettingsError::Json(python_json_error(&e, &text)))?;
        match parsed {
            Value::Object(map) => map,
            _ => {
                return Err(SettingsError::Value(format!(
                    "Expected a JSON object in {}",
                    path.display()
                )));
            }
        }
    } else {
        Map::new()
    };
    let original = current.clone();
    callback(&mut current);
    let updated = Value::Object(current);
    let original_value = Value::Object(original);
    if options.always_write || updated != original_value || (options.write_if_missing && !existed) {
        let opts = JsonWriteOptions {
            mode: options.mode,
            ..JsonWriteOptions::default()
        };
        atomic_write_json_opts(path, &updated, &opts).map_err(|e| {
            io_error_in(&e, path).unwrap_or_else(|| classify_update_json_error(e, path))
        })?;
    }
    match updated {
        Value::Object(map) => Ok(map),
        _ => unreachable!("locked update keeps an object"),
    }
}

/// Port of v1 `settings_store.update_status`.
pub fn update_status<F>(
    anima_dir: &Path,
    fallback_data_dir: &Path,
    role: &str,
    callback: F,
) -> Result<Map<String, Value>, SettingsError>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let path = anima_dir.join("status.json");
    assert_settings_write_allowed(Some(&path), fallback_data_dir, role)?;
    locked_update_json(&path, &UpdateJsonOptions::new(None, false, true), callback)
}

pub fn update_config_file<F>(
    config_path: &Path,
    fallback_data_dir: &Path,
    role: &str,
    callback: F,
) -> Result<Config, SettingsError>
where
    F: FnOnce(&mut Config),
{
    assert_settings_write_allowed(Some(config_path), fallback_data_dir, role)?;
    update_config_at(config_path, |config| {
        callback(config);
        Ok(())
    })
    .map_err(|e| {
        if let Some(source) = e
            .chain()
            .find_map(|source| source.downcast_ref::<serde_json::Error>())
        {
            return SettingsError::Json(python_json_error(source, ""));
        }
        let text = e.to_string();
        if text.contains("Expected a JSON object in") {
            return SettingsError::Value(text);
        }
        if let Some(error) = io_error_in(&e, config_path) {
            return error;
        }
        SettingsError::Other(text)
    })
}

fn write_text_setting(
    path: &Path,
    content: &str,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    assert_settings_write_allowed(Some(path), fallback_data_dir, role)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| SettingsError::Os(python_os_message(&e, parent)))?;
    }
    let lock_path = path.with_file_name(format!(
        "{}.lock",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("setting")
    ));
    let _guard = locked_path(&lock_path, true, true, true, false).map_err(|e| {
        io_error_in(&e, &lock_path).unwrap_or_else(|| classify_update_json_error(e, &lock_path))
    })?;
    atomic_write_text(path, content, None, false)
        .map_err(|e| io_error_in(&e, path).unwrap_or_else(|| classify_update_json_error(e, path)))
}

pub fn write_identity(
    anima_dir: &Path,
    content: &str,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    write_text_setting(
        &anima_dir.join(IDENTITY_FILE),
        content,
        fallback_data_dir,
        role,
    )
}

pub fn write_soul(
    anima_dir: &Path,
    content: &str,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    write_text_setting(&anima_dir.join(SOUL_FILE), content, fallback_data_dir, role)
}

pub fn write_agents(
    anima_dir: &Path,
    content: &str,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    write_text_setting(
        &anima_dir.join(AGENTS_FILE),
        content,
        fallback_data_dir,
        role,
    )
}

pub fn write_injection(
    anima_dir: &Path,
    content: &str,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    write_agents(anima_dir, content, fallback_data_dir, role)
}

/// Port of v1 `settings_store.write_permissions`.
pub fn write_permissions(
    anima_dir: &Path,
    permissions: &Map<String, Value>,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    let path = anima_dir.join("permissions.json");
    assert_settings_write_allowed(Some(&path), fallback_data_dir, role)?;
    let payload = Value::Object(permissions.clone());
    let _ = serialize_json_compact(&payload);
    locked_update_json(
        &path,
        &UpdateJsonOptions::new(None, true, true),
        move |current| {
            *current = permissions.clone();
        },
    )?;
    Ok(())
}

/// v1 `update_status_model` (model_config.py:675-708).
///
/// `background_model` / `background_credential`: `None` leaves unchanged,
/// `Some("")` removes the key, any other `Some(value)` sets it.
pub fn update_status_model(
    anima_dir: &Path,
    fallback_data_dir: &Path,
    model: Option<&str>,
    credential: Option<&str>,
    background_model: Option<&str>,
    background_credential: Option<&str>,
    role: &str,
) -> Result<(), SettingsError> {
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return Err(SettingsError::NotFound(format!(
            "status.json not found: {}",
            status_path.display()
        )));
    }
    let model = model.map(str::to_string);
    let credential = credential.map(str::to_string);
    let background_model = background_model.map(str::to_string);
    let background_credential = background_credential.map(str::to_string);
    update_status(anima_dir, fallback_data_dir, role, move |data| {
        if let Some(model) = &model {
            data.insert("model".into(), Value::String(model.clone()));
        }
        if let Some(credential) = &credential {
            data.insert("credential".into(), Value::String(credential.clone()));
        }
        if let Some(background_model) = &background_model {
            if background_model.is_empty() {
                data.shift_remove("background_model");
            } else {
                data.insert(
                    "background_model".into(),
                    Value::String(background_model.clone()),
                );
            }
        }
        if let Some(background_credential) = &background_credential {
            if background_credential.is_empty() {
                data.shift_remove("background_credential");
            } else {
                data.insert(
                    "background_credential".into(),
                    Value::String(background_credential.clone()),
                );
            }
        }
    })?;
    Ok(())
}

fn model_family(model: &str) -> &str {
    if model.starts_with("claude-") || model == "claude" {
        return "claude";
    }
    if let Some((prefix, _)) = model.split_once('/') {
        return prefix;
    }
    model
}

fn family_credential(family: &str) -> Option<&'static str> {
    match family {
        "anthropic" | "claude" | "bedrock" | "cursor" => Some("anthropic"),
        "openai" | "codex" => Some("openai"),
        "ollama" => Some("ollama"),
        "google" => Some("google"),
        "vertex_ai" => Some("vertex_ai"),
        "gemini" => Some("gemini"),
        "grok" | "xai" => Some("grok"),
        "agy" => Some("google"),
        "azure" => Some("azure"),
        _ => None,
    }
}

/// Port of v1 `smart_update_model` (`core/config/model_config.py:774-863`).
pub fn smart_update_model(
    anima_dir: &Path,
    data_dir: &Path,
    model: &str,
    credential: Option<&str>,
    role: &str,
) -> Result<Map<String, Value>, SettingsError> {
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return Err(SettingsError::NotFound(format!(
            "status.json not found: {}",
            status_path.display()
        )));
    }
    let config = load_config(config_path(Some(data_dir)))
        .map_err(|e| SettingsError::Other(e.to_string()))?;
    let new_family = model_family(model).to_string();
    let next_mode = resolve_execution_mode_in(&config, model, None, data_dir);
    let new_family_for_callback = new_family.clone();
    let next_mode_for_callback = next_mode.clone();
    let config_for_callback = config.clone();
    let explicit_credential = credential.map(str::to_string);
    let mut result = Map::new();
    let result_ref = &mut result;
    let mut callback_error: Option<String> = None;
    let error_ref = &mut callback_error;
    update_status(anima_dir, data_dir, role, move |data| {
        let old_value = data
            .get("model")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let old_model = match &old_value {
            Value::String(text) => text.clone(),
            other => {
                let type_name = match other {
                    Value::Null => "NoneType",
                    Value::Bool(_) => "bool",
                    Value::Number(number) if number.is_i64() || number.is_u64() => "int",
                    Value::Number(_) => "float",
                    Value::Array(_) => "list",
                    Value::Object(_) => "dict",
                    Value::String(_) => unreachable!(),
                };
                *error_ref = Some(format!(
                    "'{type_name}' object has no attribute 'startswith'"
                ));
                return;
            }
        };
        let family_changed = model_family(&old_model) != new_family_for_callback;
        data.insert("model".into(), Value::String(model.to_string()));
        data.insert(
            "execution_mode".into(),
            Value::String(next_mode_for_callback.clone()),
        );
        if let Some(credential) = &explicit_credential {
            data.insert("credential".into(), Value::String(credential.clone()));
        } else if family_changed {
            let mapped = family_credential(&new_family_for_callback)
                .filter(|name| config_for_callback.credentials.contains_key(*name))
                .map(str::to_string);
            if let Some(mapped) = mapped {
                data.insert("credential".into(), Value::String(mapped));
            } else if !config_for_callback.anima_defaults.credential.is_empty() {
                data.insert(
                    "credential".into(),
                    Value::String(config_for_callback.anima_defaults.credential.clone()),
                );
            }
        }
        let next_credential = data
            .get("credential")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let credential_name = next_credential.as_str().unwrap_or("");
        if next_mode_for_callback == "S" && !credential_truthy(&next_credential) {
            data.shift_remove("mode_s_auth");
        } else if next_mode_for_callback == "S" {
            let inferred = infer_mode_s_auth("S", credential_name, &config_for_callback);
            if let Some(auth) = inferred.filter(|v| !v.is_empty()) {
                data.insert("mode_s_auth".into(), Value::String(auth));
            } else {
                data.shift_remove("mode_s_auth");
            }
        } else {
            data.shift_remove("mode_s_auth");
        }
        let mut cleared = Vec::new();
        if family_changed && explicit_credential.is_none() {
            for field in ["thinking", "max_tokens"] {
                if data.shift_remove(field).is_some() {
                    cleared.push(Value::String(field.to_string()));
                }
            }
        }
        result_ref.insert("model".into(), Value::String(model.to_string()));
        result_ref.insert("credential".into(), next_credential);
        result_ref.insert(
            "execution_mode".into(),
            Value::String(next_mode_for_callback.clone()),
        );
        result_ref.insert(
            "mode_s_auth".into(),
            data.get("mode_s_auth").cloned().unwrap_or(Value::Null),
        );
        result_ref.insert("family_changed".into(), Value::Bool(family_changed));
        result_ref.insert("cleared_fields".into(), Value::Array(cleared));
    })?;
    if let Some(message) = callback_error {
        return Err(SettingsError::Other(message));
    }
    Ok(result)
}

fn credential_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

// ── Bootstrap status ────────────────────────────────────────────────────────

const STATE_PENDING_USER_INPUT: &str = "pending_user_input";
const STATE_RUNNING: &str = "running";
const STATE_COMPLETED: &str = "completed";
const STATE_FAILED: &str = "failed";
const STATE_NEEDS_REPAIR: &str = "needs_repair";
const UNDEFINED_MARKERS: [&str; 2] = ["未定義", "undefined"];

fn bootstrap_state_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("bootstrap_state.json")
}

fn bootstrap_artifacts(anima_dir: &Path) -> [PathBuf; 2] {
    [
        anima_dir.join(format!("{BOOTSTRAP_FILE}.auto_resolved")),
        anima_dir.join(format!("{BOOTSTRAP_FILE}.failed")),
    ]
}

fn read_json_object_tolerant(path: &Path) -> Map<String, Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn read_bootstrap_state(anima_dir: &Path) -> Map<String, Value> {
    read_json_object_tolerant(&bootstrap_state_path(anima_dir))
}

fn py_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => {
            if n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(Value::Array(a)) => {
            if a.is_empty() {
                String::new()
            } else {
                serialize_json_compact(value.unwrap())
            }
        }
        Some(Value::Object(o)) => {
            if o.is_empty() {
                String::new()
            } else {
                serialize_json_compact(value.unwrap())
            }
        }
    }
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn py_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

fn py_list(value: Option<&Value>) -> Vec<Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(s)) if s.is_empty() => Vec::new(),
        Some(Value::String(s)) => s.chars().map(|c| Value::String(c.to_string())).collect(),
        Some(Value::Object(o)) => o.keys().cloned().map(Value::String).collect(),
        Some(Value::Number(n)) => vec![Value::Number(n.clone())],
        Some(Value::Bool(_)) => Vec::new(),
    }
}

struct BaseStateArgs {
    state: &'static str,
    mode: String,
    reason: String,
    validation_errors: Vec<Value>,
    last_error: String,
    retry_count: i64,
    started_at: Value,
    completed_at: Value,
}

fn base_state(args: BaseStateArgs) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("version".into(), Value::Number(1.into()));
    map.insert("state".into(), Value::String(args.state.to_string()));
    map.insert("mode".into(), Value::String(args.mode));
    map.insert("reason".into(), Value::String(args.reason));
    map.insert("started_at".into(), args.started_at);
    map.insert("completed_at".into(), args.completed_at);
    map.insert("updated_at".into(), Value::String(now_iso()));
    map.insert("last_error".into(), Value::String(args.last_error));
    map.insert(
        "validation_errors".into(),
        Value::Array(args.validation_errors),
    );
    map.insert("retry_count".into(), Value::Number(args.retry_count.into()));
    map
}

fn apply_flags(anima_dir: &Path, mut payload: Map<String, Value>) -> Map<String, Value> {
    let state = match payload.get("state") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => STATE_NEEDS_REPAIR.to_string(),
    };
    let has_bootstrap = anima_dir.join(BOOTSTRAP_FILE).exists();
    let has_character_sheet = anima_dir.join("character_sheet.md").exists();
    let artifacts = bootstrap_artifacts(anima_dir);
    let has_blocking_artifact = artifacts.iter().any(|path| path.exists());
    let needs_user_input = state == STATE_PENDING_USER_INPUT
        && has_bootstrap
        && !has_character_sheet
        && !has_blocking_artifact;
    let needs_repair = state == STATE_NEEDS_REPAIR;
    let needs_background_bootstrap = has_bootstrap
        && has_character_sheet
        && ![STATE_RUNNING, STATE_FAILED, STATE_NEEDS_REPAIR].contains(&state.as_str())
        && !has_blocking_artifact;
    let needs_bootstrap = state != STATE_COMPLETED;
    payload.insert("needs_user_input".into(), Value::Bool(needs_user_input));
    payload.insert("needs_repair".into(), Value::Bool(needs_repair));
    payload.insert(
        "needs_background_bootstrap".into(),
        Value::Bool(needs_background_bootstrap),
    );
    payload.insert("needs_bootstrap".into(), Value::Bool(needs_bootstrap));
    payload
}

fn read_text_or_empty(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

pub fn file_is_defined(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let content = read_text_or_empty(path).trim().to_string();
    if content.is_empty() {
        return false;
    }
    let lower = content.to_lowercase();
    !UNDEFINED_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn identity_is_undefined(anima_dir: &Path) -> bool {
    !file_is_defined(&anima_dir.join(IDENTITY_FILE))
}

fn injection_is_undefined(anima_dir: &Path) -> bool {
    !file_is_defined(&anima_dir.join(AGENTS_FILE))
}

/// Port of v1 `core.anima.bootstrap_state.get_bootstrap_status`.
pub fn get_bootstrap_status(anima_dir: &Path) -> Map<String, Value> {
    let persisted = read_bootstrap_state(anima_dir);
    let persisted_state = py_string_or_empty(persisted.get("state"));
    let retry_count = py_int(persisted.get("retry_count"));
    let persisted_mode = py_string_or_empty(persisted.get("mode"));

    if !anima_dir.exists() {
        return apply_flags(
            anima_dir,
            base_state(BaseStateArgs {
                state: STATE_COMPLETED,
                mode: String::new(),
                reason: "anima_dir_missing".to_string(),
                validation_errors: Vec::new(),
                last_error: String::new(),
                retry_count,
                started_at: Value::Null,
                completed_at: Value::Null,
            }),
        );
    }

    let artifact_names: Vec<String> = bootstrap_artifacts(anima_dir)
        .iter()
        .filter(|path| path.exists())
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    if !artifact_names.is_empty() {
        return apply_flags(
            anima_dir,
            base_state(BaseStateArgs {
                state: STATE_NEEDS_REPAIR,
                mode: persisted_mode,
                reason: "bootstrap_artifact_requires_repair".to_string(),
                validation_errors: artifact_names
                    .iter()
                    .map(|name| Value::String(format!("unexpected_bootstrap_artifact:{name}")))
                    .collect(),
                last_error: String::new(),
                retry_count,
                started_at: Value::Null,
                completed_at: Value::Null,
            }),
        );
    }

    let has_bootstrap = anima_dir.join(BOOTSTRAP_FILE).exists();
    let has_character_sheet = anima_dir.join("character_sheet.md").exists();

    if [STATE_RUNNING, STATE_FAILED, STATE_NEEDS_REPAIR].contains(&persisted_state.as_str()) {
        let payload = base_state(BaseStateArgs {
            state: match persisted_state.as_str() {
                STATE_RUNNING => STATE_RUNNING,
                STATE_FAILED => STATE_FAILED,
                _ => STATE_NEEDS_REPAIR,
            },
            mode: persisted_mode,
            reason: py_string_or_empty(persisted.get("reason")),
            validation_errors: py_list(persisted.get("validation_errors")),
            last_error: py_string_or_empty(persisted.get("last_error")),
            retry_count,
            started_at: persisted.get("started_at").cloned().unwrap_or(Value::Null),
            completed_at: persisted
                .get("completed_at")
                .cloned()
                .unwrap_or(Value::Null),
        });
        return apply_flags(anima_dir, payload);
    }

    if has_bootstrap {
        if has_character_sheet {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_PENDING_USER_INPUT,
                    mode: "character_sheet".to_string(),
                    reason: "character_sheet_background_ready".to_string(),
                    validation_errors: Vec::new(),
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        if persisted_state == STATE_PENDING_USER_INPUT
            && persisted.get("mode").and_then(Value::as_str) == Some("interactive")
        {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_PENDING_USER_INPUT,
                    mode: "interactive".to_string(),
                    reason: "interactive_bootstrap_in_progress".to_string(),
                    validation_errors: Vec::new(),
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        if identity_is_undefined(anima_dir) {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_PENDING_USER_INPUT,
                    mode: "interactive".to_string(),
                    reason: "identity_undefined_without_character_sheet".to_string(),
                    validation_errors: Vec::new(),
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        if injection_is_undefined(anima_dir) {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_NEEDS_REPAIR,
                    mode: String::new(),
                    reason: "injection_undefined_with_bootstrap".to_string(),
                    validation_errors: vec![Value::String("injection_undefined".to_string())],
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        return apply_flags(
            anima_dir,
            base_state(BaseStateArgs {
                state: STATE_NEEDS_REPAIR,
                mode: String::new(),
                reason: "bootstrap_file_left_after_definition".to_string(),
                validation_errors: vec![Value::String(
                    "bootstrap_file_left_after_definition".to_string(),
                )],
                last_error: String::new(),
                retry_count,
                started_at: Value::Null,
                completed_at: Value::Null,
            }),
        );
    }

    if persisted_state == STATE_COMPLETED {
        return apply_flags(
            anima_dir,
            base_state(BaseStateArgs {
                state: STATE_COMPLETED,
                mode: persisted_mode,
                reason: match persisted.get("reason") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => "completed".to_string(),
                },
                validation_errors: Vec::new(),
                last_error: String::new(),
                retry_count,
                started_at: Value::Null,
                completed_at: persisted
                    .get("completed_at")
                    .cloned()
                    .unwrap_or(Value::Null),
            }),
        );
    }

    if persisted_state == STATE_PENDING_USER_INPUT {
        let identity_defined = file_is_defined(&anima_dir.join(IDENTITY_FILE));
        let injection_defined = file_is_defined(&anima_dir.join(AGENTS_FILE));
        if identity_defined && injection_defined {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_COMPLETED,
                    mode: if persisted_mode.is_empty() {
                        "interactive".to_string()
                    } else {
                        persisted_mode.clone()
                    },
                    reason: "interactive_bootstrap_completed".to_string(),
                    validation_errors: Vec::new(),
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        if identity_defined && !injection_defined {
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_NEEDS_REPAIR,
                    mode: if persisted_mode.is_empty() {
                        "interactive".to_string()
                    } else {
                        persisted_mode.clone()
                    },
                    reason: "interactive_bootstrap_incomplete".to_string(),
                    validation_errors: vec![Value::String("injection_undefined".to_string())],
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        if !has_bootstrap {
            let mut errors = vec![Value::String("bootstrap_missing".to_string())];
            if !identity_defined {
                errors.push(Value::String("identity_undefined".to_string()));
            }
            if !injection_defined {
                errors.push(Value::String("injection_undefined".to_string()));
            }
            return apply_flags(
                anima_dir,
                base_state(BaseStateArgs {
                    state: STATE_NEEDS_REPAIR,
                    mode: if persisted_mode.is_empty() {
                        "interactive".to_string()
                    } else {
                        persisted_mode.clone()
                    },
                    reason: "interactive_bootstrap_prompt_missing".to_string(),
                    validation_errors: errors,
                    last_error: String::new(),
                    retry_count,
                    started_at: Value::Null,
                    completed_at: Value::Null,
                }),
            );
        }
        return apply_flags(
            anima_dir,
            base_state(BaseStateArgs {
                state: STATE_PENDING_USER_INPUT,
                mode: if persisted_mode.is_empty() {
                    "interactive".to_string()
                } else {
                    persisted_mode.clone()
                },
                reason: match persisted.get("reason") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => "pending_user_input".to_string(),
                },
                validation_errors: Vec::new(),
                last_error: String::new(),
                retry_count,
                started_at: Value::Null,
                completed_at: Value::Null,
            }),
        );
    }

    apply_flags(
        anima_dir,
        base_state(BaseStateArgs {
            state: STATE_COMPLETED,
            mode: String::new(),
            reason: "no_bootstrap_artifacts".to_string(),
            validation_errors: Vec::new(),
            last_error: String::new(),
            retry_count,
            started_at: Value::Null,
            completed_at: Value::Null,
        }),
    )
}

fn write_bootstrap_state_map(
    anima_dir: &Path,
    payload: Map<String, Value>,
) -> anyhow::Result<Map<String, Value>> {
    let written = crate::api::write_bootstrap_state(anima_dir, Value::Object(payload))?;
    Ok(written.as_object().cloned().unwrap_or_default())
}

fn bootstrap_pending_task_files(anima_dir: &Path) -> Vec<PathBuf> {
    let candidates = [
        anima_dir
            .join("state")
            .join("background_tasks")
            .join("pending"),
        anima_dir
            .join("state")
            .join("background_tasks")
            .join("pending")
            .join("processing"),
    ];
    let mut found = Vec::new();
    for directory in candidates {
        if !directory.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file() && path.extension().and_then(|s| s.to_str()) == Some("json")
            })
            .collect();
        paths.sort();
        for path in paths {
            let data = read_json_object_tolerant(&path);
            let from_task_id = py_string_or_empty(data.get("task_id"));
            let from_id = py_string_or_empty(data.get("id"));
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let task_id = if !from_task_id.is_empty() {
                from_task_id
            } else if !from_id.is_empty() {
                from_id
            } else {
                stem
            };
            if task_id.starts_with("bootstrap-") {
                found.push(path);
            }
        }
    }
    found
}

/// Port of v1 `mark_bootstrap_running`.
pub fn mark_bootstrap_running(anima_dir: &Path, mode: &str) -> anyhow::Result<Map<String, Value>> {
    let persisted = read_bootstrap_state(anima_dir);
    let payload = base_state(BaseStateArgs {
        state: STATE_RUNNING,
        mode: mode.to_string(),
        reason: "background_bootstrap_running".to_string(),
        validation_errors: Vec::new(),
        last_error: String::new(),
        retry_count: py_int(persisted.get("retry_count")),
        started_at: Value::String(now_iso()),
        completed_at: Value::Null,
    });
    write_bootstrap_state_map(anima_dir, payload)
}

/// Port of v1 `mark_bootstrap_failed`. `error` is persisted as `last_error`, `reason` as the
/// lifecycle reason (v1 defaults reason to `"bootstrap_failed"`).
pub fn mark_bootstrap_failed(
    anima_dir: &Path,
    error: &str,
    reason: &str,
) -> anyhow::Result<Map<String, Value>> {
    let persisted = read_bootstrap_state(anima_dir);
    let mode = match persisted.get("mode") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "background".to_string(),
    };
    let payload = base_state(BaseStateArgs {
        state: STATE_FAILED,
        mode,
        reason: reason.to_string(),
        validation_errors: Vec::new(),
        last_error: error.to_string(),
        retry_count: py_int(persisted.get("retry_count")) + 1,
        started_at: persisted.get("started_at").cloned().unwrap_or(Value::Null),
        completed_at: Value::Null,
    });
    write_bootstrap_state_map(anima_dir, payload)
}

/// Port of v1 `validate_bootstrap` (does not write files).
pub fn validate_bootstrap(anima_dir: &Path) -> Map<String, Value> {
    let mut errors: Vec<Value> = Vec::new();
    if !file_is_defined(&anima_dir.join(IDENTITY_FILE)) {
        errors.push(Value::String("identity_undefined".to_string()));
    }
    if !file_is_defined(&anima_dir.join(AGENTS_FILE)) {
        errors.push(Value::String("injection_undefined".to_string()));
    }
    for artifact in bootstrap_artifacts(anima_dir) {
        if artifact.exists() {
            let name = artifact
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            errors.push(Value::String(format!(
                "unexpected_bootstrap_artifact:{name}"
            )));
        }
    }
    if anima_dir.join("character_sheet.md").exists() {
        errors.push(Value::String("character_sheet_unprocessed".to_string()));
    }
    for path in bootstrap_pending_task_files(anima_dir) {
        let relative = path
            .strip_prefix(anima_dir)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        errors.push(Value::String(format!("bootstrap_pending_task:{relative}")));
    }
    let state = if errors.is_empty() {
        STATE_COMPLETED
    } else {
        STATE_NEEDS_REPAIR
    };
    let payload = base_state(BaseStateArgs {
        state,
        mode: String::new(),
        reason: if errors.is_empty() {
            "validation_passed".to_string()
        } else {
            "validation_failed".to_string()
        },
        validation_errors: errors,
        last_error: String::new(),
        retry_count: py_int(read_bootstrap_state(anima_dir).get("retry_count")),
        started_at: Value::Null,
        completed_at: Value::Null,
    });
    apply_flags(anima_dir, payload)
}

fn archive_processed_character_sheet(anima_dir: &Path) -> anyhow::Result<()> {
    let character_sheet = anima_dir.join("character_sheet.md");
    if !character_sheet.exists() {
        return Ok(());
    }
    if !(file_is_defined(&anima_dir.join(IDENTITY_FILE))
        && file_is_defined(&anima_dir.join(AGENTS_FILE)))
    {
        return Ok(());
    }
    let timestamp = crate::rt::state::now_local()
        .format("%Y%m%d_%H%M%S")
        .to_string();
    crate::api::archive_named_file(
        anima_dir,
        &character_sheet,
        &format!("character_sheet-{timestamp}.md"),
    )?;
    Ok(())
}

/// Port of v1 `finalize_bootstrap_run`: archive a processed character sheet, validate, then
/// persist completed or needs_repair state (archiving `BOOTSTRAP.md` on completion).
pub fn finalize_bootstrap_run(anima_dir: &Path) -> anyhow::Result<Map<String, Value>> {
    archive_processed_character_sheet(anima_dir)?;
    let status = validate_bootstrap(anima_dir);
    if status.get("state").and_then(Value::as_str) != Some(STATE_COMPLETED) {
        let persisted = read_bootstrap_state(anima_dir);
        let mut payload: Map<String, Value> = status
            .into_iter()
            .filter(|(key, _)| !key.starts_with("needs_"))
            .collect();
        let mode = persisted
            .get("mode")
            .and_then(Value::as_str)
            .filter(|mode| !mode.is_empty())
            .unwrap_or("background")
            .to_string();
        payload.insert("mode".into(), Value::String(mode));
        return write_bootstrap_state_map(anima_dir, payload);
    }

    let mut status = status;
    let bootstrap_file = anima_dir.join(BOOTSTRAP_FILE);
    if bootstrap_file.exists() {
        let archive_path = crate::api::archive_bootstrap_file(anima_dir, &bootstrap_file)?;
        status.insert(
            "reason".into(),
            Value::String("completed_bootstrap_archived".to_string()),
        );
        status.insert(
            "archived_bootstrap".into(),
            Value::String(archive_path.to_string_lossy().to_string()),
        );
    }
    let mut payload: Map<String, Value> = status
        .into_iter()
        .filter(|(key, _)| !key.starts_with("needs_"))
        .collect();
    payload.insert("completed_at".into(), Value::String(now_iso()));
    write_bootstrap_state_map(anima_dir, payload)
}

/// Port of v1 `_icon_path_template_from_mapping`.
pub fn icon_path_template_from_mapping(channel_config: &Map<String, Value>) -> String {
    let raw = channel_config
        .get(ICON_PATH_TEMPLATE_CONFIG_KEY)
        .filter(|v| py_truthy(Some(v)))
        .or_else(|| {
            channel_config
                .get(ICON_URL_TEMPLATE_CONFIG_KEY)
                .filter(|v| py_truthy(Some(v)))
        })
        .map(py_raw_string)
        .unwrap_or_default();
    raw.trim().to_string()
}

fn py_raw_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => serialize_json_compact(other),
    }
}

pub fn template_is_external_icon_url(template: &str) -> bool {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn icon_style_for_config(cfg: &Config) -> String {
    match cfg.extra.get("image_gen").and_then(Value::as_object) {
        Some(image_gen) => match image_gen.get("image_style") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::String(_)) => "anime".to_string(),
            Some(Value::Null) | None => "realistic".to_string(),
            Some(other) => py_raw_string(other),
        },
        None => "realistic".to_string(),
    }
}

/// Port of v1 `persist_anima_icon_path_template`.
pub fn persist_anima_icon_path_template(
    data_dir: &Path,
    fallback_data_dir: &Path,
    role: &str,
) -> Result<(), SettingsError> {
    if std::env::var(ICON_URL_TEMPLATE_ENV_KEY)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(());
    }
    if role == "anima"
        || role == "task_runner"
        || role == "mcp"
        || (role == "cli" && is_server_running(data_dir))
    {
        let server =
            crate::rt::comms::interactive::ServerConfig::from_ctx(data_dir, &Default::default());
        let path = "/api/internal/settings/anima-icon-template";
        let response = crate::rt::comms::interactive::post_server_json(
            &server,
            path,
            &serde_json::json!({}),
            15.0,
        )
        .map_err(SettingsError::Other)?;
        if !(200..300).contains(&response.status) {
            let url = format!(
                "{}/{}",
                server.base_url.trim_end_matches('/'),
                path.trim_start_matches('/')
            );
            return Err(SettingsError::Other(
                crate::rt::comms::interactive::httpx_status_error(response.status, &url),
            ));
        }
        return Ok(());
    }
    let path = config_path(Some(data_dir));
    update_config_file(&path, fallback_data_dir, role, |cfg| {
        let icon_url_set = cfg
            .extra
            .get(ICON_URL_TEMPLATE_CONFIG_KEY)
            .map(|v| py_truthy(Some(v)))
            .unwrap_or(false);
        if icon_url_set || cfg.human_notification.channels.is_empty() {
            return;
        }
        let style = icon_style_for_config(cfg);
        let want = if style == "realistic" {
            DEFAULT_INTERNAL_ICON_PATH_TEMPLATE_REALISTIC
        } else {
            DEFAULT_INTERNAL_ICON_PATH_TEMPLATE
        };
        for ch in &mut cfg.human_notification.channels {
            if ch.r#type != "slack" || !ch.enabled {
                continue;
            }
            let cur = icon_path_template_from_mapping(&ch.config);
            if template_is_external_icon_url(&cur) {
                continue;
            }
            if cur != want {
                ch.config.insert(
                    ICON_PATH_TEMPLATE_CONFIG_KEY.to_string(),
                    Value::String(want.to_string()),
                );
                ch.config.shift_remove(ICON_URL_TEMPLATE_CONFIG_KEY);
            }
        }
    })?;
    Ok(())
}

#[cfg(test)]
#[path = "settings_store_tests.rs"]
mod tests;
