//! Full system prompt facade (v1 `core/agent/priming.py` and
//! `core/prompt/builder.py::build_system_prompt`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, FixedOffset};
use regex::Regex;

use super::assembler::{allocate_sections, assemble_with_tags, compute_system_budget};
use super::config::{self as prompt_config, AnimaConfig as PromptAnimaConfig};
use super::context::compose_system_budget;
use super::groups123::{EventContext as GroupEventContext, group1, group2, group3};
use super::groups456::{group4, group5, group6};
use super::priming::EventContext;
use super::readers::{self, Clock as PromptClock};
use super::session::{
    SESSION_TYPE_HEARTBEAT, SESSION_TYPE_INBOX, resolve_runtime_session_type,
    trigger_uses_chat_session,
};
use super::skills;
use super::tokens::estimate_tokens;
use crate::rt::assets;
use crate::rt::config::Config;
use crate::rt::runtime::prompt_log::Clock;

const REFERENCE_WINDOW: f64 = 128_000.0;

/// v1 `core/agent/priming.py` `SystemPromptContext`.
#[derive(Debug, Clone)]
pub struct SystemPromptContext {
    pub event_context: Option<EventContext>,
    pub execution_mode: String,
    pub message: String,
    pub trigger: String,
    pub context_window: i64,
    pub thread_id: String,
    pub shortterm_text: String,
}

/// v1 `_compose_system_prompt` + `build_system_prompt`.
pub fn compose_system_prompt(
    anima_dir: &Path,
    data_dir: &Path,
    config: &Config,
    clock: &Clock,
    ctx: &SystemPromptContext,
) -> Result<String> {
    let prompt_config = prompt_config_from_runtime(data_dir, config);
    let prompt_clock = prompt_clock_from_runtime(clock);

    let (tool_registry, _personal_tools) = skills::tool_inputs(anima_dir);
    let (limit, reserved, system_budget) = compose_system_budget(
        ctx.context_window,
        &ctx.message,
        tool_registry.len(),
        &ctx.execution_mode,
    );
    let budget = compute_system_budget(ctx.context_window, Some(system_budget), &prompt_config);

    let session_type = resolve_runtime_session_type(&ctx.trigger);
    let is_heartbeat = session_type == SESSION_TYPE_HEARTBEAT;
    let is_inbox = session_type == SESSION_TYPE_INBOX;
    let is_chat = trigger_uses_chat_session(&ctx.trigger);
    let is_background_auto = !is_chat;
    let scale = (ctx.context_window as f64 / REFERENCE_WINDOW).min(1.0);
    let other_animas = discover_other_animas(anima_dir, data_dir);

    let permissions = read_permissions(anima_dir)?;
    let permissions_text = format_permissions_for_prompt(&permissions, &anima_name(anima_dir));

    let event_context = ctx.event_context.as_ref().map(|event| GroupEventContext {
        sender_profile: event.sender_profile.clone(),
        pending_tasks: event.pending_tasks.clone(),
        recent_outbound: event.recent_outbound.clone(),
        pending_human_notifications: event.pending_human_notifications.clone(),
    });

    let g1 = group1(anima_dir, data_dir, &prompt_config, is_chat, is_inbox);
    let g2 = group2(anima_dir, data_dir, &permissions_text, is_background_auto);
    let g3 = group3(
        anima_dir,
        data_dir,
        &prompt_config,
        &prompt_clock,
        scale,
        event_context.as_ref(),
        is_heartbeat,
        is_chat,
        &ctx.shortterm_text,
    );
    let g4 = group4(
        anima_dir,
        &ctx.execution_mode,
        is_heartbeat,
        is_chat,
        &ctx.thread_id,
    );
    let g5 = group5(
        anima_dir,
        &other_animas,
        &ctx.execution_mode,
        is_background_auto,
        &prompt_config,
    );
    let g6 = group6(&ctx.execution_mode, is_chat, is_background_auto);

    // Keep dynamic state after cacheable instructions (v1 order).
    let mut sections = Vec::new();
    sections.extend(g1);
    sections.extend(g2);
    sections.extend(g4);
    sections.extend(g5);
    sections.extend(g6);
    sections.extend(g3);

    let allocated = allocate_sections(&sections, budget, &prompt_config);
    let result = assemble_with_tags(&allocated);

    let estimated = estimate_tokens(&result) as i64 + reserved;
    if estimated > limit {
        let estimated_text = estimated.to_string();
        let limit_text = limit.to_string();
        return Err(anyhow!(assets::t(
            "agent.context_cannot_fit_safely",
            &[
                ("estimated", estimated_text.as_str()),
                ("limit", limit_text.as_str())
            ],
        )));
    }
    Ok(result)
}

