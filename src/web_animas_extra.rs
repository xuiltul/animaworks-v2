//! v1 A1a extras: background tasks, active-skill writes and skill trust promotion.

use axum::body::Bytes;
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use std::path::{Path as FsPath, PathBuf};

use crate::Shared;
use crate::rt::comms::interaction_store::{InteractionResult, InteractionRouter, ResolveArgs};
use crate::rt::slack::inbound::SlackInboundState;

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn detail(code: StatusCode, text: String) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"detail": text})))
}

fn list_background_tasks_blocking(dir: PathBuf) -> Value {
    let bg_dir = dir.join("state").join("background_tasks");
    let mut tasks = Vec::new();
    if bg_dir.exists() {
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&bg_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".json"))
            })
            .collect();
        paths.sort();
        paths.reverse();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            tasks.push(data);
        }
    }
    json!({"tasks": tasks})
}

async fn list_background_tasks(State(a): State<Shared>, Path(name): Path<String>) -> Out {
    let dir = crate::rt::paths::animas_dir_in(&a.root).join(&name);
    if !dir.exists() {
        return Err(detail(
            StatusCode::NOT_FOUND,
            format!("Anima not found: {name}"),
        ));
    }
    let tasks = tokio::task::spawn_blocking(move || list_background_tasks_blocking(dir))
        .await
        .map_err(|_| crate::web::internal_error())?;
    Ok(Json(tasks))
}

async fn get_background_task(
    State(a): State<Shared>,
    Path((name, task_id)): Path<(String, String)>,
) -> Out {
    if crate::web::has_encoded_slash(&[&name, &task_id]) {
        return Err(crate::web::route_not_found());
    }
    let dir = crate::rt::paths::animas_dir_in(&a.root).join(name);
    let path = dir
        .join("state")
        .join("background_tasks")
        .join(format!("{task_id}.json"));
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        if !path.exists() {
            return Err("missing".into());
        }
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| crate::web::internal_error())?;
    match result {
        Ok(data) => Ok(Json(data)),
        Err(msg) if msg == "missing" => Err(detail(
            StatusCode::NOT_FOUND,
            format!("Background task not found: {task_id}"),
        )),
        Err(msg) => Err(detail(StatusCode::INTERNAL_SERVER_ERROR, msg)),
    }
}

fn strip_ascii(bytes: &[u8]) -> &[u8] {
    fn ws(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
    }
    let mut start = 0;
    while start < bytes.len() && ws(bytes[start]) {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && ws(bytes[end - 1]) {
        end -= 1;
    }
    &bytes[start..end]
}

pub(crate) fn pydantic_err(kind: &str, loc: Value, msg: &str, input: Value) -> Value {
    let mut e = Map::new();
    e.insert("type".into(), Value::String(kind.into()));
    e.insert("loc".into(), loc);
    e.insert("msg".into(), Value::String(msg.into()));
    e.insert("input".into(), input);
    Value::Object(e)
}

pub(crate) fn request_is_json(headers: &HeaderMap) -> bool {
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime == "application/json" || mime.ends_with("+json")
}

fn json_error_message(error: &serde_json::Error) -> &'static str {
    let text = error.to_string();
    if text.contains("key must be a string") || text.contains("object key") {
        "Expecting property name enclosed in double quotes"
    } else if text.contains("expected `:`") {
        "Expecting ':' delimiter"
    } else if text.contains("expected `,`") {
        "Expecting ',' delimiter"
    } else if text.contains("EOF while parsing a string") {
        "Unterminated string starting at"
    } else {
        "Expecting value"
    }
}

