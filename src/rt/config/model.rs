use super::schema_a::*;
use super::*;
use crate::rt::paths;
use anyhow::{Result, anyhow};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelConfig {
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub fallback_model: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<String>,
    #[serde(default = "model_max_tokens_default")]
    pub max_tokens: i64,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub credential_type: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "model_api_key_env_default")]
    pub api_key_env: String,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default = "context_threshold_default")]
    pub context_threshold: f64,
    #[serde(default = "context_ceiling_default")]
    pub context_absolute_ceiling: f64,
    #[serde(default)]
    pub task_compaction_tokens: i64,
    #[serde(default = "task_compaction_max_default")]
    pub task_compaction_max: i64,
    #[serde(default = "max_session_age_default")]
    pub max_session_age_hours: f64,
    #[serde(default = "history_threshold_default")]
    pub conversation_history_threshold: f64,
    #[serde(default)]
    pub execution_mode: Option<String>,
    #[serde(default)]
    pub supervisor: Option<String>,
    #[serde(default)]
    pub speciality: Option<String>,
    #[serde(default)]
    pub resolved_mode: Option<String>,
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub thinking_effort: Option<String>,
    /// `thinking_effort` was picked in the chat for this message; never stored.
    #[serde(skip)]
    pub effort_override: bool,
    /// Effort per model name or pattern; wins over models.json and `thinking_effort`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub model_thinking_efforts: IndexMap<String, String>,
    #[serde(default)]
    pub background_model: Option<String>,
    #[serde(default)]
    pub background_credential: Option<String>,
    #[serde(default)]
    pub background_thinking_effort: Option<String>,
    #[serde(default)]
    pub voice_thinking_effort: Option<String>,
    #[serde(default = "default_true")]
    pub heartbeat_enabled: bool,
    #[serde(default)]
    pub token_budget_monthly: Option<i64>,
    #[serde(default)]
    pub extra_keys: IndexMap<String, String>,
    #[serde(default)]
    pub mode_s_auth: Option<String>,
    #[serde(default)]
    pub frequency_penalty: Option<f64>,
    #[serde(default)]
    pub presence_penalty: Option<f64>,
    #[serde(default)]
    pub extra_mcp_servers: IndexMap<String, Map<String, Value>>,
    // Additional status/config fields requested by the runtime foundation plan.
    #[serde(default)]
    pub max_turns: Option<i64>,
    #[serde(default)]
    pub heartbeat_interval_minutes: Option<i64>,
    #[serde(default = "role_default")]
    pub role: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub company: Option<String>,
}
fn model_max_tokens_default() -> i64 {
    8192
}
fn model_api_key_env_default() -> String {
    "ANTHROPIC_API_KEY".to_string()
}
fn role_default() -> String {
    "general".to_string()
}
impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            model: default_model(),
            fallback_model: None,
            fallback_models: Vec::new(),
            max_tokens: model_max_tokens_default(),
            credential: None,
            credential_type: None,
            api_key: None,
            api_key_env: model_api_key_env_default(),
            api_base_url: None,
            context_threshold: context_threshold_default(),
            context_absolute_ceiling: context_ceiling_default(),
            task_compaction_tokens: 0,
            task_compaction_max: task_compaction_max_default(),
            max_session_age_hours: max_session_age_default(),
            conversation_history_threshold: history_threshold_default(),
            execution_mode: None,
            supervisor: None,
            speciality: None,
            resolved_mode: None,
            thinking: None,
            thinking_effort: None,
            effort_override: false,
            model_thinking_efforts: IndexMap::new(),
            background_model: None,
            background_credential: None,
            background_thinking_effort: None,
            voice_thinking_effort: None,
            heartbeat_enabled: true,
            token_budget_monthly: None,
            extra_keys: IndexMap::new(),
            mode_s_auth: None,
            frequency_penalty: None,
            presence_penalty: None,
            extra_mcp_servers: IndexMap::new(),
            max_turns: None,
            heartbeat_interval_minutes: None,
            role: role_default(),
            enabled: true,
            company: None,
        }
    }
}

