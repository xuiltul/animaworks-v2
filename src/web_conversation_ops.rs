//! Runtime conversation mutation routes: `DELETE /api/animas/{name}/conversation`
//! and `POST /api/animas/{name}/conversation/compress` (v1 `server/routes/memory_routes.py`
//! 272-315, runner handlers `core/runtime/runner.py` 845-852 and 877-890).
//!
//! v1 runs both through the anima's `ConversationMemory` and its StateWriter without the chat
//! thread lock (runner.py 845-852, 877-890), so a running chat never delays them; the Rust
//! routes do the same. A failure is FastAPI's unhandled 500 (`text/plain`).

use crate::api;
use crate::rt::config::load_model_config_in;
use crate::rt::llm::helper_completion::one_shot_helper_completion;
use crate::rt::llm::oneshot::{OneShotDeps, OneShotRequest};
use crate::rt::memory::conversation::HelperLlm;
use crate::rt::memory::conversation::memory::ConversationMemory;
use crate::rt::runtime::fallback;
use crate::rt::runtime::rate_guard::RateGuard;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const DEFAULT_THREAD_ID: &str = "default";

#[derive(Clone)]
pub(crate) struct ConversationOps {
    data_dir: PathBuf,
    helper: HelperLlm,
}

impl ConversationOps {
    pub(crate) fn new(data_dir: PathBuf, helper: HelperLlm) -> Self {
        Self { data_dir, helper }
    }

    #[cfg(test)]
    fn offline(data_dir: PathBuf, helper: HelperLlm) -> Self {
        Self::new(data_dir, helper)
    }
}

/// Production helper-model assembly for conversation compression (v1
/// `core/memory/conversation/compression.py::_call_llm` -> `one_shot_helper_completion`).
/// `actor` is the anima the rate guard names as `updated_by`: v1 runs chat in the anima's
/// runner child (env `ANIMAWORKS_ANIMA_NAME`), while the web routes run in the server process
/// and record the env fallback.
pub(crate) fn production_helper(
    data_dir: PathBuf,
    env: Vec<(String, String)>,
    actor: Option<String>,
) -> HelperLlm {
    Arc::new(move |call| {
        let data_dir = data_dir.clone();
        let env = env.clone();
        let actor = actor.clone();
        Box::pin(async move {
            let config_path = crate::rt::config::config_path(Some(data_dir.as_path()));
            let config = if config_path.exists() {
                crate::rt::config::load_config(&config_path)?
            } else {
                crate::rt::config::Config::default()
            };
            let mut guard = RateGuard::new(
                Some(config.llm_rate_guard.clone()),
                Some(data_dir.join("shared").join("llm_rate_guard.json")),
            );
            if let Some(actor) = actor {
                guard = guard.with_actor(actor);
            }
            let deps = OneShotDeps {
                data_dir: data_dir.clone(),
                config,
                guard,
                http: reqwest::Client::new(),
                claude_cli: fallback::cli_path_for_mode(crate::rt::engine::Mode::S),
                codex_cli: fallback::cli_path_for_mode(crate::rt::engine::Mode::C),
                env,
            };
            let request = OneShotRequest {
                prompt: call.user,
                system_prompt: call.system,
                model: String::new(),
                credential: String::new(),
                max_tokens: Some(call.max_tokens as i64),
                ..OneShotRequest::default()
            };
            one_shot_helper_completion(&deps, &call.role, &call.anima_dir, request)
                .await
                .ok_or_else(|| {
                    anyhow::anyhow!("All helper-model backends failed for conversation LLM call")
                })
        })
    })
}

pub(crate) fn router<S>(ops: ConversationOps) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/api/animas/{name}/conversation", delete(clear))
        .route("/api/animas/{name}/conversation/compress", post(compress))
        .with_state(ops)
}

/// FastAPI's answer to an unhandled exception in a route.
pub(crate) fn unhandled() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        "Internal Server Error",
    )
        .into_response()
}