pub(crate) fn parse_body_json(
    body: &[u8],
    headers: &HeaderMap,
) -> Result<Value, (StatusCode, Json<Value>)> {
    let raw = strip_ascii(body);
    if raw.is_empty() {
        let e = pydantic_err("missing", json!(["body"]), "Field required", Value::Null);
        return Err(unprocessable(vec![e]));
    }
    if request_is_json(headers) {
        return match serde_json::from_slice::<Value>(raw) {
            Ok(v) => Ok(v),
            Err(error) => {
                let line_start = if error.line() <= 1 {
                    0
                } else {
                    raw.iter()
                        .enumerate()
                        .filter(|(_, byte)| **byte == b'\n')
                        .nth(error.line() - 2)
                        .map(|(i, _)| i + 1)
                        .unwrap_or(0)
                };
                let pos = line_start + error.column().saturating_sub(1);
                let mut e = Map::new();
                e.insert("type".into(), Value::String("json_invalid".into()));
                e.insert("loc".into(), json!(["body", pos]));
                e.insert("msg".into(), Value::String("JSON decode error".into()));
                e.insert("input".into(), json!({}));
                e.insert("ctx".into(), json!({"error": json_error_message(&error)}));
                Err(unprocessable(vec![Value::Object(e)]))
            }
        };
    }
    let text = match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => String::from_utf8_lossy(raw).into_owned(),
    };
    Ok(Value::String(text))
}

pub(crate) fn unprocessable(errors: Vec<Value>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": errors})),
    )
}

fn body_field_loc(field: &str) -> Value {
    json!(["body", field])
}

struct ActiveRequest {
    thread_id: String,
    refs: Vec<String>,
    confirm_risk: bool,
}

fn parse_active_request(
    body: &[u8],
    headers: &HeaderMap,
) -> Result<ActiveRequest, (StatusCode, Json<Value>)> {
    let raw = parse_body_json(body, headers)?;
    let Value::Object(obj) = &raw else {
        return Err(unprocessable(vec![pydantic_err(
            "model_attributes_type",
            json!(["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw,
        )]));
    };
    let mut errors = Vec::new();
    let thread_id = match obj.get("thread_id") {
        None => "default".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_field_loc("thread_id"),
                "Input should be a valid string",
                v.clone(),
            ));
            String::new()
        }
    };
    let refs = match obj.get("refs") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            for (i, item) in items.iter().enumerate() {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => errors.push(pydantic_err(
                        "string_type",
                        json!(["body", "refs", i]),
                        "Input should be a valid string",
                        other.clone(),
                    )),
                }
            }
            out
        }
        Some(v) => {
            errors.push(pydantic_err(
                "list_type",
                body_field_loc("refs"),
                "Input should be a valid list",
                v.clone(),
            ));
            Vec::new()
        }
    };
    let confirm_risk = match obj.get("confirm_risk") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => {
            errors.push(pydantic_err(
                "bool_type",
                body_field_loc("confirm_risk"),
                "Input should be a valid boolean",
                v.clone(),
            ));
            false
        }
    };
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    Ok(ActiveRequest {
        thread_id,
        refs,
        confirm_risk,
    })
}

struct TrustRequest {
    reference: String,
    trust_reason: String,
}

fn parse_trust_request(
    body: &[u8],
    headers: &HeaderMap,
) -> Result<TrustRequest, (StatusCode, Json<Value>)> {
    let raw = parse_body_json(body, headers)?;
    let Value::Object(obj) = &raw else {
        return Err(unprocessable(vec![pydantic_err(
            "model_attributes_type",
            json!(["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            raw,
        )]));
    };
    let mut errors = Vec::new();
    let reference = match obj.get("ref") {
        None => {
            errors.push(pydantic_err(
                "missing",
                body_field_loc("ref"),
                "Field required",
                raw.clone(),
            ));
            String::new()
        }
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_field_loc("ref"),
                "Input should be a valid string",
                v.clone(),
            ));
            String::new()
        }
    };
    let trust_reason = match obj.get("trust_reason") {
        None => "human_instruction".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            errors.push(pydantic_err(
                "string_type",
                body_field_loc("trust_reason"),
                "Input should be a valid string",
                v.clone(),
            ));
            String::new()
        }
    };
    if !errors.is_empty() {
        return Err(unprocessable(errors));
    }
    Ok(TrustRequest {
        reference,
        trust_reason,
    })
}

