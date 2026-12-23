//! v1 `server/routes/skills.py` read routes: `GET /api/animas/{name}/skills` and
//! `GET /api/animas/{name}/skills/active` (A1a). The writes (`PUT .../skills/active`,
//! `POST .../skills/trust`) follow in the same WP.

use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::Shared;

type Out = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn detail(code: StatusCode, text: String) -> (StatusCode, Json<Value>) {
    (code, Json(json!({"detail": text})))
}

/// v1 `_resolve_anima_dir`: 400 for `..`, `/` or `\`, 404 when `animas_dir / name` does not
/// exist. A `%2F` in the path parameter never reaches v1's route (Starlette 404).
pub(crate) fn resolve_anima_dir(
    a: &crate::App,
    name: &str,
) -> Result<std::path::PathBuf, (StatusCode, Json<Value>)> {
    if crate::web::has_encoded_slash(&[name]) {
        return Err(crate::web::route_not_found());
    }
    if name.contains("..") || name.contains('\\') {
        return Err(detail(StatusCode::BAD_REQUEST, "Invalid anima name".into()));
    }
    let dir = crate::rt::paths::animas_dir_in(&a.root).join(name);
    if !dir.exists() {
        return Err(detail(
            StatusCode::NOT_FOUND,
            format!("Anima not found: {name}"),
        ));
    }
    Ok(dir)
}

fn thread_id(raw: &Option<String>) -> Result<String, (StatusCode, Json<Value>)> {
    let params = crate::web::raw_query_params(raw.as_deref());
    let value = params
        .get("thread_id")
        .map(String::as_str)
        .unwrap_or("default");
    crate::web::validated_thread_id(value)
}

async fn list_skills(
    State(a): State<Shared>,
    Path(name): Path<String>,
    RawQuery(raw): RawQuery,
) -> Out {
    let dir = resolve_anima_dir(&a, &name)?;
    let thread_id = thread_id(&raw)?;
    let thread = thread_id.clone();
    let skills = tokio::task::spawn_blocking(move || {
        crate::rt::prompt::skills::skill_catalog(&dir, &thread)
    })
    .await
    .map_err(|_| crate::web::internal_error())?;
    Ok(Json(json!({
        "anima": name,
        "thread_id": thread_id,
        "skills": skills,
    })))
}

async fn active_skills(
    State(a): State<Shared>,
    Path(name): Path<String>,
    RawQuery(raw): RawQuery,
) -> Out {
    let dir = resolve_anima_dir(&a, &name)?;
    let thread_id = thread_id(&raw)?;
    let thread = thread_id.clone();
    let state = tokio::task::spawn_blocking(move || {
        crate::rt::prompt::skills::active_skill_state(&dir, &thread)
    })
    .await
    .map_err(|_| crate::web::internal_error())?;
    let mut body = serde_json::Map::new();
    body.insert("anima".into(), json!(name));
    body.insert("thread_id".into(), json!(thread_id));
    if let Value::Object(fields) = state {
        body.extend(fields);
    }
    Ok(Json(Value::Object(body)))
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/animas/{name}/skills", get(list_skills))
        .route(
            "/api/animas/{name}/skills/active",
            get(active_skills).put(crate::web_animas_extra::update_active_skills),
        )
}
