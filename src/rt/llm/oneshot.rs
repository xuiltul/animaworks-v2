//! One-shot completions without tools (v1 `core/llm/oneshot.py`), used by the helper roles
//! (`helper_completion.rs`) for summaries, compression and episodes.
//!
//! v1 tries, in order (`one_shot_completion`, 734-856):
//! - `codex/*` models: only the Codex stage (488-564), guarded by the rate guard.
//! - otherwise LiteLLM (580-684 with 391-416), skipped for Anthropic models when there is no
//!   Anthropic API key (259-273); a terminal LiteLLM outcome returns `None`;
//! - then, for Anthropic models, the Agent SDK stage (417-487), guarded by the Mode S realm.
//!
//! Production (2026-12-20): `codex/gpt-6.3-astra` with a `codex_login` credential (Codex stage),
//! `claude-opus-5-5` with a `claude_code_login` credential (no API key: LiteLLM skipped, Claude
//! stage) and an OpenAI-compatible local model with an `api_key` credential (LiteLLM stage).
//!
//! The Rust engines already drive both CLIs: the Codex stage runs `codex exec` and the Claude
//! stage runs the `claude` CLI in stream-json mode, like `crate::rt::engine::{codex, claude}` do
//! for full cycles. Do NOT re-implement the Python SDKs' JSON-RPC wire formats: what must match
//! v1 is the model, the credential/env, the sandbox/approval/tool restrictions and the returned
//! text. LiteLLM goes through `crate::rt::engine::litellm::http::call_completion`
//! (OpenAI-compatible endpoints). An Anthropic-API LiteLLM call (an Anthropic model with an API
//! key) is not supported in Rust: log it and continue to the Claude stage (not used in
//! production).

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};

use std::collections::BTreeMap;

use crate::rt::config::Config;
use crate::rt::engine::claude_config::{
    ClaudeConfig, aws_keys_from_secret_text, read_enclave_secret,
};
use crate::rt::engine::claude_failure::{Reason, classify_message};
use crate::rt::engine::claude_options;
use crate::rt::engine::claude_stream::StreamState;
use crate::rt::engine::codex_config;
use crate::rt::engine::codex_env;
use crate::rt::engine::codex_events::EventParser;
use crate::rt::engine::litellm::http::{self, LlmKwargs};
use crate::rt::engine::process;
use crate::rt::engine::{Failure, McpLaunch, Mode, RunRequest};
use crate::rt::runtime::fallback::{guard_key, litellm_realm_of, provider_family_of};
use crate::rt::runtime::rate_guard::RateGuard;

/// Arguments of v1 `one_shot_completion` (734-760).
#[derive(Clone, Debug, Default)]
pub struct OneShotRequest {
    pub prompt: String,
    pub system_prompt: String,
    /// Empty = `config.consolidation.llm_model` (v1 default).
    pub model: String,
    pub credential: String,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    pub timeout: Option<Duration>,
    pub structured_output: bool,
    /// v1 `llm_extra` (memory LLM kwargs, 157-199).
    pub llm_extra: Option<Value>,
    pub allow_agent_sdk_fallback: bool,
}

/// What the stages need, passed explicitly (never read process env or the real DATA in tests).
pub struct OneShotDeps {
    pub data_dir: PathBuf,
    pub config: Config,
    pub guard: RateGuard,
    pub http: reqwest::Client,
    /// `claude` / `codex` executables (production: `fallback::cli_path_for_mode`).
    pub claude_cli: Option<PathBuf>,
    pub codex_cli: Option<PathBuf>,
    /// Base environment for the CLI subprocesses (production: the process env; tests: a map).
    pub env: Vec<(String, String)>,
}

/// v1 `_litellm_stage_with_guard` outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageOutcome {
    Success(String),
    /// Stop: return `None` without trying the next stage.
    Terminal,
    /// Try the next stage.
    Continue,
}

/// v1 `one_shot_completion` (734-856): the stage order above. `None` when every stage fails.
pub async fn one_shot_completion(deps: &OneShotDeps, req: &OneShotRequest) -> Option<String> {
    let env = credential_env(&deps.config, &deps.env);
    let mut kwargs = llm_kwargs_for_model(
        &deps.config,
        &env,
        &req.model,
        &req.credential,
        req.llm_extra.as_ref(),
    );
    if let Some(temperature) = req.temperature {
        kwargs["temperature"] = serde_json::json!(temperature);
    }
    if let Some(timeout) = req.timeout {
        kwargs["timeout"] = serde_json::json!(timeout.as_secs_f64());
    }
    let resolved_model = kwargs
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    sanitize_temperature_for_model(&resolved_model, &mut kwargs);
    if req.structured_output
        && supports_structured_output(&resolved_model)
        && let Some(obj) = kwargs.as_object_mut()
    {
        obj.entry("response_format".to_string())
            .or_insert_with(|| serde_json::json!({"type": "json_object"}));
    }

    let family = provider_family_of(&resolved_model);
    if is_codex_model(&resolved_model) {
        let key = guard_key(&family, "codex");
        if !sdk_stage_guarded(&deps.guard, &key) {
            return codex_stage(deps, req, &resolved_model).await;
        }
        return None;
    }

    let litellm_skipped = litellm_lacks_anthropic_key(&resolved_model, &kwargs, &env);
    if litellm_skipped {
        eprintln!("one-shot LiteLLM skipped for {resolved_model}: no Anthropic API key");
    } else {
        let key = guard_key(&family, &litellm_realm_of(&resolved_model));
        match litellm_stage(deps, req, &kwargs, &key).await {
            StageOutcome::Success(text) => return Some(text),
            StageOutcome::Terminal => return None,
            StageOutcome::Continue => {}
        }
    }

    if !req.allow_agent_sdk_fallback {
        eprintln!(
            "one-shot Agent SDK fallback disabled for {resolved_model} after LiteLLM {}",
            if litellm_skipped {
                "was skipped (no Anthropic API key)"
            } else {
                "failure"
            }
        );
    } else if is_anthropic_model(&resolved_model) {
        let key = guard_key(&family, &mode_s_realm(&deps.config));
        if !sdk_stage_guarded(&deps.guard, &key) {
            return claude_stage(deps, req, &resolved_model).await;
        }
    }
    None
}

/// v1 `_PROVIDER_ENV_MAP` (30-35).
fn provider_env_key(provider: &str) -> Option<&'static str> {
    match provider {
        "gemini" | "google" => Some("GEMINI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        _ => None,
    }
}

fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

/// v1 `ensure_credentials_in_env` (44-77) applied to `base`: each config credential with an
/// API key is exported to its provider's variable unless that variable is already set. The
/// result is what v1's process environment looks like to LiteLLM and the SDK stages.
pub fn credential_env(config: &Config, base: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = base.to_vec();
    for (provider, cred) in &config.credentials {
        if cred.api_key.is_empty() {
            continue;
        }
        let Some(key) = provider_env_key(provider) else {
            continue;
        };
        if env_get(&env, key).is_none() {
            env.push((key.to_string(), cred.api_key.clone()));
        }
    }
    env
}