fn app_now_local_iso(a: &crate::App) -> String {
    let local = (a.now)().with_timezone(&crate::rt::state::app_offset());
    crate::rt::state::format_iso(&local)
}

fn utc_now_iso_from(dt: chrono::DateTime<chrono::Utc>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

pub(crate) async fn update_active_skills(
    State(a): State<Shared>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Out {
    if crate::web::has_encoded_slash(&[&name]) {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"detail": "Method Not Allowed"})),
        ));
    }
    let parsed = parse_active_request(&body, &headers)?;
    let dir = crate::web_skills::resolve_anima_dir(&a, &name)?;
    let thread_id = crate::web::validated_thread_id(&parsed.thread_id)?;
    let now_iso = app_now_local_iso(&a);
    let request_thread = thread_id.clone();
    let resolution = tokio::task::spawn_blocking(move || {
        crate::rt::prompt::skills::set_active_skill_refs(
            &dir,
            &parsed.refs,
            &request_thread,
            parsed.confirm_risk,
            &now_iso,
        )
    })
    .await
    .map_err(|_| crate::web::internal_error())?
    .map_err(|e| detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut map = Map::new();
    map.insert("anima".into(), Value::String(name));
    map.insert("thread_id".into(), Value::String(thread_id));
    if let Value::Object(fields) = resolution {
        map.extend(fields);
    }
    Ok(Json(Value::Object(map)))
}

fn human_actor(user: Option<Extension<crate::auth::RequestUser>>) -> String {
    user.and_then(|Extension(u)| {
        let username = u.username.trim();
        if username.is_empty() {
            None
        } else {
            Some(username.to_string())
        }
    })
    .unwrap_or_else(|| "local_user".to_string())
}

