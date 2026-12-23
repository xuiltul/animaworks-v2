//! v1 `core/llm/helper_completion.py`: a one-shot completion for a helper role (summaries,
//! compression, episodes), trying the resolved helper model and then its fallbacks.

use std::collections::HashSet;
use std::path::Path;

use crate::rt::llm::helper_models::{ResolvedHelperModel, resolve_helper_model};
use crate::rt::llm::oneshot::{OneShotDeps, OneShotRequest};

/// v1 `_candidates` (17-44): (model, credential) pairs to try, de-duplicated in v1 order.
pub fn candidates(
    resolved: &ResolvedHelperModel,
    primary_model: &str,
    primary_credential: Option<&str>,
) -> Vec<(String, Option<String>)> {
    let effective_primary_model = if primary_model.is_empty() {
        resolved.model.clone()
    } else {
        primary_model.to_string()
    };
    let primary_credential = match primary_credential {
        Some(credential) => Some(credential.to_string()),
        None if effective_primary_model == resolved.model => resolved.credential.clone(),
        None => None,
    };
    let mut pairs = vec![(effective_primary_model, primary_credential)];
    pairs.extend(
        resolved
            .fallbacks
            .iter()
            .map(|fallback| (fallback.model.clone(), fallback.credential.clone())),
    );

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut candidates = Vec::new();
    for (model, credential) in pairs {
        let normalized_model = model.trim().to_string();
        if normalized_model.is_empty() {
            continue;
        }
        let credential_key = credential.unwrap_or_default();
        let key = (normalized_model.clone(), credential_key.clone());
        if !seen.insert(key) {
            continue;
        }
        let credential = if credential_key.is_empty() {
            None
        } else {
            Some(credential_key)
        };
        candidates.push((normalized_model, credential));
    }
    candidates
}

