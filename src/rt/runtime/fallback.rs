//! Model selection and runtime fallback (v1 `core/config/model_config.py`
//! 33-48, 112-596 and `core/execution/fallback_activity.py` 31-296).
//!
//! All stateful collaborators (config, rate guard, busy probe, clock, engine
//! availability) are injected through [`FallbackContext`] so tests and the
//! runtime can exercise the same selection pipeline without global env races.
use crate::rt::activity::{ActivityFields, ActivityLogger, Clock as ActivityClock};
use crate::rt::config::{Config, CredentialConfig};
use crate::rt::config::{
    ModelConfig, match_models_json_entry, parse_fallback_entry, resolve_execution_mode,
};
use crate::rt::engine::Mode;
use crate::rt::runtime::busy_probe::BusyProbe;
use crate::rt::runtime::rate_guard::{Clock, RateGuard, SystemClock};
use anyhow::{Result, anyhow};
use chrono::{DateTime, FixedOffset, Local, TimeZone, Timelike};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

// ── Availability ────────────────────────────────────────────────────────────

pub type AvailabilityFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Environment lookup for CLI discovery (non-empty values only). Production reads the process
/// environment; tests pass a map so they never change the process `PATH` under other tests.
type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn expand_tilde(raw: &str, env: EnvLookup<'_>) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = env("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    if raw == "~"
        && let Some(home) = env("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(raw)
}

fn find_in_path(name: &str, env: EnvLookup<'_>) -> Option<PathBuf> {
    let path = env("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn configured_or_path(env_names: &[&str], name: &str, env: EnvLookup<'_>) -> Option<PathBuf> {
    for env_name in env_names {
        if let Some(raw) = env(env_name) {
            let p = expand_tilde(&raw, env);
            if p.is_file() {
                return Some(p);
            }
            return None;
        }
    }
    find_in_path(name, env)
}

/// CLI-present check per mode (`codex`, `claude`, `grok`, `agy` on PATH or a
/// configured path). This is the single discovery helper for engine CLIs.
pub fn cli_path_for_mode(mode: Mode) -> Option<PathBuf> {
    cli_path_for_mode_in(mode, &env_nonempty)
}

/// Environment-injected variant of [`cli_path_for_mode`] for tests and request handlers
/// that must not mutate or read process-global environment state.
pub fn cli_path_for_mode_with_env(
    mode: Mode,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    cli_path_for_mode_in(mode, lookup)
}

fn cli_path_for_mode_in(mode: Mode, env: EnvLookup<'_>) -> Option<PathBuf> {
    match mode {
        Mode::S => configured_or_path(&["ANIMAWORKS_CLAUDE_CLI"], "claude", env),
        Mode::C => {
            for env_name in ["ANIMAWORKS_CODEX_PATH", "CODEX_PATH"] {
                if let Some(raw) = env(env_name) {
                    let p = expand_tilde(&raw, env);
                    return p.is_file().then_some(p);
                }
            }
            if let Some(home) = env("HOME") {
                let local = PathBuf::from(home).join(".local/bin/codex");
                if local.is_file() {
                    return Some(local);
                }
            }
            find_in_path("codex", env)
        }
        Mode::X => configured_or_path(&["ANIMAWORKS_GROK_PATH", "GROK_PATH"], "grok", env),
        Mode::Y => configured_or_path(&["ANIMAWORKS_AGY_PATH", "AGY_PATH"], "agy", env),
        Mode::A => None,
    }
}

/// Whether a mode's CLI is available. Like v1 (`model_config.py:342-353`), Grok (X) and
/// Antigravity (Y) count as available whenever their CLI is found, so the fallback chain
/// skips them exactly when v1 would.
pub fn engine_available(mode: Mode) -> bool {
    match mode {
        Mode::A => true,
        Mode::S | Mode::C | Mode::X | Mode::Y => cli_path_for_mode(mode).is_some(),
    }
}

/// Letter-based default availability used by [`FallbackContext::from_env`].
pub fn engine_available_letter(letter: &str) -> bool {
    match letter.trim().to_ascii_lowercase().as_str() {
        "a" => true,
        "s" => cli_path_for_mode(Mode::S).is_some(),
        "c" => cli_path_for_mode(Mode::C).is_some(),
        "x" => cli_path_for_mode(Mode::X).is_some(),
        "y" => cli_path_for_mode(Mode::Y).is_some(),
        "d" | "g" => false,
        _ => false,
    }
}

// ── Context ─────────────────────────────────────────────────────────────────

/// Injected runtime collaborators for fallback resolution.
pub struct FallbackContext {
    pub config: Config,
    pub guard: RateGuard,
    pub busy_probe: BusyProbe,
    pub availability: AvailabilityFn,
    pub clock: Arc<dyn Clock>,
    pub activity_clock: ActivityClock,
    /// Pre-resolved v1 activity context for this runtime session (e.g. `chat`).
    pub activity_context: String,
}

impl FallbackContext {
    pub fn new(
        config: Config,
        guard: RateGuard,
        busy_probe: BusyProbe,
        availability: AvailabilityFn,
        clock: Arc<dyn Clock>,
        activity_clock: ActivityClock,
    ) -> Self {
        Self {
            config,
            guard,
            busy_probe,
            availability,
            clock,
            activity_clock,
            activity_context: String::new(),
        }
    }

    /// Production context from the runtime data directory/config.
    pub fn from_env() -> Result<Self> {
        let path = crate::rt::config::config_path(None);
        let config = if path.exists() {
            crate::rt::config::load_config(&path)?
        } else {
            Config::default()
        };
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let guard = RateGuard::with_clock(
            Some(config.llm_rate_guard.clone()),
            Some(path.with_file_name("shared/llm_rate_guard.json")),
            clock.clone(),
        );
        let activity_clock: ActivityClock = Arc::new(crate::rt::state::now_local);
        Ok(Self {
            config,
            guard,
            busy_probe: BusyProbe::http(),
            availability: Arc::new(engine_available_letter),
            clock,
            activity_clock,
            activity_context: String::new(),
        })
    }
}

// ── Effective key / guard key ───────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectiveModelKey {
    pub model: String,
    pub execution_mode: Option<String>,
    pub resolved_mode: Option<String>,
    pub credential: Option<String>,
}

/// v1 `effective_model_key` (`model_config.py:33-48`).
pub fn effective_model_key(config: &ModelConfig) -> EffectiveModelKey {
    EffectiveModelKey {
        model: config.model.clone(),
        execution_mode: config.execution_mode.clone(),
        resolved_mode: config.resolved_mode.clone(),
        credential: config.credential.clone(),
    }
}

/// v1 `same_effective_model`.
pub fn same_effective_model(left: &ModelConfig, right: &ModelConfig) -> bool {
    effective_model_key(left) == effective_model_key(right)
}

/// v1 `_resolved_mode_for_config`.
pub fn resolved_mode_for_config(model_config: &ModelConfig, config: &Config) -> String {
    let mode = model_config
        .resolved_mode
        .as_deref()
        .filter(|m| !m.is_empty())
        .or_else(|| {
            model_config
                .execution_mode
                .as_deref()
                .filter(|m| !m.is_empty())
        });
    match mode {
        Some(mode) => resolve_execution_mode(config, &model_config.model, Some(mode)),
        None => resolve_execution_mode(config, &model_config.model, None),
    }
}

/// v1 `provider_family_of` (`engine_base.py`).
pub fn provider_family_of(model: &str) -> String {
    static ANTHROPIC_FAMILY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(anthropic/|bedrock/|vertex_ai/)?([a-z]{2}\.anthropic\.)?claude-").unwrap()
    });
    let m = model.trim().to_lowercase();
    if m.is_empty() {
        return "unknown".to_string();
    }
    if ANTHROPIC_FAMILY.is_match(&m) {
        return "anthropic".to_string();
    }
    let prefix = if m.contains('/') {
        m.split_once('/').map(|(p, _)| p).unwrap_or("")
    } else {
        ""
    };
    if ["gemini", "google", "vertex_ai"].contains(&prefix) || m.contains("gemini") {
        return "google".to_string();
    }
    if prefix == "openai"
        || (!m.contains("claude")
            && (m.starts_with("gpt")
                || m.starts_with("o1-")
                || m.starts_with("o3-")
                || m.starts_with("o4-")
                || m.starts_with("codex")))
        || ["codex", "openai-codex", "azure"].contains(&prefix)
    {
        return "openai".to_string();
    }
    if m.contains("claude") {
        return "anthropic".to_string();
    }
    if !prefix.is_empty() {
        return prefix.to_string();
    }
    "unknown".to_string()
}

/// v1 `litellm_realm_of`.
pub fn litellm_realm_of(model: &str) -> String {
    let m = model.trim().to_lowercase();
    if m.starts_with("bedrock/") || m.starts_with("bedrock-") {
        return "bedrock".to_string();
    }
    if m.starts_with("vertex_ai/") {
        return "vertex".to_string();
    }
    "api".to_string()
}

/// v1 `guard_key`.
pub fn guard_key(family: &str, realm: &str) -> String {
    format!("{family}:{realm}")
}

/// v1 `engine_guard_key` (`engine_base.py`).
pub fn engine_guard_key(mode: &str, model: &str, mode_s_auth: Option<&str>) -> String {
    let m = mode.trim().to_uppercase();
    let realm_opt = match m.as_str() {
        "C" => Some("codex".to_string()),
        "D" => Some("cursor".to_string()),
        "G" => Some("gemini".to_string()),
        "X" => Some("grok".to_string()),
        "Y" => Some("agy".to_string()),
        "S" => Some(
            mode_s_auth
                .filter(|v| !v.is_empty())
                .unwrap_or("max")
                .to_string(),
        ),
        _ => None,
    };
    let realm = realm_opt.unwrap_or_else(|| litellm_realm_of(model));
    let family = match m.as_str() {
        "S" => "anthropic".to_string(),
        "C" => "openai".to_string(),
        "G" => "google".to_string(),
        "X" => "grok".to_string(),
        "Y" => "google".to_string(),
        _ => provider_family_of(model),
    };
    guard_key(&family, &realm)
}