fn promote_skill_to_trusted_blocking(
    anima_dir: &FsPath,
    data_dir: &FsPath,
    reference: &str,
    actor: &str,
    trust_reason: &str,
    trusted_at: &str,
    scanned_at: &str,
) -> Result<Value, String> {
    let external_roots = crate::rt::prompt::config::Config::load(data_dir).skills_external_roots;
    let mut index = crate::rt::skills::index::SkillIndex::for_anima(
        anima_dir,
        Some(data_dir),
        Some(external_roots),
    );
    let Some(meta) = index.resolve_skill_reference(reference) else {
        return Err(format!("Skill not found: {reference}"));
    };
    if meta.is_procedure {
        return Err(
            "Procedure memories cannot be promoted directly; create a skill first".to_string(),
        );
    }
    if matches!(
        meta.lifecycle_state.as_str(),
        "archived" | "blocked" | "deleted"
    ) {
        return Err(format!(
            "Cannot promote lifecycle state: {}",
            meta.lifecycle_state
        ));
    }
    if matches!(meta.trust_level.as_str(), "blocked" | "quarantine") {
        return Err(format!("Cannot promote trust level: {}", meta.trust_level));
    }
    let promotion = meta
        .promotion_status
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    if promotion != "probation" {
        return Err("Only probation skills can be promoted to trusted".to_string());
    }
    if matches!(
        meta.security_verdict.as_str(),
        "dangerous" | "warn" | "caution"
    ) {
        return Err(format!(
            "Cannot promote unsafe skill: {}",
            meta.security_verdict
        ));
    }

    let skill_path = meta.path.clone();
    let text = std::fs::read_to_string(&skill_path).map_err(|e| e.to_string())?;
    let (mut frontmatter, body) = crate::rt::memory::frontmatter::parse_frontmatter(&text);
    let scan_target = if skill_path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
        skill_path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| skill_path.clone())
    } else {
        skill_path.clone()
    };
    let scan = crate::rt::mcp::memory::skill_guard::scan_skill(&scan_target);
    if matches!(scan.verdict.as_str(), "dangerous" | "warn" | "caution")
        || !scan.size_violations.is_empty()
    {
        return Err(format!("Cannot promote unsafe skill: {}", scan.verdict));
    }

    let source_value = match frontmatter.get("source") {
        Some(Value::String(s)) => json!({"type": s}),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        _ => json!({"type": "anima"}),
    };
    let mut security = Map::new();
    security.insert("verdict".into(), Value::String(scan.verdict.clone()));
    security.insert("scan_status".into(), Value::String("scanned".into()));
    security.insert("findings".into(), Value::Array(scan.findings_values()));
    security.insert("scanned_at".into(), Value::String(scanned_at.to_string()));
    security.insert(
        "scanner_version".into(),
        Value::String(crate::rt::mcp::memory::skill_guard::SCANNER_VERSION.to_string()),
    );

    frontmatter.insert("trust_level".into(), Value::String("trusted".into()));
    frontmatter.insert("promotion_status".into(), Value::String("trusted".into()));
    frontmatter.insert("source".into(), source_value);
    frontmatter.insert(
        "skill_policy".into(),
        json!({"use_mode": "primary_guidance", "injection": "body_allowed"}),
    );
    frontmatter.insert("trusted_by".into(), Value::String(actor.to_string()));
    frontmatter.insert("trusted_at".into(), Value::String(trusted_at.to_string()));
    frontmatter.insert(
        "trust_reason".into(),
        Value::String(trust_reason.to_string()),
    );
    frontmatter.insert("security".into(), Value::Object(security));

    let rendered = crate::rt::memory::frontmatter::yaml_dump_preserve_order(&frontmatter)
        .trim()
        .to_string();
    let updated_text = format!("---\n{rendered}\n---\n\n{}\n", body.trim_end());

    let capture =
        crate::rt::memory::ledger::capture_skill_document(&skill_path, anima_dir, data_dir);
    crate::rt::state::atomic_write_text(&skill_path, &updated_text, None, false)
        .map_err(|e| e.to_string())?;
    if let Some(capture) = capture.as_ref() {
        crate::rt::memory::ledger::record_skill_change(crate::rt::memory::ledger::SkillChange {
            capture,
            anima_dir,
            data_dir,
            after_text: Some(&updated_text),
            after_exists: true,
            actor,
            route: "promote_skill_to_trusted",
            reason: trust_reason,
        })
        .map_err(|e| e.to_string())?;
    }
    crate::rt::memory::usage::record_event(
        anima_dir,
        crate::rt::memory::usage::UsageEvent {
            ts: trusted_at,
            skill_name: &meta.name,
            event_type: "patch",
            is_common: meta.is_common,
            is_procedure: false,
            reference: None,
            notes: Some("trusted_promotion"),
            source_origin: None,
        },
    )
    .map_err(|e| e.to_string())?;

    let path_string = skill_path
        .strip_prefix(anima_dir)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| skill_path.to_string_lossy().to_string());
    let mut result = Map::new();
    result.insert("skill_name".into(), Value::String(meta.name.clone()));
    result.insert("path".into(), Value::String(path_string));
    result.insert("trusted_by".into(), Value::String(actor.to_string()));
    result.insert("trusted_at".into(), Value::String(trusted_at.to_string()));
    result.insert(
        "trust_reason".into(),
        Value::String(trust_reason.to_string()),
    );
    Ok(Value::Object(result))
}

pub(crate) async fn trust_skill(
    State(a): State<Shared>,
    Path(name): Path<String>,
    user: Option<Extension<crate::auth::RequestUser>>,
    headers: HeaderMap,
    body: Bytes,
) -> Out {
    if crate::web::has_encoded_slash(&[&name]) {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"detail": "Method Not Allowed"})),
        ));
    }
    let parsed = parse_trust_request(&body, &headers)?;
    let dir = crate::web_skills::resolve_anima_dir(&a, &name)?;
    let actor = human_actor(user);
    let trusted_at = app_now_local_iso(&a);
    let scanned_at = utc_now_iso_from((a.now)());
    let root = a.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        promote_skill_to_trusted_blocking(
            &dir,
            &root,
            &parsed.reference,
            &actor,
            &parsed.trust_reason,
            &trusted_at,
            &scanned_at,
        )
    })
    .await
    .map_err(|_| crate::web::internal_error())?
    .map_err(|e| detail(StatusCode::BAD_REQUEST, e))?;
    let mut map = Map::new();
    map.insert("anima".into(), Value::String(name));
    map.insert("status".into(), Value::String("trusted".into()));
    if let Value::Object(fields) = result {
        map.extend(fields);
    }
    Ok(Json(Value::Object(map)))
}