/// v1 `_get_provider_for_model` (80-83).
fn provider_for_model(model: &str) -> String {
    match model.split_once('/') {
        Some((provider, _)) if !model.is_empty() => provider.to_lowercase(),
        _ => String::new(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// v1 `get_llm_kwargs_for_model` (96-156). `env` is the process environment with the
/// credentials exported ([`credential_env`]).
fn plain_llm_kwargs(
    config: &Config,
    env: &[(String, String)],
    model: &str,
    credential: &str,
) -> Map<String, Value> {
    let default_model = config.consolidation.llm_model.as_str();
    let resolved_model = if model.is_empty() {
        default_model
    } else {
        model
    };
    let mut kwargs = Map::new();
    kwargs.insert("model".into(), Value::String(resolved_model.to_string()));

    // A gateway's credential can differ from the model's provider prefix.
    let matches_default = model.is_empty()
        || model == default_model
        || (!model.contains('/')
            && model
                == default_model
                    .split_once('/')
                    .map_or(default_model, |(_, m)| m));
    let mut explicit_cred = credential.to_string();
    if explicit_cred.is_empty() && matches_default {
        explicit_cred = config.consolidation.llm_credential.clone();
    }

    let provider = provider_for_model(resolved_model);
    let key = if explicit_cred.is_empty() {
        provider.as_str()
    } else {
        explicit_cred.as_str()
    };
    let cred = (!key.is_empty())
        .then(|| config.credentials.get(key))
        .flatten();

    if provider == "ollama" {
        let base_url = match cred
            .and_then(|c| c.base_url.as_deref())
            .filter(|u| !u.is_empty())
        {
            Some(url) => Some(url.to_string()),
            None => Some(local_llm_base_url(config)),
        };
        if let Some(url) = base_url.filter(|u| !u.is_empty()) {
            kwargs.insert("api_base".into(), Value::String(url));
        }
        return kwargs;
    }

    let api_key = if !explicit_cred.is_empty() {
        cred.map(|c| c.api_key.clone()).filter(|k| !k.is_empty())
    } else {
        // v1 `_get_api_key_for_provider` (86-93).
        cred.map(|c| c.api_key.clone())
            .filter(|k| !k.is_empty())
            .or_else(|| {
                provider_env_key(&provider)
                    .and_then(|env_key| env_get(env, env_key))
                    .map(str::to_string)
            })
    };
    if let Some(api_key) = api_key {
        kwargs.insert("api_key".into(), Value::String(api_key));
    }
    if let Some(url) = cred
        .and_then(|c| c.base_url.as_deref())
        .filter(|u| !u.is_empty())
    {
        kwargs.insert("api_base".into(), Value::String(url.to_string()));
    }
    if resolved_model.starts_with("bedrock/")
        && let Some(cred) = cred.filter(|c| !c.keys.is_empty())
    {
        let mut keys: std::collections::BTreeMap<String, String> = cred
            .keys
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let secret = keys.get("aws_secret").and_then(|name| {
            read_enclave_secret(
                config.enclave.enabled,
                env_get(env, "CREDENTIALS_DIRECTORY"),
                config
                    .enclave
                    .secrets_dir
                    .as_deref()
                    .map(std::path::Path::new),
                name,
            )
        });
        keys.extend(aws_keys_from_secret_text(secret.as_deref()));
        for key in [
            "aws_access_key_id",
            "aws_secret_access_key",
            "aws_session_token",
            "aws_region_name",
        ] {
            if let Some(value) = keys.get(key).filter(|v| !v.is_empty()) {
                kwargs.insert(key.into(), Value::String(value.clone()));
            }
        }
    }
    kwargs
}

/// `config.local_llm.base_url` (v1 `LocalLLMConfig`, default `DEFAULT_LOCAL_LLM_BASE_URL`).
fn local_llm_base_url(config: &Config) -> String {
    match config
        .extra
        .get("local_llm")
        .and_then(Value::as_object)
        .and_then(|o| o.get("base_url"))
    {
        Some(Value::String(url)) => url.clone(),
        Some(_) => String::new(),
        None => crate::rt::config::DEFAULT_LOCAL_LLM_BASE_URL.to_string(),
    }
}

/// The kwargs v1 `one_shot_completion` starts from (776-778): `get_llm_kwargs_for_model`
/// (96-156), or `get_memory_llm_kwargs_for_model` (157-199) when `llm_extra` is given (even
/// empty). `env` is the process environment; the credentials are exported into it first, as
/// v1's `ensure_credentials_in_env` does.
pub fn llm_kwargs_for_model(
    config: &Config,
    env: &[(String, String)],
    model: &str,
    credential: &str,
    llm_extra: Option<&Value>,
) -> Value {
    let env = credential_env(config, env);
    let mut kwargs = plain_llm_kwargs(config, &env, model, credential);
    let Some(llm_extra) = llm_extra else {
        return Value::Object(kwargs);
    };
    // A background model served by a custom gateway needs the background credential.
    if credential.is_empty() && !truthy(kwargs.get("api_key")) && !truthy(kwargs.get("api_base")) {
        let defaults = &config.anima_defaults;
        if let (Some(bg_cred), Some(bg_model)) = (
            defaults
                .background_credential
                .as_deref()
                .filter(|c| !c.is_empty()),
            defaults
                .background_model
                .as_deref()
                .filter(|m| !m.is_empty()),
        ) && kwargs.get("model").and_then(Value::as_str) == Some(bg_model)
        {
            kwargs = plain_llm_kwargs(config, &env, model, bg_cred);
        }
    }
    if let Value::Object(extra) = llm_extra {
        for (key, value) in extra {
            kwargs.insert(key.clone(), value.clone());
        }
    }
    let resolved = match kwargs.get("model") {
        Some(Value::String(m)) if !m.is_empty() => m.clone(),
        _ => model.to_string(),
    };
    if !resolved.is_empty() && !resolved.contains('/') && truthy(kwargs.get("api_base")) {
        kwargs.insert("model".into(), Value::String(format!("openai/{resolved}")));
    }
    Value::Object(kwargs)
}

/// v1 `_sanitize_temperature_for_model` (685-718).
pub fn sanitize_temperature_for_model(model: &str, kwargs: &mut Value) {
    let Some(obj) = kwargs.as_object_mut() else {
        return;
    };
    let Some(temperature) = obj.get("temperature").and_then(Value::as_f64) else {
        return;
    };
    if temperature == 1.0 {
        return;
    }
    let lower = model.to_lowercase();
    let is_anthropic = lower.contains("claude") || lower.starts_with("anthropic");
    if is_anthropic {
        obj.remove("temperature");
        obj.entry("drop_params".to_string())
            .or_insert(Value::Bool(true));
    }
}

/// v1 `supports_structured_output` (274-294).
pub fn supports_structured_output(model: &str) -> bool {
    let family = crate::rt::runtime::fallback::provider_family_of(model);
    let bare = model.split_once('/').map(|(_, rest)| rest).unwrap_or(model);
    if family == "openai" && bare.starts_with("deepseek-") {
        return false;
    }
    matches!(family.as_str(), "anthropic" | "openai")
}

/// v1 `_is_anthropic_model` (251-258).
pub fn is_anthropic_model(model: &str) -> bool {
    let rest = model
        .strip_prefix("anthropic/")
        .or_else(|| model.strip_prefix("bedrock/"))
        .or_else(|| model.strip_prefix("vertex_ai/"))
        .unwrap_or(model);
    let rest = strip_optional_anthropic_region(rest);
    rest.starts_with("claude-")
}

/// v1 `_litellm_lacks_anthropic_key` (259-273): an Anthropic-API model (`anthropic/` or bare
/// `claude-`) with no key in the kwargs and none in the environment ([`credential_env`]).
/// Bedrock and Vertex Claude models authenticate differently and are never skipped.
pub fn litellm_lacks_anthropic_key(model: &str, kwargs: &Value, env: &[(String, String)]) -> bool {
    if !model
        .strip_prefix("anthropic/")
        .unwrap_or(model)
        .starts_with("claude-")
    {
        return false;
    }
    if truthy(kwargs.get("api_key")) || truthy(kwargs.get("extra_headers")) {
        return false;
    }
    env_get(env, "ANTHROPIC_API_KEY").is_none() && env_get(env, "ANTHROPIC_AUTH_TOKEN").is_none()
}

/// v1 `_is_codex_model` (295-299).
pub fn is_codex_model(model: &str) -> bool {
    model.starts_with("codex/") || model.starts_with("openai-codex/")
}

/// v1 `_strip_provider_prefix` (300-315).
pub fn strip_provider_prefix(model: &str) -> String {
    let Some(rest) = model
        .strip_prefix("anthropic/")
        .or_else(|| model.strip_prefix("bedrock/"))
        .or_else(|| model.strip_prefix("vertex_ai/"))
    else {
        return model.to_string();
    };
    strip_optional_anthropic_region(rest).to_string()
}

/// Strip the `([a-z]{2}\.anthropic\.)?` region prefix used by Bedrock model ids.
fn strip_optional_anthropic_region(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    if bytes.len() >= 13
        && bytes[0].is_ascii_lowercase()
        && bytes[1].is_ascii_lowercase()
        && &bytes[2..13] == b".anthropic."
    {
        &rest[13..]
    } else {
        rest
    }
}

/// v1 `_mode_s_realm` (565-579): `anima_defaults.mode_s_auth`, `max` when unset or empty.
pub fn mode_s_realm(config: &Config) -> String {
    config
        .anima_defaults
        .mode_s_auth
        .as_deref()
        .filter(|realm| !realm.is_empty())
        .unwrap_or("max")
        .to_string()
}

/// v1 `_sdk_stage_guarded` (719-733): true when the rate guard blocks the stage's
/// `<family>:<realm>` key.
pub fn sdk_stage_guarded(guard: &RateGuard, stage_key: &str) -> bool {
    let blocked = guard.blocked_remaining(stage_key);
    if blocked > 0.0 {
        eprintln!("one-shot stage skipped: {stage_key} rate-guarded for {blocked:.0}s");
        return true;
    }
    false
}

/// v1 `_build_sdk_env` (316-390): the environment for the Claude CLI.
pub fn sdk_env(deps: &OneShotDeps, credential: &str) -> Vec<(String, String)> {
    let base = credential_env(&deps.config, &deps.env);
    let mut env: BTreeMap<String, String> = base.iter().cloned().collect();
    let inherited = env.clone();
    if !env.contains_key("PATH") {
        env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    }
    let claude_config = oneshot_claude_config(&deps.config, credential);
    let sdk_model =
        claude_options::resolve_sdk_model(&claude_config.model, claude_config.auth_mode());
    claude_options::apply_sdk_auth_env(&mut env, &claude_config, &inherited, false, sdk_model);
    if let Some(url) = claude_config
        .api_base_url
        .as_deref()
        .filter(|u| !u.is_empty())
    {
        env.insert("ANTHROPIC_BASE_URL".to_string(), url.to_string());
    }
    env.into_iter().collect()
}

fn oneshot_claude_config(config: &Config, credential: &str) -> ClaudeConfig {
    let cred = config
        .credentials
        .get(credential)
        .or_else(|| config.credentials.get("anthropic"));
    let normalized = if credential.is_empty() {
        "anthropic"
    } else {
        credential
    };
    ClaudeConfig {
        model: config.anima_defaults.model.clone(),
        credential: Some(normalized.to_string()),
        mode_s_auth: config.anima_defaults.mode_s_auth.clone(),
        api_key: cred.map(|c| c.api_key.clone()).filter(|k| !k.is_empty()),
        api_key_env: format!("{}_API_KEY", normalized.to_uppercase()),
        api_base_url: cred
            .and_then(|c| c.base_url.clone())
            .filter(|u| !u.is_empty()),
        extra_keys: cred
            .map(|c| c.keys.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        extra_mcp_servers: Vec::new(),
        thinking: None,
        thinking_effort: None,
        enclave_enabled: config.enclave.enabled,
        enclave_secrets_dir: config
            .enclave
            .secrets_dir
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        github_identities: config
            .github_identities
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        context_threshold: config.anima_defaults.context_threshold,
        context_absolute_ceiling: config.anima_defaults.context_absolute_ceiling,
        model_context_windows: config
            .model_context_windows
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect(),
    }
}

/// v1 `_litellm_stage_with_guard` (580-684) with `_try_litellm` (391-416), through
/// `engine::litellm::http::call_completion` (no tools, not streaming).
pub async fn litellm_stage(
    deps: &OneShotDeps,
    req: &OneShotRequest,
    kwargs: &Value,
    guard_key: &str,
) -> StageOutcome {
    if deps.guard.blocked_remaining(guard_key) > 0.0 {
        eprintln!("one-shot LiteLLM stage skipped: {guard_key} rate-guarded");
        return StageOutcome::Continue;
    }
    let llm_kwargs = litellm_http_kwargs(req, kwargs);
    let messages = litellm_messages(req);
    let timeout = req
        .timeout
        .or_else(|| {
            kwargs
                .get("timeout")
                .and_then(Value::as_f64)
                .filter(|s| *s > 0.0)
                .map(Duration::from_secs_f64)
        })
        .unwrap_or_else(|| Duration::from_secs(llm_kwargs.timeout.max(1) as u64));

    let first = call_litellm(&deps.http, &llm_kwargs, &messages, timeout).await;
    match first {
        Ok(result) if !result.text.is_empty() => StageOutcome::Success(result.text),
        Ok(_) => StageOutcome::Continue,
        Err(err) => {
            let (reason, retry_after, retryable) = litellm_error_hint(&err);
            match reason {
                Reason::ContentPolicy => {
                    eprintln!("one-shot LiteLLM content policy stop: {}", err.message);
                    StageOutcome::Terminal
                }
                Reason::RateLimit | Reason::Overloaded => {
                    let reason_name = if reason == Reason::Overloaded {
                        "overloaded"
                    } else {
                        "rate_limit"
                    };
                    report_guard_block(deps, guard_key, retry_after, reason_name);
                    let wait_s = match retry_after {
                        Some(delay) => delay.as_secs_f64(),
                        None => http::decorrelated_jitter(0.0, 5.0, 15.0, 0.5),
                    };
                    eprintln!(
                        "one-shot LiteLLM {reason_name}: {} (retry in {wait_s:.1}s)",
                        err.message
                    );
                    if retryable && wait_s <= 15.0 {
                        if wait_s > 0.0 {
                            tokio::time::sleep(Duration::from_secs_f64(wait_s)).await;
                        }
                        match call_litellm(&deps.http, &llm_kwargs, &messages, timeout).await {
                            Ok(result) if !result.text.is_empty() => {
                                return StageOutcome::Success(result.text);
                            }
                            Ok(_) => return StageOutcome::Continue,
                            Err(err) => {
                                let (retry_reason, retry_after, _) = litellm_error_hint(&err);
                                match retry_reason {
                                    Reason::ContentPolicy => return StageOutcome::Terminal,
                                    Reason::RateLimit | Reason::Overloaded => {
                                        let name = if retry_reason == Reason::Overloaded {
                                            "overloaded"
                                        } else {
                                            "rate_limit"
                                        };
                                        report_guard_block(deps, guard_key, retry_after, name);
                                    }
                                    _ => {
                                        eprintln!("one-shot LiteLLM retry failed: {}", err.message);
                                    }
                                }
                                return StageOutcome::Continue;
                            }
                        }
                    }
                    StageOutcome::Continue
                }
                _ => {
                    eprintln!("one-shot LiteLLM failed: {}", err.message);
                    StageOutcome::Continue
                }
            }
        }
    }
}

fn report_guard_block(
    deps: &OneShotDeps,
    guard_key: &str,
    retry_after: Option<Duration>,
    reason: &str,
) {
    let default_seconds = deps.guard.config().default_block_seconds as f64;
    let seconds = retry_after
        .map(|d| d.as_secs_f64())
        .unwrap_or(default_seconds);
    deps.guard.report_block(guard_key, seconds, reason, None);
}

fn litellm_error_hint(err: &http::LlmCallError) -> (Reason, Option<Duration>, bool) {
    let (message_reason, message_retry_after) = classify_message(&err.message);
    let reason = match message_reason {
        Reason::ContentPolicy => Reason::ContentPolicy,
        _ => match &err.failure {
            Failure::RateLimited { retry_after } => {
                if message_reason == Reason::ContentPolicy {
                    Reason::ContentPolicy
                } else {
                    let _ = retry_after;
                    Reason::RateLimit
                }
            }
            Failure::Busy => Reason::Overloaded,
            Failure::Timeout => Reason::Timeout,
            Failure::Unavailable => message_reason,
            Failure::Other(_) => message_reason,
        },
    };
    let retry_after = err
        .retry_after
        .or(match &err.failure {
            Failure::RateLimited { retry_after } => *retry_after,
            _ => None,
        })
        .or(message_retry_after);
    (reason, retry_after, err.retryable)
}

async fn call_litellm(
    client: &reqwest::Client,
    kwargs: &LlmKwargs,
    messages: &[Value],
    timeout: Duration,
) -> Result<http::CallResult, http::LlmCallError> {
    match tokio::time::timeout(
        timeout,
        http::call_completion(client, kwargs, messages, &[], false, 0, false, &mut |_| {}),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(http::other_error("one-shot LiteLLM request timed out")),
    }
}

fn litellm_messages(req: &OneShotRequest) -> Vec<Value> {
    let mut messages = Vec::new();
    if !req.system_prompt.is_empty() {
        messages.push(serde_json::json!({
            "role": "system",
            "content": req.system_prompt,
        }));
    }
    messages.push(serde_json::json!({
        "role": "user",
        "content": req.prompt,
    }));
    messages
}

fn litellm_http_kwargs(req: &OneShotRequest, kwargs: &Value) -> LlmKwargs {
    let map = kwargs.as_object();
    let get = |key: &str| map.and_then(|m| m.get(key));
    let model = get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let timeout_s = get("timeout")
        .and_then(Value::as_f64)
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| seconds.ceil() as i64)
        .or_else(|| req.timeout.map(|d| d.as_secs().max(1) as i64))
        .unwrap_or(1200);
    let mut top_level = Map::new();
    let mut extra_body = Map::new();
    if let Some(map) = map {
        for (key, value) in map {
            match key.as_str() {
                "model" | "max_tokens" | "timeout" | "num_retries" | "api_key" | "api_base" => {}
                "extra_body" => {
                    if let Some(obj) = value.as_object() {
                        for (k, v) in obj {
                            extra_body.insert(k.clone(), v.clone());
                        }
                    }
                }
                _ => {
                    top_level.insert(key.clone(), value.clone());
                }
            }
        }
    }
    LlmKwargs {
        model,
        max_tokens: req.max_tokens.unwrap_or(2048),
        timeout: timeout_s,
        num_retries: 0,
        api_key: get("api_key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        api_base: get("api_base")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        top_level,
        extra_body,
    }
}

/// v1 `_try_agent_sdk` (417-487) as a `claude` CLI run: print mode, stream-json output, no
/// tools allowed, the system prompt, the SDK model name (`engine::claude_options::
/// resolve_sdk_model`), env from [`sdk_env`]; the text is the concatenated assistant text.
/// Any failure returns `None`.
pub async fn claude_stage(deps: &OneShotDeps, req: &OneShotRequest, model: &str) -> Option<String> {
    let cli = deps.claude_cli.as_deref()?;
    let auth = mode_s_realm(&deps.config);
    let sdk_model = claude_options::resolve_sdk_model(model, &auth);
    let args = vec![
        "--print".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--system-prompt".to_string(),
        req.system_prompt.clone(),
        "--model".to_string(),
        sdk_model,
        "--tools".to_string(),
        String::new(),
        "--input-format".to_string(),
        "stream-json".to_string(),
    ];
    let env = sdk_env(deps, &req.credential);
    let timeout = req.timeout.unwrap_or(Duration::from_secs(1200));
    let cwd = if deps.data_dir.is_dir() {
        deps.data_dir.clone()
    } else {
        PathBuf::from(".")
    };
    let stdin = claude_prompt_stdin(&req.prompt);
    let mut spawned = process::spawn(cli, &args, &cwd, &env, Some(&stdin), timeout)
        .await
        .ok()?;
    let mut state = StreamState::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            spawned.kill();
            return None;
        }
        let line = match tokio::time::timeout(remaining, spawned.next_line()).await {
            Ok(Ok(line)) => line,
            Ok(Err(_)) => return None,
            Err(_) => {
                spawned.kill();
                return None;
            }
        };
        let Some(line) = line else {
            break;
        };
        state.feed_line(&line);
    }
    let (code, _stderr) = match tokio::time::timeout(timeout, spawned.finish()).await {
        Ok(Ok(pair)) => pair,
        _ => return None,
    };
    if code != 0 {
        return None;
    }
    if let Some(error) = state.assistant_error.as_deref()
        && !error.is_empty()
    {
        eprintln!("one-shot Claude stage assistant error: {error}");
        return None;
    }
    if let Some(result) = state.result_value.as_ref() {
        if result.get("is_error").and_then(Value::as_bool) == Some(true) {
            eprintln!("one-shot Claude stage reported is_error");
            return None;
        }
        if result
            .get("subtype")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("error_"))
        {
            eprintln!("one-shot Claude stage reported error subtype");
            return None;
        }
    }
    let text = state.assistant_text_joined();
    if text.is_empty() { None } else { Some(text) }
}

fn claude_prompt_stdin(prompt: &str) -> String {
    let content = serde_json::to_string(prompt).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":{content}}},\"parent_tool_use_id\":null,\"session_id\":\"\"}}\n"
    )
}