const STATUS_JSON_FIELD_MAP: [(&str, &str); 26] = [
    ("model", "model"),
    ("background_model", "background_model"),
    ("background_credential", "background_credential"),
    ("context_threshold", "context_threshold"),
    ("context_absolute_ceiling", "context_absolute_ceiling"),
    ("task_compaction_tokens", "task_compaction_tokens"),
    ("task_compaction_max", "task_compaction_max"),
    ("max_session_age_hours", "max_session_age_hours"),
    (
        "conversation_history_threshold",
        "conversation_history_threshold",
    ),
    ("credential", "credential"),
    ("execution_mode", "execution_mode"),
    ("supervisor", "supervisor"),
    ("speciality", "speciality"),
    ("max_tokens", "max_tokens"),
    ("fallback_model", "fallback_model"),
    ("fallback_models", "fallback_models"),
    ("thinking", "thinking"),
    ("thinking_effort", "thinking_effort"),
    ("model_thinking_efforts", "model_thinking_efforts"),
    ("background_thinking_effort", "background_thinking_effort"),
    ("voice_thinking_effort", "voice_thinking_effort"),
    ("mode_s_auth", "mode_s_auth"),
    ("default_workspace", "default_workspace"),
    ("heartbeat_enabled", "heartbeat_enabled"),
    ("token_budget_monthly", "token_budget_monthly"),
    ("extra_mcp_servers", "extra_mcp_servers"),
];

fn load_status_json(anima_dir: &Path) -> Map<String, Value> {
    let data = crate::rt::state::read_status(anima_dir);
    let mut result = Map::new();
    for (status_key, config_key) in STATUS_JSON_FIELD_MAP {
        if let Some(value) = data.get(status_key) {
            let nullable = matches!(
                status_key,
                "supervisor" | "speciality" | "token_budget_monthly"
            );
            if (value.is_null() && nullable) || (!value.is_null() && value != &json!("")) {
                result.insert(config_key.to_string(), value.clone());
            }
        }
    }
    result
}

fn load_status_role(anima_dir: &Path) -> String {
    let data = crate::rt::state::read_status(anima_dir);
    match data.get("role") {
        Some(Value::String(role)) if !role.trim().is_empty() => role.clone(),
        _ => "general".to_string(),
    }
}