fn resolve_actor(user: Option<Extension<crate::auth::RequestUser>>) -> String {
    user.and_then(|Extension(u)| {
        if u.username.is_empty() {
            None
        } else {
            Some(u.username)
        }
    })
    .unwrap_or_else(|| "web_user".to_string())
}

fn internal_message(text: String) -> (StatusCode, Json<Value>) {
    detail(StatusCode::INTERNAL_SERVER_ERROR, text)
}

pub(crate) async fn resolve_interaction(
    State(a): State<Shared>,
    Path((name, callback_id)): Path<(String, String)>,
    user: Option<Extension<crate::auth::RequestUser>>,
    body: Bytes,
) -> Out {
    if crate::web::has_encoded_slash(&[&name, &callback_id]) {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            Json(json!({"detail": "Method Not Allowed"})),
        ));
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') {
        return Err(detail(StatusCode::BAD_REQUEST, "Invalid anima name".into()));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| detail(StatusCode::BAD_REQUEST, "Invalid JSON body".into()))?;
    let (decision, comment) = match value.as_object() {
        Some(obj) => {
            let decision = obj
                .get("decision")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let comment = obj
                .get("comment")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (decision, comment)
        }
        None => (String::new(), String::new()),
    };
    if decision.is_empty() {
        return Err(detail(StatusCode::BAD_REQUEST, "Missing decision".into()));
    }
    let actor = resolve_actor(user);
    let root = a.root.clone();
    let now_fn = a.now;
    let callback_id_for_worker = callback_id.clone();
    let response_decision = decision.clone();
    let result =
        tokio::task::spawn_blocking(move || -> Result<Option<InteractionResult>, String> {
            let offset = crate::rt::state::app_offset();
            let state =
                SlackInboundState::new(&root).with_clock(move || now_fn().with_timezone(&offset));
            let router = InteractionRouter::from_state(&state);
            router
                .resolve(
                    &state,
                    ResolveArgs {
                        callback_id: callback_id_for_worker,
                        decision,
                        actor,
                        source: "web".to_string(),
                        comment,
                    },
                )
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|_| crate::web::internal_error())?
        .map_err(internal_message)?;
    match result {
        Some(_) => {
            let mut map = Map::new();
            map.insert("status".into(), Value::String("ok".into()));
            map.insert("decision".into(), Value::String(response_decision));
            Ok(Json(Value::Object(map)))
        }
        None => Err(detail(
            StatusCode::CONFLICT,
            "Already resolved or expired".into(),
        )),
    }
}

fn approve_page_blocking(
    root: PathBuf,
    callback_id: String,
    token: String,
    now_fn: fn() -> chrono::DateTime<chrono::Utc>,
) -> Result<String, (StatusCode, Json<Value>)> {
    let offset = crate::rt::state::app_offset();
    let router = InteractionRouter::with_clock_arc(
        &root,
        std::sync::Arc::new(move || now_fn().with_timezone(&offset)),
    );
    if !router.verify_approval_token(&callback_id, &token) {
        return Err(detail(
            StatusCode::FORBIDDEN,
            "Invalid or expired token".into(),
        ));
    }
    let request = match router.lookup(&callback_id) {
        Ok(Some(request)) => request,
        Ok(None) => {
            return Err(detail(
                StatusCode::NOT_FOUND,
                "Approval request not found or expired".into(),
            ));
        }
        Err(e) => return Err(internal_message(e.to_string())),
    };
    let mut context = Map::new();
    context.insert(
        "callback_id".into(),
        Value::String(request.callback_id.clone()),
    );
    context.insert("token".into(), Value::String(token));
    context.insert("category".into(), Value::String(request.category.clone()));
    context.insert(
        "options".into(),
        Value::Array(request.options.iter().cloned().map(Value::String).collect()),
    );
    context.insert(
        "anima_name".into(),
        Value::String(request.anima_name.clone()),
    );
    let context_json = crate::rt::board::activity::py_dumps_spaced(&Value::Object(context))
        .map_err(|e| internal_message(e.to_string()))?;
    let template = include_str!("web_approve.html");
    Ok(template.replace("__APPROVAL_CONTEXT__", &context_json))
}