/// Starlette matches routes on the percent-decoded path, so a `%2F` in `{name}` never reaches
/// v1's route (404 `Not Found`); axum decodes after matching, so refuse it here.
fn missing_route(name: &str) -> Option<Response> {
    crate::web::has_encoded_slash(&[name]).then(|| crate::web::route_not_found().into_response())
}

fn anima_dir(ops: &ConversationOps, name: &str) -> PathBuf {
    crate::rt::paths::animas_dir_in(&ops.data_dir).join(name)
}

fn conversation(
    ops: &ConversationOps,
    anima_dir: &std::path::Path,
) -> Result<ConversationMemory, anyhow::Error> {
    let model_config = load_model_config_in(&ops.data_dir, anima_dir)?;
    Ok(ConversationMemory::new(
        anima_dir,
        model_config,
        DEFAULT_THREAD_ID,
        Arc::clone(&ops.helper),
    )
    .with_data_dir(&ops.data_dir))
}

async fn clear(State(ops): State<ConversationOps>, Path(name): Path<String>) -> Response {
    if let Some(response) = missing_route(&name) {
        return response;
    }
    let dir = anima_dir(&ops, &name);
    if !dir.exists() {
        return api::not_found(&name).into_response();
    }
    match clear_inner(&ops, &dir).await {
        Ok(()) => Json(json!({"status": "cleared", "anima": name})).into_response(),
        Err(err) => {
            eprintln!("conversation clear failed for {name}: {err:#}");
            unhandled()
        }
    }
}

async fn clear_inner(
    ops: &ConversationOps,
    anima_dir: &std::path::Path,
) -> Result<(), anyhow::Error> {
    conversation(ops, anima_dir)?.aclear().await
}

async fn compress(State(ops): State<ConversationOps>, Path(name): Path<String>) -> Response {
    if let Some(response) = missing_route(&name) {
        return response;
    }
    let dir = anima_dir(&ops, &name);
    if !dir.exists() {
        return api::not_found(&name).into_response();
    }
    match compress_inner(&ops, &dir, &name).await {
        Ok(body) => Json(body).into_response(),
        Err(err) => {
            eprintln!("conversation compress failed for {name}: {err:#}");
            unhandled()
        }
    }
}

