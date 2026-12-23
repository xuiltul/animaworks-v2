//! Dynamic model discovery ported from v1 `core/config/model_discovery.py` and
//! `model_catalog.py`: available-model listing, configured entries, static fallback,
//! and override id validation. Probes use the injectable `CliEnv` so tests never
//! touch the process environment; the catalog is cached for 300 seconds.
use super::cli_env::CliEnv;
use super::cli_tools;
use crate::rt::config::{Config, resolve_execution_mode_in};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub const CACHE_TTL_SECONDS: f64 = 300.0;

/// Static compatibility catalog shared by discovery's fallback and chat validation.
pub const KNOWN_MODELS: &[(&str, &str)] = &[
    ("claude-haiku-4-5", "S"),
    ("openai/gpt-4o-mini", "A"),
    ("openai/o3", "A"),
    ("openai/o4-mini", "A"),
    ("deepseek/deepseek-chat", "A"),
    ("openai/deepseek-v4-flash", "A"),
    ("openai/deepseek-v4-flash-0731", "A"),
    ("gemini/gemini-2.5-flash", "G"),
    ("claude-opus-5-5", "S"),
    ("claude-sonnet-5-5", "S"),
    ("claude-haiku-4-5-20251001", "S"),
    ("claude-opus-4-6", "S"),
    ("claude-sonnet-4-6", "S"),
    ("claude-opus-4-5-20251101", "S"),
    ("claude-opus-4-1-20250805", "S"),
    ("claude-sonnet-4-5-20250929", "S"),
    ("claude-sonnet-4-20250514", "S"),
    ("openai/gpt-4.1", "A"),
    ("openai/gpt-4.1-mini", "A"),
    ("openai/gpt-4.1-nano", "A"),
    ("openai/gpt-4o", "A"),
    ("openai/o3-2025-04-16", "A"),
    ("openai/o4-mini-2025-04-16", "A"),
    ("azure/gpt-4.1-mini", "A"),
    ("azure/gpt-4.1", "A"),
    ("google/gemini-2.5-pro", "A"),
    ("google/gemini-2.5-flash", "A"),
    ("google/gemini-2.5-flash-lite", "A"),
    ("vertex_ai/gemini-2.5-flash", "A"),
    ("vertex_ai/gemini-2.5-pro", "A"),
    ("xai/grok-4", "A"),
    ("xai/grok-3-beta", "A"),
    ("xai/grok-3-mini-beta", "A"),
    ("ollama/qwen3.5:9b", "A"),
    ("openai/gemma4-26b-a4b", "A"),
    ("ollama/glm-4.7", "A"),
    ("ollama/qwen3:14b", "A"),
    ("ollama/qwen3:30b", "A"),
    ("ollama/qwen3:32b", "A"),
    ("codex/gpt-5.4", "C"),
    ("codex/gpt-5.4-mini", "C"),
    ("codex/gpt-5.3-codex", "C"),
    ("codex/o4-mini", "C"),
    ("codex/o3", "C"),
    ("codex/gpt-4.1", "C"),
    ("grok/grok-4.5", "X"),
    ("grok/grok-composer-2.5-fast", "X"),
    ("agy/gemini-4-argon", "Y"),
    ("agy/gemini-3.8-flash-medium", "Y"),
    ("ollama/gemma3:4b", "A"),
    ("ollama/gemma3:12b", "A"),
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub label: String,
    pub credential: String,
    pub mode: String,
    pub model: String,
    pub group: String,
    pub note: String,
    pub source: String,
}

pub fn model_family(model: &str) -> &str {
    if model.starts_with("claude-") || model == "claude" {
        return "claude";
    }
    if let Some((prefix, _)) = model.split_once('/') {
        return prefix;
    }
    model
}