/// v1 `_collect_event_context`.
pub fn collect_event_context(
    anima_dir: &Path,
    data_dir: &Path,
    trigger: &str,
    clock: &Clock,
) -> EventContext {
    let sender = if trigger.starts_with("goal:") {
        "goal"
    } else {
        trigger.strip_prefix("message:").unwrap_or("human")
    };
    let channel = resolve_runtime_session_type(trigger);
    let now = clock();
    super::priming::engine::collect_event_context_with_data_dir(
        data_dir, anima_dir, sender, channel, None, now,
    )
}

/// v1 `_load_context_window_overrides`: load `model_context_windows` from config.json,
/// returning an empty map on any failure.
pub fn load_context_window_overrides(data_dir: &Path) -> BTreeMap<String, i64> {
    let path = data_dir.join("config.json");
    let config = match crate::rt::config::load_config(&path) {
        Ok(config) => config,
        Err(_) => return BTreeMap::new(),
    };
    config
        .model_context_windows
        .iter()
        .map(|(model, window)| (model.clone(), *window))
        .collect()
}

/// v1 `_preflight_size_check`: drop NUL bytes from both prompts and return them.
/// The byte thresholds only emit logs in v1 and never rewrite the prompts.
pub fn preflight_size_check(system_prompt: String, prompt: String) -> (String, String) {
    if system_prompt.contains('\0') || prompt.contains('\0') {
        return (system_prompt.replace('\0', ""), prompt.replace('\0', ""));
    }
    (system_prompt, prompt)
}

/// v1 `AgentCore._extract_sender`.
pub fn extract_sender(prompt: &str, trigger: &str) -> String {
    let _ = prompt;
    if trigger.starts_with("goal:") {
        return "goal".to_string();
    }
    match trigger.strip_prefix("message:") {
        Some(rest) => rest.to_string(),
        None => trigger.to_string(),
    }
}

fn prompt_clock_from_runtime(clock: &Clock) -> PromptClock {
    let now = clock();
    PromptClock::new(now, zone_label(&now))
}

