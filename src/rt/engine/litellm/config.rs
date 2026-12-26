//! LiteLLM engine configuration helpers on top of the runtime foundation.
//!
//! `Config`, credential/config schema types, `ModelConfig`, `load_config` and
//! vault resolution come from `crate::rt::config` / `crate::rt::vault`; this
//! module only adds the v1 LiteLLM-specific model helpers (models.json
//! matching, max_tokens/penalties/context-window resolution and the
//! request-scoped model config resolution used by Mode A).
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::fs;
use std::path::Path;

#[allow(unused_imports)]
pub use crate::rt::config::{
    AnimaDefaults, AnimaModelConfig as AnimaEntry, Config, CredentialConfig as Credential,
    HumanNotificationConfig as HumanNotification, ModelConfig,
    NotificationChannelConfig as NotificationChannel,
};
#[allow(unused_imports)]
pub use crate::rt::vault::{resolve_vault_references, vault_get};

/// Load `DATA/config.json` through the foundation loader (vault references resolved).
pub fn load_config(data_dir: &Path) -> Result<Config> {
    crate::rt::config::load_config(data_dir.join("config.json"))
}

/// Resolve the per-run model configuration (v1 `load_model_config` plus the
/// request overrides supplied by the runtime).
pub fn load_model_config(
    req_model: &str,
    req_credential: Option<&str>,
    req_thinking_effort: Option<&str>,
    anima_dir: &Path,
    config: &Config,
) -> Result<ModelConfig> {
    let anima_name = anima_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let (resolved, _) =
        crate::rt::config::resolve_anima_config(config, anima_name, Some(anima_dir))?;
    let credential_name = req_credential
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| resolved.credential.clone());
    let credential = config.credentials.get(&credential_name).cloned().ok_or_else(|| {
        anyhow!(
            "Credential '{credential_name}' (for anima '{anima_name}') not found in config.credentials"
        )
    })?;
    let model = if req_model.is_empty() {
        resolved.model.clone()
    } else {
        req_model.to_string()
    };
    Ok(ModelConfig {
        model,
        max_tokens: resolved.max_tokens.max(0),
        credential: Some(credential_name.clone()),
        credential_type: if credential.r#type.is_empty() {
            None
        } else {
            Some(credential.r#type.clone())
        },
        api_key: if credential.api_key.is_empty() {
            None
        } else {
            Some(credential.api_key.clone())
        },
        api_key_env: format!("{}_API_KEY", credential_name.to_uppercase()),
        api_base_url: credential.base_url.clone().filter(|s| !s.is_empty()),
        extra_keys: credential.keys.clone(),
        thinking: resolved.thinking,
        thinking_effort: req_thinking_effort
            .map(str::to_string)
            .or_else(|| resolved.thinking_effort.clone()),
        context_threshold: resolved.context_threshold,
        context_absolute_ceiling: resolved.context_absolute_ceiling,
        ..Default::default()
    })
}

/// models.json document is an object mapping pattern -> config object.
pub fn load_models_json(data_dir: &Path) -> Value {
    let path = data_dir.join("models.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Value::Object(serde_json::Map::new());
    };
    serde_json::from_str(&text).unwrap_or(Value::Object(serde_json::Map::new()))
}

/// Python `fnmatch.fnmatch` translated to `*`/`?`/`[]` matching (path separators included).
pub fn fnmatch(value: &str, pattern: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let pat: Vec<char> = pattern.chars().collect();
    fn inner(c: &[char], p: &[char], ci: usize, pi: usize) -> bool {
        if pi >= p.len() {
            return ci >= c.len();
        }
        match p[pi] {
            '*' => {
                let mut i = ci;
                loop {
                    if inner(c, p, i, pi + 1) {
                        return true;
                    }
                    if i >= c.len() {
                        return false;
                    }
                    i += 1;
                }
            }
            '?' => ci < c.len() && inner(c, p, ci + 1, pi + 1),
            '[' => {
                if ci >= c.len() {
                    return false;
                }
                let mut j = pi + 1;
                let negate = j < p.len() && (p[j] == '!' || p[j] == '^');
                if negate {
                    j += 1;
                }
                let mut matched = false;
                let mut first = true;
                while j < p.len() && (p[j] != ']' || first) {
                    first = false;
                    let start = p[j];
                    if j + 2 < p.len() && p[j + 1] == '-' && p[j + 2] != ']' {
                        let end = p[j + 2];
                        if c[ci] >= start && c[ci] <= end {
                            matched = true;
                        }
                        j += 3;
                    } else {
                        if c[ci] == start {
                            matched = true;
                        }
                        j += 1;
                    }
                }
                if j >= p.len() {
                    return c[ci] == '[' && inner(c, p, ci + 1, pi + 1);
                }
                if matched != negate {
                    inner(c, p, ci + 1, j + 1)
                } else {
                    false
                }
            }
            ch => ci < c.len() && c[ci] == ch && inner(c, p, ci + 1, pi + 1),
        }
    }
    inner(&chars, &pat, 0, 0)
}

