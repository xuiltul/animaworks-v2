//! Codex per-anima setup: model/provider resolution, `config.toml`,
//! `instructions.md`, and `hooks.json` (v1
//! `core/execution/engines/codex/setup.py:80-130,282-360,497-536,556-838`).
use crate::policy;
use crate::rt::engine::RunRequest;
use crate::rt::engine::codex_env;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const DEVELOPER_INSTRUCTIONS: &str = "IMPORTANT: You MUST always provide a text response to the user. After performing any tool calls, write a concise text message summarising what you did or responding to the user's message. Never end a turn with only tool operations and no text output. For conversational messages (greetings, questions, casual chat), respond naturally in text before or after any tool use.";

#[derive(Debug, Clone, Default)]
pub(crate) struct Credential {
    pub(crate) credential_type: Option<String>,
    pub(crate) api_key: String,
    pub(crate) base_url: String,
    pub(crate) keys: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ModelSettings {
    pub(crate) model: String,
    pub(crate) raw_model: String,
    pub(crate) provider: String,
    pub(crate) is_azure: bool,
    pub(crate) base_url: Option<String>,
    pub(crate) api_version: Option<String>,
    pub(crate) env_key: String,
    pub(crate) wire_api: String,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) task_compaction_tokens: i64,
    pub(crate) credential: Option<Credential>,
    pub(crate) credential_name: Option<String>,
}

pub(crate) struct Setup {
    pub(crate) codex_home: PathBuf,
    pub(crate) task_cwd: Option<PathBuf>,
}

pub(crate) fn codex_home(req: &RunRequest) -> PathBuf {
    let base = req.anima_dir.join(".codex_home");
    match req.worker_slot {
        Some(slot) => base.join("workers").join(slot.to_string()),
        None => base,
    }
}

pub(crate) fn task_cwd(req: &RunRequest) -> Option<PathBuf> {
    if req.cwd.as_os_str().is_empty() {
        return None;
    }
    if policy::resolve(&req.cwd) == policy::resolve(&req.anima_dir) {
        None
    } else {
        Some(req.cwd.clone())
    }
}

/// Resolve `codex/<model>` provider settings and credential overrides.
pub(crate) fn resolve_model_settings(req: &RunRequest) -> Result<ModelSettings> {
    let config = read_config(&req.data_dir)?;
    let status = read_status(&req.anima_dir)?;
    let defaults = config.get("anima_defaults").and_then(Value::as_object);
    let status_obj = status.as_object();

    let raw_model = if !req.model.is_empty() {
        req.model.clone()
    } else {
        status_obj
            .and_then(|o| nonempty_str(o, "model"))
            .or_else(|| defaults.and_then(|o| nonempty_str(o, "model")))
            .unwrap_or_default()
    };

    let credential_name = req
        .credential
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| status_obj.and_then(|o| nonempty_str(o, "credential")))
        .or_else(|| defaults.and_then(|o| nonempty_str(o, "credential")));

    let credential = credential_name
        .as_deref()
        .and_then(|name| {
            config
                .get("credentials")
                .and_then(Value::as_object)
                .and_then(|m| m.get(name))
        })
        .and_then(Value::as_object)
        .map(read_credential);

    let thinking_effort = req
        .thinking_effort
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| status_obj.and_then(|o| nonempty_str(o, "thinking_effort")))
        .or_else(|| defaults.and_then(|o| nonempty_str(o, "thinking_effort")));

    let task_compaction_tokens = numeric_field(status_obj, "task_compaction_tokens")
        .or_else(|| numeric_field(defaults, "task_compaction_tokens"))
        .unwrap_or(0);

    let extra = credential
        .as_ref()
        .map(|c| c.keys.clone())
        .unwrap_or_default();
    let model_entry = match_models_json(&req.data_dir, &raw_model);
    let config_model = if let Some(model) = extra.get("codex_model").filter(|s| !s.is_empty()) {
        model.clone()
    } else {
        resolve_codex_model(&raw_model)
    };
    let reasoning_effort = extra
        .get("codex_reasoning_effort")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| {
            model_entry
                .as_ref()
                .and_then(|e| nonempty_str(e, "reasoning_effort"))
        })
        .or(thinking_effort);
    let reasoning_effort = if req.effort_override {
        req.thinking_effort.clone()
    } else {
        reasoning_effort
    };

    let mut settings = ModelSettings {
        model: config_model,
        raw_model,
        provider: "openai".to_string(),
        is_azure: false,
        base_url: None,
        api_version: None,
        env_key: String::new(),
        wire_api: String::new(),
        reasoning_effort,
        task_compaction_tokens,
        credential: credential.clone(),
        credential_name,
    };

    if credential
        .as_ref()
        .and_then(|c| c.credential_type.as_deref())
        == Some("codex_azure")
    {
        let Some(cred) = credential.as_ref() else {
            bail!("Codex Azure credential missing");
        };
        ensure!(
            !cred.base_url.is_empty(),
            "Codex Azure credential requires base_url for the Azure OpenAI resource"
        );
        let api_version = extra
            .get("api_version")
            .filter(|s| !s.is_empty())
            .cloned()
            .context("Codex Azure credential requires keys.api_version")?;
        let mut base_url = cred.base_url.trim_end_matches('/').to_string();
        if !base_url.ends_with("/openai") {
            base_url.push_str("/openai");
        }
        settings.provider = "azure".to_string();
        settings.is_azure = true;
        settings.base_url = Some(base_url);
        settings.api_version = Some(api_version);
        settings.env_key = "AZURE_OPENAI_API_KEY".to_string();
        settings.wire_api = extra
            .get("codex_wire_api")
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| "responses".to_string());
    }
    Ok(settings)
}