pub fn family_credential(name: &str) -> Option<String> {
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

struct CacheEntry {
    at: Instant,
    models: Vec<DiscoveredModel>,
}

static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

fn cache_map() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_cache() {
    cache_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

pub fn parse_codex_models(raw: &str) -> Vec<(String, String)> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(entries) = value.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String, i64)> = Vec::new();
    for item in entries {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let slug = obj
            .get("slug")
            .map(|v| value_to_string(v).trim().to_string())
            .unwrap_or_default();
        if slug.is_empty() {
            continue;
        }
        let visibility = obj
            .get("visibility")
            .map(|v| value_to_string(v).trim().to_string())
            .unwrap_or_default();
        if visibility != "list" {
            continue;
        }
        let priority = obj.get("priority").map(python_int_or_zero).unwrap_or(0);
        let label = obj
            .get("display_name")
            .map(|v| value_to_string(v).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| slug.clone());
        out.push((slug, label, priority));
    }
    out.sort_by_key(|(_, _, p)| *p);
    out.into_iter().map(|(s, l, _)| (s, l)).collect()
}

fn value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::Bool(true) => "True".to_string(),
        serde_json::Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

fn python_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

fn python_int_or_zero(value: &serde_json::Value) -> i64 {
    if !python_truthy(value) {
        return 0;
    }
    match value {
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else {
                n.as_f64()
                    .map(|f| if f.is_finite() { f.trunc() as i64 } else { 0 })
                    .unwrap_or(0)
            }
        }
        serde_json::Value::String(s) => s.trim().replace('_', "").parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn python_str_or_empty(value: Option<&serde_json::Value>) -> String {
    match value {
        None => String::new(),
        Some(v) if !python_truthy(v) => String::new(),
        Some(v) => value_to_string(v),
    }
}

pub fn parse_grok_models(text: &str) -> Vec<String> {
    let mut models = Vec::new();
    let mut in_available = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with("Available models:") {
            in_available = true;
            continue;
        }
        if !in_available {
            continue;
        }
        if (stripped.starts_with('*') || stripped.starts_with('-')) && stripped.contains(' ') {
            let mut parts = stripped.split_whitespace();
            let _bullet = parts.next();
            if let Some(name) = parts.next() {
                models.push(name.to_string());
            }
        } else if !stripped.is_empty() {
            break;
        }
    }
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|m| seen.insert(m.clone()))
        .collect()
}

pub fn parse_agy_models(text: &str) -> Vec<String> {
    let prefixes = ["gemini-", "claude-", "gpt-oss-"];
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        for raw_token in line.replace('|', " ").split_whitespace() {
            let token = raw_token.trim_matches(|c: char| "`'\"*,;:()[].".contains(c));
            if !prefixes.iter().any(|p| token.starts_with(p)) || !seen.insert(token.to_string()) {
                continue;
            }
            models.push(token.to_string());
        }
    }
    models
}

pub fn parse_claude_help(help_text: &str) -> Vec<String> {
    let lines: Vec<&str> = help_text.lines().collect();
    let Some(idx) = lines.iter().position(|line| {
        let stripped = line.trim();
        stripped.starts_with("--model") && stripped.contains("<model>")
    }) else {
        return Vec::new();
    };
    let mut block = lines[idx].to_string();
    for line in &lines[idx + 1..] {
        let stripped = line.trim();
        if stripped.starts_with("--") {
            break;
        }
        block.push(' ');
        block.push_str(stripped);
    }
    let marker = "an alias for the latest model";
    let Some(pos) = block.find(marker) else {
        return Vec::new();
    };
    let tail = &block[pos..];
    let Some(start) = tail.find('(') else {
        return Vec::new();
    };
    let Some(end_rel) = tail[start..].find(')') else {
        return Vec::new();
    };
    let inside = &tail[start + 1..start + end_rel];
    let mut out = Vec::new();
    let mut chars = inside.chars();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut token = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == '\'' {
                closed = true;
                break;
            }
            token.push(next);
        }
        if closed && !token.is_empty() {
            out.push(token);
        }
    }
    out
}

fn http_get_models(env: &dyn CliEnv, base_url: &str, api_key: &str) -> Vec<String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let auth = format!("Bearer {api_key}");
    let Some(body) = env.http_get(&url, &[("Authorization", auth.as_str())]) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Vec::new();
    };
    let mut ids = BTreeSet::new();
    let Some(data) = value.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    for item in data {
        let Some(obj) = item.as_object() else {
            return Vec::new();
        };
        if let Some(id) = obj.get("id").filter(|v| python_truthy(v)) {
            ids.insert(value_to_string(id).trim().to_string());
        }
    }
    ids.into_iter().collect()
}

