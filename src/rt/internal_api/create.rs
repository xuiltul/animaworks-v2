//! `POST /api/internal/anima/create` — host-side Anima creation.
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::config_write::validate_anima_name;
use crate::rt::anima_create::{
    CreateError, FactoryCtx, create_blank, create_from_md, create_from_template,
};
use crate::rt::assets::t;
use crate::rt::config::config_path;
use crate::rt::config::{AnimaModelConfig, load_config, update_config_at};
use crate::rt::internal_api::validation::ApiError;
use crate::rt::internal_auth::Caller;
use crate::rt::mcp::surface::{has_newstaff_skill, read_anima_supervisor};
use crate::rt::paths::animas_dir_in;
use crate::rt::settings_store::update_status;

use super::{InternalApiState, RequestCaller, parse_model_request};

fn py_truthy_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn py_path_name(template: &str) -> String {
    template
        .split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or("")
        .to_string()
}

fn error_response(err: CreateError) -> Response {
    let status = match err {
        CreateError::FileExists(_) => 409,
        CreateError::Value(_) | CreateError::FileNotFound(_) => 422,
        CreateError::Other(_) => 500,
    };
    ApiError::detail(status, err.message()).into_response()
}

fn register_anima_in_config(data_dir: &std::path::Path, anima_dir: &std::path::Path) {
    let path = config_path(Some(data_dir));
    if !path.is_file() {
        return;
    }
    let config = match load_config(&path) {
        Ok(config) => config,
        Err(_) => return,
    };
    let name = match anima_dir.file_name().and_then(|value| value.to_str()) {
        Some(name) => name,
        None => return,
    };
    if config.animas.contains_key(name) {
        return;
    }
    let supervisor = read_anima_supervisor(anima_dir);
    let _ = update_config_at(&path, |config| {
        if !config.animas.contains_key(name) {
            config.animas.insert(
                name.to_string(),
                AnimaModelConfig {
                    supervisor: supervisor.clone(),
                    ..Default::default()
                },
            );
        }
        Ok(())
    });
}