/// v1 `_guard_key_for_model_config`.
pub fn guard_key_for_model_config(model_config: &ModelConfig, config: &Config) -> String {
    engine_guard_key(
        &resolved_mode_for_config(model_config, config),
        &model_config.model,
        model_config.mode_s_auth.as_deref(),
    )
}

// ── Credential resolution / override builder ────────────────────────────────

fn model_family(model: &str) -> &str {
    if model.starts_with("claude-") || model == "claude" {
        return "claude";
    }
    if model.contains('/') {
        return model.split_once('/').map(|(p, _)| p).unwrap_or(model);
    }
    model
}

fn family_credential(name: &str) -> Option<String> {
    match name {
        "anthropic" | "claude" | "bedrock" | "cursor" => Some("anthropic".into()),
        "openai" | "codex" => Some("openai".into()),
        "ollama" => Some("ollama".into()),
        "google" => Some("google".into()),
        "vertex_ai" => Some("vertex_ai".into()),
        "gemini" => Some("gemini".into()),
        "grok" | "xai" => Some("grok".into()),
        "agy" => Some("google".into()),
        "azure" => Some("azure".into()),
        _ => None,
    }
}

/// v1 `_fallback_credential_name` (`model_config.py:129-159`), including the
/// `openai/deepseek-*` background-gateway routing rule.
pub fn fallback_credential_name(model: &str, config: &Config) -> Option<String> {
    if let Some(entry) = match_models_json_entry(model)
        && let Some(cred) = entry.get("credential").and_then(Value::as_str)
    {
        return Some(cred.to_string());
    }
    let family = model_family(model);
    if family == "openai" {
        let rest = model.split_once('/').map(|(_, r)| r).unwrap_or(model);
        if rest.starts_with("deepseek-") {
            return config
                .anima_defaults
                .background_credential
                .clone()
                .filter(|s| !s.is_empty());
        }
    }
    family_credential(family).or_else(|| family_credential(&provider_family_of(model)))
}

