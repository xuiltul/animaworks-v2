//! Tolerant config accessors for the prompt builders.  Values mirror v1's
//! `AnimaWorksConfig` defaults, while malformed/missing files fall back to
//! defaults (v1 raises `ConfigError`; callers in prompt-building paths catch it).

use super::fsutil::parse_timestamp;
use crate::rt::skills::index::{default_external_skill_roots, parse_external_roots_array};
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    root: Value,
}

impl Config {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("config.json");
        let root = fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null);
        Self { root }
    }

    pub fn at(&self, path: &[&str]) -> Option<&Value> {
        let mut cur = &self.root;
        for key in path {
            cur = cur.as_object()?.get(*key)?;
        }
        Some(cur)
    }

    fn str_at(&self, path: &[&str]) -> Option<String> {
        self.at(path)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    fn bool_at(&self, path: &[&str], default: bool) -> bool {
        self.at(path).and_then(|v| v.as_bool()).unwrap_or(default)
    }

    fn int_at(&self, path: &[&str], default: i64) -> i64 {
        match self.at(path) {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
            _ => default,
        }
    }

    /// v1's strict-int helper: booleans and non-integers fall back to default.
    pub fn heartbeat_int(&self, name: &str, default: i64) -> i64 {
        self.int_at(&["heartbeat", name], default)
    }

    pub fn current_state_max_chars(&self) -> i64 {
        self.heartbeat_int("current_state_max_chars", 8000)
    }

    pub fn heartbeat_md_max_bytes(&self) -> i64 {
        self.heartbeat_int("heartbeat_md_max_bytes", 8000)
    }

    pub fn recent_dialogue_max_age_hours(&self) -> i64 {
        self.heartbeat_int("recent_dialogue_max_age_hours", 6)
    }

    pub fn human_messages_per_day(&self) -> i64 {
        self.heartbeat_int("human_messages_per_day", 2)
    }

    pub fn digest_max_chars(&self) -> i64 {
        let value = self.heartbeat_int("digest_max_chars", 3000);
        value.clamp(500, 20000)
    }

    pub fn slack_auto_response(&self) -> bool {
        self.bool_at(&["external_messaging", "slack", "auto_response"], false)
    }

    pub fn discord_auto_response(&self) -> bool {
        self.bool_at(&["external_messaging", "discord", "auto_response"], false)
    }

    pub fn default_approver_ids(&self) -> Vec<String> {
        let Some(value) = self.at(&["interaction", "default_approver_ids"]) else {
            return Vec::new();
        };
        let raw: Vec<String> = match value {
            Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            Value::Object(map) => map
                .values()
                .filter_map(|v| v.as_array())
                .flat_map(|items| items.iter())
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        raw
    }

    /// Returns `(slack_user_id, discord_user_id)` for every configured alias.
    pub fn user_aliases(&self) -> Vec<(String, String)> {
        let Some(Value::Object(map)) = self.at(&["external_messaging", "user_aliases"]) else {
            return Vec::new();
        };
        map.values()
            .filter_map(|v| v.as_object())
            .map(|obj| {
                (
                    obj.get("slack_user_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    obj.get("discord_user_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                )
            })
            .collect()
    }

    pub fn workspaces(&self) -> HashMap<String, String> {
        let Some(Value::Object(map)) = self.at(&["workspaces"]) else {
            return HashMap::new();
        };
        map.iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect()
    }

    pub fn cron_skill_config(&self) -> CronSkillConfig {
        CronSkillConfig {
            max_skill_chars: self
                .int_at(&["skills", "cron", "max_skill_chars"], 6000)
                .max(0) as usize,
            max_total_chars: self
                .int_at(&["skills", "cron", "max_total_chars"], 12000)
                .max(0) as usize,
            allow_warn_caution: self.bool_at(&["skills", "cron", "allow_warn_caution"], false),
            allow_destructive: self.bool_at(&["skills", "cron", "allow_destructive"], false),
            allow_external_send: self.bool_at(&["skills", "cron", "allow_external_send"], false),
        }
    }

    pub fn external_skill_roots(&self) -> Vec<ExternalSkillRoot> {
        match self.at(&["skills", "external_roots"]) {
            Some(Value::Array(items)) => parse_external_roots_array(items),
            Some(_) => Vec::new(),
            None => default_external_skill_roots(),
        }
    }

    /// Resolve the heartbeat harness profile (`lean` or `full`) following v1's
    /// model-selection plus `models.json` matching rules.
    pub fn heartbeat_harness_profile(&self, data_dir: &Path, anima_dir: &Path) -> String {
        let anima_name = anima_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let base_model = self
            .at(&["animas", anima_name, "model"])
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let base_model = if base_model.is_empty() {
            self.str_at(&["anima_defaults", "model"])
                .unwrap_or_else(|| "claude-sonnet-5-5".to_string())
        } else {
            base_model
        };
        let background_model = self
            .str_at(&["anima_defaults", "background_model"])
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.str_at(&["heartbeat", "default_model"])
                    .unwrap_or_default()
            });
        let model = if background_model.is_empty() {
            base_model
        } else {
            background_model
        };
        resolve_harness_profile(data_dir, &model)
    }

    pub fn locale(&self) -> String {
        self.str_at(&["locale"]).unwrap_or_else(|| "ja".to_string())
    }
}

