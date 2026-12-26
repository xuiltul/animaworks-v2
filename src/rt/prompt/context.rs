//! Context-window resolution and prompt budget helpers ported from
//! `core/prompt/context.py` and the tool-overhead portion of
//! `core/agent/priming.py`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

use super::config::Config;
use super::tokens::estimate_tokens;
use crate::rt::paths;

/// Hardcoded fallback table in v1 insertion order (prefix matching is ordered).
pub const MODEL_CONTEXT_WINDOWS: &[(&str, i64)] = &[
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
    ("gemini-2.0-flash", 1_048_576),
    ("gemini-2.5-pro", 1_048_576),
    ("gemini-2.5-flash", 1_048_576),
    ("gemini-4-argon", 1_048_576),
    ("gemini-3.8-flash", 1_048_576),
    ("o4-mini", 200_000),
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

pub const DEFAULT_CONTEXT_WINDOW: i64 = 128_000;
pub const THRESHOLD_REFERENCE_WINDOW: i64 = 200_000;
pub const THRESHOLD_CEILING: f64 = 0.98;

pub const TOKENS_PER_MCP_SCHEMA: i64 = 200;
pub const TOKENS_PER_TOOL_SCHEMA: i64 = 150;
pub const MIN_TOOL_OVERHEAD: i64 = 5_000;
pub const MAX_TOOL_OVERHEAD: i64 = 20_000;
pub const COMPOSE_LIMIT_RATIO: f64 = 0.8;

/// v1 `resolve_context_threshold` (`core/prompt/context.py:115-135`).
pub fn resolve_context_threshold(configured: f64, context_window: i64) -> f64 {
    if context_window >= THRESHOLD_REFERENCE_WINDOW {
        return configured;
    }
    let ratio = context_window as f64 / THRESHOLD_REFERENCE_WINDOW as f64;
    let scaled = THRESHOLD_CEILING - (THRESHOLD_CEILING - configured) * ratio;
    let capped = scaled.min(THRESHOLD_CEILING);
    (capped * 10_000.0).round_ties_even() / 10_000.0
}

/// v1 `_pattern_specificity` (`core/config/model_mode.py:257-274`).
fn pattern_specificity(pattern: &str) -> (u8, i64, i64) {
    if !pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
        return (0, 0, -(pattern.chars().count() as i64));
    }
    let prefix_len = pattern
        .chars()
        .position(|c| matches!(c, '*' | '?' | '['))
        .unwrap_or(pattern.chars().count());
    (1, -(prefix_len as i64), -(pattern.chars().count() as i64))
}