fn credential_supports_mode(credential: &CredentialConfig, mode: &str) -> bool {
    !(mode.to_uppercase() == "S" && ["openai", "codex_login"].contains(&credential.r#type.as_str()))
}

fn mode_s_default_credential(resolved_mode: &str) -> Option<String> {
    if resolved_mode.to_uppercase() == "S" {
        return Some("anthropic".to_string());
    }
    None
}

fn cli_auth_mode(mode: &str) -> bool {
    ["C", "D", "G", "X", "Y"].contains(&mode.to_uppercase().as_str())
}

/// v1 `can_build_model_override` (`model_config.py:192-205`).
pub fn can_build_model_override(mode: &str, model: &str, config: &Config) -> bool {
    let resolved_mode = mode.to_uppercase();
    if cli_auth_mode(&resolved_mode) {
        return true;
    }
    let name = fallback_credential_name(model, config)
        .or_else(|| mode_s_default_credential(&resolved_mode));
    match name.and_then(|n| config.credentials.get(&n)) {
        Some(credential) => credential_supports_mode(credential, &resolved_mode),
        None => false,
    }
}

/// v1 `infer_mode_s_auth` (`model_config.py:747-768`).
pub fn infer_mode_s_auth(mode: &str, credential_name: &str, config: &Config) -> Option<String> {
    if mode.to_uppercase() != "S" {
        return None;
    }
    let cred_type = config
        .credentials
        .get(credential_name)
        .map(|c| c.r#type.as_str())
        .unwrap_or("");
    match cred_type {
        "claude_code_login" => Some("max".to_string()),
        "api_key" => Some("api".to_string()),
        _ => config.anima_defaults.mode_s_auth.clone(),
    }
}

/// v1 `build_model_override_config` (`model_config.py:208-270`).
pub fn build_model_override_config(
    base: &ModelConfig,
    mode: &str,
    model: &str,
    config: &Config,
    credential_name: Option<&str>,
) -> Option<ModelConfig> {
    let resolved_mode = mode.to_uppercase();
    let mut out = base.clone();
    out.model = model.to_string();
    out.execution_mode = Some(resolved_mode.clone());
    out.resolved_mode = Some(resolved_mode.clone());
    if cli_auth_mode(&resolved_mode) && credential_name.is_none() {
        out.credential = None;
        out.credential_type = None;
        out.api_key = None;
        out.api_base_url = None;
        out.mode_s_auth = None;
        out.api_key_env = String::new();
        out.extra_keys.clear();
        return Some(out);
    }
    let name = credential_name
        .map(|s| s.to_string())
        .or_else(|| fallback_credential_name(model, config))
        .or_else(|| mode_s_default_credential(&resolved_mode))?;
    let credential = config.credentials.get(&name)?;
    if !credential_supports_mode(credential, &resolved_mode) {
        return None;
    }
    out.credential = Some(name.clone());
    out.credential_type = Some(credential.r#type.clone());
    out.api_key = Some(credential.api_key.clone()).filter(|k| !k.is_empty());
    out.api_key_env = format!("{}_API_KEY", name.to_uppercase());
    out.api_base_url = credential.base_url.clone();
    out.extra_keys = credential.keys.clone();
    out.mode_s_auth = infer_mode_s_auth(&resolved_mode, &name, config);
    Some(out)
}

// ── Effective model resolution ──────────────────────────────────────────────

fn resolve_effective_selected(
    model_config: &ModelConfig,
    ctx: &FallbackContext,
    unavailable_modes: &HashSet<String>,
) -> Option<ModelConfig> {
    if model_config.fallback_models.is_empty() {
        return None;
    }
    let primary_key = guard_key_for_model_config(model_config, &ctx.config);
    let primary_remaining = ctx.guard.blocked_remaining(&primary_key);
    if primary_remaining <= 0.0 {
        return None;
    }
    let mut earliest_config: Option<ModelConfig> = None;
    let mut earliest_until = ctx.guard.blocked_until(&primary_key);
    let mut earliest_remaining = primary_remaining;
    let mut busy_candidate: Option<ModelConfig> = None;

    for entry in &model_config.fallback_models {
        let Some((mode, model)) = parse_fallback_entry(entry, &ctx.config) else {
            continue;
        };
        let resolved_mode = mode.to_uppercase();
        if unavailable_modes.contains(&resolved_mode)
            || unavailable_modes.contains(&resolved_mode.to_lowercase())
        {
            continue;
        }
        if !(ctx.availability)(&resolved_mode.to_lowercase()) {
            continue;
        }
        let Some(candidate) =
            build_model_override_config(model_config, &mode, &model, &ctx.config, None)
        else {
            continue;
        };
        let candidate_key = guard_key_for_model_config(&candidate, &ctx.config);
        let candidate_remaining = ctx.guard.blocked_remaining(&candidate_key);
        if candidate_remaining > 0.0 {
            let candidate_until = ctx.guard.blocked_until(&candidate_key);
            if candidate_until < earliest_until {
                earliest_until = candidate_until;
                earliest_remaining = candidate_remaining;
                earliest_config = Some(candidate);
            }
            continue;
        }
        let entry_value = match_models_json_entry(&model);
        if ctx.busy_probe.is_model_busy(entry_value.as_ref()) {
            if busy_candidate.is_none() {
                busy_candidate = Some(candidate);
            }
            continue;
        }
        return Some(candidate);
    }
    let _ = earliest_remaining;
    if busy_candidate.is_some() {
        return busy_candidate;
    }
    earliest_config
}

/// v1 `resolve_effective_model_config` (`model_config.py:299-412`).
pub fn resolve_effective_model_config(
    model_config: &ModelConfig,
    ctx: &FallbackContext,
    unavailable_modes: &HashSet<String>,
) -> ModelConfig {
    resolve_effective_selected(model_config, ctx, unavailable_modes)
        .unwrap_or_else(|| model_config.clone())
}

// ── ModelSelection / resolve_model_selection ────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct ModelSelection {
    pub primary: ModelConfig,
    pub effective: ModelConfig,
    pub mode: String,
    pub credential: Option<String>,
    pub reason: String,
}

impl ModelSelection {
    pub fn guard_key(&self, config: &Config) -> String {
        guard_key_for_model_config(&self.effective, config)
    }
}

fn py_repr_str(value: &str) -> String {
    format!("'{value}'")
}

fn py_repr_opt(value: Option<&str>) -> String {
    match value {
        Some(v) => py_repr_str(v),
        None => "None".to_string(),
    }
}

/// v1 `resolve_model_selection` (`model_config.py:413-596`).
///
/// `lane` should be `"chat"`, `"background"`, `"heartbeat"`, `"cron"`,
/// `"voice"`, etc. `apply_fallback=false` is available for callers that want
/// the lane/request layer without rate-guard fallback.
pub fn resolve_model_selection(
    ctx: &FallbackContext,
    base: &ModelConfig,
    lane: &str,
    requested_model: Option<&str>,
    apply_fallback: bool,
) -> Result<ModelSelection> {
    let mut primary = base.clone();
    let mut reason = "anima_default".to_string();
    if ["background", "heartbeat", "cron"].contains(&lane) {
        let background = base
            .background_model
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                ctx.config
                    .heartbeat
                    .default_model
                    .clone()
                    .filter(|s| !s.is_empty())
            });
        let mut credential_name = base.background_credential.clone().filter(|s| !s.is_empty());
        let mut background_mode = resolved_mode_for_config(base, &ctx.config);
        if let Some(bg) = &background {
            let parsed = parse_fallback_entry(bg, &ctx.config)
                .ok_or_else(|| anyhow!("Invalid background model: {}", py_repr_str(bg)))?;
            background_mode = parsed.0.to_uppercase();
        }
        let background_credential = credential_name
            .as_ref()
            .and_then(|name| ctx.config.credentials.get(name));
        if let Some(credential) = background_credential
            && !credential_supports_mode(credential, &background_mode)
        {
            credential_name = None;
        }
        if let Some(bg) = background.as_deref()
            && bg != base.model
        {
            let (mode, model) = parse_fallback_entry(bg, &ctx.config)
                .ok_or_else(|| anyhow!("Invalid background model: {}", py_repr_str(bg)))?;
            if credential_name.is_none()
                && mode.to_uppercase() == resolved_mode_for_config(base, &ctx.config)
                && model_family(&model) == model_family(&base.model)
            {
                primary = base.clone();
                primary.model = model;
                primary.execution_mode = Some(mode.to_uppercase());
                primary.resolved_mode = Some(mode.to_uppercase());
            } else {
                let mut candidate = build_model_override_config(
                    base,
                    &mode,
                    &model,
                    &ctx.config,
                    credential_name.as_deref(),
                )
                .ok_or_else(|| {
                    anyhow!(
                        "No credential configured for background model: {}",
                        py_repr_str(bg)
                    )
                })?;
                if let Some(cred) = candidate.credential.clone() {
                    candidate.background_credential = Some(cred);
                }
                primary = candidate;
            }
            reason = if base.background_model.is_some() {
                "background_model".to_string()
            } else {
                "heartbeat_default".to_string()
            };
        } else if credential_name.is_some() {
            let mode = resolved_mode_for_config(base, &ctx.config);
            let credential_name_ref = credential_name.as_deref();
            primary = build_model_override_config(
                base,
                &mode,
                &base.model,
                &ctx.config,
                credential_name_ref,
            )
            .ok_or_else(|| {
                anyhow!(
                    "Unknown background credential: {}",
                    py_repr_opt(base.background_credential.as_deref())
                )
            })?;
            reason = "background_credential".to_string();
        }
        if let Some(effort) = base
            .background_thinking_effort
            .as_ref()
            .filter(|s| !s.is_empty())
            && primary.thinking_effort.as_ref() != Some(effort)
        {
            primary.thinking_effort = Some(effort.clone());
        }
    }

    if let Some(requested) = requested_model.filter(|s| !s.is_empty()) {
        let (mode, model) = parse_fallback_entry(requested, &ctx.config)
            .ok_or_else(|| anyhow!("Invalid model override: {}", py_repr_str(requested)))?;
        if model != primary.model
            || mode.to_uppercase() != resolved_mode_for_config(&primary, &ctx.config)
        {
            primary = build_model_override_config(&primary, &mode, &model, &ctx.config, None)
                .ok_or_else(|| {
                    anyhow!(
                        "No credential configured for model override: {}",
                        py_repr_str(requested)
                    )
                })?;
        }
        reason = "explicit_override".to_string();
    }

    if lane == "voice" {
        let effort = base
            .voice_thinking_effort
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("low")
            .to_string();
        primary.thinking_effort = Some(effort);
    }

    let selected = if apply_fallback {
        resolve_effective_selected(&primary, ctx, &HashSet::new())
    } else {
        None
    };
    let effective = match selected {
        Some(candidate) => {
            reason = "rate_guard_fallback".to_string();
            candidate
        }
        None => primary.clone(),
    };
    let mode = resolved_mode_for_config(&effective, &ctx.config);
    let credential = effective.credential.clone();
    Ok(ModelSelection {
        primary,
        effective,
        mode,
        credential,
        reason,
    })
}

/// v1 `resolve_unavailable_model_config` (`model_config.py:596-...`).
pub fn resolve_unavailable_model_config(
    ctx: &FallbackContext,
    base: &ModelConfig,
    unavailable_modes: &HashSet<String>,
) -> Option<ModelConfig> {
    let key = guard_key_for_model_config(base, &ctx.config);
    let default_block_s = ctx.guard.config().default_block_seconds as f64;
    ctx.guard
        .report_block(&key, default_block_s, "executor_unavailable", None);
    let mut entries = base.fallback_models.clone();
    if let Some(single) = base.fallback_model.as_deref().filter(|s| !s.is_empty())
        && !entries.iter().any(|e| e == single)
    {
        entries.push(single.to_string());
    }
    if entries.is_empty() {
        return None;
    }
    let mut primary = base.clone();
    primary.fallback_models = entries;
    let effective = resolve_effective_model_config(&primary, ctx, unavailable_modes);
    let mode = resolved_mode_for_config(&effective, &ctx.config);
    if unavailable_modes.contains(&mode) || unavailable_modes.contains(&mode.to_lowercase()) {
        return None;
    }
    Some(effective)
}

/// v1 `fallback_event_meta` (`model_config.py:...`).
pub fn fallback_event_meta(
    ctx: &FallbackContext,
    primary: &ModelConfig,
    effective: &ModelConfig,
) -> Option<Map<String, Value>> {
    let primary_mode = primary
        .resolved_mode
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(primary.execution_mode.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_uppercase();
    let effective_mode = effective
        .resolved_mode
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(effective
            .execution_mode
            .as_deref()
            .filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_uppercase();
    if primary.model == effective.model && primary_mode == effective_mode {
        return None;
    }
    let key = guard_key_for_model_config(primary, &ctx.config);
    let remaining = ctx.guard.blocked_remaining(&key);
    let reason = ctx
        .guard
        .block_reason(&key)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let mut meta = Map::new();
    meta.insert("primary".into(), json!(primary.model));
    meta.insert(
        "fallback".into(),
        json!(format!(
            "{}:{}",
            effective_mode.to_lowercase(),
            effective.model
        )),
    );
    meta.insert(
        "reason".into(),
        json!(format!("rate_guard_blocked:{reason}")),
    );
    meta.insert("remaining".into(), json!(remaining));
    Some(meta)
}

// ── Partial execution / activity logging ────────────────────────────────────

/// Result shape used by v1 `has_partial_execution` (`fallback_activity.py:31-`).
/// Implemented for JSON objects and engine outcomes; CY4 result types can
/// implement the same trait.
pub trait PartialExecutionResult {
    fn is_partial_execution(&self) -> bool;
}

impl PartialExecutionResult for Value {
    fn is_partial_execution(&self) -> bool {
        match self {
            Value::Object(map) => {
                let tool_records_nonempty = map
                    .get("tool_call_records")
                    .map(|v| match v {
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(o) => !o.is_empty(),
                        Value::String(s) => !s.is_empty(),
                        Value::Null => false,
                        _ => true,
                    })
                    .unwrap_or(false);
                let fallback_safe_false = map.get("fallback_safe") == Some(&Value::Bool(false));
                tool_records_nonempty || fallback_safe_false
            }
            _ => false,
        }
    }
}

impl PartialExecutionResult for Map<String, Value> {
    fn is_partial_execution(&self) -> bool {
        Value::Object(self.clone()).is_partial_execution()
    }
}

impl PartialExecutionResult for crate::rt::engine::RunOutcome {
    fn is_partial_execution(&self) -> bool {
        self.tool_calls > 0
    }
}

/// v1 `has_partial_execution` (`fallback_activity.py:31-`).
pub fn has_partial_execution<T: PartialExecutionResult + ?Sized>(result: &T) -> bool {
    result.is_partial_execution()
}

/// v1 `log_model_fallback` (`fallback_activity.py:...`), writing the exact
/// `model_fallback` activity entry and returning the meta written.
pub fn log_model_fallback(
    ctx: &FallbackContext,
    activity: &ActivityLogger,
    primary: &ModelConfig,
    effective: &ModelConfig,
    channel: &str,
    phase: &str,
) -> Option<Map<String, Value>> {
    let mut meta = fallback_event_meta(ctx, primary, effective)?;
    meta.insert("phase".into(), json!(phase));
    let primary_model = meta
        .get("primary")
        .and_then(Value::as_str)
        .unwrap_or(&primary.model)
        .to_string();
    let fallback_model = meta
        .get("fallback")
        .and_then(Value::as_str)
        .unwrap_or(&effective.model)
        .to_string();
    let summary = format!("Model fallback: {primary_model} -> {fallback_model}");
    let fields = ActivityFields {
        summary,
        channel: channel.to_string(),
        meta: meta.clone(),
        safe: true,
        ..Default::default()
    };
    let _ = activity.log("model_fallback", fields);
    Some(meta)
}

// ── Failure classifier (minimal exact message/status port) ──────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverReason {
    Auth,
    Billing,
    QuotaExhausted,
    RateLimit,
    Overloaded,
    ContextOverflow,
    PayloadTooLarge,
    ContentPolicy,
    Timeout,
    Network,
    ServerError,
    InvalidRequest,
    ModelUnavailable,
    Unknown,
}

impl FailoverReason {
    pub fn value(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Billing => "billing",
            Self::QuotaExhausted => "quota_exhausted",
            Self::RateLimit => "rate_limit",
            Self::Overloaded => "overloaded",
            Self::ContextOverflow => "context_overflow",
            Self::PayloadTooLarge => "payload_too_large",
            Self::ContentPolicy => "content_policy",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::ServerError => "server_error",
            Self::InvalidRequest => "invalid_request",
            Self::ModelUnavailable => "model_unavailable",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_capacity(self) -> bool {
        matches!(
            self,
            Self::RateLimit
                | Self::Overloaded
                | Self::QuotaExhausted
                | Self::Auth
                | Self::Billing
                | Self::Network
                | Self::Timeout
                | Self::ServerError
                | Self::ModelUnavailable
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecoveryHint {
    pub retryable: bool,
    pub fallback_ok: bool,
    pub backoff_s: Option<f64>,
    pub is_terminal: bool,
    pub reset_in_s: Option<f64>,
}

pub(crate) fn hint_for_reason(reason: FailoverReason) -> RecoveryHint {
    hint_for(reason, None)
}

fn hint_for(reason: FailoverReason, backoff_s: Option<f64>) -> RecoveryHint {
    let (retryable, fallback_ok, base_backoff, is_terminal) = match reason {
        FailoverReason::Auth => (false, true, None, false),
        FailoverReason::Billing => (false, true, None, false),
        FailoverReason::QuotaExhausted => (false, true, Some(1800.0), true),
        FailoverReason::RateLimit | FailoverReason::Overloaded => (true, true, None, false),
        FailoverReason::ContextOverflow | FailoverReason::PayloadTooLarge => {
            (false, true, None, false)
        }
        FailoverReason::ContentPolicy => (false, false, None, true),
        FailoverReason::Timeout | FailoverReason::Network | FailoverReason::ServerError => {
            (true, true, None, false)
        }
        FailoverReason::InvalidRequest | FailoverReason::ModelUnavailable => {
            (false, true, None, true)
        }
        FailoverReason::Unknown => (true, true, None, false),
    };
    RecoveryHint {
        retryable,
        fallback_ok,
        backoff_s: backoff_s.or(base_backoff),
        is_terminal,
        reset_in_s: None,
    }
}

const QUOTA_PATTERNS: &[&str] = &[
    "usagelimitexceeded",
    "usage limit exceeded",
    "hit your usage limit",
    "usage limit reached",
    "usage balance exhausted",
    "weekly limit",
    "usage_limit_reached",
    "limit. switch to another model",
    "limit_message, to continue",
    "quota exceeded",
    "insufficient_quota",
    "exceeded your current quota",
];
const CONTENT_POLICY_PATTERNS: &[&str] = &[
    "flagged for possible cybersecurity risk",
    "trusted access for cyber",
    "violates our usage policies",
    "violates openai's usage policies",
    "your request was flagged by",
    "prompt was flagged by our safety",
    "responses cannot be generated due to safety",
    "content_filter",
    "responsibleaipolicyviolation",
];
const OVERLOADED_PATTERNS: &[&str] = &[
    "overloaded",
    "temporarily overloaded",
    "server is overloaded",
    "service is overloaded",
    "currently overloaded",
    "at capacity",
    "over capacity",
];
const RATE_LIMIT_PATTERNS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "too many requests",
    "throttled",
    "throttlingexception",
    "requests per minute",
    "tokens per minute",
    "requests per day",
    "resource_exhausted",
    "please retry after",
    "try again in",
];
const BILLING_PATTERNS: &[&str] = &[
    "insufficient credits",
    "insufficient balance",
    "credit balance",
    "credits exhausted",
    "payment required",
    "billing hard limit",
    "account is deactivated",
    "out of funds",
    "balance_depleted",
];
const CONTEXT_OVERFLOW_PATTERNS: &[&str] = &[
    "context length",
    "context size",
    "maximum context",
    "context window",
    "token limit",
    "too many tokens",
    "reduce the length",
    "prompt is too long",
    "prompt exceeds max length",
    "context_length_exceeded",
    "maximum number of tokens",
    "input is too long",
    "max_model_len",
];
const REQUEST_VALIDATION_PATTERNS: &[&str] = &[
    "unknown parameter",
    "unsupported parameter",
    "unrecognized request argument",
    "invalid_request_error",
    "unknown_parameter",
    "unsupported_parameter",
];
const MODEL_UNAVAILABLE_PATTERNS: &[&str] = &[
    "invalid model selection",
    "is not recognized as a known model",
];
const AUTH_PATTERNS: &[&str] = &[
    "missing credentials",
    "invalid api key",
    "invalid_api_key",
    "authentication",
    "unauthorized",
    "forbidden",
    "invalid token",
    "token expired",
    "token revoked",
    "access denied",
    "permission denied",
];
const TIMEOUT_PATTERNS: &[&str] = &["timed out", "timeout", "deadline exceeded"];
const NETWORK_PATTERNS: &[&str] = &[
    "connectionrefused",
    "econnrefused",
    "connection reset",
    "connection refused",
    "connection aborted",
    "connection error",
    "server disconnected",
    "broken pipe",
    "peer closed connection",
    "network is unreachable",
    "name resolution",
    "temporary failure in name resolution",
];

fn any_pattern(msg: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| msg.contains(p))
}

fn extract_retry_after(msg: &str) -> Option<f64> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:try again in|retry after|please retry after)\s+([0-9]+(?:\.[0-9]+)?)\s*(m?s(?:ec)?|s|seconds?|minutes?|m)?",
        )
        .unwrap()
    });
    let cap = RE.captures(msg)?;
    let val: f64 = cap.get(1)?.as_str().parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let unit = cap.get(2).map(|m| m.as_str()).unwrap_or("s").trim();
    if unit.starts_with('m') && unit != "ms" && !unit.starts_with("ms") {
        return Some(val * 60.0);
    }
    if unit.starts_with("ms") {
        return Some(val / 1000.0);
    }
    Some(val)
}

