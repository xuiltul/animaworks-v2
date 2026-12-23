//! Resolution of the v1 config/status fields that affect the Claude CLI process.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::RunRequest;

/// Values v1 `load_model_config` / `resolve_anima_config` feeds into `_build_env`.
#[derive(Debug, Clone)]
pub(crate) struct ClaudeConfig {
    pub model: String,
    pub credential: Option<String>,
    pub mode_s_auth: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: String,
    pub api_base_url: Option<String>,
    pub extra_keys: BTreeMap<String, String>,
    pub extra_mcp_servers: Vec<(String, Value)>,
    pub thinking: Option<bool>,
    pub thinking_effort: Option<String>,
    pub enclave_enabled: bool,
    pub enclave_secrets_dir: Option<PathBuf>,
    pub github_identities: BTreeMap<String, String>,
    pub context_threshold: f64,
    pub context_absolute_ceiling: f64,
    pub model_context_windows: BTreeMap<String, i64>,
}

impl ClaudeConfig {
    pub(crate) fn auth_mode(&self) -> &str {
        self.mode_s_auth.as_deref().unwrap_or("max")
    }

    /// v1 `_resolve_api_key`: direct config key, then inherited `<CREDENTIAL>_API_KEY`.
    pub(crate) fn resolve_api_key(&self, inherited: &BTreeMap<String, String>) -> Option<String> {
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            return Some(key.to_string());
        }
        if self.api_key_env.is_empty() {
            return None;
        }
        inherited
            .get(&self.api_key_env)
            .filter(|v| !v.is_empty())
            .cloned()
    }

    /// Read an enclave secret (`core/enclave/secrets.py`) using an explicit env map.
    pub(crate) fn read_secret_from_env(
        &self,
        env: &BTreeMap<String, String>,
        name: &str,
    ) -> Option<String> {
        let credentials_dir = env.get("CREDENTIALS_DIRECTORY").map(String::as_str);
        read_enclave_secret(
            self.enclave_enabled,
            credentials_dir,
            self.enclave_secrets_dir.as_deref(),
            name,
        )
    }

    pub(crate) fn aws_keys_from_secret_from_env(
        &self,
        env: &BTreeMap<String, String>,
        name: Option<&str>,
    ) -> BTreeMap<String, String> {
        let raw = name
            .filter(|n| !n.is_empty())
            .and_then(|n| self.read_secret_from_env(env, n));
        aws_keys_from_secret_text(raw.as_deref())
    }

    pub(crate) fn oauth_token_from_secret_from_env(
        &self,
        env: &BTreeMap<String, String>,
        name: Option<&str>,
    ) -> Option<String> {
        let name = name.filter(|n| !n.is_empty())?;
        self.read_secret_from_env(env, name)
            .filter(|t| !t.is_empty())
    }
}

/// v1 `core/enclave/secrets.py` `read_secret`: only with the enclave enabled, a safe name, from
/// `$CREDENTIALS_DIRECTORY` (given here, so callers choose process or request env) or the
/// configured `enclave.secrets_dir`, without the trailing newline.
pub(crate) fn read_enclave_secret(
    enabled: bool,
    credentials_dir: Option<&str>,
    secrets_dir: Option<&Path>,
    name: &str,
) -> Option<String> {
    if !enabled || name.is_empty() || name.len() > 64 {
        return None;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    let dir = credentials_dir
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| secrets_dir.map(Path::to_path_buf))?;
    let text = fs::read_to_string(dir.join(name)).ok()?;
    Some(text.trim_end_matches(['\r', '\n']).to_string())
}

/// v1 `aws_keys_from_secret` on the secret's text: the AWS keys present in its JSON object.
pub(crate) fn aws_keys_from_secret_text(raw: Option<&str>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    for key in [
        "aws_access_key_id",
        "aws_secret_access_key",
        "aws_session_token",
    ] {
        if let Some(value) = map.get(key).filter(|v| is_truthy(v)) {
            out.insert(key.to_string(), value_to_string(value));
        }
    }
    out
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn object<'a>(value: &'a Value, key: &str) -> Option<&'a serde_json::Map<String, Value>> {
    value.get(key).and_then(Value::as_object)
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// `_load_status_json`: status.json wins over anima_defaults; null/empty are unset.
fn status_fields(status: &Value) -> BTreeMap<String, Value> {
    const FIELDS: &[&str] = &[
        "model",
        "credential",
        "thinking",
        "thinking_effort",
        "mode_s_auth",
        "extra_mcp_servers",
    ];
    const NULLABLE: &[&str] = &["supervisor", "speciality", "token_budget_monthly"];
    let mut out = BTreeMap::new();
    let Some(map) = status.as_object() else {
        return out;
    };
    for field in FIELDS {
        if let Some(value) = map.get(*field) {
            let empty_string = value.as_str() == Some("");
            let nullable = NULLABLE.contains(field);
            let present = !empty_string && (nullable || !matches!(value, Value::Null));
            if present {
                out.insert((*field).to_string(), value.clone());
            }
        }
    }
    out
}