/// v1 `_try_codex_sdk` (488-564) as `codex exec`: approval never (v1 `deny_all`), sandbox
/// read-only, the model without its `codex/` prefix, the same CODEX_HOME/HOME/PATH v1 uses
/// (see `engine::codex_env` for the cycle's equivalents), JSON events parsed for the final
/// agent message. Any failure returns `None`. Kill the process group on timeout and do not wait
/// on its pipes afterwards.
pub async fn codex_stage(deps: &OneShotDeps, req: &OneShotRequest, model: &str) -> Option<String> {
    let cli = deps.codex_cli.as_deref()?;
    let base = credential_env(&deps.config, &deps.env);
    let mut surface_env = base.clone();
    let has_home = surface_env
        .iter()
        .rev()
        .find(|(k, _)| k == "HOME")
        .is_some_and(|(_, v)| !v.is_empty());
    if !has_home {
        surface_env.push(("HOME".to_string(), "/".to_string()));
    }
    if !surface_env.iter().any(|(k, _)| k == "PATH") {
        surface_env.push(("PATH".to_string(), String::new()));
    }
    let cwd = if deps.data_dir.is_dir() {
        deps.data_dir.clone()
    } else {
        PathBuf::from(".")
    };
    let timeout = req.timeout.unwrap_or(Duration::from_secs(1200));
    let codex_home = deps.data_dir.join(".codex_home");
    let synthetic = RunRequest {
        effort_override: false,
        anima: String::new(),
        anima_dir: deps.data_dir.clone(),
        data_dir: deps.data_dir.clone(),
        mode: Mode::C,
        model: model.to_string(),
        credential: Some(req.credential.clone()),
        thinking_effort: None,
        system_prompt: req.system_prompt.clone(),
        user_prompt: req.prompt.clone(),
        cwd: cwd.clone(),
        trigger: String::new(),
        session_type: String::new(),
        thread_id: String::new(),
        resume: false,
        streaming: false,
        worker_slot: None,
        idle_timeout: timeout,
        prior_messages: Vec::new(),
        images: Vec::new(),
        deadline: None,
        interrupt: None,
        mcp: McpLaunch {
            command: PathBuf::new(),
            args: Vec::new(),
            env: Vec::new(),
        },
        env: surface_env,
    };
    let home = codex_env::effective_home(&synthetic);
    let path = codex_env::default_path_env(&synthetic, Some(cli));
    let mut env = base;
    env_set_value(&mut env, "PATH", &path);
    env_set_value(&mut env, "HOME", &home);
    env_set_value(&mut env, "CODEX_HOME", &codex_home.to_string_lossy());
    // Nothing else sets up this shared home; without it a Codex login is not found.
    if let Err(err) = std::fs::create_dir_all(&codex_home)
        .map_err(anyhow::Error::from)
        .and_then(|()| codex_env::propagate_auth(&codex_home, &home))
    {
        eprintln!("one-shot Codex home setup failed: {err:#}");
    }

    let kwargs = llm_kwargs_for_model(
        &deps.config,
        &deps.env,
        model,
        &req.credential,
        req.llm_extra.as_ref(),
    );
    if let Some(key) = kwargs
        .get("api_key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        env_set_value(&mut env, "OPENAI_API_KEY", key);
    }
    if let Some(url) = kwargs
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        env_set_value(&mut env, "OPENAI_BASE_URL", url);
    }

    let codex_model = codex_config::resolve_codex_model(model);
    let mut args = vec![
        // A global option: `codex exec` itself rejects it.
        "--ask-for-approval".to_string(),
        "never".to_string(),
        "exec".to_string(),
        "--sandbox".to_string(),
        "read-only".to_string(),
        "--model".to_string(),
        codex_model,
        "-C".to_string(),
        cwd.to_string_lossy().into_owned(),
        "--skip-git-repo-check".to_string(),
        "--json".to_string(),
        "-".to_string(),
    ];
    if !req.system_prompt.is_empty() {
        let instructions = serde_json::to_string(&req.system_prompt).unwrap_or_default();
        args.splice(
            3..3,
            [
                "-c".to_string(),
                format!("developer_instructions={instructions}"),
            ],
        );
    }

    let mut spawned = process::spawn(cli, &args, &cwd, &env, Some(&req.prompt), timeout)
        .await
        .ok()?;
    let mut parser = EventParser::new();
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            spawned.kill();
            return None;
        }
        let line = match tokio::time::timeout(remaining, spawned.next_line()).await {
            Ok(Ok(line)) => line,
            Ok(Err(_)) => return None,
            Err(_) => {
                spawned.kill();
                return None;
            }
        };
        let Some(line) = line else {
            break;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&line) {
            parser.feed(&value, &mut events);
        }
    }
    let final_text = parser.final_response();
    let (code, stderr) = match tokio::time::timeout(timeout, spawned.finish()).await {
        Ok(Ok(pair)) => pair,
        _ => return None,
    };
    if code != 0 {
        eprintln!(
            "one-shot Codex stage failed (exit {code}): {}",
            stderr.trim()
        );
        return None;
    }
    let outcome = parser.finish(code, &stderr, false);
    if outcome.failure.is_some() {
        return None;
    }
    final_text.filter(|text| !text.is_empty())
}