fn zone_fixed_offset(name: &str) -> Option<FixedOffset> {
    let lower = name.trim().to_lowercase();
    let hours = match lower.as_str() {
        "utc" | "etc/utc" | "gmt" | "europe/london" => 0.0,
        "asia/tokyo" | "asia/seoul" => 9.0,
        "asia/shanghai" | "asia/singapore" | "asia/hong_kong" => 8.0,
        "europe/berlin" | "europe/paris" | "europe/rome" => 1.0,
        "america/new_york" => -5.0,
        "america/los_angeles" => -8.0,
        _ => return None,
    };
    // Use whole-hour offsets; the fixture clock tests use named fixed-offset
    // zones where DST is not in play.
    let seconds = (hours * 3600.0) as i32;
    FixedOffset::east_opt(seconds)
}

fn extract_reset_in_s(msg: &str, now: f64) -> Option<f64> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:try again at|resets?(?: at)?)\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?(?:\s*\(([a-z_+\-]+(?:/[a-z_+\-]+)+)\))?",
        )
        .unwrap()
    });
    let cap = RE.captures(msg)?;
    let mut hour: i32 = cap.get(1)?.as_str().parse().ok()?;
    let minute: i32 = cap
        .get(2)
        .map(|m| m.as_str().parse().ok())
        .unwrap_or(Some(0))?;
    let meridiem = cap
        .get(3)
        .map(|m| m.as_str().to_lowercase())
        .unwrap_or_default();
    if meridiem == "pm" && hour < 12 {
        hour += 12;
    } else if meridiem == "am" && hour == 12 {
        hour = 0;
    }
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let secs = now.floor() as i64;
    let nanos = ((now - secs as f64) * 1e9).clamp(0.0, 999_999_999.0) as u32;
    let current: DateTime<FixedOffset> = if let Some(name) = cap.get(4).map(|m| m.as_str()) {
        match zone_fixed_offset(name) {
            Some(offset) => offset.timestamp_opt(secs, nanos).single()?,
            None => Local.timestamp_opt(secs, nanos).single()?.fixed_offset(),
        }
    } else {
        Local.timestamp_opt(secs, nanos).single()?.fixed_offset()
    };
    let target = current
        .with_hour(hour as u32)?
        .with_minute(minute as u32)?
        .with_second(0)?
        .with_nanosecond(0)?;
    let mut delta = target.signed_duration_since(current).num_milliseconds() as f64 / 1000.0;
    if delta < -300.0 {
        delta += 86400.0;
    } else if delta <= 0.0 {
        delta = 60.0;
    }
    Some(delta)
}

fn with_quota_reset(
    reason: FailoverReason,
    hint: RecoveryHint,
    msg: &str,
    now: f64,
) -> RecoveryHint {
    if reason != FailoverReason::QuotaExhausted {
        return hint;
    }
    match extract_reset_in_s(msg, now) {
        Some(reset) => RecoveryHint {
            reset_in_s: Some(reset),
            ..hint
        },
        None => hint,
    }
}

fn classify_by_message(
    msg: &str,
    retry_after: Option<f64>,
) -> Option<(FailoverReason, RecoveryHint)> {
    if any_pattern(msg, QUOTA_PATTERNS) {
        return Some((
            FailoverReason::QuotaExhausted,
            hint_for(FailoverReason::QuotaExhausted, None),
        ));
    }
    if any_pattern(msg, OVERLOADED_PATTERNS) {
        return Some((
            FailoverReason::Overloaded,
            hint_for(FailoverReason::Overloaded, retry_after),
        ));
    }
    if any_pattern(msg, RATE_LIMIT_PATTERNS) {
        return Some((
            FailoverReason::RateLimit,
            hint_for(FailoverReason::RateLimit, retry_after),
        ));
    }
    if any_pattern(msg, BILLING_PATTERNS) {
        return Some((
            FailoverReason::Billing,
            hint_for(FailoverReason::Billing, None),
        ));
    }
    if any_pattern(msg, CONTEXT_OVERFLOW_PATTERNS) {
        return Some((
            FailoverReason::ContextOverflow,
            hint_for(FailoverReason::ContextOverflow, None),
        ));
    }
    if any_pattern(msg, MODEL_UNAVAILABLE_PATTERNS) {
        return Some((
            FailoverReason::ModelUnavailable,
            hint_for(FailoverReason::ModelUnavailable, None),
        ));
    }
    if any_pattern(msg, AUTH_PATTERNS) {
        return Some((FailoverReason::Auth, hint_for(FailoverReason::Auth, None)));
    }
    if any_pattern(msg, TIMEOUT_PATTERNS) {
        return Some((
            FailoverReason::Timeout,
            hint_for(FailoverReason::Timeout, None),
        ));
    }
    if any_pattern(msg, NETWORK_PATTERNS) {
        return Some((
            FailoverReason::Network,
            hint_for(FailoverReason::Network, None),
        ));
    }
    None
}

