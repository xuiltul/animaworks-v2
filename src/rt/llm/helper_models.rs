//! Port of v1 `core/config/helper_models.py`: helper-role model resolution and
//! credential validation for memory / asset one-shot jobs.
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::rt::config::{
    Config, CredentialConfig, HelperModelFallback, resolve_anima_config, resolve_execution_mode,
};

pub const HELPER_MODEL_ROLES: [&str; 2] = ["episode_summary", "asset_reconcile"];
pub const ONE_SHOT_EXECUTION_MODES: [&str; 3] = ["A", "S", "C"];
pub const SELF_SOURCE: &str = "anima.self";
const DEFAULT_CONSOLIDATION_MODEL: &str = crate::rt::config::DEFAULT_ANIMA_MODEL;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedHelperModel {
    pub model: String,
    pub credential: Option<String>,
    pub fallbacks: Vec<HelperModelFallback>,
    pub allow_agent_sdk_fallback: bool,
    pub max_output_tokens: Option<i64>,
    pub source: String,
}

impl ResolvedHelperModel {
    pub fn is_self(&self) -> bool {
        self.source == SELF_SOURCE
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ModelCandidate {
    model: String,
    credential: Option<String>,
    source: String,
}

#[derive(Debug, Clone)]
struct RoleLayer {
    role: crate::rt::config::HelperModelRole,
    present: HashSet<String>,
}

fn configured_credential_for_model(model: &str, _config: &Config) -> Option<String> {
    if let Some(entry) = crate::rt::config::match_models_json_entry(model)
        && let Some(cred) = nonempty_string(entry.get("credential"))
    {
        return Some(cred);
    }
    family_credential_map(&model_family(model))
}

pub(crate) fn model_family(model: &str) -> String {
    if model.starts_with("claude-") || model == "claude" {
        return "claude".to_string();
    }
    if let Some((prefix, _)) = model.split_once('/') {
        return prefix.to_string();
    }
    model.to_string()
}

pub(crate) fn family_credential_map(family: &str) -> Option<String> {
    let value = match family {
        "anthropic" => "anthropic",
        "claude" => "anthropic",
        "openai" => "openai",
        "ollama" => "ollama",
        "google" => "google",
        "vertex_ai" => "vertex_ai",
        "gemini" => "gemini",
        "codex" => "openai",
        "bedrock" => "anthropic",
        "cursor" => "anthropic",
        "grok" => "grok",
        "xai" => "grok",
        "agy" => "google",
        "azure" => "azure",
        _ => return None,
    };
    Some(value.to_string())
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) => {
            let cleaned = s.trim();
            (!cleaned.is_empty()).then(|| cleaned.to_string())
        }
        _ => None,
    }
}

fn nonempty_str(value: Option<&str>) -> Option<String> {
    let cleaned = value?.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn parse_role(value: Option<&Value>) -> Option<RoleLayer> {
    let map = value?.as_object()?;
    let role: crate::rt::config::HelperModelRole =
        serde_json::from_value(Value::Object(map.clone())).ok()?;
    // v1 pydantic validation enforces fallback model min_length=1 and
    // max_output_tokens >= 1.
    if role.fallbacks.iter().any(|f| f.model.is_empty()) {
        return None;
    }
    if role.max_output_tokens.is_some_and(|n| n < 1) {
        return None;
    }
    let present = map.keys().cloned().collect();
    Some(RoleLayer { role, present })
}

fn read_status(anima_dir: Option<&Path>) -> Map<String, Value> {
    let Some(dir) = anima_dir else {
        return Map::new();
    };
    let path = dir.join("status.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn anima_self_candidate(anima_dir: Option<&Path>, config: &Config) -> Option<ModelCandidate> {
    let anima_path = anima_dir?;
    let anima_name = anima_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())?;
    let (resolved, _credential) =
        resolve_anima_config(config, &anima_name, Some(anima_path)).ok()?;
    let model = nonempty_str(Some(resolved.model.as_str()))?;
    let mode = resolve_execution_mode(config, &model, resolved.execution_mode.as_deref());
    if !ONE_SHOT_EXECUTION_MODES.contains(&mode.to_uppercase().as_str()) {
        return None;
    }
    Some(ModelCandidate {
        model,
        credential: nonempty_str(Some(resolved.credential.as_str())),
        source: SELF_SOURCE.to_string(),
    })
}

fn coerce_fallbacks(
    value: Option<&Vec<HelperModelFallback>>,
    config: &Config,
) -> Vec<HelperModelFallback> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    for item in value.into_iter().flatten() {
        let Some(model) = nonempty_str(Some(item.model.as_str())) else {
            continue;
        };
        let credential = nonempty_str(item.credential.as_deref())
            .or_else(|| configured_credential_for_model(&model, config));
        let key = (model.clone(), credential.clone());
        if !seen.insert(key) {
            continue;
        }
        out.push(HelperModelFallback { model, credential });
    }
    out
}

