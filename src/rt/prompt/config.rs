//! Minimal typed reader for the v1 `DATA/config.json` keys used by prompt groups 1-3
//! and the assembler. Defaults mirror `core/config/schemas.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::rt::skills::index::{
    ExternalSkillRoot, default_external_skill_roots, parse_external_roots_array,
};
use anyhow::{Context, Result};
use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct PromptConfig {
    pub identity_business_exclude_headings: Vec<String>,
    pub system_prompt_target_tokens: i64,
    pub system_prompt_ceiling_pct: f64,
}

impl Default for PromptConfig {
    fn default() -> Self {
        Self {
            identity_business_exclude_headings: vec![
                "外見".to_string(),
                "基本プロフィール".to_string(),
                "Appearance".to_string(),
                "Basic Profile".to_string(),
            ],
            system_prompt_target_tokens: 6000,
            system_prompt_ceiling_pct: 0.35,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PrimingConfig {
    pub max_tokens: i64,
}

impl Default for PrimingConfig {
    fn default() -> Self {
        Self { max_tokens: 2000 }
    }
}

#[derive(Debug, Clone)]
pub struct HeartbeatConfig {
    pub resolved_interaction_reminder_hours: i64,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            resolved_interaction_reminder_hours: 48,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AnimaConfig {
    pub supervisor: Option<String>,
    pub company: Option<String>,
    pub speciality: Option<String>,
    pub model: Option<String>,
    pub heartbeat_enabled: Option<bool>,
    pub token_budget_monthly: Option<i64>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub locale: String,
    pub prompt: PromptConfig,
    pub priming: PrimingConfig,
    pub heartbeat: HeartbeatConfig,
    pub model_context_windows: BTreeMap<String, i64>,
    pub human_notification_enabled: bool,
    pub animas: BTreeMap<String, AnimaConfig>,
    pub workspaces: BTreeMap<String, String>,
    pub skills_external_roots: Vec<ExternalSkillRoot>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            locale: "ja".to_string(),
            prompt: PromptConfig::default(),
            priming: PrimingConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            model_context_windows: BTreeMap::new(),
            human_notification_enabled: false,
            animas: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            skills_external_roots: default_external_skill_roots(),
        }
    }
}

impl Config {
    /// Load `DATA/config.json`, falling back to defaults when missing or invalid.
    pub fn load(data_dir: &Path) -> Self {
        Self::try_load(data_dir).unwrap_or_default()
    }

    /// Load `DATA/config.json`; a missing file yields defaults, malformed JSON is an error.
    pub fn try_load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("config.json");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let value: Value =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let Some(root) = value.as_object() else {
            return Ok(Self::default());
        };
        Ok(Self::from_json(root))
    }

    fn from_json(root: &Map<String, Value>) -> Self {
        let mut cfg = Self::default();
        if let Some(locale) = root.get("locale").and_then(Value::as_str) {
            cfg.locale = locale.to_string();
        }
        if let Some(prompt) = root.get("prompt").and_then(Value::as_object) {
            if let Some(list) = prompt
                .get("identity_business_exclude_headings")
                .and_then(Value::as_array)
            {
                cfg.prompt.identity_business_exclude_headings = list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
            }
            if let Some(target) = prompt
                .get("system_prompt_target_tokens")
                .and_then(Value::as_i64)
            {
                cfg.prompt.system_prompt_target_tokens = target;
            }
            if let Some(pct) = prompt
                .get("system_prompt_ceiling_pct")
                .and_then(Value::as_f64)
            {
                cfg.prompt.system_prompt_ceiling_pct = pct;
            }
        }
        if let Some(max_tokens) = root
            .get("priming")
            .and_then(|value| value.get("max_tokens"))
            .and_then(Value::as_i64)
        {
            cfg.priming.max_tokens = max_tokens;
        }
        if let Some(hours) = root
            .get("heartbeat")
            .and_then(|value| value.get("resolved_interaction_reminder_hours"))
            .and_then(Value::as_i64)
        {
            cfg.heartbeat.resolved_interaction_reminder_hours = hours;
        }
        if let Some(enabled) = root
            .get("human_notification")
            .and_then(|value| value.get("enabled"))
            .and_then(Value::as_bool)
        {
            cfg.human_notification_enabled = enabled;
        }
        if let Some(windows) = root.get("model_context_windows").and_then(Value::as_object) {
            for (model, window) in windows {
                if let Some(n) = window.as_i64() {
                    cfg.model_context_windows.insert(model.clone(), n);
                }
            }
        }
        if let Some(workspaces) = root.get("workspaces").and_then(Value::as_object) {
            for (alias, path) in workspaces {
                if let Some(s) = path.as_str() {
                    cfg.workspaces.insert(alias.clone(), s.to_string());
                }
            }
        }
        if let Some(skills) = root.get("skills").and_then(Value::as_object)
            && let Some(roots) = skills.get("external_roots")
        {
            cfg.skills_external_roots = match roots {
                Value::Array(items) => parse_external_roots_array(items),
                _ => Vec::new(),
            };
        }
        if let Some(animas) = root.get("animas").and_then(Value::as_object) {
            for (name, value) in animas {
                if let Some(obj) = value.as_object() {
                    cfg.animas.insert(name.clone(), anima_from_json(obj));
                }
            }
        }
        cfg
    }
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn anima_from_json(obj: &Map<String, Value>) -> AnimaConfig {
    let aliases = obj
        .get("aliases")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    AnimaConfig {
        supervisor: opt_string(obj, "supervisor"),
        company: opt_string(obj, "company"),
        speciality: opt_string(obj, "speciality"),
        model: opt_string(obj, "model"),
        heartbeat_enabled: obj.get("heartbeat_enabled").and_then(Value::as_bool),
        token_budget_monthly: obj.get("token_budget_monthly").and_then(Value::as_i64),
        aliases,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_schema() {
        let cfg = Config::default();
        assert_eq!(cfg.locale, "ja");
        assert_eq!(cfg.prompt.system_prompt_target_tokens, 6000);
        assert_eq!(cfg.prompt.system_prompt_ceiling_pct, 0.35);
        assert_eq!(cfg.prompt.identity_business_exclude_headings.len(), 4);
        assert_eq!(cfg.priming.max_tokens, 2000);
        assert_eq!(cfg.heartbeat.resolved_interaction_reminder_hours, 48);
        assert!(cfg.model_context_windows.is_empty());
        assert!(cfg.animas.is_empty());
    }

    #[test]
    fn loads_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("config.json"),
            r#"{
              "locale": "en",
              "prompt": {
                "identity_business_exclude_headings": ["Appearance"],
                "system_prompt_target_tokens": 4000,
                "system_prompt_ceiling_pct": 0.5
              },
              "priming": {"max_tokens": 500},
              "heartbeat": {"resolved_interaction_reminder_hours": 12},
              "model_context_windows": {"model-a": 128000},
              "workspaces": {"demo": "/tmp/demo"},
              "animas": {
                "mika": {"supervisor": "root", "speciality": "dev", "aliases": ["ミカ"]}
              }
            }"#,
        )
        .expect("write config");
        let cfg = Config::load(dir.path());
        assert_eq!(cfg.locale, "en");
        assert_eq!(
            cfg.prompt.identity_business_exclude_headings,
            vec!["Appearance"]
        );
        assert_eq!(cfg.prompt.system_prompt_target_tokens, 4000);
        assert_eq!(cfg.prompt.system_prompt_ceiling_pct, 0.5);
        assert_eq!(cfg.priming.max_tokens, 500);
        assert_eq!(cfg.heartbeat.resolved_interaction_reminder_hours, 12);
        assert_eq!(cfg.model_context_windows.get("model-a"), Some(&128000));
        assert_eq!(cfg.workspaces.get("demo"), Some(&"/tmp/demo".to_string()));
        assert_eq!(
            cfg.animas.get("mika").and_then(|a| a.supervisor.as_deref()),
            Some("root")
        );
    }

    #[test]
    fn missing_file_uses_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::load(dir.path());
        assert_eq!(cfg.locale, "ja");
    }
}