fn classify_400(msg: &str) -> (FailoverReason, RecoveryHint) {
    if any_pattern(msg, QUOTA_PATTERNS) {
        return (
            FailoverReason::QuotaExhausted,
            hint_for(FailoverReason::QuotaExhausted, None),
        );
    }
    if any_pattern(msg, REQUEST_VALIDATION_PATTERNS) {
        return (
            FailoverReason::InvalidRequest,
            hint_for(FailoverReason::InvalidRequest, None),
        );
    }
    if any_pattern(msg, CONTEXT_OVERFLOW_PATTERNS) {
        return (
            FailoverReason::ContextOverflow,
            hint_for(FailoverReason::ContextOverflow, None),
        );
    }
    if any_pattern(msg, OVERLOADED_PATTERNS) {
        return (
            FailoverReason::Overloaded,
            hint_for(FailoverReason::Overloaded, None),
        );
    }
    if any_pattern(msg, RATE_LIMIT_PATTERNS) {
        return (
            FailoverReason::RateLimit,
            hint_for(FailoverReason::RateLimit, None),
        );
    }
    if any_pattern(msg, BILLING_PATTERNS) {
        return (
            FailoverReason::Billing,
            hint_for(FailoverReason::Billing, None),
        );
    }
    (
        FailoverReason::InvalidRequest,
        hint_for(FailoverReason::InvalidRequest, None),
    )
}

fn classify_by_status(
    status: u16,
    msg: &str,
    retry_after: Option<f64>,
) -> Option<(FailoverReason, RecoveryHint)> {
    if any_pattern(msg, QUOTA_PATTERNS) {
        return Some((
            FailoverReason::QuotaExhausted,
            hint_for(FailoverReason::QuotaExhausted, None),
        ));
    }
    match status {
        401 | 403 => {
            if status == 403 && any_pattern(msg, BILLING_PATTERNS) {
                Some((
                    FailoverReason::Billing,
                    hint_for(FailoverReason::Billing, None),
                ))
            } else {
                Some((FailoverReason::Auth, hint_for(FailoverReason::Auth, None)))
            }
        }
        402 => {
            if any_pattern(msg, RATE_LIMIT_PATTERNS) {
                Some((
                    FailoverReason::RateLimit,
                    hint_for(FailoverReason::RateLimit, retry_after),
                ))
            } else {
                Some((
                    FailoverReason::Billing,
                    hint_for(FailoverReason::Billing, None),
                ))
            }
        }
        413 => Some((
            FailoverReason::PayloadTooLarge,
            hint_for(FailoverReason::PayloadTooLarge, None),
        )),
        429 => {
            if any_pattern(msg, OVERLOADED_PATTERNS) {
                Some((
                    FailoverReason::Overloaded,
                    hint_for(FailoverReason::Overloaded, retry_after),
                ))
            } else if any_pattern(msg, RATE_LIMIT_PATTERNS) {
                Some((
                    FailoverReason::RateLimit,
                    hint_for(FailoverReason::RateLimit, retry_after),
                ))
            } else if any_pattern(msg, BILLING_PATTERNS) {
                Some((
                    FailoverReason::Billing,
                    hint_for(FailoverReason::Billing, None),
                ))
            } else {
                Some((
                    FailoverReason::RateLimit,
                    hint_for(FailoverReason::RateLimit, retry_after),
                ))
            }
        }
        400 => Some(classify_400(msg)),
        500 | 502 => {
            if any_pattern(msg, REQUEST_VALIDATION_PATTERNS) {
                Some((
                    FailoverReason::InvalidRequest,
                    hint_for(FailoverReason::InvalidRequest, None),
                ))
            } else if any_pattern(msg, CONTEXT_OVERFLOW_PATTERNS) {
                Some((
                    FailoverReason::ContextOverflow,
                    hint_for(FailoverReason::ContextOverflow, None),
                ))
            } else {
                Some((
                    FailoverReason::ServerError,
                    hint_for(FailoverReason::ServerError, None),
                ))
            }
        }
        503 | 529 => {
            if any_pattern(msg, CONTEXT_OVERFLOW_PATTERNS) {
                Some((
                    FailoverReason::ContextOverflow,
                    hint_for(FailoverReason::ContextOverflow, None),
                ))
            } else {
                Some((
                    FailoverReason::Overloaded,
                    hint_for(FailoverReason::Overloaded, retry_after),
                ))
            }
        }
        401..=499 => Some((
            FailoverReason::InvalidRequest,
            hint_for(FailoverReason::InvalidRequest, None),
        )),
        501..=599 => Some((
            FailoverReason::ServerError,
            hint_for(FailoverReason::ServerError, None),
        )),
        _ => None,
    }
}

/// v1 `classify_llm_error_message` (`error_classifier.py`), with an explicit
/// clock for provider-stated quota reset parsing.
pub fn classify_llm_error_message_with_now(
    message: &str,
    now: f64,
) -> (FailoverReason, RecoveryHint) {
    static STATUS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^\s*API Error:\s*([45]\d\d)\b").unwrap());
    let msg = message.to_lowercase();
    if let Some(cap) = STATUS_RE.captures(message) {
        let status: u16 = cap
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        if any_pattern(&msg, CONTENT_POLICY_PATTERNS) {
            return (
                FailoverReason::ContentPolicy,
                hint_for(FailoverReason::ContentPolicy, None),
            );
        }
        let retry_after = extract_retry_after(&msg);
        if any_pattern(&msg, QUOTA_PATTERNS) {
            let hint = hint_for(FailoverReason::QuotaExhausted, None);
            return (
                FailoverReason::QuotaExhausted,
                with_quota_reset(FailoverReason::QuotaExhausted, hint, &msg, now),
            );
        }
        if let Some((reason, hint)) = classify_by_status(status, &msg, retry_after) {
            return (reason, with_quota_reset(reason, hint, &msg, now));
        }
        if let Some((reason, hint)) = classify_by_message(&msg, retry_after) {
            return (reason, with_quota_reset(reason, hint, &msg, now));
        }
        return (
            FailoverReason::Unknown,
            hint_for(FailoverReason::Unknown, None),
        );
    }
    if any_pattern(&msg, CONTENT_POLICY_PATTERNS) {
        return (
            FailoverReason::ContentPolicy,
            hint_for(FailoverReason::ContentPolicy, None),
        );
    }
    let retry_after = extract_retry_after(&msg);
    if let Some((reason, hint)) = classify_by_message(&msg, retry_after) {
        return (reason, with_quota_reset(reason, hint, &msg, now));
    }
    (
        FailoverReason::Unknown,
        hint_for(FailoverReason::Unknown, None),
    )
}

/// v1 `classify_llm_error_message` using the system clock.
pub fn classify_llm_error_message(message: &str) -> (FailoverReason, RecoveryHint) {
    classify_llm_error_message_with_now(
        message,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    )
}

/// v1 `detect_cli_error_envelope`.
pub fn detect_cli_error_envelope(text: &str) -> Option<String> {
    static FIRST_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^API Error:\s*(?:ConnectionRefused\b|ECONNREFUSED\b|Connection error\b|Unable to connect\b|[45]\d\d\b)",
        )
        .unwrap()
    });
    static LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^You've reached your [^\n]{1,64} limit\. Switch to another model\.$").unwrap()
    });
    let body = text.trim();
    if FIRST_RE.is_match(body) {
        return Some(body.to_string());
    }
    if body.starts_with("Failed to authenticate.") && body.contains("API Error:") {
        return Some(body.to_string());
    }
    if LIMIT_RE.is_match(body) {
        return Some(body.to_string());
    }
    None
}

// ── Fallback activity ───────────────────────────────────────────────────────

pub fn preflight_fallback_config(
    ctx: &FallbackContext,
    anima_dir: &Path,
    base_config: &ModelConfig,
    channel: &str,
) -> ModelConfig {
    if base_config.fallback_models.is_empty() {
        return base_config.clone();
    }
    match resolve_effective_selected(base_config, ctx, &HashSet::new()) {
        Some(effective) => {
            let activity = ActivityLogger::with_clock_arc(anima_dir, ctx.activity_clock.clone());
            if !ctx.activity_context.is_empty() {
                activity.set_bound_context(&ctx.activity_context);
            }
            let _ = log_model_fallback(
                ctx,
                &activity,
                base_config,
                &effective,
                channel,
                "preflight",
            );
            effective
        }
        None => base_config.clone(),
    }
}

/// v1 `report_capacity_block`.
pub fn report_capacity_block(
    ctx: &FallbackContext,
    active_config: &ModelConfig,
    reason: FailoverReason,
    hint: &RecoveryHint,
) {
    if !reason.is_capacity() {
        return;
    }
    let key = guard_key_for_model_config(active_config, &ctx.config);
    if ctx.guard.blocked_remaining(&key) > 0.0 {
        return;
    }
    let cfg = ctx.guard.config();
    let long_lived = matches!(
        reason,
        FailoverReason::QuotaExhausted
            | FailoverReason::Auth
            | FailoverReason::Billing
            | FailoverReason::ModelUnavailable
    );
    let seconds = if long_lived {
        cfg.quota_block_seconds as f64
    } else {
        hint.backoff_s
            .filter(|v| *v != 0.0)
            .unwrap_or(cfg.default_block_seconds as f64)
    };
    ctx.guard
        .report_block(&key, seconds, reason.value(), hint.reset_in_s);
}

/// v1 `runtime_fallback_config` (`fallback_activity.py`), including capacity
/// block recording and `runtime_retry` activity logging.
#[expect(clippy::too_many_arguments)]
pub fn runtime_fallback_config(
    ctx: &FallbackContext,
    anima_dir: &Path,
    primary: &ModelConfig,
    active: &ModelConfig,
    error_text: &str,
    reason: &str,
    channel: &str,
    partial_execution: bool,
) -> Option<ModelConfig> {
    if partial_execution || primary.fallback_models.is_empty() {
        return None;
    }
    let message = format!("{} {}", reason.replace('_', " "), error_text)
        .trim()
        .to_string();
    let (classified, hint) = classify_llm_error_message_with_now(&message, ctx.clock.now());
    if !hint.fallback_ok {
        return None;
    }
    report_capacity_block(ctx, active, classified, &hint);
    let retry = resolve_effective_model_config(primary, ctx, &HashSet::new());
    if same_effective_model(&retry, active) {
        return None;
    }
    let activity = ActivityLogger::with_clock_arc(anima_dir, ctx.activity_clock.clone());
    if !ctx.activity_context.is_empty() {
        activity.set_bound_context(&ctx.activity_context);
    }
    let _ = log_model_fallback(ctx, &activity, primary, &retry, channel, "runtime_retry");
    Some(retry)
}

