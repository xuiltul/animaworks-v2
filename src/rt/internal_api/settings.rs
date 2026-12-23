//! Root-owned settings routes: company boundary, anima control, prompt
//! settings, and icon-template persistence.
use super::{ApiError, InternalApiState, RequestCaller};
use crate::rt::config::{config_path, load_config};
use crate::rt::internal_auth::{self, Caller, valid_anima_name};
use crate::rt::mcp::comms::read_anima_company_checked;
use crate::rt::paths::animas_dir_in;
use crate::rt::settings_store::{
    self, SettingsError, get_bootstrap_status, smart_update_model, update_status,
    update_status_model, write_agents, write_identity, write_soul,
};
use axum::Json;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};
use std::fs;

fn query_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (decode_query(key), decode_query(value))
        })
        .collect()
}

fn decode_query(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = &text[i + 1..i + 3];
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn last_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn query_missing_detail(field: &str, errors: &mut Vec<Value>) {
    let error = super::validation::query_missing(field);
    if let Some(items) = error.body.get("detail").and_then(Value::as_array) {
        errors.extend(items.iter().cloned());
    }
}

pub(crate) fn header_token(request: &Request) -> Option<String> {
    request
        .headers()
        .get(internal_auth::HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn require_settings_caller(
    state: &InternalApiState,
    caller: Option<Caller>,
    header: Option<&str>,
) -> Result<Caller, ApiError> {
    if let Some(caller) = caller {
        return Ok(caller);
    }
    match state.auth.verify(header) {
        Some(caller) => Ok(caller),
        None => Err(ApiError::detail(
            401,
            "Internal settings authentication is required",
        )),
    }
}

fn invalid_anima_target(target: &str) -> bool {
    !valid_anima_name(target)
}

fn control_error(error: SettingsError) -> ApiError {
    let status = match error {
        SettingsError::Value(_) | SettingsError::Json(_) => 400,
        SettingsError::NotFound(_) => 404,
        SettingsError::Os(_) => 409,
        SettingsError::Other(_) => 500,
    };
    ApiError::detail(status, error.detail().to_string())
}

fn prompt_writer_error(error: SettingsError) -> ApiError {
    let status = match error {
        SettingsError::Value(_)
        | SettingsError::Json(_)
        | SettingsError::NotFound(_)
        | SettingsError::Os(_) => 409,
        SettingsError::Other(_) => 500,
    };
    ApiError::detail(status, error.detail().to_string())
}

fn plain_internal_server_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}

/// Port of v1 `core.org.company.get_company_display_name` with safe path resolution.
fn company_display_name(company_name: &str, data_dir: &std::path::Path) -> String {
    let trimmed = company_name.trim();
    if trimmed.is_empty() {
        return company_name.to_string();
    }
    let companies_root = data_dir.join("companies");
    let companies_dir = fs::canonicalize(&companies_root).unwrap_or(companies_root);
    let lexical = companies_dir.join(trimmed);
    let candidate = fs::canonicalize(&lexical).unwrap_or(lexical);
    if candidate.parent() != Some(companies_dir.as_path()) {
        return company_name.to_string();
    }
    let config_path = candidate.join("company.json");
    if !config_path.is_file() {
        return company_name.to_string();
    }
    let Ok(text) = fs::read_to_string(&config_path) else {
        return company_name.to_string();
    };
    let Ok(Value::Object(config)) = serde_json::from_str::<Value>(&text) else {
        return company_name.to_string();
    };
    match config.get("display_name").and_then(Value::as_str) {
        Some(display) if !display.trim().is_empty() => display.trim().to_string(),
        _ => company_name.to_string(),
    }
}

/// POST `/api/internal/workspace/grant` (v1 `internal.py` 840-958): a human-origin grant of a
/// workspace to a top-level caller or one of its descendants, through the root-owned writers.
pub async fn internal_workspace_grant(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    let body = match super::parse_model_request(
        request,
        super::validation::validate_workspace_grant,
    )
    .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let caller = match require_settings_caller(&state, caller, header.as_deref()) {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    match tokio::task::spawn_blocking(move || workspace_grant(&state, &caller, &body)).await {
        Ok(response) => response,
        Err(_) => plain_internal_server_error(),
    }
}

fn workspace_grant(
    state: &InternalApiState,
    caller: &Caller,
    body: &Map<String, Value>,
) -> Response {
    use crate::rt::mcp::admin::{
        WorkspacePathViolation, expand_home, grant_permissions_root, qualified_alias,
        validate_alias, workspace_path_violation,
    };
    use crate::rt::memory::paths::resolve_path;
    use std::path::{Path as FsPath, PathBuf};

    let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
    let flag = |key: &str, default: bool| {
        body.get(key)
            .map(|value| super::validation::parse_bool_value(value).unwrap_or(default))
            .unwrap_or(default)
    };
    let raw_alias = text("alias");
    let raw_path = text("path");
    let target = text("target_anima").to_string();

    if !flag("human_origin", false) {
        return ApiError::detail(403, "Human-origin instruction required").into_response();
    }
    if !validate_alias(raw_alias) {
        return ApiError::detail(400, "Invalid workspace alias").into_response();
    }
    let config_file = config_path(Some(state.data_dir.as_path()));
    let config = match load_config(&config_file) {
        Ok(config) => config,
        Err(_) => return plain_internal_server_error(),
    };
    let caller_name = match caller {
        Caller::Anima(name) => name.clone(),
        Caller::Operator => text("caller_anima").to_string(),
    };
    if matches!(caller, Caller::Operator) && caller_name.is_empty() {
        return ApiError::detail(400, "caller_anima is required for operator callers")
            .into_response();
    }
    match config.animas.get(&caller_name) {
        Some(entry) if entry.supervisor.is_none() => {}
        _ => {
            return ApiError::detail(403, "Only top-level Animas can grant workspaces")
                .into_response();
        }
    }
    if !config.animas.contains_key(&target) {
        return ApiError::detail(404, format!("Target Anima not found: {target}")).into_response();
    }
    if target != caller_name
        && !internal_auth::descendants_of(&config, &caller_name).contains(&target)
    {
        return ApiError::detail(
            403,
            "Top-level Animas can grant workspaces only to themselves or descendants",
        )
        .into_response();
    }

    // v1 resolves with the server's HOME; the server passes its env copy.
    let home = state.env.get("HOME").map(PathBuf::from);
    let workspace_path = resolve_path(&expand_home(raw_path, home.as_deref()));
    let animas_root = animas_dir_in(&state.data_dir);
    if let Some(violation) =
        workspace_path_violation(&workspace_path, home.as_deref(), &animas_root)
    {
        let shown = workspace_path.display();
        return match violation {
            WorkspacePathViolation::NotDirectory => ApiError::detail(
                400,
                format!("Workspace path is not an existing directory: {shown}"),
            ),
            WorkspacePathViolation::FilesystemRoot => {
                ApiError::detail(403, "Filesystem root cannot be granted")
            }
            WorkspacePathViolation::HomeRoot => {
                ApiError::detail(403, "Home directory root cannot be granted")
            }
            WorkspacePathViolation::ProtectedSystem => {
                ApiError::detail(403, format!("Protected system directory: {shown}"))
            }
            WorkspacePathViolation::AnimaHome => {
                ApiError::detail(403, "Anima home directories cannot be workspaces")
            }
        }
        .into_response();
    }
    if raw_path.trim().is_empty() {
        return ApiError::detail(400, "path is required").into_response();
    }
    let target_dir = resolve_path(&resolve_path(&animas_root).join(&target));
    if !target_dir.is_dir() || !target_dir.join(settings_store::IDENTITY_FILE).is_file() {
        return ApiError::detail(404, format!("Target Anima directory not found: {target}"))
            .into_response();
    }

    let alias = raw_alias.trim().to_string();
    let workspace_str = workspace_path.to_string_lossy().to_string();
    let qualified = qualified_alias(&alias, &workspace_str);
    let role = state.process_role.as_str();
    let data_dir: &FsPath = &state.data_dir;
    let applied = (|| -> Result<(bool, bool, bool), SettingsError> {
        settings_store::update_config_file(&config_file, data_dir, role, |current| {
            current
                .workspaces
                .insert(alias.clone(), workspace_str.clone());
        })?;
        let (permissions_changed, permissions_unrestricted) = grant_permissions_root(
            &target_dir,
            &workspace_path,
            SettingsError::Value,
            |updated| {
                let dumped = updated.model_dump();
                let map = dumped.as_object().cloned().unwrap_or_default();
                settings_store::write_permissions(&target_dir, &map, data_dir, role)
            },
        )?;
        let mut status_changed = false;
        if flag("make_default", true) {
            update_status(&target_dir, data_dir, role, |status| {
                if status.get("default_workspace") != Some(&Value::String(qualified.clone())) {
                    status.insert(
                        "default_workspace".to_string(),
                        Value::String(qualified.clone()),
                    );
                    status_changed = true;
                }
            })?;
        }
        Ok((
            permissions_changed,
            permissions_unrestricted,
            status_changed,
        ))
    })();
    let (permissions_changed, permissions_unrestricted, status_changed) = match applied {
        Ok(values) => values,
        Err(error) => return prompt_writer_error(error).into_response(),
    };
    Json(serde_json::json!({
        "status": "ok",
        "qualified_alias": qualified,
        "alias": alias,
        "path": workspace_str,
        "target_anima": target,
        "global_workspace_registered": true,
        "permissions_changed": permissions_changed,
        "permissions_unrestricted": permissions_unrestricted,
        "default_workspace_changed": status_changed,
        "effective_next_codex_run": true,
    }))
    .into_response()
}

/// GET `/api/internal/company/boundary`.
pub async fn internal_company_boundary(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let raw_query = request.uri().query().unwrap_or("");
    let pairs = query_pairs(raw_query);
    let mut errors = Vec::new();
    let from_anima = match last_value(&pairs, "from_anima") {
        Some(value) => value.to_string(),
        None => {
            query_missing_detail("from_anima", &mut errors);
            String::new()
        }
    };
    let to_anima = match last_value(&pairs, "to_anima") {
        Some(value) => value.to_string(),
        None => {
            query_missing_detail("to_anima", &mut errors);
            String::new()
        }
    };
    if !errors.is_empty() {
        return ApiError {
            status: 422,
            body: super::validation::validation_body(errors),
        }
        .into_response();
    }
    if let Some(error) = state.ensure_self(caller.as_ref(), &from_anima) {
        return error.into_response();
    }
    if invalid_anima_target(&from_anima) || invalid_anima_target(&to_anima) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let animas_dir = animas_dir_in(&state.data_dir);
    let (from_readable, from_company) = read_anima_company_checked(&animas_dir.join(&from_anima));
    let (to_readable, to_company) = read_anima_company_checked(&animas_dir.join(&to_anima));
    if !from_readable || !to_readable {
        let mut unreadable = Vec::new();
        if !from_readable {
            unreadable.push(from_anima);
        }
        if !to_readable {
            unreadable.push(to_anima);
        }
        return ApiError::detail(
            503,
            format!(
                "Company membership unreadable for: {}",
                unreadable.join(", ")
            ),
        )
        .into_response();
    }
    let cross_company =
        from_company.is_some() && to_company.is_some() && from_company != to_company;
    let to_display_name =
        company_display_name(to_company.as_deref().unwrap_or(""), &state.data_dir);
    let mut out = Map::new();
    out.insert(
        "from_company".into(),
        from_company.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert(
        "to_company".into(),
        to_company.map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("cross_company".into(), Value::Bool(cross_company));
    out.insert("to_display_name".into(), Value::String(to_display_name));
    Json(Value::Object(out)).into_response()
}

/// POST `/api/internal/animas/{target}/control`.
pub async fn internal_anima_control(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    Path(target): Path<String>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    let body = match super::parse_model_request(request, super::validation::validate_control).await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let caller = match require_settings_caller(&state, caller, header.as_deref()) {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    if invalid_anima_target(&target) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let config = match load_config(config_path(Some(state.data_dir.as_path()))) {
        Ok(config) => config,
        Err(error) => {
            return ApiError::detail(503, error.to_string()).into_response();
        }
    };
    if let Caller::Anima(caller_name) = &caller {
        let descendants = internal_auth::descendants_of(&config, caller_name);
        if target == *caller_name || !descendants.contains(&target) {
            return ApiError::detail(403, "Target must be a descendant of the caller")
                .into_response();
        }
    }
    let target_dir = animas_dir_in(&state.data_dir).join(&target);
    if !target_dir.is_dir() || !target_dir.join(settings_store::IDENTITY_FILE).is_file() {
        return ApiError::detail(404, format!("Anima not found: {target}")).into_response();
    }
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    let credential = body.get("credential").and_then(Value::as_str).unwrap_or("");
    let background_model = body
        .get("background_model")
        .and_then(Value::as_str)
        .unwrap_or("");
    let background_credential = body
        .get("background_credential")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut changed = false;
    let mut result = Map::new();
    let persist_result: Result<(), SettingsError> = match action.as_str() {
        "enable" | "disable" => {
            let enabled = action == "enable";
            let mut changed_inner = false;
            update_status(
                &target_dir,
                &state.data_dir,
                &state.process_role,
                |status| {
                    let current = status.get("enabled").cloned().unwrap_or(Value::Bool(true));
                    if current != Value::Bool(enabled) {
                        status.insert("enabled".into(), Value::Bool(enabled));
                        changed_inner = true;
                    }
                },
            )
            .map(|_| {
                changed = changed_inner;
            })
        }
        "request_restart" => update_status(
            &target_dir,
            &state.data_dir,
            &state.process_role,
            |status| {
                status.insert("restart_requested".into(), Value::Bool(true));
            },
        )
        .map(|_| {
            changed = true;
        }),
        "set_model" => {
            let model = model.trim().to_string();
            if model.is_empty() {
                Err(SettingsError::Value("model is required".to_string()))
            } else {
                let credential = credential.trim();
                let credential = if credential.is_empty() {
                    None
                } else {
                    Some(credential)
                };
                match smart_update_model(
                    &target_dir,
                    &state.data_dir,
                    &model,
                    credential,
                    &state.process_role,
                ) {
                    Ok(updated) => {
                        result = updated;
                        changed = true;
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        }
        "set_background_model" => {
            let model = background_model.trim();
            let credential = background_credential.trim();
            update_status_model(
                &target_dir,
                &state.data_dir,
                None,
                None,
                Some(model),
                Some(credential),
                &state.process_role,
            )
            .map(|_| {
                result.insert("background_model".into(), Value::String(model.to_string()));
                result.insert(
                    "background_credential".into(),
                    Value::String(credential.to_string()),
                );
                changed = true;
            })
        }
        _ => Ok(()),
    };
    if let Err(error) = persist_result {
        return control_error(error).into_response();
    }
    if action == "set_model" || action == "set_background_model" {
        (state.reload)(&target);
    }
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("action".into(), Value::String(action));
    out.insert("target_anima".into(), Value::String(target));
    out.insert("changed".into(), Value::Bool(changed));
    out.insert("result".into(), Value::Object(result));
    Json(Value::Object(out)).into_response()
}

/// POST `/api/internal/animas/{target}/prompt-settings`.
pub async fn internal_update_anima_prompt_setting(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    Path(target): Path<String>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    let body = match super::parse_model_request(
        request,
        super::validation::validate_prompt_settings,
    )
    .await
    {
        Ok(map) => map,
        Err(error) => return error.into_response(),
    };
    let caller = match require_settings_caller(&state, caller, header.as_deref()) {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    if invalid_anima_target(&target) {
        return ApiError::detail(400, "Invalid anima name").into_response();
    }
    let target_dir = animas_dir_in(&state.data_dir).join(&target);
    if !target_dir.is_dir() || !target_dir.join(settings_store::IDENTITY_FILE).is_file() {
        return ApiError::detail(404, format!("Anima not found: {target}")).into_response();
    }
    let setting = body
        .get("setting")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Caller::Anima(caller_name) = &caller {
        if target == *caller_name && ["injection", "agents", "soul"].contains(&setting.as_str()) {
            // Allowed regardless of bootstrap state.
        } else if target == *caller_name {
            let bootstrap = get_bootstrap_status(&target_dir);
            let needs_user_input = bootstrap
                .get("needs_user_input")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let needs_repair = bootstrap
                .get("needs_repair")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !(needs_user_input || needs_repair) {
                return ApiError::detail(
                    403,
                    "Anima prompt settings are root-owned outside bootstrap/repair",
                )
                .into_response();
            }
        } else if ["injection", "agents"].contains(&setting.as_str()) {
            let config = match load_config(config_path(Some(state.data_dir.as_path()))) {
                Ok(config) => config,
                Err(_) => return plain_internal_server_error(),
            };
            if !internal_auth::descendants_of(&config, caller_name).contains(&target) {
                return ApiError::detail(
                    403,
                    "Only an ancestor may request subordinate injection changes",
                )
                .into_response();
            }
        } else {
            return ApiError::detail(403, "Anima identity is root-owned").into_response();
        }
    }
    let filename = match setting.as_str() {
        "identity" => settings_store::IDENTITY_FILE,
        "soul" => settings_store::SOUL_FILE,
        "agents" | "injection" => settings_store::AGENTS_FILE,
        _ => settings_store::AGENTS_FILE,
    };
    let path = target_dir.join(filename);
    let content = body.get("content").and_then(Value::as_str).unwrap_or("");
    let mode = body
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("overwrite");
    let final_content = if mode == "append" {
        let existing = if path.is_file() {
            match fs::read(&path) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(_) => return plain_internal_server_error(),
                },
                Err(error) => {
                    return ApiError::detail(409, settings_store::python_os_error(&error, &path))
                        .into_response();
                }
            }
        } else {
            String::new()
        };
        format!("{existing}{content}")
    } else {
        content.to_string()
    };
    let written = match setting.as_str() {
        "identity" => write_identity(
            &target_dir,
            &final_content,
            &state.data_dir,
            &state.process_role,
        ),
        "soul" => write_soul(
            &target_dir,
            &final_content,
            &state.data_dir,
            &state.process_role,
        ),
        "agents" | "injection" => write_agents(
            &target_dir,
            &final_content,
            &state.data_dir,
            &state.process_role,
        ),
        _ => write_agents(
            &target_dir,
            &final_content,
            &state.data_dir,
            &state.process_role,
        ),
    };
    if let Err(error) = written {
        return prompt_writer_error(error).into_response();
    }
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("target_anima".into(), Value::String(target));
    out.insert("setting".into(), Value::String(setting));
    out.insert(
        "length".into(),
        Value::Number((final_content.chars().count() as u64).into()),
    );
    Json(Value::Object(out)).into_response()
}

/// POST `/api/internal/settings/anima-icon-template`.
pub async fn internal_persist_anima_icon_template(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let header = header_token(&request);
    if let Err(error) = require_settings_caller(&state, caller, header.as_deref()) {
        return error.into_response();
    }
    if let Err(error) = settings_store::persist_anima_icon_path_template(
        &state.data_dir,
        &state.data_dir,
        &state.process_role,
    ) {
        return ApiError::detail(500, error.detail().to_string()).into_response();
    }
    Json(serde_json::json!({"ok": true})).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::config::Config;
    use crate::rt::internal_auth::InternalAuth;
    use axum::body::Body;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    fn test_state(data: &Path, role: &str) -> InternalApiState {
        InternalApiState {
            data_dir: data.to_path_buf(),
            auth: InternalAuth::from_secret([7u8; 32]),
            auth_mode: "off".to_string(),
            process_role: role.to_string(),
            wake: Arc::new(|_, _| {}),
            reload: Arc::new(|_| {}),
            notify: Arc::new(|_| {}),
            call_human_keys: Arc::new(Mutex::new(crate::rt::internal_api::CallHumanKeys::new())),
            clock: Arc::new(crate::rt::state::now_local),
            new_post_id: Arc::new(|| "0123456789abcdef".to_string()),
            env: Arc::new(BTreeMap::new()),
            events: None,
        }
    }

    fn write_test_config(data: &Path, with_slack_channel: bool) {
        let mut value = Config::default().to_value();
        value["animas"] = json!({"alice": {}});
        if with_slack_channel {
            value["human_notification"]["channels"] =
                json!([{"type": "slack", "enabled": true, "config": {}}]);
        }
        fs::write(
            config_path(Some(data)),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();
    }

    fn write_anima(data: &Path, name: &str) {
        let dir = data.join("animas").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("IDENTITY.md"), "old identity").unwrap();
        fs::write(dir.join("status.json"), "{}\n").unwrap();
    }

    fn post_request(path: &str, body: Value) -> Request {
        Request::builder()
            .method("POST")
            .uri(path)
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    async fn response_parts(response: Response) -> (u16, Value) {
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_control(data: &Path, role: &str) -> (u16, Value) {
        let response = internal_anima_control(
            State(test_state(data, role)),
            Extension(RequestCaller(Some(Caller::Operator))),
            Path("alice".to_string()),
            post_request(
                "/api/internal/animas/alice/control",
                json!({"action": "disable"}),
            ),
        )
        .await;
        response_parts(response).await
    }

    async fn call_prompt_setting(data: &Path, role: &str) -> (u16, Value) {
        let response = internal_update_anima_prompt_setting(
            State(test_state(data, role)),
            Extension(RequestCaller(Some(Caller::Operator))),
            Path("alice".to_string()),
            post_request(
                "/api/internal/animas/alice/prompt-settings",
                json!({"setting": "identity", "content": "new identity", "mode": "overwrite"}),
            ),
        )
        .await;
        response_parts(response).await
    }

    async fn call_icon_template(data: &Path, role: &str) -> (u16, Value) {
        let response = internal_persist_anima_icon_template(
            State(test_state(data, role)),
            Extension(RequestCaller(Some(Caller::Operator))),
            post_request("/api/internal/settings/anima-icon-template", Value::Null),
        )
        .await;
        response_parts(response).await
    }

    fn block_on_ready<F: std::future::Future>(future: F) -> F::Output {
        let waker = futures_util::task::noop_waker();
        let mut context = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(value) => return value,
                std::task::Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[tokio::test]
    async fn anima_control_writes_only_for_root_role() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        write_test_config(data, false);
        write_anima(data, "alice");

        let (status, body) = call_control(data, "anima").await;
        assert_eq!(status, 409);
        assert_eq!(
            body["detail"],
            json!("Process role 'anima' cannot write root-owned settings")
        );
        assert_eq!(
            fs::read_to_string(data.join("animas/alice/status.json")).unwrap(),
            "{}\n"
        );

        let (status, body) = call_control(data, "root").await;
        assert_eq!(status, 200, "{body}");
        let saved: Value = serde_json::from_str(
            &fs::read_to_string(data.join("animas/alice/status.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["enabled"], json!(false));
    }

    #[tokio::test]
    async fn prompt_setting_writes_only_for_root_role() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        write_test_config(data, false);
        write_anima(data, "alice");

        let (status, body) = call_prompt_setting(data, "anima").await;
        assert_eq!(status, 409);
        assert_eq!(
            body["detail"],
            json!("Process role 'anima' cannot write root-owned settings")
        );
        assert_eq!(
            fs::read_to_string(data.join("animas/alice/IDENTITY.md")).unwrap(),
            "old identity"
        );

        let (status, body) = call_prompt_setting(data, "root").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            fs::read_to_string(data.join("animas/alice/IDENTITY.md")).unwrap(),
            "new identity"
        );
    }

    #[test]
    fn icon_template_persists_locally_only_for_root_role() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path();
        write_test_config(data, true);

        let (_, _) = block_on_ready(call_icon_template(data, "anima"));
        let unchanged = load_config(config_path(Some(data))).unwrap();
        assert!(
            unchanged.human_notification.channels[0]
                .config
                .get("icon_path_template")
                .is_none()
        );

        let (status, body) = block_on_ready(call_icon_template(data, "root"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ok"], json!(true));
        let updated = load_config(config_path(Some(data))).unwrap();
        assert_eq!(
            updated.human_notification.channels[0]
                .config
                .get("icon_path_template"),
            Some(&json!("/api/animas/{name}/assets/icon_realistic.png"))
        );
    }
}
