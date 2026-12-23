//! Chat model override validation.
use super::*;

fn read_models_json(root: &FsPath) -> IndexMap<String, Map<String, Value>> {
    let mut out = IndexMap::new();
    let Ok(raw) = std::fs::read_to_string(root.join("models.json")) else {
        return out;
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    for (k, v) in obj {
        if let Value::Object(m) = v {
            out.insert(k, m);
        }
    }
    out
}

fn glob_match(pattern: &str, name: &str) -> bool {
    fn m(p: &[char], n: &[char]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        match p[0] {
            '*' => m(&p[1..], n) || (!n.is_empty() && m(p, &n[1..])),
            '?' => !n.is_empty() && m(&p[1..], &n[1..]),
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
                    let mut i = start;
                    while i < close_index {
                        if i + 2 < close_index && p[i + 1] == '-' {
                            if n[0] >= p[i] && n[0] <= p[i + 2] {
                                matched = true;
                            }
                            i += 3;
                        } else {
                            if p[i] == n[0] {
                                matched = true;
                            }
                            i += 1;
                        }
                    }
                    if matched == negate {
                        return false;
                    }
                    m(&p[close_index + 1..], &n[1..])
                } else {
                    n.first() == Some(&'[') && m(&p[1..], &n[1..])
                }
            }
            ch => !n.is_empty() && n[0] == ch && m(&p[1..], &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    m(&p, &n)
}

fn specificity(pattern: &str) -> (i32, i32, i32) {
    let chars: Vec<char> = pattern.chars().collect();
    if !chars.iter().any(|c| matches!(c, '*' | '?' | '[')) {
        return (0, 0, -(chars.len() as i32));
    }
    let prefix = chars
        .iter()
        .position(|c| matches!(c, '*' | '?' | '['))
        .unwrap_or(chars.len());
    (1, -(prefix as i32), -(chars.len() as i32))
}

fn match_table(model: &str, table: &IndexMap<String, String>) -> Option<String> {
    if let Some(v) = table.get(model) {
        return Some(v.to_uppercase());
    }
    let mut wild: Vec<&str> = table
        .keys()
        .map(String::as_str)
        .filter(|p| p.chars().any(|c| matches!(c, '*' | '?' | '[')))
        .collect();
    wild.sort_by_key(|p| specificity(p));
    for p in wild {
        if glob_match(p, model) {
            return Some(table[p].to_uppercase());
        }
    }
    None
}

fn models_json_entry_for(root: &FsPath, model: &str) -> Option<Map<String, Value>> {
    let entries = read_models_json(root);
    if let Some(e) = entries.get(model) {
        return Some(e.clone());
    }
    let mut wild: Vec<(&str, &Map<String, Value>)> = entries
        .iter()
        .filter(|(p, _)| p.chars().any(|c| matches!(c, '*' | '?' | '[')))
        .map(|(p, v)| (p.as_str(), v))
        .collect();
    wild.sort_by_key(|(p, _)| specificity(p));
    for (p, v) in wild {
        if glob_match(p, model) {
            return Some(v.clone());
        }
    }
    None
}

fn mode_for_model(root: &FsPath, config: &crate::rt::config::Config, model: &str) -> String {
    if let Some(e) = models_json_entry_for(root, model)
        && let Some(mode) = e.get("mode").and_then(Value::as_str)
        && !mode.is_empty()
    {
        let normalized = crate::rt::config::normalise_mode(mode).to_lowercase();
        if ["s", "c", "d", "g", "x", "y", "a"].contains(&normalized.as_str()) {
            return normalized;
        }
    }
    if !config.model_modes.is_empty()
        && let Some(v) = match_table(model, &config.model_modes)
    {
        let normalized = crate::rt::config::normalise_mode(&v).to_lowercase();
        if ["s", "c", "d", "g", "x", "y", "a"].contains(&normalized.as_str()) {
            return normalized;
        }
    }
    let defaults: IndexMap<String, String> = crate::rt::config::DEFAULT_MODEL_MODE_PATTERNS
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if let Some(v) = match_table(model, &defaults) {
        return v.to_lowercase();
    }
    "a".into()
}

fn parse_override(
    root: &FsPath,
    config: &crate::rt::config::Config,
    entry: &str,
) -> Option<(String, String)> {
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
    let mode = mode_for_model(root, config, value);
    if !["s", "c", "d", "g", "x", "y", "a"].contains(&mode.as_str()) {
        return None;
    }
    Some((mode, value.to_string()))
}

fn can_build_override(
    root: &FsPath,
    config: &crate::rt::config::Config,
    mode: &str,
    model: &str,
) -> bool {
    let mode = mode.to_uppercase();
    if ["C", "D", "G", "X", "Y"].contains(&mode.as_str()) {
        return true;
    }
    // v1: a matching models.json entry with a string credential wins even when
    // that string is empty; family resolution is skipped in that case.
    let mut name: Option<String> = models_json_entry_for(root, model).and_then(|e| {
        e.get("credential")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    if name.is_none() {
        let family = model_family(model);
        let rest = model.split_once('/').map(|(_, r)| r).unwrap_or(model);
        if family == "openai" && rest.starts_with("deepseek-") {
            name = config
                .anima_defaults
                .background_credential
                .clone()
                .filter(|s| !s.is_empty());
        } else {
            name = family_credential(family).or_else(|| {
                family_credential(&crate::rt::runtime::fallback::provider_family_of(model))
            });
        }
    }
    if name.as_deref().is_none_or(str::is_empty) && mode == "S" {
        name = Some("anthropic".into());
    }
    let Some(name) = name else {
        return false;
    };
    let Some(cred) = config.credentials.get(&name) else {
        return false;
    };
    !(mode == "S" && (cred.r#type == "openai" || cred.r#type == "codex_login"))
}

use crate::rt::model_discovery::{family_credential, model_family};

pub fn validate_chat_model_with_env(
    root: &FsPath,
    anima_name: &str,
    requested: Option<&str>,
    env: &dyn crate::rt::cli_env::CliEnv,
) -> Option<String> {
    let requested = requested?;
    if requested.trim().is_empty() {
        return None;
    }
    let model = requested.trim();
    let len = model.chars().count();
    if len > 128 {
        return Some(format!(
            "model too long ({len} chars, max 128): {}...",
            slice_chars(model, 64)
        ));
    }
    let config = crate::rt::config::load_config(Some(root)).unwrap_or_default();
    let mut allowed = crate::rt::model_discovery::discovered_model_ids(root, &config, env, false);
    // Expand with the target anima's model config (v1 load_model_config).
    let anima_dir = root.join("animas").join(anima_name);
    if let Ok(mc) = crate::rt::config::load_model_config_in(root, &anima_dir) {
        for value in [Some(mc.model.clone()), mc.background_model.clone()]
            .into_iter()
            .flatten()
        {
            if !value.is_empty() {
                allowed.insert(value);
            }
        }
        for fb in mc
            .fallback_models
            .iter()
            .cloned()
            .chain(mc.fallback_model.clone())
        {
            if fb.is_empty() {
                continue;
            }
            if let Some((head, tail)) = fb.split_once(':')
                && head.chars().count() == 1
                && !tail.is_empty()
            {
                allowed.insert(tail.to_string());
            }
            allowed.insert(fb);
        }
    }
    let mut check = model.to_string();
    if let Some((head, tail)) = model.split_once(':')
        && head.chars().count() == 1
        && !tail.is_empty()
    {
        check = tail.to_string();
    }
    if !allowed.contains(&check) {
        return Some(format!("unknown model override '{model}'"));
    }
    let Some((mode, mdl)) = parse_override(root, &config, model) else {
        return Some(format!("unparseable model override '{model}'"));
    };
    if !can_build_override(root, &config, &mode, &mdl) {
        return Some(format!(
            "no credential configured for model override '{model}'"
        ));
    }
    None
}

pub fn validate_chat_model(
    root: &FsPath,
    anima_name: &str,
    requested: Option<&str>,
) -> Option<String> {
    validate_chat_model_with_env(
        root,
        anima_name,
        requested,
        &crate::rt::cli_env::PROCESS_CLI,
    )
}