async fn compress_inner(
    ops: &ConversationOps,
    anima_dir: &std::path::Path,
    name: &str,
) -> Result<Value, anyhow::Error> {
    let conv = conversation(ops, anima_dir)?;
    let compressed = conv.compress_if_needed().await?;
    let state = conv.load();
    Ok(json!({
        "compressed": compressed,
        "anima": name,
        "total_turn_count": state.total_turn_count(),
        "total_token_estimate": state.total_token_estimate(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::Mutex;
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).expect("create dst");
        for entry in fs::read_dir(src).expect("read seed") {
            let entry = entry.expect("seed entry");
            let from = entry.path();
            let to = dst.join(entry.file_name());
            if entry.file_type().expect("file type").is_dir() {
                copy_tree(&from, &to);
            } else {
                fs::copy(&from, &to).expect("copy seed file");
            }
        }
    }

    fn walk_files(base: &Path, data_dir: &Path, out: &mut BTreeMap<String, String>) {
        if !base.exists() {
            return;
        }
        let mut entries: Vec<_> = fs::read_dir(base)
            .expect("read anima dir")
            .map(|entry| entry.expect("anima entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type().expect("file type").is_dir() {
                walk_files(&path, data_dir, out);
            } else {
                let rel = path
                    .strip_prefix(data_dir)
                    .expect("relative to data")
                    .to_string_lossy()
                    .replace('\\', "/");
                let content = fs::read_to_string(&path).expect("read anima file");
                out.insert(rel, content);
            }
        }
    }

    fn anima_files(data_dir: &Path, name: &str) -> Value {
        let mut files = BTreeMap::new();
        walk_files(&data_dir.join("animas").join(name), data_dir, &mut files);
        Value::Object(
            files
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
        )
    }

    #[tokio::test]
    async fn encoded_slash_in_name_is_not_found_and_touches_nothing() {
        let tmp = tempdir().expect("temp dir");
        let data_dir = tmp.path().join("data");
        let outside = data_dir.join("state");
        fs::create_dir_all(data_dir.join("animas")).expect("animas dir");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("conversation.json"), "{\"keep\": true}").expect("seed");
        let helper: HelperLlm = Arc::new(|_call| {
            Box::pin(async { Err::<String, anyhow::Error>(anyhow::anyhow!("not called")) })
        });
        let app = router::<()>(ConversationOps::offline(data_dir.clone(), helper));
        for (method, path) in [
            (Method::DELETE, "/api/animas/..%2F/conversation"),
            (Method::POST, "/api/animas/..%2F/conversation/compress"),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .expect("request");
            let resp = app.clone().oneshot(request).await.expect("response");
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("body");
            assert_eq!(body.as_ref(), br#"{"detail":"Not Found"}"#, "{path}");
        }
        assert_eq!(
            fs::read_to_string(outside.join("conversation.json")).expect("still there"),
            "{\"keep\": true}"
        );
    }

    #[tokio::test]
    async fn conversation_ops_golden() {
        let golden_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/conversation_ops/expected.json");
        let golden: Value =
            serde_json::from_str(&fs::read_to_string(&golden_path).expect("read golden"))
                .expect("parse golden");
        let tmp = tempdir().expect("temp dir");
        let seed = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/conversation_ops/seed/data");
        let data_dir = tmp.path().join("data");
        copy_tree(&seed, &data_dir);
        let helper_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
        let helper: HelperLlm = {
            let data_dir = data_dir.clone();
            let helper_calls = Arc::clone(&helper_calls);
            Arc::new(move |call| {
                let anima_dir = call
                    .anima_dir
                    .to_string_lossy()
                    .replace(data_dir.to_string_lossy().as_ref(), "<DATA>");
                helper_calls.lock().expect("calls lock").push(json!({
                    "role": call.role,
                    "anima_dir": anima_dir,
                    "system": call.system,
                    "user": call.user,
                    "max_tokens": call.max_tokens,
                }));
                Box::pin(async move {
                    Ok::<String, anyhow::Error>(
                        "Compressed summary from golden helper.".to_string(),
                    )
                })
            })
        };
        let app = router::<()>(ConversationOps::offline(data_dir.clone(), helper));

        for case in golden["cases"].as_array().expect("cases") {
            let id = case["id"].as_str().expect("case id");
            helper_calls.lock().expect("calls lock").clear();
            let method = Method::from_bytes(case["method"].as_str().expect("method").as_bytes())
                .expect("valid method");
            let request = Request::builder()
                .method(method)
                .uri(case["path"].as_str().expect("path"))
                .body(Body::empty())
                .expect("request");
            let resp = app.clone().oneshot(request).await.expect("response");
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("body bytes");
            let body_text = String::from_utf8(bytes.to_vec()).expect("utf8 body");
            assert_eq!(
                status as u64,
                case["status"].as_u64().unwrap(),
                "status {id}"
            );
            assert_eq!(
                content_type,
                case["content_type"].as_str().unwrap(),
                "content_type {id}"
            );
            assert_eq!(
                body_text,
                case["body_text"].as_str().unwrap(),
                "body_text {id}"
            );
            let anima = case["anima"].as_str().expect("anima");
            let actual_files = anima_files(&data_dir, anima);
            assert_eq!(actual_files, case["anima_files"], "anima_files {id}");
            let actual_calls = Value::Array(
                helper_calls
                    .lock()
                    .expect("calls lock")
                    .iter()
                    .cloned()
                    .collect(),
            );
            assert_eq!(actual_calls, case["helper_calls"], "helper_calls {id}");
        }
    }
}