/// Resolve the local-LLM role model from `config.json`'s `local_llm` object.
pub(crate) fn resolve_local_llm_role_model(config: &Config, role: &str) -> String {
    let mut presets: IndexMap<String, String> = [
        ("coding", "ollama/qwen2.5-coder:14b"),
        ("reasoning", "ollama/deepseek-r1:8b"),
        ("general", "ollama/glm4:9b"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let mut role_presets: IndexMap<String, String> = [
        ("engineer", "coding"),
        ("researcher", "reasoning"),
        ("manager", "reasoning"),
        ("writer", "general"),
        ("ops", "general"),
        ("general", "general"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let raw = config.extra.get("local_llm");
    if let Some(obj) = raw.and_then(Value::as_object) {
        if let Some(Value::Object(p)) = obj.get("presets") {
            for (key, value) in p {
                if let Some(s) = value.as_str()
                    && !s.is_empty()
                {
                    presets.insert(key.clone(), s.to_string());
                }
            }
        }
        if let Some(Value::Object(rp)) = obj.get("role_presets") {
            for (key, value) in rp {
                if let Some(s) = value.as_str()
                    && presets.contains_key(s)
                {
                    role_presets.insert(key.clone(), s.to_string());
                }
            }
        }
        if let Some(Value::String(default_model)) = obj.get("default_model")
            && !default_model.is_empty()
        {
            presets.insert("coding".to_string(), default_model.clone());
        }
    }
    let role_name = if role.trim().is_empty() {
        "general"
    } else {
        role.trim()
    };
    let preset_name = role_presets
        .get(role_name)
        .or_else(|| role_presets.get("general"))
        .cloned()
        .unwrap_or_else(|| "general".to_string());
    let model = presets.get(&preset_name).cloned().unwrap_or_else(|| {
        presets
            .get("coding")
            .cloned()
            .unwrap_or_else(|| DEFAULT_LOCAL_LLM_MODEL.to_string())
    });
    if model.starts_with("ollama/") {
        model
    } else {
        format!("ollama/{}", model.trim())
    }
}

pub fn resolve_anima_config(
    config: &Config,
    anima_name: &str,
    anima_dir: Option<&Path>,
) -> Result<(AnimaDefaults, CredentialConfig)> {
    let empty_entry = AnimaModelConfig::default();
    let anima_entry = config.animas.get(anima_name).unwrap_or(&empty_entry);
    let defaults = &config.anima_defaults;
    let status_values = anima_dir.map(load_status_json).unwrap_or_default();
    let role = anima_dir
        .map(load_status_role)
        .unwrap_or_else(|| "general".to_string());
    let local_llm_default = defaults.credential == "ollama";

    let mut base = match serde_json::to_value(defaults)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    for field in [
        "model",
        "fallback_model",
        "fallback_models",
        "background_model",
        "background_credential",
        "background_thinking_effort",
        "voice_thinking_effort",
        "max_tokens",
        "credential",
        "context_threshold",
        "context_absolute_ceiling",
        "task_compaction_tokens",
        "task_compaction_max",
        "max_session_age_hours",
        "conversation_history_threshold",
        "execution_mode",
        "supervisor",
        "speciality",
        "extra_mcp_servers",
        "thinking",
        "thinking_effort",
        "model_thinking_efforts",
        "mode_s_auth",
        "default_workspace",
        "heartbeat_enabled",
        "token_budget_monthly",
    ] {
        let value = if let Some(status_value) = status_values.get(field) {
            Some(status_value.clone())
        } else if field == "model" && local_llm_default {
            Some(Value::String(resolve_local_llm_role_model(config, &role)))
        } else if field == "credential" && local_llm_default {
            Some(Value::String("ollama".to_string()))
        } else if matches!(
            field,
            "supervisor" | "speciality" | "heartbeat_enabled" | "token_budget_monthly"
        ) {
            match field {
                "supervisor" => anima_entry
                    .supervisor
                    .as_ref()
                    .map(|v| Value::String(v.clone()))
                    .or_else(|| base.get(field).cloned()),
                "speciality" => anima_entry
                    .speciality
                    .as_ref()
                    .map(|v| Value::String(v.clone()))
                    .or_else(|| base.get(field).cloned()),
                "heartbeat_enabled" => anima_entry
                    .heartbeat_enabled
                    .map(Value::Bool)
                    .or_else(|| base.get(field).cloned()),
                "token_budget_monthly" => anima_entry
                    .token_budget_monthly
                    .map(|v| json!(v))
                    .or_else(|| base.get(field).cloned()),
                _ => None,
            }
        } else {
            base.get(field).cloned()
        };
        if let Some(value) = value {
            base.insert(field.to_string(), value);
        }
    }
    let resolved_defaults: AnimaDefaults = serde_json::from_value(Value::Object(base))
        .map_err(|e| anyhow!("Failed to resolve anima config: {e}"))?;
    let credential_name = resolved_defaults.credential.clone();
    let credential = config
        .credentials
        .get(&credential_name)
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "Credential '{credential_name}' (for anima '{anima_name}') not found in config.credentials"
            )
        })?;
    Ok((resolved_defaults, credential))
}

fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn matches(p: &[char], n: &[char]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        match p[0] {
            '*' => {
                if matches(&p[1..], n) {
                    return true;
                }
                if !n.is_empty() {
                    matches(p, &n[1..])
                } else {
                    false
                }
            }
            '?' => !n.is_empty() && matches(&p[1..], &n[1..]),
            '[' => {
                if let Some(close) = p[1..].iter().position(|c| *c == ']') {
                    let close_index = close + 1;
                    if n.is_empty() {
                        return false;
                    }
                    let mut negate = false;
                    let mut start = 1;
                    if p.get(1) == Some(&'!') || p.get(1) == Some(&'^') {
                        negate = true;
                        start = 2;
                    }
                    let mut matched = false;
                    let mut index = start;
                    while index < close_index {
                        if index + 2 < close_index && p[index + 1] == '-' {
                            if n[0] >= p[index] && n[0] <= p[index + 2] {
                                matched = true;
                            }
                            index += 3;
                        } else {
                            if p[index] == n[0] {
                                matched = true;
                            }
                            index += 1;
                        }
                    }
                    if matched == negate {
                        return false;
                    }
                    matches(&p[close_index + 1..], &n[1..])
                } else {
                    n.first() == Some(&'[') && matches(&p[1..], &n[1..])
                }
            }
            ch => !n.is_empty() && n[0] == ch && matches(&p[1..], &n[1..]),
        }
    }
    matches(&p, &n)
}