fn read_credential(map: &Map<String, Value>) -> Credential {
    let mut keys = HashMap::new();
    if let Some(Value::Object(obj)) = map.get("keys") {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                keys.insert(k.clone(), s.to_string());
            }
        }
    }
    Credential {
        credential_type: map.get("type").and_then(Value::as_str).map(str::to_string),
        api_key: map
            .get("api_key")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        base_url: map
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        keys,
    }
}

fn read_config(data_dir: &Path) -> Result<Map<String, Value>> {
    let path = data_dir.join("config.json");
    match fs::read_to_string(&path) {
        Ok(text) => {
            let value: Value = serde_json::from_str(&text)
                .with_context(|| format!("invalid {}", path.display()))?;
            Ok(value.as_object().cloned().unwrap_or_default())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn read_status(anima_dir: &Path) -> Result<Value> {
    let path = anima_dir.join("status.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Ok(Value::Object(Map::new())),
    };
    match serde_json::from_str(&text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Ok(Value::Object(Map::new())),
    }
}

fn nonempty_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn numeric_field(map: Option<&Map<String, Value>>, key: &str) -> Option<i64> {
    let value = map?.get(key)?;
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

pub(crate) fn resolve_codex_model(raw: &str) -> String {
    let mut model = raw;
    if let Some(rest) = model.strip_prefix("codex/") {
        model = rest;
    } else if let Some(rest) = model.strip_prefix("openai-codex/") {
        model = rest;
    }
    model.to_string()
}

pub(crate) fn match_models_json(data_dir: &Path, model: &str) -> Option<Map<String, Value>> {
    let text = fs::read_to_string(data_dir.join("models.json")).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let table = value.as_object()?;
    if let Some(Value::Object(entry)) = table.get(model) {
        return Some(entry.clone());
    }
    let mut patterns: Vec<&String> = table
        .keys()
        .filter(|p| p.contains('*') || p.contains('?') || p.contains('['))
        .collect();
    patterns.sort_by_key(|p| {
        let prefix_len = p.find(['*', '?', '[']).unwrap_or(p.len());
        (1usize, -(prefix_len as isize), -(p.len() as isize))
    });
    for pattern in patterns {
        if glob_match(pattern, model)
            && let Some(Value::Object(entry)) = table.get(pattern)
        {
            return Some(entry.clone());
        }
    }
    None
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut memo = HashMap::new();
    glob_rec(&p, &t, 0, 0, &mut memo)
}

fn glob_rec(
    p: &[char],
    t: &[char],
    pi: usize,
    ti: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(&v) = memo.get(&(pi, ti)) {
        return v;
    }
    let result = if pi == p.len() {
        ti == t.len()
    } else if p[pi] == '*' {
        glob_rec(p, t, pi + 1, ti, memo) || (ti < t.len() && glob_rec(p, t, pi, ti + 1, memo))
    } else if p[pi] == '?' {
        ti < t.len() && glob_rec(p, t, pi + 1, ti + 1, memo)
    } else if p[pi] == '[' {
        match parse_class(p, pi) {
            Some((end, negated, items)) => {
                if ti < t.len() {
                    let ch = t[ti];
                    let matched = items.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                    (matched != negated) && glob_rec(p, t, end + 1, ti + 1, memo)
                } else {
                    false
                }
            }
            None => ti < t.len() && t[ti] == '[' && glob_rec(p, t, pi + 1, ti + 1, memo),
        }
    } else {
        ti < t.len() && p[pi] == t[ti] && glob_rec(p, t, pi + 1, ti + 1, memo)
    };
    memo.insert((pi, ti), result);
    result
}

type CharClass = (usize, bool, Vec<(char, char)>);

fn parse_class(p: &[char], start: usize) -> Option<CharClass> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negated = p[i] == '!';
    if negated {
        i += 1;
    }
    let mut items = Vec::new();
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((i, negated, items));
        }
        first = false;
        let ch = p[i];
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            items.push((ch, p[i + 2]));
            i += 3;
        } else {
            items.push((ch, ch));
            i += 1;
        }
    }
    None
}