/// Minimal Python `fnmatch.fnmatch` compatible matcher (`*`, `?`, `[...]`).
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = text.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some(pi);
                    pi += 1;
                    star_si = si;
                    continue;
                }
                '?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, consumed)) = match_char_class(&p[pi..], s[si])
                        && matched
                    {
                        pi += consumed;
                        si += 1;
                        continue;
                    }
                }
                ch if ch == s[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(star_pi) = star {
            pi = star_pi + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(pattern: &[char], ch: char) -> Option<(bool, usize)> {
    if pattern.first() != Some(&'[') {
        return None;
    }
    let mut i = 1;
    let negated = matches!(pattern.get(i), Some('!') | Some('^'));
    if negated {
        i += 1;
    }
    let mut matched = false;
    let start = i;
    while i < pattern.len() {
        if pattern[i] == ']' && i > start {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        if i + 2 < pattern.len() && pattern[i + 1] == '-' && pattern[i + 2] != ']' {
            let lo = pattern[i];
            let hi = pattern[i + 2];
            if lo <= ch && ch <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if pattern[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

struct ModelsEntry {
    pattern: String,
    value: Map<String, Value>,
}

fn load_models_json(data_dir: &Path) -> Vec<ModelsEntry> {
    let path = data_dir.join("models.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(root) = value.as_object() else {
        return Vec::new();
    };
    root.iter()
        .filter_map(|(key, value)| {
            value.as_object().map(|obj| ModelsEntry {
                pattern: key.clone(),
                value: obj.clone(),
            })
        })
        .collect()
}

fn json_as_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn match_models_json<'a>(
    entries: &'a [ModelsEntry],
    model: &str,
) -> Option<&'a Map<String, Value>> {
    if entries.is_empty() {
        return None;
    }
    if let Some(exact) = entries.iter().find(|entry| entry.pattern == model) {
        return Some(&exact.value);
    }
    let mut wildcards: Vec<&ModelsEntry> = entries
        .iter()
        .filter(|entry| entry.pattern.chars().any(|c| matches!(c, '*' | '?' | '[')))
        .collect();
    wildcards.sort_by_key(|entry| pattern_specificity(&entry.pattern));
    for entry in wildcards {
        if glob_match(&entry.pattern, model) {
            return Some(&entry.value);
        }
    }
    None
}

/// `resolve_context_window` with explicit data dir and config overrides.
pub fn resolve_context_window_in(
    data_dir: &Path,
    model: &str,
    overrides: Option<&BTreeMap<String, i64>>,
) -> i64 {
    let bare = match model.split_once('/') {
        Some((_, rest)) => rest,
        None => model,
    };
    let bare = {
        let bytes = bare.as_bytes();
        if bytes.len() >= 13
            && bytes[..2].iter().all(|b| b.is_ascii_lowercase())
            && &bytes[2..13] == b".anthropic."
        {
            &bare[13..]
        } else {
            bare
        }
    };

    let entries = load_models_json(data_dir);
    if let Some(entry) = match_models_json(&entries, model)
        && let Some(cw) = entry.get("context_window")
        && let Some(n) = json_as_int(cw)
    {
        return n;
    }

    if let Some(overrides) = overrides {
        for (pattern, size) in overrides {
            if glob_match(pattern, model) || glob_match(pattern, bare) {
                return *size;
            }
        }
    }

    for (prefix, size) in MODEL_CONTEXT_WINDOWS {
        if bare.starts_with(prefix) {
            return *size;
        }
    }
    DEFAULT_CONTEXT_WINDOW
}

/// Convenience wrapper: loads `models.json` and `config.json` overrides from
/// the runtime data dir, then resolves the model window (matching v1 callers
/// that pass `config.model_context_windows`).
pub fn resolve_context_window(model: &str) -> i64 {
    let data_dir = paths::data_dir();
    let overrides = Config::load(&data_dir).model_context_windows;
    resolve_context_window_in(&data_dir, model, Some(&overrides))
}

/// v1 `PrimingMixin._estimate_tool_overhead` (`core/agent/priming.py:113-119`).
pub fn estimate_tool_overhead(tool_registry_len: usize, mode: &str) -> i64 {
    let per_schema = if matches!(mode, "s" | "c" | "x" | "y") {
        TOKENS_PER_MCP_SCHEMA
    } else {
        TOKENS_PER_TOOL_SCHEMA
    };
    let raw = (tool_registry_len as i64).saturating_mul(per_schema);
    raw.clamp(MIN_TOOL_OVERHEAD, MAX_TOOL_OVERHEAD)
}

/// v1 `_compose_system_prompt` limit computation
/// (`core/agent/priming.py:41-63`): returns `(limit, reserved, system_budget)`.
pub fn compose_system_budget(
    context_window: i64,
    message: &str,
    tool_registry_len: usize,
    execution_mode: &str,
) -> (i64, i64, i64) {
    let limit = (context_window as f64 * COMPOSE_LIMIT_RATIO) as i64;
    let reserved =
        estimate_tokens(message) as i64 + estimate_tool_overhead(tool_registry_len, execution_mode);
    let budget = (limit - reserved).max(0);
    (limit, reserved, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as std_fs;

    #[test]
    fn builtin_table_and_prefix_stripping() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            resolve_context_window_in(dir.path(), "claude-sonnet-4-6", None),
            128_000
        );
        assert_eq!(
            resolve_context_window_in(dir.path(), "openai/gpt-4o", None),
            128_000
        );
        assert_eq!(
            resolve_context_window_in(dir.path(), "bedrock/jp.anthropic.claude-opus-4-6", None),
            128_000
        );
        assert_eq!(
            resolve_context_window_in(dir.path(), "unknown-model", None),
            128_000
        );
    }

    #[test]
    fn models_json_then_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        std_fs::write(
            dir.path().join("models.json"),
            r#"{"custom-*":{"context_window":555000},"exact":{"context_window":"64000"}}"#,
        )
        .expect("write");
        let mut overrides = BTreeMap::new();
        overrides.insert("custom-*".to_string(), 111_000);
        overrides.insert("gpt-4o".to_string(), 333_000);
        assert_eq!(
            resolve_context_window_in(dir.path(), "custom-x", Some(&overrides)),
            555_000
        );
        assert_eq!(
            resolve_context_window_in(dir.path(), "exact", Some(&overrides)),
            64_000
        );
        assert_eq!(
            resolve_context_window_in(dir.path(), "gpt-4o", Some(&overrides)),
            333_000
        );
    }

    #[test]
    fn threshold_scaling_and_tool_overhead() {
        assert_eq!(resolve_context_threshold(0.5, 200_000), 0.5);
        assert_eq!(resolve_context_threshold(0.5, 1_000_000), 0.5);
        assert_eq!(resolve_context_threshold(0.5, 128_000), 0.6728);
        assert_eq!(resolve_context_threshold(0.5, 30_000), 0.908);
        assert_eq!(estimate_tool_overhead(10, "s"), 5_000);
        assert_eq!(estimate_tool_overhead(100, "s"), 20_000);
        assert_eq!(estimate_tool_overhead(50, "s"), 10_000);
        assert_eq!(estimate_tool_overhead(20, "a"), 5_000);
        assert_eq!(estimate_tool_overhead(100, "a"), 15_000);
        let (limit, reserved, budget) = compose_system_budget(200_000, "hello", 50, "s");
        assert_eq!(limit, 160_000);
        assert_eq!(reserved, 1 + 10_000);
        assert_eq!(budget, 149_999);
    }

    #[test]
    fn resolve_context_window_reads_env_data_dir() {
        let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("rt")
            .join("prompt_c")
            .join("data");
        let _guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old_env = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        // SAFETY: protected by TEST_ENV_LOCK, shared with other tests that
        // mutate ANIMAWORKS_DATA_DIR.
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", fixture.as_os_str()) };
        let resolved = resolve_context_window("models-json-model");
        match old_env {
            Some(value) => unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", value) },
            None => unsafe { std::env::remove_var("ANIMAWORKS_DATA_DIR") },
        }
        assert_eq!(resolved, 777_000);
    }
}