fn merged_field(
    status: &BTreeMap<String, Value>,
    defaults: Option<&serde_json::Map<String, Value>>,
    key: &str,
) -> Option<Value> {
    status
        .get(key)
        .cloned()
        .or_else(|| defaults.and_then(|d| d.get(key)).cloned())
        .filter(|v| !matches!(v, Value::Null))
}

fn parse_extra_keys(cred: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(keys) = cred.and_then(|c| c.get("keys")).and_then(Value::as_object) else {
        return out;
    };
    for (key, value) in keys {
        if let Some(s) = match value {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        } {
            out.insert(key.clone(), s);
        }
    }
    out
}

fn parse_extra_mcp(value: Option<&Value>) -> Vec<(String, Value)> {
    let Some(map) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    map.iter()
        .filter(|(_, v)| v.is_object())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Load the effective Claude config from `<data_dir>/config.json` and the anima status.
pub(crate) fn load(req: &RunRequest) -> ClaudeConfig {
    let config_path = req.data_dir.join("config.json");
    let config = read_json(&config_path);
    let status = read_json(&req.anima_dir.join("status.json")).unwrap_or(Value::Null);
    let status_values = status_fields(&status);
    let defaults = config.as_ref().and_then(|c| object(c, "anima_defaults"));
    let has_config = config.is_some();

    let config_model = nonempty_string(merged_field(&status_values, defaults, "model").as_ref());
    let model = if req.model.is_empty() {
        config_model.unwrap_or_default()
    } else {
        req.model.clone()
    };

    let resolved_credential =
        nonempty_string(merged_field(&status_values, defaults, "credential").as_ref());
    let credential = req
        .credential
        .clone()
        .filter(|c| !c.is_empty())
        .or(resolved_credential);

    let credentials = config.as_ref().and_then(|c| object(c, "credentials"));
    let cred_value = credential
        .as_deref()
        .and_then(|name| credentials.and_then(|m| m.get(name)));

    let api_key = cred_value.and_then(|c| nonempty_string(c.get("api_key")));
    let api_base_url = cred_value.and_then(|c| nonempty_string(c.get("base_url")));
    let api_key_env = if let Some(name) = credential.as_deref() {
        format!("{}_API_KEY", name.to_uppercase())
    } else if has_config {
        String::new()
    } else {
        "ANTHROPIC_API_KEY".to_string()
    };

    let mode_s_auth =
        nonempty_string(merged_field(&status_values, defaults, "mode_s_auth").as_ref());
    let thinking = merged_field(&status_values, defaults, "thinking").and_then(|v| v.as_bool());
    let thinking_effort = req
        .thinking_effort
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            nonempty_string(merged_field(&status_values, defaults, "thinking_effort").as_ref())
        });

    let extra_mcp_servers =
        parse_extra_mcp(merged_field(&status_values, defaults, "extra_mcp_servers").as_ref());

    let context_threshold = merged_field(&status_values, defaults, "context_threshold")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.5);
    let context_absolute_ceiling =
        merged_field(&status_values, defaults, "context_absolute_ceiling")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.75);
    let mut model_context_windows = BTreeMap::new();
    if let Some(map) = config
        .as_ref()
        .and_then(|c| object(c, "model_context_windows"))
    {
        for (pattern, value) in map {
            if let Some(n) = value.as_i64() {
                model_context_windows.insert(pattern.clone(), n);
            }
        }
    }

    let enclave = config.as_ref().and_then(|c| object(c, "enclave"));
    let enclave_enabled = enclave
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enclave_secrets_dir = enclave
        .and_then(|e| nonempty_string(e.get("secrets_dir")))
        .map(PathBuf::from);

    let mut github_identities = BTreeMap::new();
    if let Some(map) = config.as_ref().and_then(|c| object(c, "github_identities")) {
        for (key, value) in map {
            if let Some(s) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                github_identities.insert(key.clone(), s.to_string());
            }
        }
    }

    ClaudeConfig {
        model,
        credential,
        mode_s_auth,
        api_key,
        api_key_env,
        api_base_url,
        extra_keys: parse_extra_keys(cred_value),
        extra_mcp_servers,
        thinking,
        thinking_effort,
        enclave_enabled,
        enclave_secrets_dir,
        github_identities,
        context_threshold,
        context_absolute_ceiling,
        model_context_windows,
    }
}