fn pattern_specificity(pattern: &str) -> (i32, i32, i32) {
    let chars: Vec<char> = pattern.chars().collect();
    if !chars.iter().any(|c| matches!(c, '*' | '?' | '[')) {
        return (0, 0, -(chars.len() as i32));
    }
    let prefix_len = chars
        .iter()
        .position(|c| matches!(c, '*' | '?' | '['))
        .unwrap_or(chars.len());
    (1, -(prefix_len as i32), -(chars.len() as i32))
}

fn match_pattern_table(model_name: &str, table: &IndexMap<String, String>) -> Option<String> {
    if let Some(value) = table.get(model_name) {
        return Some(value.to_uppercase());
    }
    let mut wildcards: Vec<&str> = table
        .keys()
        .map(String::as_str)
        .filter(|p| p.chars().any(|c| matches!(c, '*' | '?' | '[')))
        .collect();
    wildcards.sort_by_key(|p| pattern_specificity(p));
    for pattern in wildcards {
        if glob_match(pattern, model_name) {
            return Some(table[pattern].to_uppercase());
        }
    }
    None
}

/// Public models.json entry lookup (v1 `_match_models_json`), reading the
/// runtime data directory through `paths::data_dir()`.
pub fn match_models_json_entry(model_name: &str) -> Option<Map<String, Value>> {
    match_models_json(&paths::data_dir(), model_name)
}

/// Levels a per-model effort setting accepts (v1 `EFFORT_LEVELS`).
pub const EFFORT_LEVELS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// Effort set for this model itself: `model_thinking_efforts`, then the
/// `reasoning_effort` of the matching models.json entry (v1 `configured_model_effort`).
pub fn configured_model_effort(
    data_dir: &Path,
    efforts: &IndexMap<String, String>,
    model: &str,
) -> Option<String> {
    let own = efforts.get(model).or_else(|| {
        efforts
            .iter()
            .filter(|(pattern, _)| glob_match(pattern, model))
            .min_by_key(|(pattern, _)| pattern_specificity(pattern))
            .map(|(_, effort)| effort)
    });
    if let Some(effort) = own {
        return Some(effort.clone());
    }
    match_models_json(data_dir, model)?
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty())
        .map(str::to_string)
}

impl ModelConfig {
    /// Effort for the model that actually runs. A fallback inherits the Anima's
    /// `thinking_effort`, which its provider may reject, so a setting for the
    /// model itself comes first (v1 `effort_for_model`).
    pub fn effort_for_model(&self, data_dir: &Path) -> Option<String> {
        configured_model_effort(data_dir, &self.model_thinking_efforts, &self.model)
            .or_else(|| self.thinking_effort.clone())
    }

    /// Use *effort* on whichever model runs (v1 `with_fixed_effort`).
    pub fn fix_effort(&mut self, effort: String) {
        self.model_thinking_efforts = IndexMap::from([("*".to_string(), effort.clone())]);
        self.thinking_effort = Some(effort);
    }
}