fn setting_present(layer: Option<&RoleLayer>, key: &str) -> bool {
    layer.is_some_and(|layer| layer.present.contains(key))
}

pub fn resolve_helper_model(
    role: &str,
    anima_dir: Option<&Path>,
    config: Option<&Config>,
) -> Result<ResolvedHelperModel> {
    if !HELPER_MODEL_ROLES.contains(&role) {
        return Err(anyhow!("Unknown helper-model role: '{role}'"));
    }
    let loaded;
    let cfg = match config {
        Some(cfg) => cfg,
        None => {
            loaded = crate::rt::config::load_config(()).unwrap_or_default();
            &loaded
        }
    };

    let status = read_status(anima_dir);
    let status_role = status
        .get("helper_models")
        .and_then(Value::as_object)
        .and_then(|m| m.get(role))
        .and_then(|v| parse_role(Some(v)));
    let snapshot = cfg.raw_snapshot();
    let config_role = snapshot
        .get("helper_models")
        .and_then(Value::as_object)
        .and_then(|m| m.get(role))
        .and_then(|v| parse_role(Some(v)));

    let mut selected: Option<ModelCandidate> = None;
    for (layer, source) in [
        (status_role.as_ref(), "status"),
        (config_role.as_ref(), "config"),
    ] {
        if let Some(layer) = layer
            && let Some(model) = nonempty_str(layer.role.model.as_deref())
        {
            let credential = nonempty_str(layer.role.credential.as_deref())
                .or_else(|| configured_credential_for_model(&model, cfg));
            selected = Some(ModelCandidate {
                model,
                credential,
                source: format!("{source}.helper_models.{role}"),
            });
            break;
        }
    }
    let selected = match selected {
        Some(s) => s,
        None => anima_self_candidate(anima_dir, cfg).unwrap_or_else(|| ModelCandidate {
            model: DEFAULT_CONSOLIDATION_MODEL.to_string(),
            credential: configured_credential_for_model(DEFAULT_CONSOLIDATION_MODEL, cfg),
            source: "code.DEFAULT_CONSOLIDATION_MODEL".to_string(),
        }),
    };

    let fallbacks_value = if setting_present(status_role.as_ref(), "fallbacks") {
        Some(&status_role.as_ref().unwrap().role.fallbacks)
    } else if setting_present(config_role.as_ref(), "fallbacks") {
        Some(&config_role.as_ref().unwrap().role.fallbacks)
    } else {
        None
    };
    let fallbacks = coerce_fallbacks(fallbacks_value, cfg)
        .into_iter()
        .filter(|f| {
            (f.model.as_str(), f.credential.as_deref())
                != (selected.model.as_str(), selected.credential.as_deref())
        })
        .collect();

    let allow_agent_sdk_fallback =
        if setting_present(status_role.as_ref(), "allow_agent_sdk_fallback") {
            status_role.as_ref().unwrap().role.allow_agent_sdk_fallback
        } else if setting_present(config_role.as_ref(), "allow_agent_sdk_fallback") {
            config_role.as_ref().unwrap().role.allow_agent_sdk_fallback
        } else {
            selected.source == SELF_SOURCE
        };
    let max_output_tokens = if setting_present(status_role.as_ref(), "max_output_tokens") {
        status_role.as_ref().unwrap().role.max_output_tokens
    } else if setting_present(config_role.as_ref(), "max_output_tokens") {
        config_role.as_ref().unwrap().role.max_output_tokens
    } else {
        None
    };

    Ok(ResolvedHelperModel {
        model: selected.model,
        credential: selected.credential,
        fallbacks,
        allow_agent_sdk_fallback,
        max_output_tokens,
        source: selected.source,
    })
}