pub fn glob_match(value: &str, pattern: &str) -> bool {
    fnmatch(value, pattern)
}

fn pattern_specificity(pattern: &str) -> (i32, i32, i32) {
    if !pattern.contains('*') && !pattern.contains('?') && !pattern.contains('[') {
        return (0, 0, -(pattern.chars().count() as i32));
    }
    let prefix = pattern
        .chars()
        .take_while(|c| *c != '*' && *c != '?' && *c != '[')
        .count() as i32;
    (1, -prefix, -(pattern.chars().count() as i32))
}

/// `core/config/model_mode.py::_match_models_json` (exact match, then
/// specificity-sorted wildcard patterns).
pub fn match_models_json<'a>(models: &'a Value, model: &str) -> Option<&'a Value> {
    let obj = models.as_object()?;
    if let Some(exact) = obj.get(model) {
        return Some(exact);
    }
    let mut best: Option<(i32, i32, i32, &'a Value)> = None;
    for (pattern, value) in obj {
        if glob_match(model, pattern) {
            let spec = pattern_specificity(pattern);
            let better = match best {
                None => true,
                Some((a, b, c, _)) => (spec.0, spec.1, spec.2) > (a, b, c),
            };
            if better {
                best = Some((spec.0, spec.1, spec.2, value));
            }
        }
    }
    best.map(|(_, _, _, v)| v)
}

/// `core/config/models.py::resolve_max_tokens`: `config.model_max_tokens`
/// pattern table (insertion order, model or bare name) wins; otherwise the
/// thinking floor (16384) or explicit default.
pub fn resolve_max_tokens(
    config: &Config,
    model: &str,
    explicit: i64,
    thinking: Option<bool>,
) -> i64 {
    let bare = model.split_once('/').map(|(_, rest)| rest).unwrap_or(model);
    for (pattern, value) in &config.model_max_tokens {
        if glob_match(model, pattern) || glob_match(bare, pattern) {
            return *value;
        }
    }
    let base = if explicit != 8192 { explicit } else { 8192 };
    if thinking == Some(true) {
        base.max(16384)
    } else {
        base
    }
}

/// `core/config/model_config.py::resolve_penalties`.
pub fn resolve_penalties(models: &Value, model: &str) -> Vec<(&'static str, f64)> {
    let Some(entry) = match_models_json(models, model) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["frequency_penalty", "presence_penalty"] {
        let Some(v) = entry.get(key).and_then(Value::as_f64) else {
            continue;
        };
        let mut clamped = v.clamp(-2.0, 2.0);
        if clamped == -0.0 {
            clamped = 0.0;
        }
        out.push((key, clamped));
    }
    out
}