fn zone_label(now: &DateTime<FixedOffset>) -> String {
    let offset = now.offset().local_minus_utc();
    if offset == 9 * 3600 {
        return "JST".to_string();
    }
    if offset == 0 {
        return "UTC".to_string();
    }
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    format!("UTC{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

fn prompt_config_from_runtime(data_dir: &Path, config: &Config) -> prompt_config::Config {
    let mut out = prompt_config::Config::load(data_dir);
    out.locale = config.locale.clone();
    out.prompt = prompt_config::PromptConfig {
        identity_business_exclude_headings: config
            .prompt
            .identity_business_exclude_headings
            .clone(),
        system_prompt_target_tokens: config.prompt.system_prompt_target_tokens,
        system_prompt_ceiling_pct: config.prompt.system_prompt_ceiling_pct,
    };
    out.priming = prompt_config::PrimingConfig {
        max_tokens: config.priming.max_tokens,
    };
    out.heartbeat = prompt_config::HeartbeatConfig {
        resolved_interaction_reminder_hours: config.heartbeat.resolved_interaction_reminder_hours,
    };
    out.model_context_windows = config
        .model_context_windows
        .iter()
        .map(|(model, window)| (model.clone(), *window))
        .collect();
    out.human_notification_enabled = config.human_notification.enabled;
    out.animas = config
        .animas
        .iter()
        .map(|(name, anima)| {
            (
                name.clone(),
                PromptAnimaConfig {
                    supervisor: anima.supervisor.clone(),
                    company: anima.company.clone(),
                    speciality: anima.speciality.clone(),
                    model: anima.model.clone(),
                    heartbeat_enabled: anima.heartbeat_enabled,
                    token_budget_monthly: anima.token_budget_monthly,
                    aliases: anima.aliases.clone(),
                },
            )
        })
        .collect();
    out.workspaces = config
        .workspaces
        .iter()
        .map(|(alias, path)| (alias.clone(), path.clone()))
        .collect();
    out.skills_external_roots = config
        .extra
        .get("skills")
        .and_then(|skills| skills.get("external_roots"))
        .map(|roots| match roots {
            serde_json::Value::Array(items) => {
                crate::rt::skills::index::parse_external_roots_array(items)
            }
            _ => Vec::new(),
        })
        .unwrap_or(out.skills_external_roots);
    out
}

fn anima_name(anima_dir: &Path) -> String {
    anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn discover_other_animas(anima_dir: &Path, data_dir: &Path) -> Vec<String> {
    let denied = readers::load_denied_roots(anima_dir, data_dir);
    let all_animas = readers::scan_all_animas(&data_dir.join("animas"), data_dir, &denied);
    let visible = readers::filter_company_visible_animas(anima_dir, all_animas);
    let self_name = anima_dir.file_name().and_then(|name| name.to_str());
    visible
        .keys()
        .filter(|name| Some(name.as_str()) != self_name)
        .cloned()
        .collect()
}

#[derive(Debug, Clone)]
pub(crate) struct Permissions {
    pub(crate) file_roots: Vec<String>,
    pub(crate) file_roots_readonly: Vec<String>,
    pub(crate) file_roots_denied: Vec<String>,
    pub(crate) commands_allow_all: bool,
    pub(crate) commands_allow: Vec<String>,
    pub(crate) commands_deny: Vec<String>,
    pub(crate) external_allow_all: bool,
    pub(crate) external_allow: Vec<String>,
    pub(crate) external_deny: Vec<String>,
    pub(crate) tool_personal: bool,
    pub(crate) tool_shared: bool,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            file_roots: vec!["/".to_string()],
            file_roots_readonly: Vec::new(),
            file_roots_denied: Vec::new(),
            commands_allow_all: true,
            commands_allow: Vec::new(),
            commands_deny: Vec::new(),
            external_allow_all: true,
            external_allow: Vec::new(),
            external_deny: Vec::new(),
            tool_personal: true,
            tool_shared: false,
        }
    }
}

/// v1 `load_permissions` with `read_only=True` (the only parser; `memory::permissions` adapts it).
pub(crate) fn read_permissions(anima_dir: &Path) -> Result<Permissions> {
    let json_path = anima_dir.join("permissions.json");
    let json_exists = match fs::symlink_metadata(&json_path) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(anyhow!("failed to stat permissions.json: {err}")),
    };
    if json_exists {
        let text = fs::read_to_string(&json_path)
            .map_err(|err| anyhow!("failed to read permissions.json: {err}"))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|err| anyhow!("failed to parse permissions.json: {err}"))?;
        let Some(map) = value.as_object() else {
            bail!("permissions.json is not a JSON object");
        };
        return permissions_from_json(map);
    }
    let md_path = anima_dir.join("permissions.md");
    if md_path.is_file() {
        let text = match fs::read_to_string(&md_path) {
            Ok(text) => text,
            Err(_) => return Ok(Permissions::default()),
        };
        Ok(parse_permissions_md(&text))
    } else {
        Ok(Permissions::default())
    }
}