/// Pure post-failure decision used by CY4's `run_with_model_fallback` loop:
/// classify outside, then this function applies the v1 guards
/// (`partial_execution`, `fallback_ok`), records the capacity block, re-resolves
/// effective config, and rejects unchanged/already-seen candidates.
///
/// It intentionally does not log the activity entry; CY4 logs via
/// [`log_model_fallback`] after accepting `Some(retry)`, matching v1's
/// `runtime_retry` phase.
pub fn decide_runtime_retry(
    ctx: &FallbackContext,
    primary: &ModelConfig,
    active: &ModelConfig,
    classified: FailoverReason,
    hint: &RecoveryHint,
    partial_execution: bool,
    seen: &HashSet<EffectiveModelKey>,
) -> Option<ModelConfig> {
    if partial_execution || !hint.fallback_ok {
        return None;
    }
    report_capacity_block(ctx, active, classified, hint);
    let retry = resolve_effective_model_config(primary, ctx, &HashSet::new());
    if same_effective_model(&retry, active) {
        return None;
    }
    if seen.contains(&effective_model_key(&retry)) {
        return None;
    }
    Some(retry)
}

/// Result shape inspected by [`run_with_model_fallback`] (v1 `result.model_dump()`).
pub trait FallbackRunResult: Sized + PartialExecutionResult {
    /// JSON object view of the result (None for non-object results, which stop fallback).
    fn fallback_data(&self) -> Option<Map<String, Value>>;
    /// Return the result marked as an error with `reason`.
    fn with_fallback_error(self, reason: &str) -> Self;
}

impl FallbackRunResult for Value {
    fn fallback_data(&self) -> Option<Map<String, Value>> {
        self.as_object().cloned()
    }
    fn with_fallback_error(self, reason: &str) -> Self {
        let mut map = match self {
            Value::Object(map) => map,
            other => {
                return other;
            }
        };
        let mut failure_fields = Map::new();
        failure_fields.insert("action".into(), json!("error"));
        failure_fields.insert("reason".into(), json!(reason));
        failure_fields.insert("stop_kind".into(), json!("stream_error"));
        for (k, v) in failure_fields {
            map.insert(k, v);
        }
        Value::Object(map)
    }
}

impl FallbackRunResult for Map<String, Value> {
    fn fallback_data(&self) -> Option<Map<String, Value>> {
        Some(self.clone())
    }
    fn with_fallback_error(mut self, reason: &str) -> Self {
        self.insert("action".into(), json!("error"));
        self.insert("reason".into(), json!(reason));
        self.insert("stop_kind".into(), json!("stream_error"));
        self
    }
}

impl FallbackRunResult for crate::rt::engine::RunOutcome {
    fn fallback_data(&self) -> Option<Map<String, Value>> {
        let mut map = Map::new();
        map.insert("summary".into(), json!(self.text));
        map.insert(
            "action".into(),
            json!(if self.failure.is_some() {
                "error"
            } else {
                "responded"
            }),
        );
        let reason = match &self.failure {
            Some(crate::rt::engine::Failure::RateLimited { .. }) => "rate_limit".to_string(),
            Some(crate::rt::engine::Failure::Busy) => "overloaded".to_string(),
            Some(crate::rt::engine::Failure::Unavailable) => "model_unavailable".to_string(),
            Some(crate::rt::engine::Failure::Timeout) => "timeout".to_string(),
            Some(crate::rt::engine::Failure::Other(message)) => message.clone(),
            None => String::new(),
        };
        map.insert("reason".into(), json!(reason));
        map.insert("stop_kind".into(), json!(self.stop_kind));
        map.insert(
            "tool_call_records".into(),
            json!(if self.tool_calls > 0 {
                vec![json!({"tool_call": self.tool_calls})]
            } else {
                vec![]
            }),
        );
        Some(map)
    }
    fn with_fallback_error(mut self, reason: &str) -> Self {
        self.failure = Some(crate::rt::engine::Failure::Other(reason.to_string()));
        self.stop_kind = Some("stream_error".to_string());
        self
    }
}

impl PartialExecutionResult for crate::rt::runtime::cycle::CycleResult {
    fn is_partial_execution(&self) -> bool {
        !self.fallback_safe || !self.tool_call_records.is_empty()
    }
}

impl FallbackRunResult for crate::rt::runtime::cycle::CycleResult {
    fn fallback_data(&self) -> Option<Map<String, Value>> {
        let mut map = Map::new();
        map.insert("summary".into(), json!(self.summary));
        map.insert("action".into(), json!(self.action));
        map.insert("reason".into(), json!(self.reason));
        map.insert("stop_kind".into(), json!(self.stop_kind));
        map.insert("tool_call_records".into(), json!(self.tool_call_records));
        Some(map)
    }
    fn with_fallback_error(mut self, reason: &str) -> Self {
        self.action = "error".to_string();
        self.stop_kind = "stream_error".to_string();
        self.reason = reason.to_string();
        self.error_category = Some(reason.to_string());
        self
    }
}