async fn approve_page(
    State(a): State<Shared>,
    Path(callback_id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, (StatusCode, Json<Value>)> {
    if crate::web::has_encoded_slash(&[&callback_id]) {
        return Err(crate::web::route_not_found());
    }
    let token = crate::web::raw_query_params(raw_query.as_deref())
        .get("token")
        .cloned()
        .unwrap_or_default();
    let root = a.root.clone();
    let now_fn = a.now;
    let html = tokio::task::spawn_blocking(move || {
        approve_page_blocking(root, callback_id, token, now_fn)
    })
    .await
    .map_err(|_| crate::web::internal_error())??;
    Ok(Html(html).into_response())
}

enum ApprovePostFailure {
    InvalidToken,
    Other(String),
}

async fn approve_post(
    State(a): State<Shared>,
    Path(callback_id): Path<String>,
    body: Bytes,
) -> Out {
    if crate::web::has_encoded_slash(&[&callback_id]) {
        return Err(crate::web::route_not_found());
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| detail(StatusCode::BAD_REQUEST, "Invalid JSON body".into()))?;
    let Some(obj) = value.as_object() else {
        return Err(detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error".into(),
        ));
    };
    let token = obj
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let decision = obj
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let comment = obj
        .get("comment")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let actor = obj
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("web_user")
        .to_string();
    if token.is_empty() || decision.is_empty() {
        return Err(detail(
            StatusCode::BAD_REQUEST,
            "Missing token or decision".into(),
        ));
    }
    let root = a.root.clone();
    let now_fn = a.now;
    let callback_id_for_worker = callback_id.clone();
    let response_decision = decision.clone();
    let result = tokio::task::spawn_blocking(
        move || -> Result<Option<InteractionResult>, ApprovePostFailure> {
            let offset = crate::rt::state::app_offset();
            let state =
                SlackInboundState::new(&root).with_clock(move || now_fn().with_timezone(&offset));
            let router = InteractionRouter::from_state(&state);
            if !router.verify_approval_token(&callback_id_for_worker, &token) {
                return Err(ApprovePostFailure::InvalidToken);
            }
            router
                .resolve(
                    &state,
                    ResolveArgs {
                        callback_id: callback_id_for_worker,
                        decision,
                        actor,
                        source: "web".to_string(),
                        comment,
                    },
                )
                .map_err(|e| ApprovePostFailure::Other(e.to_string()))
        },
    )
    .await
    .map_err(|_| crate::web::internal_error())?;
    match result {
        Ok(Some(_)) => {
            let mut map = Map::new();
            map.insert("status".into(), Value::String("ok".into()));
            map.insert("decision".into(), Value::String(response_decision));
            Ok(Json(Value::Object(map)))
        }
        Ok(None) => Err(detail(
            StatusCode::CONFLICT,
            "Already resolved or expired".into(),
        )),
        Err(ApprovePostFailure::InvalidToken) => Err(detail(
            StatusCode::FORBIDDEN,
            "Invalid or expired token".into(),
        )),
        Err(ApprovePostFailure::Other(message)) => Err(internal_message(message)),
    }
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route(
            "/api/animas/{name}/background-tasks",
            get(list_background_tasks),
        )
        .route(
            "/api/animas/{name}/background-tasks/{task_id}",
            get(get_background_task),
        )
        .route("/api/animas/{name}/skills/trust", post(trust_skill))
        .route(
            "/api/animas/{name}/interactions/{callback_id}/resolve",
            post(resolve_interaction),
        )
        .route(
            "/api/approve/{callback_id}",
            get(approve_page).post(approve_post),
        )
}