fn read_string_list(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<Vec<String>>> {
    let Some(value) = map.get(key) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or_else(|| anyhow!("permissions.json field {key} must be an array"))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(
            item.as_str()
                .ok_or_else(|| anyhow!("permissions.json field {key} must contain strings"))?
                .to_string(),
        );
    }
    Ok(Some(out))
}

fn read_bool(
    map: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: bool,
) -> Result<bool> {
    let Some(value) = map.get(key) else {
        return Ok(default);
    };
    value
        .as_bool()
        .ok_or_else(|| anyhow!("permissions.json field {key} must be a boolean"))
}

fn normalize_denied_root(root: &str) -> Result<String> {
    if root.chars().any(|c| c == '*' || c == '?' || c == '[') {
        bail!("file_roots_denied does not support glob patterns: {root:?}");
    }
    let path = Path::new(root);
    if !path.is_absolute() {
        bail!("file_roots_denied entries must be absolute paths: {root:?}");
    }
    match fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved.to_string_lossy().to_string()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(resolve_missing_path(path)),
        // v1 resolves with `Path.resolve()` (strict=False), which fails only on a symlink loop.
        // A sandbox that hides the denied root itself still keeps the entry,
        // resolved as far as it can be read, so the deny list stays whole.
        Err(err) if err.raw_os_error() != Some(libc::ELOOP) => {
            Ok(crate::policy::resolve(path).to_string_lossy().to_string())
        }
        Err(err) => Err(anyhow!(
            "file_roots_denied entry cannot be resolved: {root:?}: {err}"
        )),
    }
}

fn resolve_missing_path(path: &Path) -> String {
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        if let Ok(base) = fs::canonicalize(&current) {
            let mut resolved = base;
            for component in suffix.iter().rev() {
                match component.to_str() {
                    Some(".") => {}
                    Some("..") => {
                        resolved.pop();
                    }
                    _ => resolved.push(component),
                }
            }
            return resolved.to_string_lossy().to_string();
        }
        let Some(name) = current.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    lexical_absolute(path)
}

fn lexical_absolute(path: &Path) -> String {
    let mut components: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => components.clear(),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                components.pop();
            }
            other => components.push(other.as_os_str().to_os_string()),
        }
    }
    let mut out = std::ffi::OsString::from("/");
    for component in components {
        out.push(component);
        out.push("/");
    }
    let mut text = out.to_string_lossy().to_string();
    if text.len() > 1 {
        text.pop();
    }
    text
}

fn permissions_from_json(map: &serde_json::Map<String, serde_json::Value>) -> Result<Permissions> {
    let mut out = Permissions::default();
    if let Some(version) = map.get("version")
        && !version.is_i64()
        && !version.is_u64()
    {
        bail!("permissions.json field version must be an integer");
    }
    if let Some(roots) = read_string_list(map, "file_roots")? {
        out.file_roots = roots;
    }
    if let Some(roots) = read_string_list(map, "file_roots_readonly")? {
        out.file_roots_readonly = roots;
    }
    if let Some(roots) = read_string_list(map, "file_roots_denied")? {
        out.file_roots_denied = roots
            .iter()
            .map(|root| normalize_denied_root(root))
            .collect::<Result<Vec<_>>>()?;
    }
    if let Some(value) = map.get("commands") {
        let commands = value
            .as_object()
            .ok_or_else(|| anyhow!("permissions.json field commands must be an object"))?;
        out.commands_allow_all = read_bool(commands, "allow_all", true)?;
        if let Some(items) = read_string_list(commands, "allow")? {
            out.commands_allow = items;
        }
        if let Some(items) = read_string_list(commands, "deny")? {
            out.commands_deny = items;
        }
    }
    if let Some(value) = map.get("external_tools") {
        let tools = value
            .as_object()
            .ok_or_else(|| anyhow!("permissions.json field external_tools must be an object"))?;
        out.external_allow_all = read_bool(tools, "allow_all", true)?;
        if let Some(items) = read_string_list(tools, "allow")? {
            out.external_allow = items;
        }
        if let Some(items) = read_string_list(tools, "deny")? {
            out.external_deny = items;
        }
    }
    if let Some(value) = map.get("tool_creation") {
        let creation = value
            .as_object()
            .ok_or_else(|| anyhow!("permissions.json field tool_creation must be an object"))?;
        out.tool_personal = read_bool(creation, "personal", true)?;
        out.tool_shared = read_bool(creation, "shared", false)?;
    }
    Ok(out)
}