fn normalize_ollama_base_url(config: &Config) -> Option<String> {
    let configured = match config.extra.get("local_llm") {
        None => "http://127.0.0.1:11434",
        Some(local) => {
            let obj = local.as_object()?;
            match obj.get("base_url") {
                None => "http://127.0.0.1:11434",
                Some(v) => v.as_str()?,
            }
        }
    };
    let mut normalized = configured.trim().to_string();
    if normalized.is_empty() {
        normalized = "http://127.0.0.1:11434".to_string();
    }
    normalized = normalized.trim_end_matches('/').to_string();
    if normalized.ends_with("/v1") {
        normalized = normalized
            .trim_end_matches("/v1")
            .trim_end_matches('/')
            .to_string();
    }
    Some(normalized)
}

fn normalize_ollama_model_name(model: &str) -> String {
    let normalized = model.trim();
    if normalized.is_empty() {
        return String::new();
    }
    if normalized.starts_with("ollama/") {
        normalized.to_string()
    } else {
        format!("ollama/{normalized}")
    }
}

fn list_ollama_models(env: &dyn CliEnv, base_url: &str) -> Vec<String> {
    let url = format!("{base_url}/api/tags");
    let Some(body) = env.http_get(&url, &[]) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Vec::new();
    };
    let mut names = BTreeSet::new();
    let Some(items) = value.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            return Vec::new();
        };
        if let Some(name) = obj.get("name").filter(|v| python_truthy(v)) {
            let name = value_to_string(name);
            let norm = normalize_ollama_model_name(&name);
            if !norm.is_empty() {
                names.insert(norm);
            }
        }
    }
    names.into_iter().collect()
}

fn model_credential_available(
    root: &Path,
    config: &Config,
    env: &dyn CliEnv,
    model: &str,
    mode: &str,
    codex_login: Option<bool>,
    grok_login: Option<bool>,
) -> bool {
    let mode = mode.to_uppercase();
    if mode == "C" {
        let login = codex_login.unwrap_or_else(|| cli_tools::is_codex_login_available(env));
        if login {
            return true;
        }
    }
    if mode == "X" {
        return grok_login.unwrap_or_else(|| cli_tools::is_grok_authenticated(env));
    }
    if mode == "Y" {
        return cli_tools::is_agy_cli_available(env);
    }
    let family = model_family(model);
    let mut provider = family_credential(family).unwrap_or_else(|| family.to_string());
    if provider == "gemini"
        && !config.credentials.contains_key("gemini")
        && config.credentials.contains_key("google")
    {
        provider = "google".to_string();
    }
    let _ = root;
    config.credentials.get(&provider).is_some_and(|c| {
        !c.api_key.is_empty() || matches!(c.r#type.as_str(), "claude_code_login" | "codex_login")
    })
}

fn parse_fallback_entry_in(root: &Path, config: &Config, entry: &str) -> Option<(String, String)> {
    let value = entry.trim();
    if value.is_empty() || value.starts_with(':') {
        return None;
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        let mode = crate::rt::config::normalise_mode(&chars[0].to_string()).to_lowercase();
        let model: String = chars[2..].iter().collect();
        let model = model.trim().to_string();
        if !["s", "c", "d", "g", "x", "y", "a"].contains(&mode.as_str()) || model.is_empty() {
            return None;
        }
        return Some((mode, model));
    }
    let mode = resolve_execution_mode_in(config, value, None, root).to_lowercase();
    if !["s", "c", "d", "g", "x", "y", "a"].contains(&mode.as_str()) {
        return None;
    }
    Some((mode, value.to_string()))
}

#[derive(Debug, Clone)]
struct ConfiguredEntry {
    id: String,
    label: String,
    credential: String,
    mode: String,
    origin: &'static str,
}

fn configured_model_entries(root: &Path, config: &Config) -> Vec<ConfiguredEntry> {
    let mut entries = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(root.join("models.json"))
        && let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        for (model, value) in obj {
            if model.chars().any(|c| matches!(c, '*' | '?' | '[')) {
                continue;
            }
            let Some(data) = value.as_object() else {
                continue;
            };
            entries.push(ConfiguredEntry {
                id: model.clone(),
                label: model,
                credential: python_str_or_empty(data.get("credential")),
                mode: python_str_or_empty(data.get("mode")),
                origin: "catalog",
            });
        }
    }
    let mut values: Vec<String> = Vec::new();
    if !config.anima_defaults.model.is_empty() {
        values.push(config.anima_defaults.model.clone());
    }
    if let Some(v) = &config.anima_defaults.background_model
        && !v.is_empty()
    {
        values.push(v.clone());
    }
    if let Some(v) = &config.anima_defaults.fallback_model
        && !v.is_empty()
    {
        values.push(v.clone());
    }
    values.extend(
        config
            .anima_defaults
            .fallback_models
            .iter()
            .filter(|s| !s.is_empty())
            .cloned(),
    );
    for item in config.animas.values() {
        if let Some(v) = &item.model
            && !v.is_empty()
        {
            values.push(v.clone());
        }
    }
    for value in values {
        let Some((mode, model)) = parse_fallback_entry_in(root, config, &value) else {
            continue;
        };
        entries.push(ConfiguredEntry {
            id: model.clone(),
            label: model,
            credential: String::new(),
            mode: mode.to_uppercase(),
            origin: "anima",
        });
    }
    entries
}