/// Port of v1 `parse_fallback_entry` (`core/config/model_mode.py:429-479`).
pub fn parse_fallback_entry(entry: &str, config: &Config) -> Option<(String, String)> {
    let value = entry.trim();
    if value.is_empty() {
        return None;
    }
    if value.starts_with(':') {
        return None;
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        let mode = normalise_mode(&chars[0].to_string()).to_lowercase();
        let model: String = chars[2..].iter().collect();
        let model = model.trim().to_string();
        if !["s", "c", "d", "g", "x", "y", "a"].contains(&mode.as_str()) {
            return None;
        }
        if model.is_empty() {
            return None;
        }
        return Some((mode, model));
    }
    let mode = resolve_execution_mode(config, value, None).to_lowercase();
    if !["s", "c", "d", "g", "x", "y", "a"].contains(&mode.as_str()) {
        return None;
    }
    Some((mode, value.to_string()))
}

fn match_models_json(data_dir: &Path, model_name: &str) -> Option<Map<String, Value>> {
    let path = data_dir.join("models.json");
    let raw = fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let obj = parsed.as_object()?;
    let entries: IndexMap<String, Map<String, Value>> = obj
        .iter()
        .filter_map(|(k, v)| v.as_object().map(|m| (k.clone(), m.clone())))
        .collect();
    if let Some(entry) = entries.get(model_name) {
        return Some(entry.clone());
    }
    let mut wildcards: Vec<(&str, &Map<String, Value>)> = entries
        .iter()
        .filter(|(p, _)| p.chars().any(|c| matches!(c, '*' | '?' | '[')))
        .map(|(p, v)| (p.as_str(), v))
        .collect();
    wildcards.sort_by_key(|(p, _)| pattern_specificity(p));
    for (pattern, entry) in wildcards {
        if glob_match(pattern, model_name) {
            return Some(entry.clone());
        }
    }
    None
}

pub fn normalise_mode(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let mapped = match lower.as_str() {
        "b" | "basic" | "autonomous" | "assisted" => Some("A"),
        "a1" => Some("S"),
        "a1f" | "a1_fallback" | "a2" => Some("A"),
        _ => None,
    };
    if let Some(mode) = mapped {
        return mode.to_string();
    }
    let upper = raw.trim().to_uppercase();
    if ["S", "C", "D", "G", "X", "Y", "A"].contains(&upper.as_str()) {
        return upper;
    }
    "A".to_string()
}

pub const DEFAULT_MODEL_MODE_PATTERNS: [(&str, &str); 38] = [
    ("claude-*", "S"),
    ("codex/*", "C"),
    ("openai-codex/*", "C"),
    ("grok/*", "X"),
    ("agy/*", "Y"),
    ("cursor/*", "D"),
    ("gemini/*", "G"),
    ("openai/*", "A"),
    ("azure/*", "A"),
    ("bedrock/*", "A"),
    ("google/*", "A"),
    ("vertex_ai/*", "A"),
    ("mistral/*", "A"),
    ("xai/*", "A"),
    ("cohere/*", "A"),
    ("zai/*", "A"),
    ("nanogpt/*", "A"),
    ("minimax/*", "A"),
    ("moonshot/*", "A"),
    ("deepseek/deepseek-chat", "A"),
    ("ollama/qwen3.5*", "A"),
    ("ollama/qwen3:14b", "A"),
    ("ollama/qwen3:30b", "A"),
    ("ollama/qwen3:32b", "A"),
    ("ollama/qwen3:235b", "A"),
    ("ollama/qwen3-coder:*", "A"),
    ("ollama/llama4:*", "A"),
    ("ollama/mistral-small3.2:*", "A"),
    ("ollama/devstral*", "A"),
    ("ollama/glm-4.7*", "A"),
    ("ollama/glm-5*", "A"),
    ("ollama/minimax*", "A"),
    ("ollama/gemma4*", "A"),
    ("ollama/kimi-k2*", "A"),
    ("ollama/gpt-oss*", "A"),
    ("ollama/gemma3*", "A"),
    ("ollama/deepseek-r1*", "A"),
    ("ollama/*", "A"),
];

pub fn resolve_execution_mode(
    config: &Config,
    model_name: &str,
    explicit_override: Option<&str>,
) -> String {
    resolve_execution_mode_in(config, model_name, explicit_override, &paths::data_dir())
}