pub(crate) fn parse_permissions_md(text: &str) -> Permissions {
    let (commands_allow_all, commands_allow, commands_deny) = extract_commands(text);
    let (external_allow_all, external_allow, external_deny) = extract_external_tools(text);
    let (tool_personal, tool_shared) = extract_tool_creation(text);
    Permissions {
        file_roots: extract_file_roots(text),
        file_roots_readonly: Vec::new(),
        file_roots_denied: Vec::new(),
        commands_allow_all,
        commands_allow,
        commands_deny,
        external_allow_all,
        external_allow,
        external_deny,
        tool_personal,
        tool_shared,
    }
}

fn extract_file_roots(text: &str) -> Vec<String> {
    let headers = [
        "ファイル操作",
        "読める場所",
        "File Operations",
        "Readable Locations",
    ];
    let mut roots = Vec::new();
    let mut found_section = false;
    let mut in_section = false;
    for line in text.lines() {
        let stripped = line.trim();
        if headers.iter().any(|header| stripped.contains(header)) {
            found_section = true;
            in_section = true;
            continue;
        }
        if in_section && stripped.starts_with('#') {
            break;
        }
        if in_section && stripped.starts_with('-') {
            let item = stripped.trim_start_matches('-').trim_start();
            let item = item.split(':').next().unwrap_or("").trim();
            if item.starts_with('/') {
                roots.push(item.to_string());
            }
        }
    }
    if !roots.is_empty() {
        roots
    } else if found_section {
        Vec::new()
    } else {
        vec!["/".to_string()]
    }
}

fn extract_commands(text: &str) -> (bool, Vec<String>, Vec<String>) {
    let mut deny = Vec::new();
    let mut in_denied = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.contains("実行できないコマンド") || stripped.contains("Denied Commands")
        {
            in_denied = true;
            continue;
        }
        if in_denied && stripped.starts_with('#') {
            break;
        }
        if in_denied && !stripped.is_empty() {
            let values = stripped.trim_start_matches(['-', '*', ' ']);
            for part in values.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    deny.push(part.to_string());
                }
            }
        }
    }
    let mut allow = Vec::new();
    let mut in_allowed = false;
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.contains("コマンド実行")
            || stripped.contains("実行できるコマンド")
            || stripped.contains("Executable Commands")
            || stripped.contains("Command Execution")
        {
            in_allowed = true;
            continue;
        }
        if in_allowed && stripped.starts_with('#') {
            break;
        }
        if in_allowed && stripped.starts_with('-') {
            let item = stripped.trim_start_matches('-').trim_start();
            let item = item.split(':').next().unwrap_or("").trim();
            if !item.is_empty() && !item.starts_with('/') {
                allow.push(item.to_string());
            }
        }
    }
    if allow.is_empty() {
        (true, allow, deny)
    } else {
        (false, allow, deny)
    }
}