fn static_fallback(root: &Path, config: &Config, env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    let codex_login = cli_tools::is_codex_login_available(env);
    let grok_login = cli_tools::is_grok_authenticated(env);
    let mut models: Vec<ConfiguredEntry> = Vec::new();
    let mut seen = HashSet::new();
    for (model_name, mode) in KNOWN_MODELS {
        let family = model_family(model_name);
        let mut provider = family_credential(family).unwrap_or_else(|| family.to_string());
        if provider == "gemini"
            && !config.credentials.contains_key("gemini")
            && config.credentials.contains_key("google")
        {
            provider = "google".to_string();
        }
        let available = model_credential_available(
            root,
            config,
            env,
            model_name,
            mode,
            Some(codex_login),
            Some(grok_login),
        );
        if !available || !seen.insert(model_name.to_string()) {
            continue;
        }
        models.push(ConfiguredEntry {
            id: model_name.to_string(),
            label: model_name
                .strip_prefix("openai/")
                .unwrap_or(model_name)
                .to_string(),
            credential: provider,
            mode: mode.to_string(),
            origin: "static",
        });
    }
    // Merge configured overrides without discarding already-listed IDs/order.
    let mut by_id: indexmap::IndexMap<String, ConfiguredEntry> =
        models.into_iter().map(|e| (e.id.clone(), e)).collect();
    for entry in configured_model_entries(root, config) {
        match by_id.get_mut(&entry.id) {
            Some(existing) => {
                if !entry.label.is_empty() {
                    existing.label = entry.label;
                }
                if !entry.credential.is_empty() {
                    existing.credential = entry.credential;
                }
                if !entry.mode.is_empty() {
                    existing.mode = entry.mode;
                }
            }
            None => {
                by_id.insert(entry.id.clone(), entry);
            }
        }
    }
    by_id
        .into_values()
        .filter(|entry| !entry.id.is_empty())
        .map(|entry| {
            let explicit = (!entry.mode.is_empty()).then_some(entry.mode.as_str());
            let mode = resolve_execution_mode_in(config, &entry.id, explicit, root).to_lowercase();
            DiscoveredModel {
                id: format!("{mode}:{}", entry.id),
                label: entry.label,
                credential: String::new(),
                mode,
                model: entry.id.clone(),
                group: entry.credential,
                note: String::new(),
                source: "static".to_string(),
            }
        })
        .collect()
}