/// `resolve_execution_mode` against an explicit DATA directory (models.json).
pub fn resolve_execution_mode_in(
    config: &Config,
    model_name: &str,
    explicit_override: Option<&str>,
    data_dir: &Path,
) -> String {
    if let Some(override_value) = explicit_override
        && !override_value.is_empty()
    {
        return normalise_mode(override_value);
    }
    if let Some(entry) = match_models_json(data_dir, model_name)
        && let Some(mode_value) = entry.get("mode").and_then(Value::as_str)
        && !mode_value.is_empty()
    {
        return normalise_mode(mode_value);
    }
    if !config.model_modes.is_empty()
        && let Some(result) = match_pattern_table(model_name, &config.model_modes)
    {
        return normalise_mode(&result);
    }
    let defaults: IndexMap<String, String> = DEFAULT_MODEL_MODE_PATTERNS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if let Some(result) = match_pattern_table(model_name, &defaults) {
        return result;
    }
    "A".to_string()
}

/// Port of v1 `load_model_config(anima_dir)` (`core/config/model_config.py:50-104`).
pub fn load_model_config(anima_dir: &Path) -> Result<ModelConfig> {
    load_model_config_from(&config_path(None), anima_dir)
}

/// `load_model_config` with the config.json of an explicit DATA directory, for callers that
/// run against a DATA other than the process one (the runtime cycle, tests).
pub fn load_model_config_in(data_dir: &Path, anima_dir: &Path) -> Result<ModelConfig> {
    load_model_config_from(&config_path(Some(data_dir)), anima_dir)
}