fn extract_external_tools(text: &str) -> (bool, Vec<String>, Vec<String>) {
    if !text.contains("外部ツール") && !text.contains("External Tools") {
        return (true, Vec::new(), Vec::new());
    }
    let allow_re =
        Regex::new(r"(?i)^[-*]?\s*(\w+)\s*:\s*(OK|yes|enabled|true|全権限|読み取り.*)\s*$")
            .expect("valid external allow regex");
    let all_re = Regex::new(r"(?i)^[-*]?\s*all\s*:\s*(OK|yes|enabled|true)\s*$")
        .expect("valid external all regex");
    let deny_re = Regex::new(r"(?i)^[-*]?\s*(\w+)\s*:\s*(no|deny|disabled|false)\s*$")
        .expect("valid external deny regex");
    let mut has_all = false;
    let mut allow = Vec::new();
    let mut deny = Vec::new();
    for line in text.lines() {
        let stripped = line.trim();
        if all_re.is_match(stripped) {
            has_all = true;
            continue;
        }
        if let Some(caps) = deny_re.captures(stripped) {
            deny.push(caps[1].to_string());
            continue;
        }
        if let Some(caps) = allow_re.captures(stripped) {
            allow.push(caps[1].to_string());
        }
    }
    if has_all {
        (true, allow, deny)
    } else if !allow.is_empty() {
        (false, allow, deny)
    } else {
        (true, Vec::new(), deny)
    }
}

fn extract_tool_creation(text: &str) -> (bool, bool) {
    let mut personal = true;
    let mut shared = false;
    if !text.contains("ツール作成") && !text.contains("Tool Creation") {
        return (personal, shared);
    }
    let perm_re = Regex::new(
        r"(?i)^[-*]?\s*(個人ツール|personal|共有ツール|shared)\s*:\s*(OK|yes|enabled|true|no|deny|disabled|false)\s*$",
    )
    .expect("valid tool creation regex");
    for line in text.lines() {
        if let Some(caps) = perm_re.captures(line.trim()) {
            let key = caps[1].to_lowercase();
            let raw = caps[2].to_lowercase();
            let value = matches!(raw.as_str(), "ok" | "yes" | "enabled" | "true");
            if key == "個人ツール" || key == "personal" {
                personal = value;
            } else if key == "共有ツール" || key == "shared" {
                shared = value;
            }
        }
    }
    (personal, shared)
}