fn dedupe_and_sort(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    let mut seen = HashSet::new();
    let mut result: Vec<DiscoveredModel> = models
        .into_iter()
        .filter(|m| seen.insert(m.id.clone()))
        .collect();
    let group_order = |name: &str| -> i32 {
        match name {
            "Claude" => 0,
            "Codex" => 1,
            "Grok" => 2,
            "Antigravity" => 3,
            "Ollama" => 4,
            _ => 100,
        }
    };
    result.sort_by(|a, b| {
        group_order(&a.group)
            .cmp(&group_order(&b.group))
            .then_with(|| a.group.cmp(&b.group))
    });
    result
}

fn discover_uncached(root: &Path, config: &Config, env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    let mut merged: Vec<DiscoveredModel> = Vec::new();
    merged.extend(probe_codex(env));
    merged.extend(probe_grok(env));
    merged.extend(probe_agy(env));
    merged.extend(probe_claude(env));
    merged.extend(probe_openai_compatible(config, env));
    merged.extend(probe_ollama(root, config, env));
    let mut result = dedupe_and_sort(merged);
    if result.is_empty() {
        return dedupe_and_sort(static_fallback(root, config, env));
    }
    let cli_listed_modes: HashSet<String> = result
        .iter()
        .filter(|m| matches!(m.mode.as_str(), "c" | "x" | "y"))
        .map(|m| m.mode.clone())
        .collect();
    let mut configured = Vec::new();
    for entry in configured_model_entries(root, config) {
        let model = entry.id.clone();
        let explicit = (!entry.mode.is_empty()).then_some(entry.mode.as_str());
        let mode = resolve_execution_mode_in(config, &model, explicit, root).to_lowercase();
        if entry.origin == "catalog"
            && (cli_listed_modes.contains(&mode)
                || !model_credential_available(root, config, env, &model, &mode, None, None))
        {
            continue;
        }
        let group = if entry.credential.is_empty() {
            "Configured".to_string()
        } else {
            entry.credential.clone()
        };
        configured.push(DiscoveredModel {
            id: format!("{mode}:{model}"),
            label: entry.label.clone(),
            credential: String::new(),
            mode: mode.clone(),
            model,
            group,
            note: String::new(),
            source: "configured".to_string(),
        });
    }
    result.extend(configured);
    dedupe_and_sort(result)
}

fn probe_codex(env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    if !cli_tools::is_codex_login_available(env) {
        return Vec::new();
    }
    let Some(executable) = cli_tools::codex_executable(env) else {
        return Vec::new();
    };
    let Some(result) = env.run(&executable, &["debug", "models"]) else {
        return Vec::new();
    };
    parse_codex_models(&result.stdout)
        .into_iter()
        .map(|(slug, label)| DiscoveredModel {
            id: format!("c:codex/{slug}"),
            label,
            credential: String::new(),
            mode: "c".to_string(),
            model: format!("codex/{slug}"),
            group: "Codex".to_string(),
            note: String::new(),
            source: "codex-cli".to_string(),
        })
        .collect()
}

fn probe_grok(env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    if !cli_tools::is_grok_authenticated(env) {
        return Vec::new();
    }
    let Some(executable) = cli_tools::grok_executable(env) else {
        return Vec::new();
    };
    let Some(result) = env.run(&executable, &["models"]) else {
        return Vec::new();
    };
    parse_grok_models(&result.combined())
        .into_iter()
        .map(|name| DiscoveredModel {
            id: format!("x:grok/{name}"),
            label: name.clone(),
            credential: String::new(),
            mode: "x".to_string(),
            model: format!("grok/{name}"),
            group: "Grok".to_string(),
            note: String::new(),
            source: "grok-cli".to_string(),
        })
        .collect()
}

fn probe_agy(env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    let Some(executable) = env.which("agy") else {
        return Vec::new();
    };
    let exe = executable.to_string_lossy().into_owned();
    let Some(result) = env.run(&exe, &["models"]) else {
        return Vec::new();
    };
    parse_agy_models(&result.combined())
        .into_iter()
        .map(|name| DiscoveredModel {
            id: format!("y:agy/{name}"),
            label: name.clone(),
            credential: String::new(),
            mode: "y".to_string(),
            model: format!("agy/{name}"),
            group: "Antigravity".to_string(),
            note: String::new(),
            source: "agy-cli".to_string(),
        })
        .collect()
}