fn env_set_value(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(pair) = env.iter_mut().rev().find(|(k, _)| k == key) {
        pair.1 = value.to_string();
    } else {
        env.push((key.to_string(), value.to_string()));
    }
}

#[cfg(test)]
mod golden_tests {
    use super::*;

    fn golden() -> Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/helper_oneshot/golden.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn env_of(golden: &Value, name: &str) -> Vec<(String, String)> {
        golden["envs"][name]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
            .collect()
    }

    /// Every kwargs/key-check/realm case v1 computed (`scripts/golden/helper_oneshot.py`).
    #[test]
    fn kwargs_key_check_and_realm_match_v1() {
        let golden = golden();
        let mut failures = Vec::new();
        let mut checked = 0;
        for case in golden["cases"].as_array().unwrap() {
            let name = case["config"].as_str().unwrap();
            let config = Config::from_value(golden["configs"][name].clone()).unwrap();
            if let Some(realm) = case.get("mode_s_realm") {
                assert_eq!(mode_s_realm(&config), realm.as_str().unwrap(), "{name}");
                continue;
            }
            let env = env_of(&golden, case["env"].as_str().unwrap());
            let model = case["model"].as_str().unwrap();
            let credential = case["credential"].as_str().unwrap();
            let extra = (!case["llm_extra"].is_null()).then(|| case["llm_extra"].clone());
            let kwargs = llm_kwargs_for_model(&config, &env, model, credential, extra.as_ref());
            let resolved = kwargs["model"].as_str().unwrap_or("").to_string();
            let lacks =
                litellm_lacks_anthropic_key(&resolved, &kwargs, &credential_env(&config, &env));
            if kwargs != case["kwargs"] || lacks != case["lacks_anthropic_key"] {
                failures.push(format!(
                    "{name}/{}/{model:?}/{credential:?}/{}: rust {kwargs} {lacks} v1 {} {}",
                    case["env"], case["llm_extra"], case["kwargs"], case["lacks_anthropic_key"]
                ));
            }
            checked += 1;
        }
        assert!(checked > 1000, "{checked}");
        assert!(
            failures.is_empty(),
            "{} of {checked} differ:\n{}",
            failures.len(),
            failures[..failures.len().min(20)].join("\n")
        );
    }