fn load_model_config_from(path: &Path, anima_dir: &Path) -> Result<ModelConfig> {
    let path = path.to_path_buf();
    if !path.exists() {
        return Ok(ModelConfig::default());
    }
    let config = load_config(&path)?;
    let anima_name = anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("Invalid anima directory: {}", anima_dir.display()))?;
    let (resolved, credential) = resolve_anima_config(&config, anima_name, Some(anima_dir))?;
    let cred_name = resolved.credential.clone();
    let api_key_env = format!("{}_API_KEY", cred_name.to_uppercase());
    let mode = resolve_execution_mode(&config, &resolved.model, resolved.execution_mode.as_deref());
    let status = crate::rt::state::read_status(anima_dir);
    let role = load_status_role(anima_dir);
    let max_turns = status.get("max_turns").and_then(Value::as_i64);
    let heartbeat_interval_minutes = status
        .get("heartbeat_interval_minutes")
        .and_then(Value::as_i64)
        .or_else(|| {
            config
                .extra
                .get("heartbeat_interval_minutes")
                .and_then(Value::as_i64)
        });
    let enabled = status
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let company = status
        .get("company")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            config
                .animas
                .get(anima_name)
                .and_then(|entry| entry.company.clone())
        });
    Ok(ModelConfig {
        model: resolved.model,
        fallback_model: resolved.fallback_model,
        fallback_models: resolved.fallback_models,
        background_model: resolved.background_model,
        background_credential: resolved.background_credential,
        max_tokens: resolved.max_tokens,
        credential: Some(cred_name.clone()),
        credential_type: Some(credential.r#type.clone()),
        api_key: if credential.api_key.is_empty() {
            None
        } else {
            Some(credential.api_key.clone())
        },
        api_key_env,
        api_base_url: credential.base_url.clone(),
        context_threshold: resolved.context_threshold,
        context_absolute_ceiling: resolved.context_absolute_ceiling,
        task_compaction_tokens: resolved.task_compaction_tokens,
        task_compaction_max: resolved.task_compaction_max,
        max_session_age_hours: resolved.max_session_age_hours,
        conversation_history_threshold: resolved.conversation_history_threshold,
        execution_mode: resolved.execution_mode,
        supervisor: resolved.supervisor,
        speciality: resolved.speciality,
        resolved_mode: Some(mode),
        thinking: resolved.thinking,
        thinking_effort: resolved.thinking_effort,
        effort_override: false,
        model_thinking_efforts: resolved.model_thinking_efforts,
        background_thinking_effort: resolved.background_thinking_effort,
        voice_thinking_effort: resolved.voice_thinking_effort,
        heartbeat_enabled: resolved.heartbeat_enabled,
        token_budget_monthly: resolved.token_budget_monthly,
        extra_keys: credential.keys.clone(),
        mode_s_auth: resolved.mode_s_auth,
        frequency_penalty: None,
        presence_penalty: None,
        extra_mcp_servers: resolved.extra_mcp_servers,
        max_turns,
        heartbeat_interval_minutes,
        role,
        enabled,
        company,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_prefers_own_table_then_models_json_then_anima_default() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let anima = root.join("animas/alice");
        fs::create_dir_all(&anima).unwrap();
        fs::write(
            root.join("config.json"),
            r#"{"credentials":{"anthropic":{"type":"claude_code_login"}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("models.json"),
            r#"{"openai/deepseek-*":{"reasoning_effort":"high"}}"#,
        )
        .unwrap();
        fs::write(
            anima.join("status.json"),
            r#"{"model":"claude-opus-5-6","credential":"anthropic","thinking_effort":"xhigh",
                "model_thinking_efforts":{"codex/*":"low","codex/gpt-6*":"medium"}}"#,
        )
        .unwrap();
        let mut config = load_model_config_in(root, &anima).unwrap();
        let mut effort = |model: &str| {
            config.model = model.into();
            config.effort_for_model(root)
        };
        assert_eq!(effort("codex/gpt-6.3-astra").as_deref(), Some("medium"));
        assert_eq!(effort("codex/o3").as_deref(), Some("low"));
        assert_eq!(effort("openai/deepseek-v4").as_deref(), Some("high"));
        assert_eq!(effort("claude-opus-5-6").as_deref(), Some("xhigh"));

        config.fix_effort("low".into());
        config.model = "openai/deepseek-v4".into();
        assert_eq!(config.effort_for_model(root).as_deref(), Some("low"));
    }

    #[test]
    fn parse_fallback_entry_matches_v1_shapes() {
        let config = Config::default();
        assert_eq!(parse_fallback_entry("", &config), None);
        assert_eq!(parse_fallback_entry("   ", &config), None);
        assert_eq!(parse_fallback_entry(":foo", &config), None);
        assert_eq!(parse_fallback_entry("c:", &config), None);
        assert_eq!(
            parse_fallback_entry(" c: codex/gpt-6.1-sol ", &config),
            Some(("c".into(), "codex/gpt-6.1-sol".into()))
        );
        // Unrecognised mode letters normalise to A, just like v1.
        assert_eq!(
            parse_fallback_entry("z:foo", &config),
            Some(("a".into(), "foo".into()))
        );
        // Model-only entries with a tag colon keep the full model string.
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let old = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", dir.path()) };
        assert_eq!(
            parse_fallback_entry("ollama/qwen3:14b", &config),
            Some(("a".into(), "ollama/qwen3:14b".into()))
        );
        match old {
            Some(v) => unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", v) },
            None => unsafe { std::env::remove_var("ANIMAWORKS_DATA_DIR") },
        }
    }

    #[test]
    fn match_models_json_entry_prefers_exact_then_specific_wildcards() {
        let _env_guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let body = r#"{
            "codex/*": {"mode": "C"},
            "codex/gpt-6.1-*": {"mode": "C", "credential": "special"},
            "openai/deepseek-*": {"mode": "A", "credential": "deepseek"}
        }"#;
        std::fs::write(dir.path().join("models.json"), body).unwrap();
        let old = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", dir.path()) };
        let exact = match_models_json_entry("codex/*").unwrap();
        assert_eq!(exact["mode"], "C");
        let wild = match_models_json_entry("codex/gpt-6.1-sol").unwrap();
        assert_eq!(wild["credential"], "special");
        let deep = match_models_json_entry("openai/deepseek-v4.1-flash-1017").unwrap();
        assert_eq!(deep["credential"], "deepseek");
        assert!(match_models_json_entry("claude-sonnet-5-5").is_none());
        match old {
            Some(v) => unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", v) },
            None => unsafe { std::env::remove_var("ANIMAWORKS_DATA_DIR") },
        }
    }
}