fn probe_claude(env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    if env.which("claude").is_none() {
        return Vec::new();
    }
    let Some(result) = env.run("claude", &["--help"]) else {
        return Vec::new();
    };
    parse_claude_help(&result.combined())
        .into_iter()
        .map(|alias| DiscoveredModel {
            id: format!("s:{alias}"),
            label: alias.clone(),
            credential: String::new(),
            mode: "s".to_string(),
            model: alias,
            group: "Claude".to_string(),
            note: String::new(),
            source: "claude-cli".to_string(),
        })
        .collect()
}

fn probe_openai_compatible(config: &Config, env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    let mut out = Vec::new();
    for (name, cred) in &config.credentials {
        let base = cred
            .base_url
            .as_deref()
            .unwrap_or("")
            .trim()
            .trim_end_matches('/')
            .to_string();
        let api_key = cred.api_key.trim();
        if base.is_empty() || api_key.is_empty() {
            continue;
        }
        if base.contains("openai.azure.com") || base.contains("api.aws") {
            continue;
        }
        for model in http_get_models(env, &base, api_key) {
            out.push(DiscoveredModel {
                id: format!("a:openai/{model}"),
                label: model.clone(),
                credential: String::new(),
                mode: "a".to_string(),
                model: format!("openai/{model}"),
                group: name.to_string(),
                note: String::new(),
                source: "openai-compatible".to_string(),
            });
        }
    }
    out
}

fn probe_ollama(root: &Path, config: &Config, env: &dyn CliEnv) -> Vec<DiscoveredModel> {
    let Some(base_url) = normalize_ollama_base_url(config) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in list_ollama_models(env, &base_url) {
        let norm = normalize_ollama_model_name(&name);
        let bare = norm.strip_prefix("ollama/").unwrap_or(&norm).to_string();
        let mode = resolve_execution_mode_in(config, &norm, None, root).to_lowercase();
        out.push(DiscoveredModel {
            id: format!("{mode}:{norm}"),
            label: bare,
            credential: String::new(),
            mode,
            model: norm,
            group: "Ollama".to_string(),
            note: String::new(),
            source: "ollama".to_string(),
        });
    }
    out
}

pub fn discover_models(
    root: &Path,
    config: &Config,
    env: &dyn CliEnv,
    refresh: bool,
) -> Vec<DiscoveredModel> {
    let key = format!("{}:{}", env.cache_key(), root.display());
    let now = Instant::now();
    if !refresh {
        let guard = cache_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&key)
            && now.duration_since(entry.at).as_secs_f64() <= CACHE_TTL_SECONDS
        {
            return entry.models.clone();
        }
    }
    let models = discover_uncached(root, config, env);
    let mut guard = cache_map().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(
        key,
        CacheEntry {
            at: Instant::now(),
            models: models.clone(),
        },
    );
    models
}

pub fn discovered_model_ids(
    root: &Path,
    config: &Config,
    env: &dyn CliEnv,
    refresh: bool,
) -> HashSet<String> {
    let mut ids = HashSet::new();
    for model in discover_models(root, config, env, refresh) {
        ids.insert(model.id.clone());
        ids.insert(model.model.clone());
        if let Some((_, tail)) = model.model.rsplit_once('/')
            && !tail.is_empty()
        {
            ids.insert(tail.to_string());
        }
    }
    ids
}

pub fn available_models_payload(
    root: &Path,
    config: &Config,
    env: &dyn CliEnv,
    refresh: bool,
) -> serde_json::Value {
    let models = discover_models(root, config, env, refresh);
    let payload: Vec<serde_json::Value> = models
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "label": m.label,
                "credential": m.group.to_lowercase(),
                "mode": m.mode,
                "model": m.model,
                "group": m.group,
                "note": m.note,
                "source": m.source,
            })
        })
        .collect();
    let mut groups = Vec::new();
    let mut seen = HashSet::new();
    for m in &models {
        if seen.insert(m.group.clone()) {
            groups.push(m.group.clone());
        }
    }
    serde_json::json!({
        "models": payload,
        "groups": groups,
        "generated_at": crate::rt::state::format_iso(&crate::rt::state::now_local()),
    })
}