pub async fn internal_anima_create(
    State(state): State<InternalApiState>,
    Extension(RequestCaller(caller)): Extension<RequestCaller>,
    request: Request,
) -> Response {
    let body = match parse_model_request(request, super::validation::validate_anima_create).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let calling_anima = body
        .get("calling_anima")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let caller = caller.as_ref();
    if let Some(error) = state.ensure_self(caller, &calling_anima) {
        return error.into_response();
    }
    if let Some(Caller::Anima(caller_name)) = caller {
        let has_skill = has_newstaff_skill(&animas_dir_in(&state.data_dir).join(caller_name));
        if !has_skill && state.auth_mode != "log" {
            return ApiError::detail(403, t("server.internal_newstaff_required", &[]))
                .into_response();
        }
        if let Some(supervisor) = body.get("supervisor").and_then(Value::as_str)
            && let Some(error) = state.ensure_self_or_descendant(caller, supervisor)
        {
            return error.into_response();
        }
    }
    let name = body.get("name").and_then(Value::as_str);
    if let Some(name) = name
        && let Some(detail) = validate_anima_name(name)
    {
        return ApiError::detail(422, detail).into_response();
    }
    let name = name.map(str::to_string);
    let supervisor = body
        .get("supervisor")
        .and_then(Value::as_str)
        .map(str::to_string);
    let role = body.get("role").and_then(Value::as_str).map(str::to_string);
    let template = body
        .get("template")
        .and_then(Value::as_str)
        .map(str::to_string);
    let content = body
        .get("character_sheet_content")
        .and_then(Value::as_str)
        .map(str::to_string);
    let sheet_path = body
        .get("character_sheet_path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let creation_type = body
        .get("creation_type")
        .and_then(Value::as_str)
        .unwrap_or("character_sheet");
    let is_blank = creation_type == "blank";
    let is_template = creation_type == "template";
    if is_blank {
        if name.as_deref().is_none_or(str::is_empty) {
            return ApiError::detail(422, "name is required for blank creation").into_response();
        }
    } else if is_template {
        let Some(template_name) = template.as_deref().filter(|s| !s.is_empty()) else {
            return ApiError::detail(422, "valid template is required").into_response();
        };
        if py_path_name(template_name) != template_name || template_name.contains("..") {
            return ApiError::detail(422, "valid template is required").into_response();
        }
    } else {
        let has_content = content.as_deref().is_some_and(|s| !s.is_empty());
        let has_path = sheet_path.as_deref().is_some_and(|s| !s.is_empty());
        if !has_content && !has_path {
            return ApiError::detail(
                422,
                "Either character_sheet_content or character_sheet_path is required",
            )
            .into_response();
        }
    }
    let data_dir = state.data_dir.clone();
    let process_role = state.process_role.clone();
    let animas_dir = animas_dir_in(&data_dir);
    let calling = calling_anima.clone();
    let blocking = tokio::task::spawn_blocking(move || {
        let ctx = FactoryCtx::from_data_dir(&data_dir, &process_role);
        let result = if is_blank {
            create_blank(&ctx, &animas_dir, name.as_deref().unwrap_or(""))
        } else if is_template {
            create_from_template(
                &ctx,
                &animas_dir,
                template.as_deref().unwrap_or(""),
                name.as_deref(),
            )
        } else {
            let md_path = sheet_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(std::path::Path::new);
            create_from_md(
                &ctx,
                &animas_dir,
                md_path,
                name.as_deref(),
                content.as_deref(),
                supervisor.as_deref(),
                role.as_deref(),
            )
        };
        let anima_dir = result?;
        if anima_dir.join("status.json").is_file() && !calling.is_empty() {
            let _ = update_status(&anima_dir, &data_dir, &process_role, |status| {
                if !py_truthy_value(status.get("supervisor")) {
                    status.insert("supervisor".into(), Value::String(calling.clone()));
                }
            });
        }
        register_anima_in_config(&data_dir, &anima_dir);
        Ok::<_, CreateError>(anima_dir)
    });
    match blocking.await {
        Ok(Ok(anima_dir)) => {
            let mut out = Map::new();
            out.insert("status".into(), Value::String("ok".into()));
            out.insert(
                "anima_dir".into(),
                Value::String(anima_dir.to_string_lossy().to_string()),
            );
            (StatusCode::OK, Json(Value::Object(out))).into_response()
        }
        Ok(Err(error)) => error_response(error),
        Err(error) => ApiError::detail(500, error.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::config::Config;
    use crate::rt::internal_api::CallHumanKeys;
    use crate::rt::internal_auth::InternalAuth;
    use axum::body::Body;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex};
    use tower::ServiceExt;

    fn golden_state(data: &Path) -> InternalApiState {
        InternalApiState {
            data_dir: data.to_path_buf(),
            auth: InternalAuth::from_secret([7u8; 32]),
            auth_mode: "off".to_string(),
            process_role: "root".to_string(),
            wake: Arc::new(|_, _| {}),
            reload: Arc::new(|_| {}),
            notify: Arc::new(|_| {}),
            call_human_keys: Arc::new(Mutex::new(CallHumanKeys::new())),
            clock: Arc::new(crate::rt::state::now_local),
            new_post_id: Arc::new(|| "0123456789abcdef".to_string()),
            env: Arc::new(BTreeMap::new()),
            events: None,
        }
    }

    fn deep_merge(target: &mut Value, patch: &Value) {
        if let (Some(target_map), Some(patch_map)) = (target.as_object_mut(), patch.as_object()) {
            for (key, patch_value) in patch_map {
                match target_map.get_mut(key) {
                    Some(existing) if existing.is_object() && patch_value.is_object() => {
                        deep_merge(existing, patch_value);
                    }
                    _ => {
                        target_map.insert(key.clone(), patch_value.clone());
                    }
                }
            }
        }
    }

    fn expand_data(value: Value, data: &str) -> Value {
        match value {
            Value::String(text) => Value::String(text.replace("<DATA>", data)),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| expand_data(item, data))
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, item)| (key, expand_data(item, data)))
                    .collect(),
            ),
            other => other,
        }
    }

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    fn walk_tree(base: &Path, root: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(base)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                out.push(format!("{rel}/"));
                walk_tree(&path, root, out);
            } else {
                out.push(rel);
            }
        }
    }

    fn tree_listing(root: &Path) -> Vec<String> {
        let mut out = Vec::new();
        walk_tree(root, root, &mut out);
        out
    }

    fn walk_files(base: &Path, root: &Path, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = fs::read_dir(base)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk_files(&path, root, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, fs::read_to_string(&path).unwrap());
            }
        }
    }

    fn normalize_string(value: &str, data_dir: &str) -> String {
        static ISO: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})")
                .unwrap()
        });
        static STAMP: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\d{8}_\d{6}").unwrap());
        let value = ISO.replace_all(value, "<NOW>");
        let value = STAMP.replace_all(&value, "<STAMP>");
        value.replace(data_dir, "<DATA>")
    }

    fn normalize_value(value: Value, data_dir: &str) -> Value {
        match value {
            Value::String(text) => Value::String(normalize_string(&text, data_dir)),
            Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .map(|item| normalize_value(item, data_dir))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(
                        normalize_string(&key, data_dir),
                        normalize_value(item, data_dir),
                    );
                }
                Value::Object(out)
            }
            other => other,
        }
    }

    #[tokio::test]
    async fn golden_anima_create() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/anima_create");
        let seed_config: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("seed/config.json")).unwrap())
                .unwrap();
        let expected: Value =
            serde_json::from_str(&fs::read_to_string(fixture.join("expected.json")).unwrap())
                .unwrap();
        let cases = expected["cases"].as_array().unwrap();

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let data_dir = base.join(id).join("data");
            fs::create_dir_all(data_dir.join("animas")).unwrap();
            let mut config = seed_config.clone();
            deep_merge(&mut config, &case["config_patch"]);
            let mut config_text = serde_json::to_string_pretty(&config).unwrap();
            config_text.push('\n');
            fs::write(data_dir.join("config.json"), config_text).unwrap();
            for (rel, content) in case["seed_files"].as_object().unwrap() {
                let target = data_dir.join(rel);
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(target, content.as_str().unwrap()).unwrap();
            }
            let data_dir = data_dir.canonicalize().unwrap();
            let data_text = data_dir.to_str().unwrap();
            let request_body = expand_data(case["request_body"].clone(), data_text);
            let request = Request::builder()
                .method("POST")
                .uri("/api/internal/anima/create")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&request_body).unwrap()))
                .unwrap();
            let response = internal_anima_create(
                State(golden_state(&data_dir)),
                Extension(RequestCaller(None)),
                request,
            )
            .await;
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body_json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

            let files: Map<String, Value> = walk_files_collect(&data_dir);
            let actual = json!({
                "id": id,
                "method": "POST",
                "path": "/api/internal/anima/create",
                "request_body": case["request_body"],
                "config_patch": case["config_patch"],
                "seed_files": case["seed_files"],
                "status": status,
                "body_json": body_json,
                "tree": tree_listing(&data_dir),
                "files": files,
            });
            let actual = normalize_value(actual, data_text);
            assert_eq!(
                &actual,
                case,
                "case {id} mismatch\nactual: {}",
                serde_json::to_string_pretty(&actual).unwrap()
            );
        }
    }

    fn write_create_test_config(data: &Path, animas: Value) {
        let mut config = Config::default().to_value();
        config["setup_complete"] = json!(true);
        config["animas"] = animas;
        fs::write(
            config_path(Some(data)),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
    }

    fn write_caller(data: &Path, name: &str) {
        let dir = animas_dir_in(data).join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("IDENTITY.md"), format!("# {name}\n")).unwrap();
        fs::write(dir.join("status.json"), "{}\n").unwrap();
    }

    fn grant_newstaff(data: &Path, name: &str) {
        let skill_dir = animas_dir_in(data).join(name).join("skills/newstaff");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), "# New staff\n").unwrap();
    }

    fn create_request(body: Value, token: Option<&str>) -> Request {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/internal/anima/create")
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header(crate::rt::internal_auth::HEADER, token);
        }
        builder
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    }

    async fn call_create(
        state: InternalApiState,
        caller: Option<Caller>,
        body: Value,
    ) -> (u16, Value) {
        let response = internal_anima_create(
            State(state),
            Extension(RequestCaller(caller)),
            create_request(body, None),
        )
        .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn create_middleware_requires_internal_token_in_enforce_mode() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({}));
        let mut state = golden_state(&data);
        state.auth_mode = "enforce".to_string();
        let app = crate::rt::internal_api::router(state);
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/internal/anima/create")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"creation_type":"blank","name":"alice"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            json!({"detail": t("server.internal_auth_required", &[])})
        );
    }

    #[tokio::test]
    async fn create_requires_newstaff_skill_for_anima_caller() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({"caller": {}}));
        write_caller(&data, "caller");
        let (status, body) = call_create(
            golden_state(&data),
            Some(Caller::Anima("caller".to_string())),
            json!({"creation_type": "blank", "name": "newbie", "calling_anima": "caller"}),
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(
            body,
            json!({"detail": t("server.internal_newstaff_required", &[])})
        );
        assert!(!animas_dir_in(&data).join("newbie").exists());
    }

    #[tokio::test]
    async fn create_rejects_caller_identity_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({"caller": {}, "other": {}}));
        write_caller(&data, "caller");
        grant_newstaff(&data, "caller");
        let (status, body) = call_create(
            golden_state(&data),
            Some(Caller::Anima("caller".to_string())),
            json!({"creation_type": "blank", "name": "newbie", "calling_anima": "other"}),
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(
            body,
            json!({"detail": t(
                "server.internal_identity_mismatch",
                &[("caller", "caller"), ("claimed", "other")]
            )})
        );
        assert!(!animas_dir_in(&data).join("newbie").exists());
    }

    #[tokio::test]
    async fn create_accepts_descendant_supervisor_and_registers_config() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(
            &data,
            json!({"caller": {}, "sub": {"supervisor": "caller"}}),
        );
        write_caller(&data, "caller");
        grant_newstaff(&data, "caller");
        let (status, body) = call_create(
            golden_state(&data),
            Some(Caller::Anima("caller".to_string())),
            json!({
                "creation_type": "blank",
                "name": "newbie",
                "calling_anima": "caller",
                "supervisor": "sub"
            }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "ok");
        assert_eq!(
            body["anima_dir"],
            animas_dir_in(&data)
                .join("newbie")
                .to_string_lossy()
                .as_ref()
        );
        assert!(animas_dir_in(&data).join("newbie/status.json").is_file());
        let config = load_config(config_path(Some(&data))).unwrap();
        let created = config.animas.get("newbie").expect("newbie registered");
        assert_eq!(created.supervisor.as_deref(), Some("caller"));
    }

    #[tokio::test]
    async fn create_rejects_non_subordinate_supervisor() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({"caller": {}, "boss": {}}));
        write_caller(&data, "caller");
        grant_newstaff(&data, "caller");
        let (status, body) = call_create(
            golden_state(&data),
            Some(Caller::Anima("caller".to_string())),
            json!({
                "creation_type": "blank",
                "name": "newbie",
                "calling_anima": "caller",
                "supervisor": "boss"
            }),
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(
            body,
            json!({"detail": t(
                "server.internal_not_subordinate",
                &[("caller", "caller"), ("claimed", "boss")]
            )})
        );
        assert!(!animas_dir_in(&data).join("newbie").exists());
    }

    #[tokio::test]
    async fn create_log_mode_skips_newstaff_and_identity_enforcement() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({"caller": {}, "boss": {}}));
        write_caller(&data, "caller");
        let mut state = golden_state(&data);
        state.auth_mode = "log".to_string();
        let (status, body) = call_create(
            state,
            Some(Caller::Anima("caller".to_string())),
            json!({
                "creation_type": "blank",
                "name": "newbie",
                "calling_anima": "other",
                "supervisor": "boss"
            }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "ok");
        assert!(animas_dir_in(&data).join("newbie/status.json").is_file());
    }

    #[tokio::test]
    async fn create_router_accepts_caller_token_with_newstaff_skill() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({"caller": {}}));
        write_caller(&data, "caller");
        grant_newstaff(&data, "caller");
        let mut state = golden_state(&data);
        state.auth_mode = "enforce".to_string();
        let token = state.auth.token_for_anima("caller");
        let app = crate::rt::internal_api::router(state);
        let body = json!({
            "creation_type": "blank",
            "name": "newbie",
            "calling_anima": "caller"
        });
        let response = app
            .oneshot(create_request(body, Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert!(animas_dir_in(&data).join("newbie/status.json").is_file());
        let config = load_config(config_path(Some(&data))).unwrap();
        let created = config.animas.get("newbie").expect("newbie registered");
        assert_eq!(created.supervisor.as_deref(), Some("caller"));
    }

    #[tokio::test]
    async fn create_invalid_body_fields_return_422_validation_errors() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        write_create_test_config(&data, json!({}));
        let (status, body) = call_create(
            golden_state(&data),
            None,
            json!({"creation_type": "weird", "name": 123}),
        )
        .await;
        assert_eq!(status, 422);
        let errors = body["detail"].as_array().unwrap();
        assert!(errors.iter().any(|item| {
            item["type"] == "literal_error" && item["loc"] == json!(["body", "creation_type"])
        }));
        assert!(errors.iter().any(|item| {
            item["type"] == "string_type" && item["loc"] == json!(["body", "name"])
        }));
    }

    fn walk_files_collect(data: &Path) -> Map<String, Value> {
        let mut out = BTreeMap::new();
        walk_files(data, data, &mut out);
        out.into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect()
    }
}