#[derive(Clone, Debug)]
pub struct CronSkillConfig {
    pub max_skill_chars: usize,
    pub max_total_chars: usize,
    pub allow_warn_caution: bool,
    pub allow_destructive: bool,
    pub allow_external_send: bool,
}

pub use crate::rt::skills::index::ExternalSkillRoot;

/// v1 `resolve_harness_profile`: strip an optional engine prefix and match the
/// model string against `data_dir/models.json` wildcard patterns.
pub fn resolve_harness_profile(data_dir: &Path, model: &str) -> String {
    let mut name = model.trim().to_string();
    if name.len() >= 2 && name.as_bytes()[1] == b':' {
        name = name.chars().skip(2).collect::<String>();
    }
    let name = name.trim();
    if name.is_empty() {
        return "full".to_string();
    }
    let models = load_models_json(data_dir);
    match match_models_json(&models, name) {
        Some(entry) => entry
            .get("harness_profile")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| s == "lean" || s == "full")
            .unwrap_or_else(|| "full".to_string()),
        None => "full".to_string(),
    }
}

fn load_models_json(data_dir: &Path) -> Vec<(String, Value)> {
    let path = data_dir.join("models.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    obj.iter()
        .filter(|(_, v)| v.is_object())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn match_models_json(entries: &[(String, Value)], name: &str) -> Option<Value> {
    if let Some((_, value)) = entries.iter().find(|(pattern, _)| pattern == name) {
        return Some(value.clone());
    }
    let mut wildcard: Vec<&(String, Value)> = entries
        .iter()
        .filter(|(pattern, _)| pattern.contains(['*', '?', '[']))
        .collect();
    wildcard.sort_by_key(|(pattern, _)| pattern_specificity(pattern));
    wildcard
        .into_iter()
        .find(|(pattern, _)| fnmatch_casefold(pattern, name))
        .map(|(_, value)| value.clone())
}

fn pattern_specificity(pattern: &str) -> (i32, i32, i32) {
    let first_wild = pattern.find(['*', '?', '[']);
    match first_wild {
        None => (0, 0, -(pattern.chars().count() as i32)),
        Some(idx) => (1, -(idx as i32), -(pattern.chars().count() as i32)),
    }
}

/// Minimal fnmatch equivalent supporting `*`, `?` and `[abc]`/`[!abc]` classes.
pub fn fnmatch_casefold(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    fnmatch_chars(&p, 0, &t, 0)
}

fn fnmatch_chars(p: &[char], pi: usize, t: &[char], ti: usize) -> bool {
    if pi == p.len() {
        return ti == t.len();
    }
    match p[pi] {
        '*' => {
            if fnmatch_chars(p, pi + 1, t, ti) {
                return true;
            }
            ti < t.len() && fnmatch_chars(p, pi, t, ti + 1)
        }
        '?' => ti < t.len() && fnmatch_chars(p, pi + 1, t, ti + 1),
        '[' => {
            if ti >= t.len() {
                return false;
            }
            if let Some((matched, next)) = match_class(p, pi, t[ti]) {
                matched && fnmatch_chars(p, next, t, ti + 1)
            } else {
                t[ti] == '[' && fnmatch_chars(p, pi + 1, t, ti + 1)
            }
        }
        ch => ti < t.len() && t[ti] == ch && fnmatch_chars(p, pi + 1, t, ti + 1),
    }
}

fn match_class(p: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negate = i < p.len() && (p[i] == '!' || p[i] == '^');
    if negate {
        i += 1;
    }
    let mut matched = false;
    let first = i;
    while i < p.len() {
        if p[i] == ']' && i > first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if p[i] <= ch && ch <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

/// Default workspace alias from `anima_dir/status.json` (missing/invalid => "").
pub fn default_workspace_alias(anima_dir: &Path) -> String {
    let path = anima_dir.join("status.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return String::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return String::new();
    };
    value
        .as_object()
        .and_then(|obj| obj.get("default_workspace"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// v1 `resolve_workspace`.  Returns the resolved directory path or None.
pub fn resolve_workspace(config: &Config, alias_or_path: &str) -> Option<PathBuf> {
    if alias_or_path.trim().is_empty() {
        return None;
    }
    let registry = config.workspaces();
    let hash_of = |path: &str| -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(path.as_bytes());
        let digest = h.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        hex[..8].to_string()
    };
    if let Some((alias_part, hash_part)) = alias_or_path.rsplit_once('#') {
        for (reg_alias, reg_path) in &registry {
            if reg_alias == alias_part && hash_of(reg_path) == hash_part {
                let p = PathBuf::from(reg_path);
                return if p.is_dir() { Some(p) } else { None };
            }
        }
    }
    if let Some(reg_path) = registry.get(alias_or_path) {
        let p = PathBuf::from(reg_path);
        return if p.is_dir() { Some(p) } else { None };
    }
    let needle: String = alias_or_path
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    if !needle.is_empty() {
        let matches: Vec<&String> = registry
            .iter()
            .filter(|(a, _)| {
                let norm: String = a
                    .to_lowercase()
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect();
                norm == needle
            })
            .map(|(a, _)| a)
            .collect();
        if matches.len() == 1 {
            let reg_path = &registry[matches[0]];
            let p = PathBuf::from(reg_path);
            return if p.is_dir() { Some(p) } else { None };
        }
        if matches.len() > 1 {
            return None;
        }
    }
    for reg_path in registry.values() {
        if hash_of(reg_path) == alias_or_path {
            let p = PathBuf::from(reg_path);
            return if p.is_dir() { Some(p) } else { None };
        }
    }
    if let Some(expanded) = expand_tilde(alias_or_path)
        && expanded.is_absolute()
        && expanded.is_dir()
    {
        return Some(expanded);
    }
    None
}

fn expand_tilde(input: &str) -> Option<PathBuf> {
    if input == "~" || input.starts_with("~/") {
        let home = std::env::var_os("HOME")?;
        let rest = input.strip_prefix("~").unwrap_or("");
        let mut path = PathBuf::from(home);
        if !rest.is_empty() {
            path.push(rest.trim_start_matches('/'));
        }
        Some(path)
    } else {
        Some(PathBuf::from(input))
    }
}

/// Resolve default workspace from status.json.  Returns (resolved, alias).
/// On resolution failure returns (None, alias) like v1; missing/empty returns
/// (None, "").
pub fn resolve_default_workspace(config: &Config, anima_dir: &Path) -> (Option<PathBuf>, String) {
    let alias = default_workspace_alias(anima_dir);
    if alias.is_empty() {
        return (None, String::new());
    }
    let resolved = resolve_workspace(config, &alias);
    (resolved, alias)
}

/// Parse an ISO string using the app offset (helper for callers).
pub fn parse_iso(value: &str, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    parse_timestamp(value, offset)
}