/// `core/prompt/context.py::resolve_context_window` with v1 priority:
/// models.json, then `config.model_context_windows`, then hardcoded table.
pub fn resolve_context_window(config: &Config, models: &Value, model: &str) -> i64 {
    let bare_full = model.split_once('/').map(|(_, rest)| rest).unwrap_or(model);
    let bare = bare_full
        .strip_prefix("us.anthropic.")
        .or_else(|| bare_full.strip_prefix("eu.anthropic."))
        .or_else(|| bare_full.strip_prefix("ap.anthropic."))
        .unwrap_or(bare_full);
    if let Some(entry) = match_models_json(models, model)
        && let Some(cw) = entry.get("context_window")
    {
        if let Some(n) = cw.as_i64() {
            return n;
        }
        if let Some(s) = cw.as_str()
            && let Ok(n) = s.parse::<i64>()
        {
            return n;
        }
    }
    for (pattern, size) in &config.model_context_windows {
        if glob_match(model, pattern) || glob_match(bare, pattern) {
            return *size;
        }
    }
    const HARDCODED: &[(&str, i64)] = &[
        ("fable", 200_000),
        ("opus", 200_000),
        ("sonnet", 200_000),
        ("haiku", 200_000),
        ("claude-fable-5", 200_000),
        ("claude-opus-5", 1_000_000),
        ("claude-sonnet-5", 1_000_000),
        ("claude-opus-4-6", 128_000),
        ("claude-sonnet-4-6", 128_000),
        ("claude-opus-4-5", 200_000),
        ("claude-sonnet-4-5", 200_000),
        ("claude-sonnet-4", 200_000),
        ("claude-sonnet-3.5", 200_000),
        ("claude-opus-4", 200_000),
        ("claude-haiku-3.5", 200_000),
        ("claude-haiku-4", 200_000),
        ("gpt-5.4", 272_000),
        ("gpt-5.3", 128_000),
        ("gpt-4.1", 1_000_000),
        ("gpt-4.1-mini", 1_000_000),
        ("gpt-4.1-nano", 1_000_000),
        ("gpt-4o", 128_000),
        ("gpt-4o-mini", 128_000),
        ("gpt-4-turbo", 128_000),
        ("o1", 200_000),
        ("o3", 200_000),
        ("o4-mini", 200_000),
        ("gemini-2.0-flash", 1_048_576),
        ("gemini-2.5-pro", 1_048_576),
        ("gemini-2.5-flash", 1_048_576),
        ("gemini-4-argon", 1_048_576),
        ("gemini-3.8-flash", 1_048_576),
        ("grok-4.5", 500_000),
        ("grok-composer-2.5-fast", 500_000),
        ("glm-4", 131_072),
        ("qwen3.5", 64_000),
        ("meta.llama4-maverick", 1_000_000),
        ("meta.llama4-scout", 1_000_000),
        ("gemma4", 8_192),
        ("gemma-4", 8_192),
        ("gemma3", 128_000),
        ("llama3", 128_000),
        ("qwen2.5", 128_000),
    ];
    for (prefix, size) in HARDCODED {
        if bare.starts_with(prefix) {
            return *size;
        }
    }
    128_000
}

/// `core/execution/base.py::_bare_model_name`.
pub fn bare_model_name(model: &str) -> String {
    let mut stripped = model;
    for prefix in ["anthropic/", "bedrock/", "vertex_ai/"] {
        if let Some(rest) = model.strip_prefix(prefix) {
            // v1: optional region prefix `[a-z]{2}.anthropic.`
            let bytes = rest.as_bytes();
            stripped = if bytes.len() >= 13
                && bytes[0].is_ascii_lowercase()
                && bytes[1].is_ascii_lowercase()
                && rest[2..].starts_with(".anthropic.")
            {
                &rest[2 + ".anthropic.".len()..]
            } else {
                rest
            };
            break;
        }
    }
    if let Some((_, last)) = stripped.rsplit_once('/') {
        last.to_string()
    } else {
        stripped.to_string()
    }
}