/// v1 `one_shot_helper_completion` (53-98): resolve the role (`helper_models::
/// resolve_helper_model(role, Some(anima_dir), Some(&deps.config))`, never the process DATA),
/// try each candidate with `oneshot::one_shot_completion`, return the first non-blank text.
pub async fn one_shot_helper_completion(
    deps: &OneShotDeps,
    role: &str,
    anima_dir: &Path,
    request: OneShotRequest,
) -> Option<String> {
    let helper = resolve_helper_model(role, Some(anima_dir), Some(&deps.config)).ok()?;
    let output_tokens = helper
        .max_output_tokens
        .filter(|tokens| *tokens != 0)
        .or(request.max_tokens);
    let primary_credential = if request.credential.is_empty() {
        None
    } else {
        Some(request.credential.as_str())
    };
    for (model, credential) in candidates(&helper, &request.model, primary_credential) {
        let candidate_request = OneShotRequest {
            model,
            credential: credential.unwrap_or_default(),
            max_tokens: output_tokens,
            allow_agent_sdk_fallback: helper.allow_agent_sdk_fallback,
            ..request.clone()
        };
        let result = crate::rt::llm::oneshot::one_shot_completion(deps, &candidate_request).await;
        if let Some(result) = result
            && !result.trim().is_empty()
        {
            return Some(result);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::config::{Config, HelperModelFallback, LlmRateGuardConfig};
    use crate::rt::llm::oneshot::{OneShotDeps, OneShotRequest};
    use crate::rt::runtime::rate_guard::RateGuard;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn resolved() -> ResolvedHelperModel {
        ResolvedHelperModel {
            model: " claude-opus-5-5 ".to_string(),
            credential: Some("anthropic".to_string()),
            fallbacks: vec![
                HelperModelFallback {
                    model: " openai/gpt-5 ".to_string(),
                    credential: Some("openai".to_string()),
                },
                HelperModelFallback {
                    model: "claude-opus-5-5".to_string(),
                    credential: Some("anthropic".to_string()),
                },
                HelperModelFallback {
                    model: "   ".to_string(),
                    credential: Some("ignored".to_string()),
                },
                HelperModelFallback {
                    model: "openai/gpt-5".to_string(),
                    credential: Some("custom".to_string()),
                },
            ],
            allow_agent_sdk_fallback: false,
            max_output_tokens: Some(77),
            source: "test".to_string(),
        }
    }

    #[test]
    fn candidates_dedup_strip_and_credential_precedence() {
        let resolved = resolved();
        assert_eq!(
            candidates(&resolved, "", None),
            vec![
                ("claude-opus-5-5".to_string(), Some("anthropic".to_string())),
                ("openai/gpt-5".to_string(), Some("openai".to_string())),
                ("openai/gpt-5".to_string(), Some("custom".to_string())),
            ]
        );
        assert_eq!(
            candidates(&resolved, " openai/gpt-5 ", Some("override")),
            vec![
                ("openai/gpt-5".to_string(), Some("override".to_string())),
                ("openai/gpt-5".to_string(), Some("openai".to_string())),
                ("claude-opus-5-5".to_string(), Some("anthropic".to_string())),
                ("openai/gpt-5".to_string(), Some("custom".to_string())),
            ]
        );
        assert_eq!(
            candidates(&resolved, &resolved.model, None),
            vec![
                ("claude-opus-5-5".to_string(), Some("anthropic".to_string())),
                ("openai/gpt-5".to_string(), Some("openai".to_string())),
                ("openai/gpt-5".to_string(), Some("custom".to_string())),
            ]
        );
        assert_eq!(
            candidates(&resolved, "claude-opus-5-5", None),
            vec![
                ("claude-opus-5-5".to_string(), None),
                ("openai/gpt-5".to_string(), Some("openai".to_string())),
                ("claude-opus-5-5".to_string(), Some("anthropic".to_string())),
                ("openai/gpt-5".to_string(), Some("custom".to_string())),
            ]
        );
        assert_eq!(
            candidates(&resolved, "new/model", None),
            vec![
                ("new/model".to_string(), None),
                ("openai/gpt-5".to_string(), Some("openai".to_string())),
                ("claude-opus-5-5".to_string(), Some("anthropic".to_string())),
                ("openai/gpt-5".to_string(), Some("custom".to_string())),
            ]
        );
    }

    async fn spawn_axum(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    fn guard_in_temp(tag: &str) -> RateGuard {
        let dir = std::env::temp_dir().join(format!(
            "helper-completion-guard-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        RateGuard::new(
            Some(LlmRateGuardConfig {
                enabled: true,
                default_block_seconds: 60,
                ..LlmRateGuardConfig::default()
            }),
            Some(dir.join("state.json")),
        )
    }

    #[tokio::test]
    async fn helper_completion_tries_fallbacks_and_applies_output_tokens() {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    let model = body["model"].as_str().unwrap().to_string();
                    captured.lock().unwrap().push(body);
                    let content = if model == "first-model" {
                        "   "
                    } else {
                        "  fallback result  "
                    };
                    Json(json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": content}
                        }]
                    }))
                }
            }),
        );
        let base = spawn_axum(app).await;
        let config = Config::from_value(json!({
            "credentials": {
                "openai": {
                    "type": "api_key",
                    "api_key": "sk-openai",
                    "base_url": base
                }
            },
            "helper_models": {
                "episode_summary": {
                    "model": "openai/first-model",
                    "credential": "openai",
                    "fallbacks": [
                        {"model": "openai/second-model", "credential": "openai"}
                    ],
                    "allow_agent_sdk_fallback": false,
                    "max_output_tokens": 77
                }
            }
        }))
        .unwrap();
        let anima_dir = tempfile::tempdir().unwrap();
        let deps = OneShotDeps {
            data_dir: anima_dir.path().to_path_buf(),
            config,
            guard: guard_in_temp("fallback"),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            claude_cli: None,
            codex_cli: None,
            env: vec![
                ("PATH".to_string(), "/bin:/usr/bin".to_string()),
                ("HOME".to_string(), "/home/test".to_string()),
            ],
        };
        let request = OneShotRequest {
            prompt: "summarize".to_string(),
            system_prompt: "short".to_string(),
            max_tokens: Some(100),
            timeout: Some(Duration::from_secs(2)),
            ..OneShotRequest::default()
        };
        let result =
            one_shot_helper_completion(&deps, "episode_summary", anima_dir.path(), request).await;
        assert_eq!(result.as_deref(), Some("  fallback result  "));
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["model"], "first-model");
        assert_eq!(bodies[0]["max_tokens"], 77);
        assert_eq!(bodies[1]["model"], "second-model");
        assert_eq!(bodies[1]["max_tokens"], 77);
        assert_eq!(bodies[0]["messages"][0]["content"], "short");
        assert_eq!(bodies[0]["messages"][1]["content"], "summarize");
    }
}