/// v1 `run_with_model_fallback` (`fallback_activity.py:211-296`).
pub async fn run_with_model_fallback<T, F, Fut>(
    ctx: &FallbackContext,
    primary_config: &ModelConfig,
    active_config: &ModelConfig,
    channel: &str,
    activity: &ActivityLogger,
    run: F,
) -> Result<T>
where
    T: FallbackRunResult,
    F: Fn(ModelConfig) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut current_config = active_config.clone();
    let mut seen: HashSet<EffectiveModelKey> = HashSet::new();
    let mut last_result: Option<T> = None;
    let mut last_failure: Option<anyhow::Error> = None;

    loop {
        let key = effective_model_key(&current_config);
        if seen.contains(&key) {
            if let Some(err) = last_failure {
                return Err(err);
            }
            return Ok(last_result.expect("at least one result before repeat"));
        }
        seen.insert(key);

        last_failure = None;
        let (reason, hint) = match run(current_config.clone()).await {
            Ok(result) => {
                let data = match result.fallback_data() {
                    Some(data) => data,
                    None => return Ok(result),
                };
                if data.get("stop_kind").and_then(Value::as_str) == Some("interrupted") {
                    return Ok(result);
                }
                let error_text = data
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let explicit_error = data.get("action").and_then(Value::as_str) == Some("error")
                    || data
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_some_and(|r| !r.is_empty());
                let envelope = detect_cli_error_envelope(&error_text);
                if !explicit_error && envelope.is_none() {
                    return Ok(result);
                }
                let reason_text = data.get("reason").and_then(Value::as_str).unwrap_or("");
                let message = format!("{reason_text} {error_text}").trim().to_string();
                let (classified, hint) =
                    classify_llm_error_message_with_now(&message, ctx.clock.now());
                let result = if data
                    .get("action")
                    .and_then(Value::as_str)
                    .is_some_and(|a| a != "error")
                {
                    result.with_fallback_error(classified.value())
                } else {
                    result
                };
                let partial = data
                    .get("tool_call_records")
                    .map(|v| match v {
                        Value::Array(a) => !a.is_empty(),
                        Value::Object(o) => !o.is_empty(),
                        Value::Null => false,
                        _ => true,
                    })
                    .unwrap_or(false)
                    || data.get("fallback_safe") == Some(&Value::Bool(false));
                last_result = Some(result);
                if partial || !hint.fallback_ok {
                    // Re-read the stored result below, preserving the v1 early return.
                    return Ok(last_result.expect("result set"));
                }
                (classified, hint)
            }
            Err(exc) => {
                let message = exc.to_string();
                let (classified, hint) =
                    classify_llm_error_message_with_now(&message, ctx.clock.now());
                if !hint.fallback_ok {
                    return Err(exc);
                }
                last_failure = Some(exc);
                (classified, hint)
            }
        };

        let retry_config = match decide_runtime_retry(
            ctx,
            primary_config,
            &current_config,
            reason,
            &hint,
            false,
            &seen,
        ) {
            Some(config) => config,
            None => {
                if let Some(err) = last_failure {
                    return Err(err);
                }
                return Ok(last_result.expect("at least one result"));
            }
        };
        let _ = log_model_fallback(
            ctx,
            activity,
            primary_config,
            &retry_config,
            channel,
            "runtime_retry",
        );
        current_config = retry_config;
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::runtime::rate_guard::FixedClock;
    use chrono::TimeZone;
    use std::sync::MutexGuard;

    struct TempDataEnv {
        _guard: MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
        old: Option<String>,
    }

    impl TempDataEnv {
        fn new() -> Self {
            let _guard = crate::rt::TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let old = std::env::var("ANIMAWORKS_DATA_DIR").ok();
            unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", dir.path()) };
            Self {
                _guard,
                _dir: dir,
                old,
            }
        }
    }

    impl Drop for TempDataEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.old {
                    Some(v) => std::env::set_var("ANIMAWORKS_DATA_DIR", v),
                    None => std::env::remove_var("ANIMAWORKS_DATA_DIR"),
                }
            }
        }
    }

    fn test_context(config: Config) -> FallbackContext {
        let clock: Arc<dyn Clock> = Arc::new(FixedClock(1_800_000_000.0));
        let guard = RateGuard::with_clock(Some(config.llm_rate_guard.clone()), None, clock.clone());
        let probe_clock: Arc<dyn Clock> = Arc::new(FixedClock(1_800_000_000.0));
        let probe = BusyProbe::new(Arc::new(|_url| Err("no network".to_string())), probe_clock);
        FallbackContext::new(
            config,
            guard,
            probe,
            Arc::new(|m| matches!(m, "a" | "s" | "c")),
            clock,
            Arc::new(|| {
                chrono::FixedOffset::east_opt(0)
                    .unwrap()
                    .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                    .unwrap()
            }),
        )
    }

    fn base_config() -> Config {
        let mut cfg = Config::default();
        cfg.credentials.insert(
            "anthropic".into(),
            CredentialConfig {
                r#type: "api_key".into(),
                api_key: "anthropic-key".into(),
                keys: Default::default(),
                base_url: None,
            },
        );
        cfg.credentials.insert(
            "openai".into(),
            CredentialConfig {
                r#type: "api_key".into(),
                api_key: "openai-key".into(),
                keys: Default::default(),
                base_url: None,
            },
        );
        cfg.anima_defaults.background_credential = Some("deepseek".into());
        cfg.credentials.insert(
            "deepseek".into(),
            CredentialConfig {
                r#type: "api_key".into(),
                api_key: "ds-key".into(),
                keys: Default::default(),
                base_url: Some("http://gateway.local".into()),
            },
        );
        cfg
    }

    #[test]
    fn provider_and_engine_guard_keys_match_v1() {
        assert_eq!(provider_family_of("claude-sonnet-5-5"), "anthropic");
        assert_eq!(
            provider_family_of("openai/deepseek-v4.1-flash-1017"),
            "openai"
        );
        assert_eq!(provider_family_of("codex/gpt-6.1-sol"), "openai");
        assert_eq!(provider_family_of("grok/grok-4.7"), "grok");
        assert_eq!(provider_family_of("agy/gemini-4-neon"), "google");
        assert_eq!(
            engine_guard_key("s", "claude-sonnet-5-5", Some("max")),
            "anthropic:max"
        );
        assert_eq!(
            engine_guard_key("S", "claude-sonnet-5-5", Some("api")),
            "anthropic:api"
        );
        assert_eq!(
            engine_guard_key("C", "codex/gpt-6.1-sol", None),
            "openai:codex"
        );
        assert_eq!(
            engine_guard_key("A", "openai/deepseek-v4.1-flash-1017", None),
            "openai:api"
        );
    }

    #[test]
    fn override_builder_clears_cli_auth_fields_and_resolves_credentials() {
        let _env = TempDataEnv::new();
        let mut cfg = base_config();
        let base = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            credential: Some("anthropic".into()),
            credential_type: Some("api_key".into()),
            api_key: Some("old".into()),
            api_key_env: "OLD_API_KEY".into(),
            mode_s_auth: Some("max".into()),
            ..Default::default()
        };
        let cli = build_model_override_config(&base, "x", "grok/grok-4.7", &cfg, None).unwrap();
        assert_eq!(cli.model, "grok/grok-4.7");
        assert_eq!(cli.execution_mode.as_deref(), Some("X"));
        assert!(cli.credential.is_none());
        assert_eq!(cli.api_key_env, "");
        assert!(cli.extra_keys.is_empty());

        let ds =
            build_model_override_config(&base, "a", "openai/deepseek-v4.1-flash-1017", &cfg, None)
                .unwrap();
        assert_eq!(ds.credential.as_deref(), Some("deepseek"));
        assert_eq!(ds.api_base_url.as_deref(), Some("http://gateway.local"));
        assert_eq!(ds.api_key.as_deref(), Some("ds-key"));
        assert_eq!(ds.api_key_env, "DEEPSEEK_API_KEY");

        let s = build_model_override_config(&base, "s", "claude-sonnet-5-5", &cfg, None).unwrap();
        assert_eq!(s.credential.as_deref(), Some("anthropic"));
        assert_eq!(s.mode_s_auth.as_deref(), Some("api"));

        cfg.credentials.get_mut("anthropic").unwrap().r#type = "claude_code_login".into();
        let s2 = build_model_override_config(&base, "s", "claude-sonnet-5-5", &cfg, None).unwrap();
        assert_eq!(s2.mode_s_auth.as_deref(), Some("max"));
    }

    #[test]
    fn selection_uses_background_lane_and_explicit_override_rules() {
        let _env = TempDataEnv::new();
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        ctx.config.heartbeat.default_model = Some("a:openai/deepseek-v4.1-flash-1017".into());
        let base = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            background_model: Some("a:openai/deepseek-v4.1-flash-1017".into()),
            background_thinking_effort: Some("high".into()),
            thinking_effort: Some("low".into()),
            ..Default::default()
        };
        let sel = resolve_model_selection(&ctx, &base, "background", None, true).unwrap();
        assert_eq!(sel.primary.model, "openai/deepseek-v4.1-flash-1017");
        assert_eq!(sel.primary.execution_mode.as_deref(), Some("A"));
        assert_eq!(sel.primary.credential.as_deref(), Some("deepseek"));
        assert_eq!(
            sel.primary.background_credential.as_deref(),
            Some("deepseek")
        );
        assert_eq!(sel.primary.thinking_effort.as_deref(), Some("high"));
        assert_eq!(sel.reason, "background_model");

        let err = resolve_model_selection(&ctx, &base, "chat", Some(":"), true).unwrap_err();
        assert_eq!(err.to_string(), "Invalid model override: ':'");
        let explicit = resolve_model_selection(
            &ctx,
            &base,
            "chat",
            Some("a:openai/deepseek-v4.1-flash-1017"),
            true,
        )
        .unwrap();
        assert_eq!(explicit.reason, "explicit_override");
        assert_eq!(explicit.credential.as_deref(), Some("deepseek"));

        let voice = resolve_model_selection(&ctx, &base, "voice", None, false).unwrap();
        assert_eq!(voice.primary.thinking_effort.as_deref(), Some("low"));
    }

    #[test]
    fn fallback_skips_unavailable_and_blocked_and_returns_earliest_or_busy() {
        let _env = TempDataEnv::new();
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        let guard_path = tempfile::tempdir().unwrap();
        let clock: Arc<dyn Clock> = Arc::new(FixedClock(1_000.0));
        let guard = RateGuard::with_clock(
            Some(ctx.config.llm_rate_guard.clone()),
            Some(guard_path.path().join("guard.json")),
            clock.clone(),
        );
        ctx.guard = guard;
        let base = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec![
                "x:grok/grok-4.7".into(),
                "c:codex/gpt-6.1-sol".into(),
                "a:openai/deepseek-v4.1-flash-1017".into(),
                "s:claude-sonnet-5-5".into(),
            ],
            ..Default::default()
        };
        ctx.guard
            .report_block("openai:codex", 100.0, "rate_limit", None);
        let sel = resolve_model_selection(&ctx, &base, "chat", None, true).unwrap();
        assert_eq!(sel.effective.model, "openai/deepseek-v4.1-flash-1017");
        assert_eq!(sel.mode, "A");
        assert_eq!(sel.reason, "rate_guard_fallback");
        let meta = fallback_event_meta(&ctx, &sel.primary, &sel.effective).unwrap();
        assert_eq!(meta["primary"], "codex/gpt-6.1-sol");
        assert_eq!(meta["fallback"], "a:openai/deepseek-v4.1-flash-1017");
        assert!(
            meta["reason"]
                .as_str()
                .unwrap()
                .starts_with("rate_guard_blocked:")
        );
    }

    #[test]
    fn runtime_fallback_logs_exact_activity_entry_and_blocks_capacity() {
        let _env = TempDataEnv::new();
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        let tmp = tempfile::tempdir().unwrap();
        ctx.guard = RateGuard::with_clock(
            Some(ctx.config.llm_rate_guard.clone()),
            Some(tmp.path().join("shared/llm_rate_guard.json")),
            Arc::new(FixedClock(1_800_000_000.0)),
        );
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        // No pre-existing block: runtime_fallback_config itself records the
        // capacity block before re-resolving effective config.
        let active = primary.clone();
        let retry = runtime_fallback_config(
            &ctx,
            &anima_dir,
            &primary,
            &active,
            "API Error: 429 rate limit exceeded",
            "",
            "chat",
            false,
        )
        .unwrap();
        assert_eq!(retry.model, "openai/deepseek-v4.1-flash-1017");
        let day_file = anima_dir.join("activity_log/2026-01-01.jsonl");
        let raw = std::fs::read_to_string(day_file).unwrap();
        let entry: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(entry["type"], "model_fallback");
        assert_eq!(
            entry["summary"],
            "Model fallback: codex/gpt-6.1-sol -> a:openai/deepseek-v4.1-flash-1017"
        );
        assert_eq!(entry["meta"]["phase"], "runtime_retry");
        assert_eq!(entry["meta"]["primary"], "codex/gpt-6.1-sol");
        assert_eq!(
            entry["meta"]["fallback"],
            "a:openai/deepseek-v4.1-flash-1017"
        );
        assert_eq!(entry["meta"]["reason"], "rate_guard_blocked:rate_limit");
        assert!(ctx.guard.blocked_remaining("openai:codex") > 0.0);
        assert_eq!(
            ctx.guard.block_reason("openai:codex").as_deref(),
            Some("rate_limit")
        );
    }

    #[test]
    fn classifier_and_partial_execution_match_v1_contracts() {
        let (r, h) = classify_llm_error_message_with_now("API Error: 429 too many requests", 0.0);
        assert_eq!(r, FailoverReason::RateLimit);
        assert!(h.fallback_ok);
        let (r, h) =
            classify_llm_error_message_with_now("API Error: 400 content_filter triggered", 0.0);
        assert_eq!(r, FailoverReason::ContentPolicy);
        assert!(!h.fallback_ok);
        let (r, h) =
            classify_llm_error_message_with_now("API Error: 429 overloaded, try again in 2m", 0.0);
        assert_eq!(r, FailoverReason::Overloaded);
        assert_eq!(h.backoff_s, Some(120.0));
        let (r, _) = classify_llm_error_message_with_now("quota exceeded", 0.0);
        assert_eq!(r, FailoverReason::QuotaExhausted);
        let (r, _) = classify_llm_error_message_with_now("invalid model selection", 0.0);
        assert_eq!(r, FailoverReason::ModelUnavailable);
        assert!(detect_cli_error_envelope("API Error: 500 server").is_some());
        assert!(detect_cli_error_envelope("random prose").is_none());
        let value = json!({"tool_call_records": [{"name": "x"}], "fallback_safe": true});
        assert!(has_partial_execution(&value));
        let value = json!({"tool_call_records": [], "fallback_safe": false});
        assert!(has_partial_execution(&value));
        let value = json!({"tool_call_records": [], "fallback_safe": true});
        assert!(!has_partial_execution(&value));
    }

    #[test]
    fn unavailable_model_reports_block_and_returns_next_candidate() {
        let _env = TempDataEnv::new();
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        let tmp = tempfile::tempdir().unwrap();
        ctx.guard = RateGuard::with_clock(
            Some(ctx.config.llm_rate_guard.clone()),
            Some(tmp.path().join("guard.json")),
            Arc::new(FixedClock(1_000.0)),
        );
        let base = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_model: Some("a:openai/deepseek-v4.1-flash-1017".into()),
            ..Default::default()
        };
        let unavailable: HashSet<String> = ["C".to_string()].into_iter().collect();
        let effective = resolve_unavailable_model_config(&ctx, &base, &unavailable).unwrap();
        assert_eq!(effective.model, "openai/deepseek-v4.1-flash-1017");
        assert!(ctx.guard.blocked_remaining("openai:codex") > 0.0);
        assert_eq!(
            ctx.guard.block_reason("openai:codex").as_deref(),
            Some("executor_unavailable")
        );
    }

    #[test]
    fn cli_present_checks_respect_env_and_path() {
        // A map stands in for the process environment: setting the real PATH here made other
        // tests that spawn `git` fail intermittently while this test ran.
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("codex"), "#!/bin/sh\n").unwrap();
        let mut vars = std::collections::HashMap::from([
            ("PATH".to_string(), bin.to_string_lossy().to_string()),
            (
                "HOME".to_string(),
                tmp.path().join("home").to_string_lossy().to_string(),
            ),
            (
                "ANIMAWORKS_CLAUDE_CLI".to_string(),
                tmp.path()
                    .join("missing-claude")
                    .to_string_lossy()
                    .to_string(),
            ),
        ]);
        let found = |vars: &std::collections::HashMap<String, String>, mode: Mode| {
            let env = |name: &str| vars.get(name).filter(|v| !v.is_empty()).cloned();
            cli_path_for_mode_in(mode, &env)
        };
        assert_eq!(found(&vars, Mode::C), Some(bin.join("codex")));
        assert_eq!(
            found(&vars, Mode::S),
            None,
            "a configured path that is missing wins"
        );
        assert_eq!(found(&vars, Mode::X), None);
        assert!(engine_available(Mode::A));
        std::fs::write(bin.join("grok"), "#!/bin/sh\n").unwrap();
        assert_eq!(found(&vars, Mode::X), Some(bin.join("grok")));
        std::fs::write(bin.join("claude"), "#!/bin/sh\n").unwrap();
        vars.insert("ANIMAWORKS_CLAUDE_CLI".to_string(), "~/claude".to_string());
        std::fs::create_dir_all(tmp.path().join("home")).unwrap();
        std::fs::write(tmp.path().join("home/claude"), "#!/bin/sh\n").unwrap();
        assert_eq!(
            found(&vars, Mode::S),
            Some(tmp.path().join("home/claude")),
            "~ expands"
        );
        vars.insert(
            "ANIMAWORKS_CODEX_PATH".to_string(),
            tmp.path().join("nope").to_string_lossy().to_string(),
        );
        assert_eq!(
            found(&vars, Mode::C),
            None,
            "a configured Codex path that is missing wins"
        );
    }

    fn run_fallback_test_ctx(tmp: &tempfile::TempDir) -> FallbackContext {
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        ctx.guard = RateGuard::with_clock(
            Some(ctx.config.llm_rate_guard.clone()),
            Some(tmp.path().join("guard.json")),
            Arc::new(FixedClock(1_800_000_000.0)),
        );
        ctx
    }

    fn run_fallback_activity(ctx: &FallbackContext, anima_dir: &Path) -> ActivityLogger {
        ActivityLogger::with_clock_arc(anima_dir, ctx.activity_clock.clone())
    }

    #[tokio::test]
    async fn model_fallback_primary_success_runs_once() {
        let _env = TempDataEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = run_fallback_test_ctx(&tmp);
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let activity = run_fallback_activity(&ctx, &anima_dir);
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result =
            run_with_model_fallback(&ctx, &primary, &primary, "chat", &activity, |config| {
                let calls = &calls;
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(config.model, "codex/gpt-6.1-sol");
                    Ok(json!({"action": "responded", "summary": "ok"}))
                }
            })
            .await
            .unwrap();
        assert_eq!(result["summary"], "ok");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!anima_dir.join("activity_log/2026-01-01.jsonl").exists());
    }

    #[tokio::test]
    async fn model_fallback_rate_limit_runs_next_and_logs_activity() {
        let _env = TempDataEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = run_fallback_test_ctx(&tmp);
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let activity = run_fallback_activity(&ctx, &anima_dir);
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let result =
            run_with_model_fallback(&ctx, &primary, &primary, "chat", &activity, |config| {
                let seen = &seen;
                async move {
                    seen.lock().unwrap().push(config.model.clone());
                    if config.model == "codex/gpt-6.1-sol" {
                        Ok(json!({
                            "action": "error",
                            "reason": "rate_limit",
                            "summary": "API Error: 429 rate limit exceeded",
                        }))
                    } else {
                        Ok(json!({"action": "responded", "summary": "fallback ok"}))
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(result["summary"], "fallback ok");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "codex/gpt-6.1-sol".to_string(),
                "openai/deepseek-v4.1-flash-1017".to_string()
            ]
        );
        assert!(ctx.guard.blocked_remaining("openai:codex") > 0.0);
        assert_eq!(
            ctx.guard.block_reason("openai:codex").as_deref(),
            Some("rate_limit")
        );
        let raw = std::fs::read_to_string(anima_dir.join("activity_log/2026-01-01.jsonl")).unwrap();
        let entry: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(entry["type"], "model_fallback");
        assert_eq!(entry["meta"]["phase"], "runtime_retry");
        assert_eq!(entry["meta"]["primary"], "codex/gpt-6.1-sol");
        assert_eq!(
            entry["meta"]["fallback"],
            "a:openai/deepseek-v4.1-flash-1017"
        );
    }

    #[tokio::test]
    async fn model_fallback_repeated_config_stops() {
        let _env = TempDataEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = run_fallback_test_ctx(&tmp);
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let activity = run_fallback_activity(&ctx, &anima_dir);
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result =
            run_with_model_fallback(&ctx, &primary, &primary, "chat", &activity, |_config| {
                let calls = &calls;
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({
                        "action": "error",
                        "reason": "rate_limit",
                        "summary": "API Error: 429 rate limit exceeded",
                    }))
                }
            })
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(result["action"], "error");
        assert_eq!(result["reason"], "rate_limit");
    }

    #[tokio::test]
    async fn model_fallback_interrupted_result_is_not_retried() {
        let _env = TempDataEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = run_fallback_test_ctx(&tmp);
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let activity = run_fallback_activity(&ctx, &anima_dir);
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result =
            run_with_model_fallback(&ctx, &primary, &primary, "chat", &activity, |_config| {
                let calls = &calls;
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({
                        "action": "error",
                        "reason": "rate_limit",
                        "stop_kind": "interrupted",
                        "summary": "API Error: 429 rate limit exceeded",
                    }))
                }
            })
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(result["stop_kind"], "interrupted");
        assert_eq!(result["action"], "error");
        assert_eq!(ctx.guard.blocked_remaining("openai:codex"), 0.0);
        assert!(!anima_dir.join("activity_log/2026-01-01.jsonl").exists());
    }

    #[tokio::test]
    async fn model_fallback_partial_execution_is_not_retried() {
        let _env = TempDataEnv::new();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = run_fallback_test_ctx(&tmp);
        let anima_dir = tmp.path().join("animas/test");
        std::fs::create_dir_all(&anima_dir).unwrap();
        let activity = run_fallback_activity(&ctx, &anima_dir);
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let result =
            run_with_model_fallback(&ctx, &primary, &primary, "chat", &activity, |_config| {
                let calls = &calls;
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({
                        "action": "error",
                        "reason": "rate_limit",
                        "summary": "API Error: 429 rate limit exceeded",
                        "tool_call_records": [{"name": "read_file"}],
                    }))
                }
            })
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(result["action"], "error");
        assert_eq!(ctx.guard.blocked_remaining("openai:codex"), 0.0);
        assert!(!anima_dir.join("activity_log/2026-01-01.jsonl").exists());
    }

    #[test]
    fn decide_runtime_retry_rejects_seen_and_partial() {
        let _env = TempDataEnv::new();
        let cfg = base_config();
        let mut ctx = test_context(cfg);
        let tmp = tempfile::tempdir().unwrap();
        ctx.guard = RateGuard::with_clock(
            Some(ctx.config.llm_rate_guard.clone()),
            Some(tmp.path().join("guard.json")),
            Arc::new(FixedClock(1_000.0)),
        );
        let primary = ModelConfig {
            model: "codex/gpt-6.1-sol".into(),
            execution_mode: Some("C".into()),
            resolved_mode: Some("C".into()),
            fallback_models: vec!["a:openai/deepseek-v4.1-flash-1017".into()],
            ..Default::default()
        };
        ctx.guard
            .report_block("openai:codex", 100.0, "rate_limit", None);
        let hint = hint_for(FailoverReason::RateLimit, None);
        assert!(
            decide_runtime_retry(
                &ctx,
                &primary,
                &primary,
                FailoverReason::RateLimit,
                &hint,
                true,
                &HashSet::new(),
            )
            .is_none()
        );
        let retry = decide_runtime_retry(
            &ctx,
            &primary,
            &primary,
            FailoverReason::RateLimit,
            &hint,
            false,
            &HashSet::new(),
        )
        .unwrap();
        let mut seen = HashSet::new();
        seen.insert(effective_model_key(&retry));
        assert!(
            decide_runtime_retry(
                &ctx,
                &primary,
                &primary,
                FailoverReason::RateLimit,
                &hint,
                false,
                &seen,
            )
            .is_none()
        );
    }
}