pub fn is_adaptive_model(model: &str) -> bool {
    let bare = bare_model_name(model);
    let Some(rest) = bare.strip_prefix("claude-") else {
        return false;
    };
    let Some((family, rest)) = rest.split_once('-') else {
        return false;
    };
    if !matches!(family, "opus" | "sonnet" | "fable" | "mythos" | "haiku") {
        return false;
    }
    let major_end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if major_end == 0 {
        return false;
    }
    let Ok(major) = rest[..major_end].parse::<u32>() else {
        return false;
    };
    let mut minor = 0u32;
    let tail = &rest[major_end..];
    if let Some(tail) = tail.strip_prefix('-') {
        let digits_end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        // `(?:-(\d{1,2}))?(?!\d)`: only consume the minor when 1-2 digits and
        // not followed by another digit.
        if digits_end > 0
            && digits_end <= 2
            && (digits_end == tail.len()
                || !tail[digits_end..].starts_with(|c: char| c.is_ascii_digit()))
        {
            minor = tail[..digits_end].parse::<u32>().unwrap_or(0);
        }
    }
    if family == "haiku" {
        return false;
    }
    if (major, minor) >= (4, 7) {
        return true;
    }
    (major, minor) == (4, 6) && matches!(family, "opus" | "sonnet")
}
pub fn is_anthropic_claude(model: &str) -> bool {
    bare_model_name(model).starts_with("claude-")
}
pub fn is_bedrock_kimi(model: &str) -> bool {
    model.starts_with("bedrock/")
        && (model.to_lowercase().contains("kimi") || model.to_lowercase().contains("moonshot"))
}
pub fn is_bedrock_qwen(model: &str) -> bool {
    model.starts_with("bedrock/") && model.to_lowercase().contains("qwen")
}
pub fn is_bedrock_glm(model: &str) -> bool {
    model.starts_with("bedrock/") && model.to_lowercase().contains("glm")
}
pub fn is_openai_hosted_model(model: &str) -> bool {
    let Some(name) = model.strip_prefix("openai/") else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let lower = name.to_lowercase();
    lower.starts_with("gpt-") && !lower.starts_with("gpt-oss")
        || lower.starts_with("chatgpt-")
        || (lower.starts_with('o') && lower.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
}

pub fn supports_max_effort(model: &str) -> bool {
    if is_bedrock_kimi(model) {
        return false;
    }
    let bare = bare_model_name(model);
    if !bare.starts_with("claude-") {
        return true;
    }
    is_adaptive_model(model) && !bare.starts_with("claude-sonnet-4-6")
}

pub fn resolve_thinking_effort(model: &str, effort: Option<&str>) -> String {
    let resolved = effort.unwrap_or("high");
    if resolved == "max" && !supports_max_effort(model) {
        "high".into()
    } else {
        resolved.to_string()
    }
}
pub fn supports_streaming_tool_use(models: &Value, model: &str) -> bool {
    if let Some(entry) = match_models_json(models, model)
        && entry
            .get("tool_calling")
            .and_then(|t| t.get("stream"))
            .and_then(Value::as_bool)
            == Some(false)
    {
        return false;
    }
    if !model.starts_with("bedrock/") {
        return true;
    }
    let bare = bare_model_name(model).to_lowercase();
    !bare.contains("llama4")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn vault_reference_resolves_plaintext_and_missing_key_errors() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("vault.json"),
            r#"{"shared":{"TOKEN":"plain"}}"#,
        )
        .unwrap();
        let value: Value =
            serde_json::from_str(r#"{"a":{"$vault":"TOKEN"},"b":[{"$vault":"TOKEN"}]}"#).unwrap();
        let out = resolve_vault_references(&value, dir.path()).unwrap();
        assert_eq!(out["a"], "plain");
        assert_eq!(out["b"][0], "plain");
        let missing: Value = serde_json::from_str(r#"{"$vault":"NOPE"}"#).unwrap();
        assert!(resolve_vault_references(&missing, dir.path()).is_err());
    }

    #[test]
    fn vault_sealedbox_decrypts_pynacl_vector() {
        // Vector generated with PyNaCl SealedBox: sk=bytes(range(1,33)), text="secret-api-key".
        let dir = tempdir().unwrap();
        let sk_b64 = "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=";
        let cipher =
            "b7Rlw3STrNesVRMUas+cL6bL3fdFaU6tQ2d3muKRylTTdCE4dIxearRzu6HeW+R3o9AzXg33b8CoKv4PZfs=";
        fs::write(dir.path().join("vault.key"), sk_b64).unwrap();
        fs::write(
            dir.path().join("vault.json"),
            format!(r#"{{"shared":{{"K":"{cipher}"}}}}"#),
        )
        .unwrap();
        assert_eq!(
            vault_get(dir.path(), "shared", "K").unwrap().as_deref(),
            Some("secret-api-key")
        );
    }

    #[test]
    fn models_json_specificity_and_max_tokens() {
        let models: Value = serde_json::from_str(
            r#"{
            "openai/*":{"context_window":128000},
            "openai/deepseek-v4-flash":{"context_window":1048576,"compaction_threshold_tokens":200000,"frequency_penalty":1.5,"presence_penalty":-3.0}
        }"#,
        )
        .unwrap();
        assert_eq!(
            resolve_context_window(&Config::default(), &models, "openai/deepseek-v4-flash"),
            1048576
        );
        assert_eq!(
            resolve_context_window(&Config::default(), &models, "openai/other"),
            128000
        );
        let penalties = resolve_penalties(&models, "openai/deepseek-v4-flash");
        assert_eq!(
            penalties,
            vec![("frequency_penalty", 1.5), ("presence_penalty", -2.0)]
        );
        let mut cfg = Config::default();
        cfg.model_max_tokens.insert("deepseek-*".into(), 4096);
        assert_eq!(
            resolve_max_tokens(&cfg, "openai/deepseek-v4-flash", 8192, Some(false)),
            4096
        );
        assert_eq!(
            resolve_max_tokens(&cfg, "openai/deepseek-v4-flash", 8192, Some(true)),
            4096
        );
        assert_eq!(
            resolve_max_tokens(&Config::default(), "openai/x", 8192, Some(true)),
            16384
        );
    }

    #[test]
    fn model_helpers_match_v1() {
        assert!(is_adaptive_model("anthropic/claude-opus-4-7"));
        assert!(is_adaptive_model("claude-sonnet-4-6"));
        assert!(!is_adaptive_model("claude-haiku-4-6"));
        assert!(is_openai_hosted_model("openai/gpt-5.4"));
        assert!(!is_openai_hosted_model("openai/gpt-oss-120b"));
        assert!(!is_openai_hosted_model("openai/deepseek-v4.1-flash"));
        assert!(is_bedrock_kimi("bedrock/moonshot-kimi-k2"));
        let models: Value =
            serde_json::from_str(r#"{"openai/*":{"tool_calling":{"stream":false}}}"#).unwrap();
        assert!(!supports_streaming_tool_use(&models, "openai/x"));
    }

    #[test]
    fn fnmatch_handles_wildcards_and_classes() {
        assert!(glob_match("openai/deepseek-v4.1-flash-1017", "openai/*"));
        assert!(glob_match("abc", "a?c"));
        assert!(glob_match("b", "[a-c]"));
        assert!(glob_match("d", "[!a-c]"));
    }

    #[test]
    fn load_config_reads_foundation_schema_and_vault() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("vault.json"),
            json!({"shared":{"KEY":"sk-test"}}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("config.json"),
            json!({
                "credentials": {"local": {"type": "openai", "api_key": {"$vault": "KEY"}, "base_url": "http://127.0.0.1:9/v1"}},
                "model_max_tokens": {"openai/*": 4096},
                "server": {"llm_num_retries": 5},
                "human_notification": {"enabled": true, "web_ui": false}
            })
            .to_string(),
        )
        .unwrap();
        let cfg = load_config(dir.path()).unwrap();
        assert_eq!(
            cfg.credentials.get("local").map(|c| c.api_key.as_str()),
            Some("sk-test")
        );
        assert_eq!(cfg.server.llm_num_retries, 5);
        assert_eq!(cfg.model_max_tokens.get("openai/*"), Some(&4096));
    }

    #[test]
    fn load_model_config_applies_request_overrides() {
        let dir = tempdir().unwrap();
        let anima_dir = dir.path().join("animas").join("alice");
        fs::create_dir_all(&anima_dir).unwrap();
        fs::write(
            anima_dir.join("status.json"),
            json!({"model": "openai/from-status", "credential": "local", "max_tokens": 2048, "thinking": true}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("config.json"),
            json!({
                "credentials": {"local": {"type": "openai", "api_key": "sk-x"}},
                "anima_defaults": {"model": "openai/default", "credential": "local", "max_tokens": 8192}
            })
            .to_string(),
        )
        .unwrap();
        let cfg = load_config(dir.path()).unwrap();
        let mc = load_model_config(
            "openai/req-model",
            Some("local"),
            Some("low"),
            &anima_dir,
            &cfg,
        )
        .unwrap();
        assert_eq!(mc.model, "openai/req-model");
        assert_eq!(mc.credential.as_deref(), Some("local"));
        assert_eq!(mc.api_key.as_deref(), Some("sk-x"));
        assert_eq!(mc.max_tokens, 2048);
        assert_eq!(mc.thinking, Some(true));
        assert_eq!(mc.thinking_effort.as_deref(), Some("low"));
    }
}