fn escape_toml_string(value: &str) -> String {
    let mut result = String::new();
    for ch in value.chars() {
        match ch {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '\u{0008}' => result.push_str("\\b"),
            '\t' => result.push_str("\\t"),
            '\n' => result.push_str("\\n"),
            '\u{000C}' => result.push_str("\\f"),
            '\r' => result.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{007F}' => {
                result.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => result.push(c),
        }
    }
    result
}

fn set_rule(map: &mut Vec<(String, String)>, key: &str, access: &str) {
    if let Some((_, value)) = map.iter_mut().find(|(k, _)| k == key) {
        *value = access.to_string();
    } else {
        map.push((key.to_string(), access.to_string()));
    }
}

fn setdefault_rule(map: &mut Vec<(String, String)>, key: &str, access: &str) {
    if !map.iter().any(|(k, _)| k == key) {
        map.push((key.to_string(), access.to_string()));
    }
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn git_metadata_write_paths(root: &Path, forbidden: &[PathBuf]) -> Vec<PathBuf> {
    let git_path = root.join(".git");
    let allowed = |path: &Path| -> bool {
        !forbidden
            .iter()
            .any(|anc| path == anc || path.starts_with(anc))
    };
    let mut results = Vec::new();
    if git_path.is_dir() {
        results.push(policy::resolve(&git_path));
    } else if git_path.is_file() {
        let Ok(content) = fs::read_to_string(&git_path) else {
            return results;
        };
        let content = content.trim();
        if let Some(raw) = content.strip_prefix("gitdir:") {
            let target = Path::new(raw.trim());
            let target = if target.is_absolute() {
                target.to_path_buf()
            } else {
                root.join(target)
            };
            let gitdir = policy::resolve(&target);
            if gitdir.is_dir() && allowed(&gitdir) {
                results.push(gitdir.clone());
                let commondir_file = gitdir.join("commondir");
                if commondir_file.is_file()
                    && let Ok(common_raw) = fs::read_to_string(&commondir_file)
                {
                    let common_path = Path::new(common_raw.trim());
                    let common_path = if common_path.is_absolute() {
                        common_path.to_path_buf()
                    } else {
                        gitdir.join(common_path)
                    };
                    let common = policy::resolve(&common_path);
                    if common.is_dir() && allowed(&common) {
                        results.push(common);
                    }
                }
            }
        }
    }
    let mut deduped: Vec<PathBuf> = Vec::new();
    for path in results {
        if !deduped
            .iter()
            .any(|kept| path == *kept || path.starts_with(kept))
        {
            deduped.push(path);
        }
    }
    deduped
}

fn foreign_owned_ssh_config_dirs() -> Vec<String> {
    let dir = Path::new("/etc/ssh/ssh_config.d");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = unsafe { libc::geteuid() };
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".conf")
                && entry.metadata().map(|m| m.uid() != uid).unwrap_or(false)
            {
                return vec![path_string(dir)];
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Vec::new()
}

/// Write `CODEX_HOME` (auth, instructions, config.toml, hooks.json) for `req`.
pub(crate) fn write_setup(
    req: &RunRequest,
    settings: &ModelSettings,
    executable: Option<&Path>,
    home: &str,
) -> Result<Setup> {
    let codex_home = codex_home(req);
    fs::create_dir_all(&codex_home).with_context(|| format!("create {}", codex_home.display()))?;
    codex_env::propagate_auth(&codex_home, home)?;

    let instructions_file = codex_home.join("instructions.md");
    fs::write(&instructions_file, req.system_prompt.as_bytes())
        .with_context(|| format!("write {}", instructions_file.display()))?;

    let policy = policy::codex_permissions(&req.anima_dir)?;
    let task_cwd = task_cwd(req);
    let write_roots = policy::codex_write_roots(&req.anima_dir, &policy, task_cwd.as_deref())?;
    let tool_cache_root = policy::codex_tool_cache_root(&req.anima_dir);
    let denied_roots = policy::codex_denied_roots(&req.anima_dir, &policy);
    let anima_root = policy::resolve(&req.anima_dir);
    let data_dir = anima_root
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));

    let sandbox_lines = if !denied_roots.is_empty() {
        let root_is_writable = policy.file_roots.iter().any(|r| r == "/");
        let mut shell_rules = vec![
            (":root".to_string(), "read".to_string()),
            (":tmpdir".to_string(), "write".to_string()),
            (":slash_tmp".to_string(), "write".to_string()),
            (path_string(&anima_root), "write".to_string()),
        ];
        let mut mcp_rules = vec![(
            ":root".to_string(),
            if root_is_writable { "write" } else { "read" }.to_string(),
        )];
        if !root_is_writable {
            mcp_rules.push((":tmpdir".to_string(), "write".to_string()));
            mcp_rules.push((":slash_tmp".to_string(), "write".to_string()));
            mcp_rules.push((path_string(&anima_root), "write".to_string()));
        }
        let mut git_forbidden = vec![data_dir.clone()];
        git_forbidden.extend(denied_roots.iter().cloned());
        for root in &write_roots {
            let root_str = path_string(root);
            let parent_name = root
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !parent_name.is_empty()
                && root.file_name().is_some_and(|n| n == "shared")
                && let Some(parent) = root.parent()
            {
                let company_root = path_string(parent);
                setdefault_rule(&mut shell_rules, &company_root, "read");
                setdefault_rule(&mut mcp_rules, &company_root, "read");
            }
            set_rule(&mut shell_rules, &root_str, "write");
            set_rule(&mut mcp_rules, &root_str, "write");
            for git_path in git_metadata_write_paths(root, &git_forbidden) {
                let git_str = path_string(&git_path);
                set_rule(&mut shell_rules, &git_str, "write");
                set_rule(&mut mcp_rules, &git_str, "write");
            }
        }
        for root in &denied_roots {
            let root_str = path_string(&policy::resolve(root));
            set_rule(&mut shell_rules, &root_str, "deny");
            set_rule(&mut mcp_rules, &root_str, "deny");
        }
        if let Some(cache) = &tool_cache_root {
            let cache_str = path_string(cache);
            set_rule(&mut shell_rules, &cache_str, "write");
            set_rule(&mut mcp_rules, &cache_str, "write");
        }
        let internal_codex = policy::resolve(&anima_root.join(".codex_home"));
        set_rule(&mut shell_rules, &path_string(&internal_codex), "deny");
        for ssh_dir in foreign_owned_ssh_config_dirs() {
            set_rule(&mut shell_rules, &ssh_dir, "deny");
        }
        let permissions_path = policy::resolve(&req.anima_dir.join("permissions.json"));
        let permissions_str = path_string(&permissions_path);
        set_rule(&mut shell_rules, &permissions_str, "read");
        set_rule(&mut mcp_rules, &permissions_str, "read");

        let shell_lines = shell_rules
            .iter()
            .map(|(path, access)| {
                format!(
                    "\"{}\" = \"{}\"",
                    escape_toml_string(path),
                    escape_toml_string(access)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mcp_lines = mcp_rules
            .iter()
            .map(|(path, access)| {
                format!(
                    "\"{}\" = \"{}\"",
                    escape_toml_string(path),
                    escape_toml_string(access)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "default_permissions = \"animaworks\"\n\
approval_policy = \"never\"\n\
\n\
[permissions.animaworks.filesystem]\n\
{shell_lines}\n\
\n\
[permissions.animaworks.network]\n\
enabled = true\n\
\n\
[permissions.animaworks_mcp.filesystem]\n\
{mcp_lines}\n\
\n\
[permissions.animaworks_mcp.network]\n\
enabled = true\n"
        )
    } else if policy.file_roots.iter().any(|r| r == "/") {
        "sandbox_mode = \"danger-full-access\"\napproval_policy = \"never\"\n".to_string()
    } else {
        let mut writable_roots = vec![path_string(&req.anima_dir)];
        for root in &write_roots {
            writable_roots.push(path_string(root));
        }
        if let Some(cache) = &tool_cache_root {
            writable_roots.push(path_string(cache));
        }
        let initial_roots = writable_roots.clone();
        for root_str in initial_roots {
            for git_path in
                git_metadata_write_paths(Path::new(&root_str), std::slice::from_ref(&data_dir))
            {
                let git_str = path_string(&git_path);
                if !writable_roots.contains(&git_str) {
                    writable_roots.push(git_str);
                }
            }
        }
        let roots_list = writable_roots
            .iter()
            .map(|r| format!("\"{}\"", escape_toml_string(r)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "sandbox_mode = \"workspace-write\"\n\
approval_policy = \"never\"\n\
\n\
[sandbox_workspace_write]\n\
writable_roots = [{roots_list}]\n\
network_access = true\n"
        )
    };

    let mut mcp_env = if req.mcp.env.is_empty() {
        let runtime = crate::rt::engine::run_env::RuntimeEnvContext::from_request(req);
        let mut env = crate::rt::engine::run_env::build_mcp_env(req, &runtime);
        let path = crate::rt::engine::codex_env::default_path_env(req, executable);
        crate::rt::engine::run_env::env_set_vec(&mut env, "PATH", &path);
        env
    } else {
        req.mcp.env.clone()
    };
    if !denied_roots.is_empty() {
        map_insert(&mut mcp_env, "CODEX_HOME", &path_string(&codex_home));
        map_insert(&mut mcp_env, "ANIMAWORKS_FILE_DENY_ACTIVE", "1");
    }
    let mcp_env_lines = mcp_env
        .iter()
        .map(|(key, value)| format!("{key} = \"{}\"", escape_toml_string(value)))
        .collect::<Vec<_>>()
        .join("\n");

    let (mcp_command, mcp_args) = if !denied_roots.is_empty() {
        let Some(exe) = executable else {
            bail!(
                "Codex CLI executable is required to sandbox the MCP server when file_roots_denied is configured"
            );
        };
        let mut args = vec![
            "sandbox".to_string(),
            "-P".to_string(),
            "animaworks_mcp".to_string(),
            "--".to_string(),
            path_string(&req.mcp.command),
        ];
        args.extend(req.mcp.args.iter().cloned());
        (path_string(exe), args)
    } else {
        (path_string(&req.mcp.command), req.mcp.args.clone())
    };
    let mcp_args_toml = mcp_args
        .iter()
        .map(|arg| format!("\"{}\"", escape_toml_string(arg)))
        .collect::<Vec<_>>()
        .join(", ");

    let provider_section = if settings.is_azure {
        format!(
            "\n\
[model_providers.azure]\n\
name = \"Azure\"\n\
base_url = \"{}\"\n\
env_key = \"{}\"\n\
query_params = {{ api-version = \"{}\" }}\n\
wire_api = \"{}\"\n",
            escape_toml_string(settings.base_url.as_deref().unwrap_or("")),
            escape_toml_string(&settings.env_key),
            escape_toml_string(settings.api_version.as_deref().unwrap_or("")),
            escape_toml_string(&settings.wire_api),
        )
    } else {
        String::new()
    };

    let effort_line = settings
        .reasoning_effort
        .as_ref()
        .filter(|s| !s.is_empty())
        .map(|effort| {
            format!(
                "model_reasoning_effort = \"{}\"\n",
                escape_toml_string(effort)
            )
        })
        .unwrap_or_default();
    let task_compaction_line = if settings.task_compaction_tokens > 0 {
        format!(
            "model_auto_compact_token_limit = {}\n",
            settings.task_compaction_tokens
        )
    } else {
        String::new()
    };
    let project_doc_line = if task_cwd.is_none() {
        "project_doc_max_bytes = 0\n"
    } else {
        ""
    };
    let config_toml = format!(
        "model = \"{}\"\n\
{effort_line}\
{task_compaction_line}\
{project_doc_line}\
model_provider = \"{}\"\n\
model_instructions_file = \"{}\"\n\
developer_instructions = \"{}\"\n\
personality = \"friendly\"\n\
model_verbosity = \"high\"\n\
{sandbox_lines}\
{provider_section}\
\n\
[mcp_servers.aw]\n\
command = \"{}\"\n\
args = [{mcp_args_toml}]\n\
default_tools_approval_mode = \"approve\"\n\
\n\
[mcp_servers.aw.env]\n\
{mcp_env_lines}\n",
        escape_toml_string(&settings.model),
        escape_toml_string(&settings.provider),
        escape_toml_string(&path_string(&instructions_file)),
        escape_toml_string(DEVELOPER_INSTRUCTIONS),
        escape_toml_string(&mcp_command),
    );
    let config_path = codex_home.join("config.toml");
    fs::write(&config_path, config_toml.as_bytes())
        .with_context(|| format!("write {}", config_path.display()))?;
    write_hooks(req, &codex_home)?;
    Ok(Setup {
        codex_home,
        task_cwd,
    })
}

fn map_insert(map: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some((_, existing)) = map.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        map.push((key.to_string(), value.to_string()));
    }
}

fn write_hooks(req: &RunRequest, codex_home: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("current executable")?;
    let parts = [
        path_string(&exe),
        "codex-hook".to_string(),
        "--anima-dir".to_string(),
        path_string(&policy::resolve(&req.anima_dir)),
        "--global-permissions".to_string(),
        path_string(&req.data_dir.join("permissions.global.json")),
    ];
    let hook_cmd = parts
        .iter()
        .map(|part| {
            shlex::try_quote(part)
                .map(|q| q.into_owned())
                .unwrap_or_else(|_| part.clone())
        })
        .collect::<Vec<_>>()
        .join(" ");
    let command_json = ensure_ascii_json(&json_string(&hook_cmd));
    let hooks = format!(
        "{{\n  \"hooks\": {{\n    \"PreToolUse\": [\n      {{\n        \"matcher\": \"Bash\",\n        \"hooks\": [\n          {{\n            \"type\": \"command\",\n            \"command\": {command_json},\n            \"timeout\": 30\n          }}\n        ]\n      }}\n    ]\n  }}\n}}\n"
    );
    let path = codex_home.join("hooks.json");
    fs::write(&path, hooks.as_bytes()).with_context(|| format!("write {}", path.display()))
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Escape non-ASCII JSON string content the way Python `json.dumps(ensure_ascii=True)` does.
fn ensure_ascii_json(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let code = ch as u32;
            if code <= 0xFFFF {
                out.push_str(&format!("\\u{code:04x}"));
            } else {
                let offset = code - 0x1_0000;
                let high = 0xD800 + (offset >> 10);
                let low = 0xDC00 + (offset & 0x3FF);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::engine::Mode;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn normalize_golden(text: &str, root: &Path) -> String {
        let mut roots = vec![root.to_string_lossy().into_owned()];
        if let Ok(canon) = root.canonicalize() {
            roots.push(canon.to_string_lossy().into_owned());
        }
        roots.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut out = text.to_string();
        for value in roots {
            out = out.replace(&value, "{{ROOT}}");
        }
        out.replace("/Users/user/dev/animaworks", "{{V1_ROOT}}")
    }

    #[test]
    fn golden_config_and_hooks_for_three_sandbox_variants() -> Result<()> {
        let golden_base = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/golden/codex_setup");
        let mcp_env_pairs: Vec<(String, String)> =
            serde_json::from_str(&fs::read_to_string(golden_base.join("mcp_env.json"))?)?;
        for variant in ["danger", "workspace", "denied"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            let data = root.join("data");
            let anima_dir = data.join("animas").join("sora");
            fs::create_dir_all(&anima_dir)?;
            fs::create_dir_all(data.join("companies/co/shared"))?;
            fs::create_dir_all(data.join("companies/co/knowledge"))?;
            fs::create_dir_all(data.join("companies/co/skills"))?;
            if variant == "denied" {
                fs::create_dir_all(data.join("companies/other"))?;
            }
            fs::create_dir_all(root.join("workspace/.git"))?;
            fs::create_dir_all(root.join("denied-root"))?;
            fs::create_dir_all(root.join("home"))?;
            fs::create_dir_all(root.join("bin"))?;
            let fake_codex = root.join("bin").join("codex");
            fs::write(&fake_codex, "#!/bin/sh\nexit 0\n")?;
            let mut perms = fs::metadata(&fake_codex)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_codex, perms)?;
            fs::write(data.join("config.json"), "{}\n")?;
            fs::write(
                anima_dir.join("status.json"),
                serde_json::json!({
                    "company": "co",
                    "model": "codex/gpt-5",
                    "thinking_effort": "medium",
                    "task_compaction_tokens": 1234,
                })
                .to_string(),
            )?;
            let base_permissions = serde_json::json!({
                "version": 1,
                "commands": {"allow_all": true, "allow": [], "deny": []},
                "external_tools": {"allow_all": true, "allow": [], "deny": []},
            });
            let mut permissions = base_permissions;
            match variant {
                "danger" => {
                    permissions["file_roots"] = serde_json::json!(["/"]);
                    permissions["file_roots_denied"] = serde_json::json!([]);
                }
                "workspace" => {
                    permissions["file_roots"] = serde_json::json!([root.join("workspace")]);
                    permissions["file_roots_denied"] = serde_json::json!([]);
                }
                _ => {
                    permissions["file_roots"] = serde_json::json!(["/"]);
                    permissions["file_roots_denied"] =
                        serde_json::json!([root.join("denied-root")]);
                }
            }
            fs::write(anima_dir.join("permissions.json"), permissions.to_string())?;
            let mcp_command = root.join("bin").join("mcp-server");
            let mcp_env = mcp_env_pairs
                .iter()
                .map(|(k, v)| (k.clone(), v.replace("{{ROOT}}", &root.to_string_lossy())))
                .collect();
            let req = RunRequest {
                effort_override: false,
                anima: "sora".into(),
                anima_dir: anima_dir.clone(),
                data_dir: data.clone(),
                mode: Mode::C,
                model: "codex/gpt-5".into(),
                credential: None,
                thinking_effort: Some("medium".into()),
                system_prompt: "system prompt\n".into(),
                user_prompt: "hello".into(),
                cwd: anima_dir.clone(),
                trigger: "chat".into(),
                session_type: "chat".into(),
                thread_id: "default".into(),
                resume: false,
                streaming: false,
                worker_slot: None,
                idle_timeout: Duration::from_secs(5),
                prior_messages: Vec::new(),
                images: Vec::new(),
                deadline: None,
                interrupt: None,
                mcp: crate::rt::engine::McpLaunch {
                    command: mcp_command.clone(),
                    args: vec!["-m".into(), "aw.mcp".into()],
                    env: mcp_env,
                },
                env: vec![],
            };
            let settings = resolve_model_settings(&req)?;
            let setup = write_setup(
                &req,
                &settings,
                Some(&fake_codex),
                &root.join("home").to_string_lossy(),
            )?;
            let actual_config = normalize_golden(
                &fs::read_to_string(setup.codex_home.join("config.toml"))?,
                root,
            );
            let actual_hooks = normalize_golden(
                &fs::read_to_string(setup.codex_home.join("hooks.json"))?,
                root,
            );
            let mcp_command_norm = normalize_golden(&mcp_command.to_string_lossy(), root);
            let rust_args: Vec<String> = if variant == "denied" {
                vec![
                    "sandbox".into(),
                    "-P".into(),
                    "animaworks_mcp".into(),
                    "--".into(),
                    mcp_command_norm.clone(),
                    "-m".into(),
                    "aw.mcp".into(),
                ]
            } else {
                vec!["-m".into(), "aw.mcp".into()]
            };
            let mcp_command_norm = if variant == "denied" {
                normalize_golden(&fake_codex.to_string_lossy(), root)
            } else {
                mcp_command_norm
            };
            let args_toml = rust_args
                .iter()
                .map(|arg| format!("\"{arg}\""))
                .collect::<Vec<_>>()
                .join(", ");
            let golden_config = fs::read_to_string(golden_base.join(variant).join("config.toml"))?;
            let expected_config = golden_config
                .replace("{{RUST_MCP_COMMAND}}", &mcp_command_norm)
                .replace("{{RUST_MCP_ARGS}}", &args_toml);
            assert_eq!(actual_config, expected_config, "config mismatch: {variant}");

            let exe = std::env::current_exe()?;
            let hook_parts = [
                exe.to_string_lossy().into_owned(),
                "codex-hook".to_string(),
                "--anima-dir".to_string(),
                crate::policy::resolve(&req.anima_dir)
                    .to_string_lossy()
                    .into_owned(),
                "--global-permissions".to_string(),
                req.data_dir
                    .join("permissions.global.json")
                    .to_string_lossy()
                    .into_owned(),
            ];
            let hook_cmd = hook_parts
                .iter()
                .map(|part| {
                    shlex::try_quote(part)
                        .map(|q| q.into_owned())
                        .unwrap_or_else(|_| part.clone())
                })
                .collect::<Vec<_>>()
                .join(" ");
            let hook_cmd_norm = normalize_golden(&hook_cmd, root);
            let hook_json = serde_json::to_string(&hook_cmd_norm)?;
            let golden_hooks = fs::read_to_string(golden_base.join(variant).join("hooks.json"))?;
            let expected_hooks = golden_hooks.replace("\"{{RUST_HOOK_COMMAND_JSON}}\"", &hook_json);
            assert_eq!(actual_hooks, expected_hooks, "hooks mismatch: {variant}");
        }
        Ok(())
    }

    #[test]
    fn escapes_toml_and_globs() {
        assert_eq!(
            escape_toml_string("a\"b\\c\n\u{1}"),
            "a\\\"b\\\\c\\n\\u0001"
        );
        assert!(glob_match("gpt-5*", "gpt-5-mini"));
        assert!(glob_match("gpt-?mini", "gpt-5mini"));
        assert!(glob_match("gpt-[0-5]*", "gpt-3-x"));
        assert!(!glob_match("gpt-[!0-5]*", "gpt-3-x"));
        assert!(glob_match("codex/*", "codex/gpt-5"));
        assert_eq!(resolve_codex_model("codex/gpt-5"), "gpt-5");
        assert_eq!(resolve_codex_model("openai-codex/gpt-5"), "gpt-5");
        assert_eq!(
            resolve_codex_model("codex/openai-codex/gpt-5"),
            "openai-codex/gpt-5"
        );
        assert_eq!(ensure_ascii_json("\"é\""), "\"\\u00e9\"");
    }

    fn config_request(root: &Path) -> RunRequest {
        let data = root.join("data");
        let anima_dir = data.join("animas").join("sora");
        let home = root.join("home");
        fs::create_dir_all(&anima_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(data.join("config.json"), "{}\n").unwrap();
        RunRequest {
            effort_override: false,
            anima: "sora".into(),
            anima_dir: anima_dir.clone(),
            data_dir: data,
            mode: Mode::C,
            model: String::new(),
            credential: None,
            thinking_effort: None,
            system_prompt: "system".into(),
            user_prompt: "user".into(),
            cwd: anima_dir,
            trigger: "chat".into(),
            session_type: "chat".into(),
            thread_id: "default".into(),
            resume: false,
            streaming: false,
            worker_slot: Some(2),
            idle_timeout: Duration::from_secs(5),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: crate::rt::engine::McpLaunch {
                command: PathBuf::from("/bin/mcp"),
                args: vec![],
                env: vec![],
            },
            env: vec![("HOME".into(), home.to_string_lossy().into_owned())],
        }
    }

    #[test]
    fn resolves_status_defaults_and_reasoning_precedence() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut req = config_request(root);
        fs::write(
            req.data_dir.join("config.json"),
            r#"{
                "animas":{"sora":{"model":"codex/from-anima","credential":"wrong"}},
                "anima_defaults":{
                    "model":"codex/gpt-5",
                    "credential":"key",
                    "thinking_effort":"low"
                },
                "credentials":{"key":{
                    "type":"api_key",
                    "api_key":"sk-test",
                    "base_url":"https://api.openai.com/v1",
                    "keys":{"codex_reasoning_effort":"high"}
                }}
            }"#,
        )?;
        req.model.clear();
        req.credential = None;
        req.thinking_effort = None;
        fs::write(req.anima_dir.join("status.json"), "not json")?;
        let settings = resolve_model_settings(&req)?;
        assert_eq!(settings.model, "gpt-5");
        assert_eq!(settings.raw_model, "codex/gpt-5");
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(settings.credential_name.as_deref(), Some("key"));

        fs::write(
            req.data_dir.join("config.json"),
            r#"{
                "anima_defaults":{"model":"codex/gpt-5","credential":"key"},
                "credentials":{"key":{"type":"api_key","api_key":"sk-test"}}
            }"#,
        )?;
        fs::write(
            req.data_dir.join("models.json"),
            r#"{"codex/gpt-5*":{"reasoning_effort":"medium"}}"#,
        )?;
        let settings = resolve_model_settings(&req)?;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("medium"));

        // An effort picked in the chat beats both.
        req.thinking_effort = Some("xhigh".into());
        req.effort_override = true;
        let settings = resolve_model_settings(&req)?;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("xhigh"));

        fs::write(req.anima_dir.join("status.json"), "[]")?;
        let settings = resolve_model_settings(&req)?;
        assert_eq!(settings.model, "gpt-5");
        Ok(())
    }

    #[test]
    fn write_setup_accepts_permissions_without_commands_and_missing_status() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let req = config_request(root);
        fs::write(
            req.anima_dir.join("permissions.json"),
            r#"{"file_roots":["/"]}"#,
        )?;
        fs::write(req.anima_dir.join("status.json"), "{broken")?;
        let settings = resolve_model_settings(&req)?;
        assert_eq!(settings.model, "");
        let executable = root.join("codex");
        fs::write(&executable, "#!/bin/sh\n")?;
        let home = req.env[0].1.clone();
        let setup = write_setup(&req, &settings, Some(&executable), &home)?;
        assert_eq!(
            setup.codex_home,
            req.anima_dir.join(".codex_home/workers/2")
        );
        let config = fs::read_to_string(setup.codex_home.join("config.toml"))?;
        assert!(config.contains("model = \"\""));
        assert!(config.contains("project_doc_max_bytes = 0"));
        assert!(setup.codex_home.join("hooks.json").is_file());
        Ok(())
    }
}