fn format_permissions_for_prompt(config: &Permissions, anima_name: &str) -> String {
    let mut lines = Vec::new();
    let open_roots = config.file_roots.len() == 1 && config.file_roots[0] == "/";
    if !open_roots {
        if config.file_roots.is_empty() && config.file_roots_readonly.is_empty() {
            lines.push(
                "- File access: own directory and shared framework directories only".to_string(),
            );
        } else {
            if !config.file_roots.is_empty() {
                lines.push(format!(
                    "- Read/write access: {}",
                    config.file_roots.join(", ")
                ));
            }
            if !config.file_roots_readonly.is_empty() {
                lines.push(format!(
                    "- Read-only access: {}",
                    config.file_roots_readonly.join(", ")
                ));
            }
        }
    }
    if !config.file_roots_denied.is_empty() {
        lines.push(format!(
            "- Denied file access (read/write; overrides all grants): {}",
            config.file_roots_denied.join(", ")
        ));
    }
    if !config.commands_allow_all {
        if !config.commands_allow.is_empty() {
            lines.push(format!(
                "- Allowed commands: {}",
                config.commands_allow.join(", ")
            ));
        } else {
            lines.push("- Commands: none allowed".to_string());
        }
    }
    if !config.commands_deny.is_empty() {
        lines.push(format!(
            "- Additionally denied commands: {}",
            config.commands_deny.join(", ")
        ));
    }
    if !config.external_allow_all {
        if !config.external_allow.is_empty() {
            lines.push(format!(
                "- Allowed external tools: {}",
                config.external_allow.join(", ")
            ));
        } else {
            lines.push("- External tools: none allowed".to_string());
        }
    }
    if !config.external_deny.is_empty() {
        lines.push(format!(
            "- Denied external tools: {}",
            config.external_deny.join(", ")
        ));
    }
    if !config.tool_personal {
        lines.push("- Personal tool creation: not allowed".to_string());
    }
    if config.tool_shared {
        lines.push("- Shared tool creation: allowed".to_string());
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("## Permissions: {anima_name}\n{}", lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_sender_matches_v1() {
        assert_eq!(extract_sender("m", "message:boss"), "boss");
        assert_eq!(extract_sender("m", "message:"), "");
        assert_eq!(extract_sender("m", "heartbeat"), "heartbeat");
        assert_eq!(extract_sender("m", "inbox:boss"), "inbox:boss");
    }

    #[test]
    fn preflight_strips_nul_bytes_only() {
        let (system, prompt) = preflight_size_check("a\0b".to_string(), "c\0".to_string());
        assert_eq!(system, "ab");
        assert_eq!(prompt, "c");
        let big = "x".repeat(1_200_010);
        let (system, prompt) = preflight_size_check(big.clone(), "ok".to_string());
        assert_eq!(system, big);
        assert_eq!(prompt, "ok");
    }

    #[test]
    fn invalid_permissions_json_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("permissions.json"), "{not json").expect("write");
        assert!(read_permissions(dir.path()).is_err());

        fs::write(
            dir.path().join("permissions.json"),
            r#"{"file_roots":"/","commands":{"allow_all":"yes"}}"#,
        )
        .expect("write");
        assert!(read_permissions(dir.path()).is_err());

        fs::write(
            dir.path().join("permissions.json"),
            r#"{"file_roots":["/"],"file_roots_denied":["relative/path"]}"#,
        )
        .expect("write");
        assert!(read_permissions(dir.path()).is_err());
    }

    #[test]
    fn denied_root_that_cannot_be_read_is_kept_resolved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(dir.path()).expect("canonical tempdir");
        let closed = base.join("closed");
        let denied = closed.join("secret");
        fs::create_dir_all(&denied).expect("mkdir");
        // A denied root given as a symlink resolves to its target, as v1 `Path.resolve()` does.
        let link = base.join("link");
        std::os::unix::fs::symlink(&denied, &link).expect("symlink");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).expect("chmod");
        let unreadable = fs::canonicalize(&denied)
            .err()
            .map(|e| e.kind() == std::io::ErrorKind::PermissionDenied);
        let anima = base.join("anima");
        fs::create_dir(&anima).expect("mkdir anima");
        fs::write(
            anima.join("permissions.json"),
            format!(
                r#"{{"file_roots":["/"],"file_roots_denied":[{:?},{:?}]}}"#,
                denied.to_string_lossy(),
                link.to_string_lossy()
            ),
        )
        .expect("write");
        let loaded = read_permissions(&anima);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).expect("chmod back");
        if unreadable != Some(true) {
            // Running as root: the closed folder stays readable, so there is nothing to test.
            return;
        }
        let loaded = loaded.expect("permissions load although the denied root is unreadable");
        let denied = denied.to_string_lossy().to_string();
        assert_eq!(loaded.file_roots_denied, vec![denied.clone(), denied]);
    }

    #[test]
    fn permissions_formatting_matches_v1() {
        let config = Permissions {
            file_roots: vec!["/work".to_string()],
            file_roots_readonly: vec!["/ref".to_string()],
            file_roots_denied: vec!["/secret".to_string()],
            commands_allow_all: false,
            commands_allow: vec!["ls".to_string()],
            commands_deny: vec!["rm".to_string()],
            external_allow_all: false,
            external_allow: vec!["gmail".to_string()],
            external_deny: vec!["discord".to_string()],
            tool_personal: false,
            tool_shared: true,
        };
        let text = format_permissions_for_prompt(&config, "riku");
        assert_eq!(
            text,
            "## Permissions: riku\n\
- Read/write access: /work\n\
- Read-only access: /ref\n\
- Denied file access (read/write; overrides all grants): /secret\n\
- Allowed commands: ls\n\
- Additionally denied commands: rm\n\
- Allowed external tools: gmail\n\
- Denied external tools: discord\n\
- Personal tool creation: not allowed\n\
- Shared tool creation: allowed"
        );
    }
}