pub fn credential_family(
    credential_name: &str,
    credential: Option<&CredentialConfig>,
) -> Option<&'static str> {
    if let Some(cred) = credential {
        let by_type = match cred.r#type.to_lowercase().as_str() {
            "openai" | "codex_login" | "codex_azure" => Some("openai"),
            "claude_code_login" | "anthropic" => Some("anthropic"),
            "ollama" => Some("ollama"),
            "google" | "gemini" => Some("google"),
            "vertex_ai" => Some("vertex_ai"),
            "azure" => Some("azure"),
            "grok" => Some("grok"),
            "bedrock" => Some("bedrock"),
            _ => None,
        };
        if by_type.is_some() {
            return by_type;
        }
    }
    let name = credential_name.to_lowercase();
    match name.as_str() {
        "anthropic" => Some("anthropic"),
        "openai" => Some("openai"),
        "ollama" => Some("ollama"),
        "google" => Some("google"),
        "vertex_ai" => Some("vertex_ai"),
        "gemini" => Some("google"),
        "azure" => Some("azure"),
        "grok" => Some("grok"),
        "xai" => Some("grok"),
        "agy" => Some("google"),
        "bedrock" => Some("bedrock"),
        "codex" => Some("openai"),
        _ => None,
    }
}

pub fn validate_helper_model_credentials(
    animas_dir: Option<&Path>,
    config: Option<&Config>,
) -> Vec<String> {
    let loaded;
    let cfg = match config {
        Some(cfg) => cfg,
        None => match crate::rt::config::load_config(()) {
            Ok(c) => {
                loaded = c;
                &loaded
            }
            Err(_) => {
                eprintln!("Helper model credential validation skipped: config could not be loaded");
                return Vec::new();
            }
        },
    };

    let mut anima_dirs: Vec<Option<PathBuf>> = vec![None];
    if let Some(path) = animas_dir {
        let root = path;
        if root.join("status.json").is_file() {
            anima_dirs.push(Some(root.to_path_buf()));
        } else if root.is_dir() {
            let mut children: Vec<PathBuf> = fs::read_dir(root)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|child| {
                    child.is_dir()
                        && (child.join("status.json").is_file()
                            || child.join("IDENTITY.md").is_file())
                })
                .collect();
            children.sort();
            anima_dirs.extend(children.into_iter().map(Some));
        }
    }

    let credentials = &cfg.credentials;
    let mut diagnostics = Vec::new();
    let mut emitted: HashSet<(String, String, String, String)> = HashSet::new();

    for anima_dir in &anima_dirs {
        let anima_name = anima_dir
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "*".to_string());
        for role in HELPER_MODEL_ROLES {
            let resolved = match resolve_helper_model(role, anima_dir.as_deref(), Some(cfg)) {
                Ok(r) => r,
                Err(exc) => {
                    diagnostics.push(format!(
                        "role={role} anima={anima_name} resolution={}",
                        error_type_name(&exc)
                    ));
                    continue;
                }
            };
            if resolved.is_self() {
                continue;
            }
            let credential_name = resolved.credential.as_deref();
            let mut issue = "";
            if let Some(name) = credential_name {
                if !credentials.contains_key(name) {
                    issue = "credential_missing";
                } else {
                    let model_family = model_family(&resolved.model);
                    let expected_name = family_credential_map(&model_family);
                    if let Some(expected_name) = expected_name
                        && name != expected_name
                    {
                        let credential = credentials.get(name);
                        let has_custom_endpoint = credential
                            .and_then(|c| c.base_url.as_deref())
                            .is_some_and(|u| !u.is_empty());
                        let actual_family = credential_family(name, credential);
                        let expected_family =
                            credential_family(&expected_name, credentials.get(&expected_name));
                        if !has_custom_endpoint
                            && actual_family.is_some()
                            && expected_family.is_some()
                            && actual_family != expected_family
                        {
                            issue = "provider_mismatch";
                        }
                    }
                }
            }
            if issue.is_empty() {
                continue;
            }
            let key = (
                role.to_string(),
                resolved.model.clone(),
                credential_name.unwrap_or("").to_string(),
                issue.to_string(),
            );
            if !emitted.insert(key) {
                continue;
            }
            let detail = format!(
                "role={role} anima={anima_name} model={} credential={} issue={issue}",
                resolved.model,
                credential_name.unwrap_or("None")
            );
            eprintln!("Helper model credential validation: {detail}");
            diagnostics.push(detail);
        }
    }
    diagnostics
}

fn error_type_name(err: &anyhow::Error) -> &'static str {
    // v1 uses `type(exc).__name__`; resolution errors are effectively
    // ValueError for unknown roles in this module.
    let msg = err.to_string();
    if msg.starts_with("Unknown helper-model role") {
        "ValueError"
    } else {
        "Error"
    }
}