    #[test]
    fn model_name_helpers_match_v1() {
        for case in golden()["names"].as_array().unwrap() {
            let model = case["model"].as_str().unwrap();
            assert_eq!(is_codex_model(model), case["is_codex"], "{model}");
            assert_eq!(is_anthropic_model(model), case["is_anthropic"], "{model}");
            assert_eq!(
                supports_structured_output(model),
                case["structured_output"],
                "{model}"
            );
            assert_eq!(
                strip_provider_prefix(model),
                case["strip_provider_prefix"],
                "{model}"
            );
            let mut kwargs = serde_json::json!({"temperature": 0.5});
            sanitize_temperature_for_model(model, &mut kwargs);
            assert_eq!(kwargs, case["sanitized_kwargs"], "{model}");
        }
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};

    async fn spawn_axum(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    fn deps_with(_base_url: &str, guard: RateGuard) -> OneShotDeps {
        OneShotDeps {
            data_dir: std::env::temp_dir().join("oneshot-stage-test"),
            config: Config::default(),
            guard,
            http: reqwest::Client::builder().build().unwrap(),
            claude_cli: None,
            codex_cli: None,
            env: Vec::new(),
        }
    }

    fn request(model: &str, timeout: Option<Duration>) -> OneShotRequest {
        OneShotRequest {
            prompt: "hello".to_string(),
            system_prompt: "sys".to_string(),
            model: model.to_string(),
            max_tokens: Some(32),
            timeout,
            ..OneShotRequest::default()
        }
    }

    #[tokio::test]
    async fn litellm_stage_success_and_nonstream_request_body() {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    Json(serde_json::json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "result text"}
                        }],
                        "usage": {"prompt_tokens": 4, "completion_tokens": 2}
                    }))
                }
            }),
        );
        let base = spawn_axum(app).await;
        let json_kwargs = serde_json::json!({
            "model": "openai/local-model",
            "api_base": base,
            "api_key": "k",
            "temperature": 0.2,
            "response_format": {"type": "json_object"},
            "extra_body": {"seed": 7}
        });
        let req = request("openai/local-model", Some(Duration::from_secs(2)));
        let mut deps = deps_with(&base, guard_in_temp("success"));
        deps.http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let outcome = litellm_stage(&deps, &req, &json_kwargs, "openai:api").await;
        assert_eq!(outcome, StageOutcome::Success("result text".to_string()));
        let body = seen.lock().unwrap()[0].clone();
        assert_eq!(body["model"], "local-model");
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["seed"], 7);
        assert_eq!(body["max_tokens"], 32);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
    }

    #[tokio::test]
    async fn litellm_stage_429_reports_guard_and_returns_continue() {
        let calls = Arc::new(Mutex::new(0u32));
        let captured = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let captured = captured.clone();
                async move {
                    *captured.lock().unwrap() += 1;
                    let mut headers = axum::http::HeaderMap::new();
                    headers.insert("retry-after", "0".parse().unwrap());
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        headers,
                        Json(serde_json::json!({"error": {"message": "rate limit exceeded"}})),
                    )
                }
            }),
        );
        let base = spawn_axum(app).await;
        let guard = guard_in_temp("rate429");
        let deps = deps_with(&base, guard);
        let json_kwargs =
            serde_json::json!({"model": "openai/m", "api_base": base, "api_key": "k"});
        let req = request("openai/m", Some(Duration::from_secs(2)));
        let outcome = litellm_stage(&deps, &req, &json_kwargs, "openai:api").await;
        assert_eq!(outcome, StageOutcome::Continue);
        assert_eq!(*calls.lock().unwrap(), 2);
        assert!(deps.guard.blocked_remaining("openai:api") > 0.0);
        assert_eq!(
            deps.guard.block_reason("openai:api").as_deref(),
            Some("rate_limit")
        );
    }

    #[tokio::test]
    async fn litellm_stage_timeout_and_content_policy() {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                Json(serde_json::json!({
                    "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "late"}}]
                }))
            }),
        );
        let base = spawn_axum(app).await;
        let deps = deps_with(&base, guard_in_temp("timeout"));
        let json_kwargs =
            serde_json::json!({"model": "openai/m", "api_base": base, "api_key": "k"});
        let req = request("openai/m", Some(Duration::from_millis(20)));
        let outcome = litellm_stage(&deps, &req, &json_kwargs, "openai:api").await;
        assert_eq!(outcome, StageOutcome::Continue);

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": {"message": "content_filter"}})),
                )
            }),
        );
        let base = spawn_axum(app).await;
        let deps = deps_with(&base, guard_in_temp("policy"));
        let json_kwargs =
            serde_json::json!({"model": "openai/m", "api_base": base, "api_key": "k"});
        let req = request("openai/m", Some(Duration::from_secs(2)));
        let outcome = litellm_stage(&deps, &req, &json_kwargs, "openai:api").await;
        assert_eq!(outcome, StageOutcome::Terminal);
    }

    fn fake_codex_script(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("fake-codex");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn one_shot_routes_codex_only_to_codex_and_respects_guard() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_codex_script(
            dir.path(),
            r#"printf '%s\n' '{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"codex result"}}'
"#,
        );
        let mut deps = deps_with("http://unused", guard_in_temp("routecodex"));
        deps.codex_cli = Some(script);
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "p".to_string(),
            model: "codex/gpt-6.3-astra".to_string(),
            timeout: Some(Duration::from_secs(2)),
            allow_agent_sdk_fallback: true,
            ..OneShotRequest::default()
        };
        assert_eq!(
            one_shot_completion(&deps, &req).await.as_deref(),
            Some("codex result")
        );
        deps.guard
            .report_block("openai:codex", 60.0, "rate_limit", None);
        assert_eq!(one_shot_completion(&deps, &req).await, None);
    }

    #[tokio::test]
    async fn one_shot_anthropic_without_key_skips_litellm_and_uses_claude_fallback() {
        let calls = Arc::new(Mutex::new(0u32));
        let captured = calls.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let captured = captured.clone();
                async move {
                    *captured.lock().unwrap() += 1;
                    Json(serde_json::json!({
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "litellm result"}}]
                    }))
                }
            }),
        );
        let base = spawn_axum(app).await;
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_claude_script(
            dir.path(),
            r#"printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"claude result"}]},"session_id":"s"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"claude result","session_id":"s"}'
"#,
        );
        let config = Config::from_value(serde_json::json!({
            "credentials": {"claude_code_login": {"type": "claude_code_login"}},
            "anima_defaults": {"mode_s_auth": "max"}
        }))
        .unwrap();
        let mut deps = deps_with(&base, guard_in_temp("routeanth"));
        deps.config = config;
        deps.claude_cli = Some(claude);
        deps.http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "summarize".to_string(),
            model: "claude-opus-5-5".to_string(),
            credential: "claude_code_login".to_string(),
            timeout: Some(Duration::from_secs(2)),
            allow_agent_sdk_fallback: true,
            ..OneShotRequest::default()
        };
        assert_eq!(
            one_shot_completion(&deps, &req).await.as_deref(),
            Some("claude result")
        );
        assert_eq!(*calls.lock().unwrap(), 0);

        deps.guard
            .report_block("anthropic:max", 60.0, "rate_limit", None);
        assert_eq!(one_shot_completion(&deps, &req).await, None);
        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn one_shot_litellm_success_and_terminal_with_anthropic_key() {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"error": {"message": "content_filter"}})),
                    )
                }
            }),
        );
        let base = spawn_axum(app).await;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("claude-ran");
        let claude = fake_claude_script(
            dir.path(),
            &format!(
                r#"touch "{marker}"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"claude after terminal"}}]}},"session_id":"s"}}'
"#,
                marker = marker.display()
            ),
        );
        let config = Config::from_value(serde_json::json!({
            "credentials": {"anth": {"type": "api_key", "api_key": "sk-ant-x", "base_url": base}},
            "anima_defaults": {"mode_s_auth": "api"}
        }))
        .unwrap();
        let mut deps = deps_with(&base, guard_in_temp("routelite"));
        deps.config = config;
        deps.claude_cli = Some(claude);
        deps.http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "json please".to_string(),
            model: "anthropic/claude-opus-5-5".to_string(),
            credential: "anth".to_string(),
            temperature: Some(0.4),
            timeout: Some(Duration::from_secs(30)),
            structured_output: true,
            allow_agent_sdk_fallback: true,
            ..OneShotRequest::default()
        };
        assert_eq!(one_shot_completion(&deps, &req).await, None);
        assert!(!marker.exists());
        let only = seen.lock().unwrap()[0].clone();
        assert_eq!(only["model"], "claude-opus-5-5");
        assert!(only.get("temperature").is_none());
        assert_eq!(only["drop_params"], true);
        assert_eq!(only["response_format"]["type"], "json_object");

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Json(serde_json::json!({
                    "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "litellm result"}}]
                }))
            }),
        );
        let base = spawn_axum(app).await;
        let mut deps = deps_with(&base, guard_in_temp("routeliteok"));
        deps.config = Config::from_value(serde_json::json!({
            "credentials": {"anth": {"type": "api_key", "api_key": "sk-ant-x", "base_url": base}},
            "anima_defaults": {"mode_s_auth": "api"}
        }))
        .unwrap();
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "p".to_string(),
            model: "anthropic/claude-opus-5-5".to_string(),
            credential: "anth".to_string(),
            timeout: Some(Duration::from_secs(30)),
            allow_agent_sdk_fallback: true,
            ..OneShotRequest::default()
        };
        assert_eq!(
            one_shot_completion(&deps, &req).await.as_deref(),
            Some("litellm result")
        );
    }

    #[tokio::test]
    async fn codex_stage_runs_cli_takes_final_message_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("capture");
        std::fs::create_dir_all(&capture).unwrap();
        let script = fake_codex_script(
            dir.path(),
            &format!(
                r#"printf '%s\n' "$@" > "{cap}/args"
env > "{cap}/env"
/bin/cat > "{cap}/stdin"
printf '%s\n' '{{"type":"thread.started","thread_id":"t1"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"i1","type":"agent_message","text":"draft"}}}}'
printf '%s\n' '{{"type":"item.completed","item":{{"id":"i2","type":"agent_message","text":"final answer"}}}}'
printf '%s\n' '{{"type":"turn.completed","usage":{{"input_tokens":3,"output_tokens":4}}}}'
"#,
                cap = capture.display()
            ),
        );
        let config = Config::from_value(serde_json::json!({
            "credentials": {
                "openai_cred": {
                    "type": "api_key",
                    "api_key": "sk-openai-test",
                    "base_url": "https://openai.example/v1"
                }
            }
        }))
        .unwrap();
        let mut deps = deps_with("http://unused", guard_in_temp("codexok"));
        deps.config = config;
        deps.codex_cli = Some(script);
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/codex".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "do the work".to_string(),
            system_prompt: "be brief".to_string(),
            model: "codex/gpt-6.3-astra".to_string(),
            credential: "openai_cred".to_string(),
            timeout: Some(Duration::from_secs(30)),
            ..OneShotRequest::default()
        };
        let text = codex_stage(&deps, &req, "codex/gpt-6.3-astra").await;
        assert_eq!(text.as_deref(), Some("final answer"));
        let args: Vec<String> = std::fs::read_to_string(capture.join("args"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(args[..3], ["--ask-for-approval", "never", "exec"]);
        assert_eq!(
            arg_value(&args, "--model").as_deref(),
            Some("gpt-6.3-astra")
        );
        assert_eq!(arg_value(&args, "--sandbox").as_deref(), Some("read-only"));
        assert!(args.iter().any(|a| a == "--json"));
        assert!(args.iter().any(|a| a == "-"));
        let all_args = args.join("\n");
        assert!(all_args.contains("developer_instructions="));
        assert!(all_args.contains("be brief"));
        let stdin = std::fs::read_to_string(capture.join("stdin")).unwrap();
        assert_eq!(stdin, "do the work");
        let env = std::fs::read_to_string(capture.join("env")).unwrap();
        assert!(env.contains("HOME=/home/codex"));
        assert!(env.contains("PATH=/"));
        assert!(env.contains("OPENAI_API_KEY=sk-openai-test"));
        assert!(env.contains("OPENAI_BASE_URL=https://openai.example/v1"));
        assert!(env.contains("CODEX_HOME="));
    }

    #[tokio::test]
    async fn codex_stage_failure_and_timeout_kills_group_without_pipe_wait() {
        let dir = tempfile::tempdir().unwrap();
        let failing = fake_codex_script(
            dir.path(),
            "printf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"x\"}}'\nexit 3\n",
        );
        let mut deps = deps_with("http://unused", guard_in_temp("codexerr"));
        deps.codex_cli = Some(failing);
        deps.env = vec![("PATH".to_string(), "/bin:/usr/bin".to_string())];
        let req = OneShotRequest {
            prompt: "p".to_string(),
            model: "codex/gpt-5".to_string(),
            timeout: Some(Duration::from_secs(2)),
            ..OneShotRequest::default()
        };
        assert_eq!(codex_stage(&deps, &req, "codex/gpt-5").await, None);

        let slow = fake_codex_script(dir.path(), "/bin/sleep 30 &\n/bin/sleep 30\n");
        deps.codex_cli = Some(slow);
        let req = OneShotRequest {
            timeout: Some(Duration::from_millis(80)),
            ..req
        };
        let start = std::time::Instant::now();
        assert_eq!(codex_stage(&deps, &req, "codex/gpt-5").await, None);
        // The child sleeps 30 s and a background child holds the pipe: waiting on either
        // would take 30 s, so 10 s proves neither was awaited without a tight timing bound.
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    fn fake_claude_script(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("fake-claude");
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    #[tokio::test]
    async fn claude_stage_runs_cli_parses_assistant_text_and_env() {
        let dir = tempfile::tempdir().unwrap();
        let capture = dir.path().join("capture");
        std::fs::create_dir_all(&capture).unwrap();
        let script = fake_claude_script(
            dir.path(),
            &format!(
                r#"printf '%s\n' "$@" > "{cap}/args"
env > "{cap}/env"
/bin/cat > "{cap}/stdin"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"hello"}}]}},"session_id":"s1"}}'
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"world"}}]}},"session_id":"s1"}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"hello\nworld","session_id":"s1"}}'
"#,
                cap = capture.display()
            ),
        );
        let config = Config::from_value(serde_json::json!({
            "credentials": {"claude_code_login": {"type": "claude_code_login"}},
            "anima_defaults": {"mode_s_auth": "max"}
        }))
        .unwrap();
        let mut deps = deps_with("http://unused", guard_in_temp("claudeok"));
        deps.config = config;
        deps.claude_cli = Some(script);
        deps.env = vec![
            ("PATH".to_string(), "/bin:/usr/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let req = OneShotRequest {
            prompt: "summarize this".to_string(),
            system_prompt: "be terse".to_string(),
            model: "anthropic/claude-opus-5-5".to_string(),
            credential: "claude_code_login".to_string(),
            timeout: Some(Duration::from_secs(30)),
            ..OneShotRequest::default()
        };
        let text = claude_stage(&deps, &req, "anthropic/claude-opus-5-5").await;
        assert_eq!(text.as_deref(), Some("hello\nworld"));
        let args: Vec<String> = std::fs::read_to_string(capture.join("args"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(args.iter().any(|a| a == "--print"));
        assert!(arg_value(&args, "--output-format").as_deref() == Some("stream-json"));
        assert!(arg_value(&args, "--model").as_deref() == Some("claude-opus-5-5"));
        assert!(arg_value(&args, "--system-prompt").as_deref() == Some("be terse"));
        assert!(arg_value(&args, "--tools").as_deref() == Some(""));
        let stdin = std::fs::read_to_string(capture.join("stdin")).unwrap();
        assert!(stdin.contains("\"type\":\"user\""));
        assert!(stdin.contains("\"content\":\"summarize this\""));
        let env = std::fs::read_to_string(capture.join("env")).unwrap();
        assert!(env.contains("PATH=/bin:/usr/bin"));
        assert!(env.contains("HOME=/home/test"));
        assert!(!env.contains("ANTHROPIC_API_KEY="));
    }

    #[tokio::test]
    async fn claude_stage_failure_and_timeout_return_none() {
        let dir = tempfile::tempdir().unwrap();
        let error_script = fake_claude_script(
            dir.path(),
            r#"printf '%s\n' '{"type":"result","subtype":"error_max_turns","is_error":true,"result":"bad","session_id":"s"}'
"#,
        );
        let mut deps = deps_with("http://unused", guard_in_temp("claudeerr"));
        deps.claude_cli = Some(error_script);
        let req = OneShotRequest {
            prompt: "p".to_string(),
            credential: "claude_code_login".to_string(),
            timeout: Some(Duration::from_secs(2)),
            ..OneShotRequest::default()
        };
        assert_eq!(claude_stage(&deps, &req, "claude-x").await, None);

        let slow_script = fake_claude_script(dir.path(), "/bin/sleep 30\n");
        deps.claude_cli = Some(slow_script);
        let req = OneShotRequest {
            timeout: Some(Duration::from_millis(80)),
            ..req
        };
        let start = std::time::Instant::now();
        assert_eq!(claude_stage(&deps, &req, "claude-x").await, None);
        // The child sleeps 30 s and a background child holds the pipe: waiting on either
        // would take 30 s, so 10 s proves neither was awaited without a tight timing bound.
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    fn arg_value(args: &[String], flag: &str) -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    }

    #[tokio::test]
    async fn sdk_env_claude_code_login_and_api_key_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = dir.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("oauth_token_secret"), "tok-123\n").unwrap();
        let config = Config::from_value(serde_json::json!({
            "credentials": {
                "claude_code_login": {
                    "type": "claude_code_login",
                    "keys": {"oauth_token_secret": "oauth_token_secret"}
                }
            },
            "anima_defaults": {"model": "claude-opus-5-5", "mode_s_auth": "max"},
            "enclave": {"enabled": true, "secrets_dir": secrets}
        }))
        .unwrap();
        let mut deps = deps_with("http://unused", guard_in_temp("sdklogin"));
        deps.config = config;
        deps.env = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "inherited".to_string()),
        ];
        let env: BTreeMap<String, String> =
            sdk_env(&deps, "claude_code_login").into_iter().collect();
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/test"));
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert_eq!(
            env.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str),
            Some("tok-123")
        );

        let config = Config::from_value(serde_json::json!({
            "credentials": {
                "anth_api": {
                    "type": "api_key",
                    "api_key": "sk-ant-test",
                    "base_url": "https://anthropic.example"
                }
            },
            "anima_defaults": {"model": "claude-opus-5-5", "mode_s_auth": "api"}
        }))
        .unwrap();
        deps.config = config;
        deps.env = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("HOME".to_string(), "/home/test".to_string()),
        ];
        let env: BTreeMap<String, String> = sdk_env(&deps, "anth_api").into_iter().collect();
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-test")
        );
        assert_eq!(
            env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("https://anthropic.example")
        );
    }

    fn guard_in_temp(tag: &str) -> RateGuard {
        let dir = std::env::temp_dir().join(format!("oneshot-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let config = crate::rt::config::LlmRateGuardConfig {
            enabled: true,
            default_block_seconds: 60,
            ..crate::rt::config::LlmRateGuardConfig::default()
        };
        RateGuard::new(Some(config), Some(dir.join("state.json")))
    }
}
