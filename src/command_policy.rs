//! Shell command permission policy shared by the runtime execution paths.
//!
//! This ports the v1 Python `command_policy` module: the fixed nine-layer
//! evaluation order, segment splitting and path heuristics must stay identical
//! to the Python implementation so all callers reach the same decision.

use crate::policy;
use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

const SEGMENT_SPLIT_PATTERN: &str = r"\|(?!\|)|&&|\|\||;|\n|\$\(|`|<\(|\)";
static SEGMENT_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SEGMENT_SPLIT_PATTERN).expect("segment split regex is valid"));

const HEREDOC_START_PATTERN: &str = r#"<<-?\s*(['\"]?)([A-Za-z_][A-Za-z0-9_]*)\1"#;
static HEREDOC_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(HEREDOC_START_PATTERN).expect("heredoc start regex is valid"));

const GREP_FAMILY: &[&str] = &["grep", "egrep", "fgrep"];
const GREP_RECURSIVE_FLAGS: &[&str] = &["--recursive", "--dereference-recursive"];
const HEAVY_DIR_NAMES: &[&str] = &["activity_log", "logs", ".codex_home", "task_results"];
const WRITE_COMMANDS: &[&str] = &["cp", "mv", "tee", "dd", "install", "rsync"];

const EMPTY_MSG: &str = "Empty command";
const OTHER_ANIMA_WRITE_MSG: &str = "Command targets other anima's directory: {arg}";
const TRAVERSAL_MSG: &str = "Command argument resolves outside anima directory: {arg} (relative '..' path from {cwd}). This is a path heuristic, not a permission decision: if the target is legitimate, rewrite it as an absolute path and rerun.";

#[derive(Debug, Clone)]
pub struct Decision {
    pub allowed: bool,
    #[allow(dead_code)]
    pub layer: &'static str,
    pub reason: String,
    pub injection_hit: Option<String>,
}

#[derive(Debug)]
pub struct Context {
    pub anima_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cwd: PathBuf,
    pub allow_all: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    /// Combined injection regex, mode, and `(name, pattern)` pairs.
    #[allow(clippy::type_complexity)]
    pub injection: Option<(Regex, String, Vec<(String, String)>)>,
    pub blocked: Vec<(Regex, String)>,
    pub superuser: bool,
}

#[derive(Debug, Deserialize)]
struct PatternDef {
    #[serde(default)]
    name: String,
    pattern: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct GlobalConfig {
    #[serde(default)]
    injection_patterns: Vec<PatternDef>,
    #[serde(default = "default_injection_config")]
    sdk_bash_injection: SdkBashInjection,
    #[serde(default)]
    commands: GlobalCommands,
}

fn default_injection_config() -> SdkBashInjection {
    SdkBashInjection {
        mode: default_injection_mode(),
    }
}

fn default_injection_mode() -> String {
    "log".into()
}

#[derive(Debug, Deserialize)]
struct SdkBashInjection {
    #[serde(default = "default_injection_mode")]
    mode: String,
}

#[derive(Debug, Default, Deserialize)]
struct GlobalCommands {
    #[serde(default)]
    deny: Vec<PatternDef>,
}

pub fn load_context(
    anima_dir: &Path,
    cwd: Option<&Path>,
    global: Option<&Path>,
) -> Result<Context> {
    let resolved_anima = policy::resolve(anima_dir);
    let data_dir = resolved_anima
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/"))
        .to_path_buf();

    let default_global = data_dir.join("permissions.global.json");
    let global_path = global.unwrap_or(&default_global);

    let mut injection = None;
    let mut blocked = Vec::new();
    if global_path.is_file() {
        let text = fs::read_to_string(global_path)?;
        let config: GlobalConfig = serde_json::from_str(&text)?;
        if !matches!(
            config.sdk_bash_injection.mode.as_str(),
            "off" | "log" | "enforce"
        ) {
            bail!("invalid sdk_bash_injection mode");
        }
        let mode = config.sdk_bash_injection.mode;
        let names: Vec<(String, String)> = config
            .injection_patterns
            .iter()
            .map(|p| {
                let name = if p.name.is_empty() {
                    p.pattern.clone()
                } else {
                    p.name.clone()
                };
                (name, p.pattern.clone())
            })
            .collect();
        let mut valid_patterns = Vec::new();
        for item in &config.injection_patterns {
            if Regex::new(&item.pattern).is_ok() {
                valid_patterns.push(item.pattern.clone());
            }
        }
        if !valid_patterns.is_empty() {
            let combined = Regex::new(&valid_patterns.join("|"))?;
            injection = Some((combined, mode, names));
        }
        for item in &config.commands.deny {
            if let Ok(pattern) = Regex::new(&item.pattern) {
                blocked.push((pattern, item.reason.clone()));
            }
        }
    }

    let permissions = policy::load_command_permissions(&resolved_anima)?;
    let rules = &permissions.commands;
    let resolved_cwd = match cwd {
        Some(path) => policy::resolve(path),
        None => resolved_anima.clone(),
    };

    Ok(Context {
        anima_dir: resolved_anima,
        data_dir,
        cwd: resolved_cwd,
        allow_all: rules.allow_all,
        allow: rules.allow.clone(),
        deny: rules.deny.clone(),
        injection,
        blocked,
        superuser: false,
    })
}

fn base_name(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn parse_argv(segment: &str) -> Option<Vec<String>> {
    let mut argv = shlex::split(segment)?;
    while argv
        .first()
        .is_some_and(|arg| arg.contains('=') && !arg.starts_with('-'))
    {
        argv.remove(0);
    }
    Some(argv)
}

pub fn split_segments(command: &str) -> Vec<(Option<Vec<String>>, String)> {
    SEGMENT_SPLIT
        .split(command)
        .filter_map(|part| part.ok())
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(|segment| (parse_argv(segment), segment.to_string()))
        .collect()
}

fn search_targets(argv: &[String]) -> Option<Vec<String>> {
    if argv.is_empty() {
        return None;
    }
    let base = base_name(&argv[0]);
    let operands: Vec<String> = argv[1..]
        .iter()
        .filter(|arg| !arg.starts_with('-'))
        .cloned()
        .collect();

    if GREP_FAMILY.contains(&base.as_str()) {
        let flags: Vec<&str> = argv[1..]
            .iter()
            .filter(|arg| arg.starts_with('-'))
            .map(String::as_str)
            .collect();
        let recursive = flags.iter().any(|flag| {
            GREP_RECURSIVE_FLAGS.contains(flag)
                || (!flag.starts_with("--") && (flag.contains('r') || flag.contains('R')))
        });
        if !recursive {
            return None;
        }
        let paths: Vec<String> = if flags
            .iter()
            .any(|flag| *flag == "-e" || *flag == "-f" || *flag == "--regexp")
        {
            operands
        } else {
            operands.into_iter().skip(1).collect()
        };
        return Some(if paths.is_empty() {
            vec![".".to_string()]
        } else {
            paths
        });
    }

    if matches!(base.as_str(), "rg" | "ag" | "ack") {
        let paths: Vec<String> = if argv
            .iter()
            .any(|arg| arg == "-e" || arg == "--regexp" || arg == "--files")
        {
            operands
        } else {
            operands.into_iter().skip(1).collect()
        };
        return Some(if paths.is_empty() {
            vec![".".to_string()]
        } else {
            paths
        });
    }

    if matches!(base.as_str(), "find" | "fd" | "fdfind" | "du") {
        if base == "find" {
            let mut paths = Vec::new();
            for arg in &argv[1..] {
                if arg.starts_with('-') || arg == "(" || arg == "!" || arg == ")" {
                    break;
                }
                paths.push(arg.clone());
            }
            return Some(if paths.is_empty() {
                vec![".".to_string()]
            } else {
                paths
            });
        }
        if matches!(base.as_str(), "fd" | "fdfind") && operands.len() >= 2 {
            return Some(operands[1..].to_vec());
        }
        return Some(if operands.is_empty() {
            vec![".".to_string()]
        } else {
            operands
        });
    }

    None
}

fn is_broad_data_root(path: &Path, data_dir: &Path) -> bool {
    let resolved = policy::resolve(path);
    let data = policy::resolve(data_dir);
    let Ok(relative) = resolved.strip_prefix(&data) else {
        return false;
    };
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if let Some(last) = parts.last()
        && (HEAVY_DIR_NAMES.contains(&last.as_str())
            || (parts
                .iter()
                .any(|part| HEAVY_DIR_NAMES.contains(&part.as_str()))
                && path.is_dir()))
    {
        return true;
    }
    if parts.is_empty() {
        return true;
    }
    let head = parts[0].as_str();
    if matches!(head, "animas" | "companies" | "shared") && parts.len() <= 2 {
        return true;
    }
    if head == "companies" && parts.len() == 3 && parts[2] == "shared" {
        return true;
    }
    head == "animas" && parts.len() == 3 && parts[2] == "state"
}

fn check_recursive_search(command: &str, cwd: &Path, data_dir: &Path) -> Option<String> {
    let mut cwd = cwd.to_path_buf();
    for (argv, _raw) in split_segments(command) {
        let Some(argv) = argv else { continue };
        if argv.is_empty() {
            continue;
        }
        if argv[0] == "cd" {
            if argv.len() > 1 {
                let target = policy::expand_user(&argv[1]);
                cwd = if target.is_absolute() {
                    target
                } else {
                    cwd.join(target)
                };
            }
            continue;
        }
        let Some(targets) = search_targets(&argv) else {
            continue;
        };
        for raw in targets {
            let mut path = policy::expand_user(&raw);
            if !path.is_absolute() {
                path = cwd.join(path);
            }
            if is_broad_data_root(&path, data_dir) {
                return Some(format!(
                    "Recursive search over '{raw}' is denied: the runtime data tree is \
                     multi-GB and sweeping it stalls every running task. Search a specific \
                     subdirectory or file (e.g. state/current_state.md, knowledge/, \
                     shared/task_results/<file>)."
                ));
            }
        }
    }
    None
}

fn matching_injection_pattern(command: &str, names: &[(String, String)]) -> String {
    for (name, pattern) in names {
        if let Ok(regex) = Regex::new(pattern)
            && regex.is_match(command).unwrap_or(false)
        {
            return name.clone();
        }
    }
    "unknown".to_string()
}

fn strip_heredoc_bodies(command: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut terminator: Option<String> = None;
    for line in command.split('\n') {
        if let Some(current) = &terminator {
            if line.trim() == current {
                terminator = None;
            }
            continue;
        }
        out.push(line);
        if let Ok(Some(captures)) = HEREDOC_START.captures(line) {
            terminator = captures.get(2).map(|m| m.as_str().to_string());
        }
    }
    out.join("\n")
}

fn command_deny_matches(denied: &str, segment: &str, cmd_base: &str) -> bool {
    if let Some(pattern) = denied.strip_prefix("re:") {
        return Regex::new(pattern)
            .map(|regex| regex.is_match(segment).unwrap_or(false))
            .unwrap_or(false);
    }
    cmd_base.contains(denied) || segment.contains(denied)
}

fn evaluate_traversal(ctx: &Context, segments: &[(Option<Vec<String>>, String)]) -> Option<String> {
    let mut cwd = ctx.cwd.clone();
    for (argv_opt, _raw) in segments {
        let Some(argv) = argv_opt.as_ref() else {
            continue;
        };
        if argv.is_empty() {
            continue;
        }
        if argv[0] == "cd" {
            let target = if argv.len() > 1 {
                policy::expand_user(&argv[1])
            } else {
                ctx.cwd.clone()
            };
            cwd = if target.is_absolute() {
                target
            } else {
                cwd.join(target)
            };
            continue;
        }
        let inside = policy::resolve(&cwd).starts_with(&ctx.anima_dir);
        if !inside {
            continue;
        }
        for arg in argv.iter().skip(1) {
            if arg.chars().any(char::is_whitespace) || arg.starts_with('/') {
                continue;
            }
            let path_part = if arg.starts_with('-') && arg.contains('=') {
                arg.split_once('=').map(|(_, value)| value).unwrap_or(arg)
            } else {
                arg
            };
            let has_parent = Path::new(path_part)
                .components()
                .any(|component| component == Component::ParentDir);
            if !has_parent {
                continue;
            }
            let resolved = policy::resolve(&cwd.join(path_part));
            if !resolved.starts_with(&ctx.anima_dir) {
                return Some(
                    TRAVERSAL_MSG
                        .replace("{arg}", arg)
                        .replace("{cwd}", &cwd.display().to_string()),
                );
            }
        }
    }
    None
}

fn evaluate_other_anima_write(
    ctx: &Context,
    segments: &[(Option<Vec<String>>, String)],
) -> Option<String> {
    let animas_root = ctx.anima_dir.parent()?;
    for (argv_opt, _raw) in segments {
        let Some(argv) = argv_opt.as_ref() else {
            continue;
        };
        if argv.is_empty() {
            continue;
        }
        if !WRITE_COMMANDS.contains(&base_name(&argv[0]).as_str()) {
            continue;
        }
        for arg in argv.iter().skip(1) {
            if arg.starts_with('-') {
                continue;
            }
            let resolved = policy::resolve(Path::new(arg));
            if resolved.starts_with(animas_root) && !resolved.starts_with(&ctx.anima_dir) {
                return Some(OTHER_ANIMA_WRITE_MSG.replace("{arg}", arg));
            }
        }
    }
    None
}

pub fn evaluate(command: &str, ctx: &Context) -> Decision {
    if ctx.superuser {
        return Decision {
            allowed: true,
            layer: "ok",
            reason: String::new(),
            injection_hit: None,
        };
    }

    if command.is_empty() || command.trim().is_empty() {
        return Decision {
            allowed: false,
            layer: "empty",
            reason: EMPTY_MSG.to_string(),
            injection_hit: None,
        };
    }

    let mut injection_hit: Option<String> = None;
    if let Some((regex, mode, names)) = &ctx.injection
        && mode != "off"
        && regex.is_match(command).unwrap_or(false)
    {
        let hit = matching_injection_pattern(command, names);
        if mode == "enforce" {
            return Decision {
                allowed: false,
                layer: "injection",
                reason: format!("Command contains injection pattern: {hit}"),
                injection_hit: Some(hit),
            };
        }
        injection_hit = Some(hit);
    }

    for (pattern, reason) in &ctx.blocked {
        if pattern.is_match(command).unwrap_or(false) {
            return Decision {
                allowed: false,
                layer: "global_deny",
                reason: reason.clone(),
                injection_hit,
            };
        }
    }

    if let Some(reason) = check_recursive_search(command, &ctx.cwd, &ctx.data_dir) {
        return Decision {
            allowed: false,
            layer: "recursive_search",
            reason,
            injection_hit,
        };
    }

    let segments = split_segments(command);

    if !ctx.deny.is_empty() {
        for (argv_opt, raw) in &segments {
            let Some(argv) = argv_opt.as_ref() else {
                continue;
            };
            if argv.is_empty() {
                continue;
            }
            let cmd_base = &argv[0];
            for denied in &ctx.deny {
                if command_deny_matches(denied, raw, cmd_base) {
                    return Decision {
                        allowed: false,
                        layer: "anima_deny",
                        reason: format!("Command '{cmd_base}' is in denied list ('{denied}')"),
                        injection_hit,
                    };
                }
            }
        }
    }

    if !ctx.allow_all {
        if ctx.allow.is_empty() {
            return Decision {
                allowed: false,
                layer: "allowlist",
                reason: "Command execution not enabled in permissions".to_string(),
                injection_hit,
            };
        }
        for (argv_opt, _raw) in &segments {
            let Some(argv) = argv_opt.as_ref() else {
                return Decision {
                    allowed: false,
                    layer: "syntax",
                    reason: "Invalid command syntax".to_string(),
                    injection_hit,
                };
            };
            if argv.is_empty() {
                continue;
            }
            let cmd_base = &argv[0];
            if !ctx.allow.contains(cmd_base) {
                return Decision {
                    allowed: false,
                    layer: "allowlist",
                    reason: format!("Command '{cmd_base}' not in allowed list"),
                    injection_hit,
                };
            }
        }
    }

    let traversal_segments = split_segments(&strip_heredoc_bodies(command));
    if let Some(reason) = evaluate_traversal(ctx, &traversal_segments) {
        return Decision {
            allowed: false,
            layer: "traversal",
            reason,
            injection_hit,
        };
    }

    if let Some(reason) = evaluate_other_anima_write(ctx, &segments) {
        return Decision {
            allowed: false,
            layer: "other_anima_write",
            reason,
            injection_hit,
        };
    }

    Decision {
        allowed: true,
        layer: "ok",
        reason: String::new(),
        injection_hit,
    }
}

pub fn record_injection_hit(command: &str, ctx: &Context, pattern_name: &str, trigger: &str) {
    let mode = ctx
        .injection
        .as_ref()
        .map(|(_, mode, _)| mode.as_str())
        .unwrap_or("log");
    let anima = ctx
        .anima_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let truncated: String = command.chars().take(500).collect();
    let event = json!({
        "timestamp": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false),
        "pattern_name": pattern_name,
        "command": truncated,
        "anima": anima,
        "trigger": trigger,
        "mode": mode,
    });
    let Ok(line) = serde_json::to_string(&event) else {
        return;
    };
    let log_path = ctx.data_dir.join("logs").join("sdk_bash_injection.jsonl");
    let result = (|| -> Result<()> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        Ok(())
    })();
    let _ = result;
}

pub(crate) struct HookArgs {
    pub(crate) anima_dir: PathBuf,
    pub(crate) global: Option<PathBuf>,
}

pub(crate) fn parse_hook_args(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<HookArgs> {
    let mut anima_dir = None;
    let mut global = None;
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy().into_owned();
        if arg == "--anima-dir" {
            let value = args
                .next()
                .ok_or_else(|| anyhow!("missing --anima-dir value"))?;
            anima_dir = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--anima-dir=") {
            anima_dir = Some(PathBuf::from(value));
        } else if arg == "--global-permissions" {
            let value = args
                .next()
                .ok_or_else(|| anyhow!("missing --global-permissions value"))?;
            global = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--global-permissions=") {
            global = Some(PathBuf::from(value));
        } else {
            bail!("unknown argument: {arg}");
        }
    }
    let anima_dir = anima_dir.ok_or_else(|| anyhow!("missing --anima-dir"))?;
    Ok(HookArgs { anima_dir, global })
}

fn value_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(string) => !string.is_empty(),
        Value::Array(array) => !array.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

fn truthy_as_string(value: &Value) -> String {
    match value {
        Value::String(string) => string.clone(),
        other => other.to_string(),
    }
}

pub(crate) fn run_hook_payload(
    input: &str,
    args: &HookArgs,
    trigger: &str,
) -> Result<Option<String>> {
    run_hook_payload_inner(input, args, trigger, None, false)
}

/// Claude Mode S Bash hook: v1 fixes the command-policy cwd at the anima
/// directory and treats whitespace-only commands as empty (allowed before
/// policy loading).
pub(crate) fn run_claude_bash_payload(
    input: &str,
    args: &HookArgs,
    trigger: &str,
) -> Result<Option<String>> {
    let cwd = policy::resolve(&args.anima_dir);
    run_hook_payload_inner(input, args, trigger, Some(cwd.as_path()), true)
}

fn run_hook_payload_inner(
    input: &str,
    args: &HookArgs,
    trigger: &str,
    cwd_override: Option<&Path>,
    allow_blank: bool,
) -> Result<Option<String>> {
    let value: Value = serde_json::from_str(input)?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow!("invalid payload"))?;
    let command = match object.get("tool_input") {
        Some(Value::Object(tool_input)) => match tool_input.get("command") {
            Some(command) if value_truthy(command) => truthy_as_string(command),
            _ => String::new(),
        },
        Some(value) if value_truthy(value) => bail!("invalid tool_input"),
        _ => String::new(),
    };
    if command.is_empty() || (allow_blank && command.trim().is_empty()) {
        return Ok(None);
    }
    let cwd = match cwd_override {
        Some(path) => Some(path.to_path_buf()),
        None => match object.get("cwd") {
            Some(value) if value_truthy(value) => Some(PathBuf::from(truthy_as_string(value))),
            _ => None,
        },
    };
    let ctx = load_context(&args.anima_dir, cwd.as_deref(), args.global.as_deref())?;
    let decision = evaluate(&command, &ctx);
    if let Some(hit) = &decision.injection_hit {
        record_injection_hit(&command, &ctx, hit, trigger);
    }
    if decision.allowed {
        Ok(None)
    } else {
        Ok(Some(decision.reason))
    }
}

pub(crate) fn hook_error_kind(err: &anyhow::Error) -> String {
    for cause in err.chain() {
        if cause.downcast_ref::<serde_json::Error>().is_some() {
            return "JSONDecodeError".to_string();
        }
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            return format!("{:?}", io_error.kind());
        }
    }
    "Error".to_string()
}

pub(crate) fn print_deny(reason: &str) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let output = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    });
    let _ = writeln!(lock, "{output}");
}

pub fn codex_hook() {
    let outcome = (|| -> Result<Option<String>> {
        let args = parse_hook_args(std::env::args_os().skip(2))?;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        run_hook_payload(&input, &args, "codex")
    })();
    match outcome {
        Ok(None) => {}
        Ok(Some(reason)) => print_deny(&reason),
        Err(err) => print_deny(&format!(
            "Command policy check failed: {}",
            hook_error_kind(&err)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy;
    use serde_json::{Value, json};
    use std::fs;
    use tempfile::tempdir;

    #[derive(Default)]
    struct CtxOpts<'a> {
        injection_mode: Option<&'a str>,
        with_injection: Option<bool>,
        commands_deny: &'a [&'a str],
        allow_all: Option<bool>,
        allow: &'a [&'a str],
        anima_dir: Option<&'a Path>,
        cwd: Option<&'a Path>,
    }

    fn make_ctx(tmp: &Path, opts: CtxOpts<'_>) -> (Context, PathBuf, PathBuf) {
        let ad = policy::resolve(
            &opts
                .anima_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| tmp.join("animas").join("t-anima")),
        );
        let data_dir = ad
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("/"))
            .to_path_buf();
        let mode = opts.injection_mode.unwrap_or("log");
        let with_injection = opts.with_injection.unwrap_or(true);

        let names = if with_injection {
            vec![("chaining".to_string(), r"[;\n]".to_string())]
        } else {
            Vec::new()
        };
        let injection = if with_injection {
            Some((
                Regex::new(r"[;\n]").expect("injection regex"),
                mode.to_string(),
                names,
            ))
        } else {
            None
        };
        let blocked = vec![
            (
                Regex::new(r"(?i)\brm\s+(-\S+\s+)*/(?!\w)").expect("rm regex"),
                "rm / blocked".to_string(),
            ),
            (
                Regex::new(r"\bmkfs\b").expect("mkfs regex"),
                "mkfs blocked".to_string(),
            ),
        ];
        let cwd = opts.cwd.map(policy::resolve).unwrap_or_else(|| ad.clone());
        let ctx = Context {
            anima_dir: ad.clone(),
            data_dir: data_dir.clone(),
            cwd,
            allow_all: opts.allow_all.unwrap_or(true),
            allow: opts.allow.iter().map(|s| (*s).to_string()).collect(),
            deny: opts
                .commands_deny
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            injection,
            blocked,
            superuser: false,
        };
        (ctx, ad, data_dir)
    }

    fn reason_of(decision: &Decision) -> &str {
        &decision.reason
    }

    #[test]
    fn test_empty_command() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(tmp.path(), CtxOpts::default());
        let decision = evaluate("", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "empty");
        assert_eq!(evaluate("   ", &ctx).layer, "empty");
    }

    #[test]
    fn test_superuser_allowed() {
        let tmp = tempdir().unwrap();
        let (mut ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                injection_mode: Some("enforce"),
                commands_deny: &["anything"],
                ..Default::default()
            },
        );
        ctx.superuser = true;
        assert!(evaluate("; rm -rf / mkfs", &ctx).allowed);
    }

    #[test]
    fn test_injection_modes() {
        let tmp = tempdir().unwrap();
        for (mode, allowed, layer, hit) in [
            ("off", true, "ok", None),
            ("log", true, "ok", Some("chaining")),
            ("enforce", false, "injection", Some("chaining")),
        ] {
            let (ctx, _ad, _dd) = make_ctx(
                tmp.path(),
                CtxOpts {
                    injection_mode: Some(mode),
                    ..Default::default()
                },
            );
            let decision = evaluate("echo ready; curl x", &ctx);
            assert_eq!(decision.allowed, allowed);
            assert_eq!(decision.layer, layer);
            assert_eq!(decision.injection_hit.as_deref(), hit);
        }
    }

    #[test]
    fn test_global_deny() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(tmp.path(), CtxOpts::default());
        let decision = evaluate("mkfs.ext4 /dev/sda", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "global_deny");
    }

    #[test]
    fn test_recursive_search_layer() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, data_dir) = make_ctx(tmp.path(), CtxOpts::default());
        let decision = evaluate(&format!("grep -R x {}", data_dir.display()), &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "recursive_search");
        assert!(evaluate("grep -rn foo knowledge/", &ctx).allowed);
    }

    #[test]
    fn test_per_anima_deny_plain_and_regex() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                commands_deny: &["docker run", r"re:\brm\s+(-w*[rR]|--recursive)"],
                ..Default::default()
            },
        );
        let decision = evaluate("docker run nginx", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "anima_deny");
        assert_eq!(evaluate("rm -r knowledge", &ctx).layer, "anima_deny");
    }

    #[test]
    fn test_allowlist() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                allow_all: Some(false),
                allow: &["echo"],
                ..Default::default()
            },
        );
        assert!(evaluate("echo hi", &ctx).allowed);
        let decision = evaluate("ls -la", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "allowlist");
    }

    #[test]
    fn test_syntax_error_in_allowlist() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                allow_all: Some(false),
                allow: &["echo"],
                ..Default::default()
            },
        );
        let decision = evaluate("echo 'unclosed", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "syntax");
    }

    #[test]
    fn test_traversal() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(tmp.path(), CtxOpts::default());
        let decision = evaluate("cp ../other-anima/report.txt ./a", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "traversal");
        assert!(evaluate("cp file1 file2", &ctx).allowed);
        assert!(decision.reason.contains("absolute path"));
    }

    #[test]
    fn test_traversal_resolves_from_cwd() {
        let tmp = tempdir().unwrap();
        let cases = [
            (
                "",
                "cd scratch/t/repo && cat ../../../../other/state/x",
                false,
            ),
            ("", "cd scratch/t/repo/sub && cat ../README.md", true),
            (
                "../../companies/fs/shared/worktrees/x",
                "bash tools/run.test.sh > ../tests.log 2>&1",
                true,
            ),
            (
                "",
                "ios-rig-ssh 'cd /Users/user/x/pr; pnpm install > ../pnpm.log'",
                true,
            ),
            (
                "",
                "cat > state/p/a.mjs <<'EOF'\nimport {x} from '../tree/a.js';\nEOF\nnode state/p/a.mjs",
                true,
            ),
            ("", "cat /srv/shared/../common_knowledge/a.md", true),
            ("", "git diff HEAD^1...HEAD", true),
        ];
        for (cwd_rel, command, allowed) in cases {
            let ad = policy::resolve(&tmp.path().join("animas/t-anima"));
            let cwd = if cwd_rel.is_empty() {
                ad.clone()
            } else {
                policy::resolve(&ad.join(cwd_rel))
            };
            let (ctx, _ad, _dd) = make_ctx(
                tmp.path(),
                CtxOpts {
                    anima_dir: Some(&ad),
                    cwd: Some(&cwd),
                    ..Default::default()
                },
            );
            assert_eq!(
                evaluate(command, &ctx).allowed,
                allowed,
                "command {command:?} cwd_rel {cwd_rel:?}"
            );
        }
    }

    #[test]
    fn test_heredoc_stripping() {
        let command =
            "cat > state/p/a.mjs <<'EOF'\nimport {x} from '../tree/a.js';\nEOF\nnode state/p/a.mjs";
        let stripped = strip_heredoc_bodies(command);
        assert!(!stripped.contains("../tree/a.js"));
        assert!(stripped.contains("cat > state/p/a.mjs <<'EOF'"));
        assert!(stripped.contains("node state/p/a.mjs"));
    }

    #[test]
    fn test_cd_tracking_recursive_search_and_traversal() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, data_dir) = make_ctx(tmp.path(), CtxOpts::default());
        assert_eq!(
            evaluate(
                &format!("cd {}/animas && grep -rn foo natsume", data_dir.display()),
                &ctx
            )
            .layer,
            "recursive_search"
        );
        assert!(!evaluate("cd scratch/t/repo && cat ../../../../other/state/x", &ctx).allowed);
        assert!(evaluate("cd scratch/t/repo/sub && cat ../README.md", &ctx).allowed);
    }

    #[test]
    fn test_other_anima_write() {
        let tmp = tempdir().unwrap();
        let (ctx, ad, _dd) = make_ctx(tmp.path(), CtxOpts::default());
        let other = ad.parent().unwrap().join("other-anima").join("IDENTITY.md");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        let decision = evaluate(&format!("cp {} ./stolen.md", other.display()), &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.layer, "other_anima_write");
        assert!(evaluate(&format!("cat {}", other.display()), &ctx).allowed);
        assert!(
            evaluate(
                &format!("cp {}/a.md {}/b.md", ad.display(), ad.display()),
                &ctx
            )
            .allowed
        );
    }

    #[test]
    fn test_evaluation_order_global_beats_anima() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                commands_deny: &["rm -rf /"],
                ..Default::default()
            },
        );
        assert_eq!(evaluate("rm -rf /", &ctx).layer, "global_deny");
    }

    #[test]
    fn test_segment_split_unifies_compound() {
        let tmp = tempdir().unwrap();
        let (ctx, _ad, _dd) = make_ctx(
            tmp.path(),
            CtxOpts {
                commands_deny: &["rm -rf", "forbidden"],
                ..Default::default()
            },
        );
        assert_eq!(evaluate("echo ok; rm -rf x", &ctx).layer, "anima_deny");
        assert_eq!(evaluate("echo $(forbidden)", &ctx).layer, "anima_deny");
        assert_eq!(evaluate("FOO=1 forbidden", &ctx).layer, "anima_deny");
    }

    #[test]
    fn test_split_segments_signature() {
        let segments = split_segments("A=1 forbidden; echo hi");
        let (argv, raw) = &segments[0];
        assert_eq!(argv, &Some(vec!["forbidden".to_string()]));
        assert!(raw.contains("forbidden"));
    }

    #[test]
    fn test_load_context_absent_global_empty_patterns() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ad = root.join("animas").join("t");
        fs::create_dir_all(&ad).unwrap();
        fs::write(
            ad.join("permissions.json"),
            json!({"commands": {"allow_all": true}}).to_string(),
        )
        .unwrap();
        let missing = root.join("missing.json");
        let ctx = load_context(&ad, None, Some(&missing)).unwrap();
        assert!(ctx.blocked.is_empty());
        assert!(ctx.injection.is_none());
        assert!(ctx.allow_all);
        assert_eq!(ctx.data_dir, root);
        assert_eq!(ctx.data_dir, ad.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn test_load_context_broken_global_raises() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ad = root.join("animas").join("t");
        fs::create_dir_all(&ad).unwrap();
        fs::write(
            ad.join("permissions.json"),
            json!({"commands": {"allow_all": true}}).to_string(),
        )
        .unwrap();
        let broken = root.join("permissions.global.json");
        fs::write(&broken, "{ not json").unwrap();
        let result = load_context(&ad, None, Some(&broken));
        match result {
            Ok(_) => panic!("broken global should fail"),
            Err(err) => assert!(
                err.chain()
                    .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some())
            ),
        }
    }

    #[test]
    fn test_record_injection_hit_writes_jsonl() {
        let tmp = tempdir().unwrap();
        let (ctx, ad, data_dir) = make_ctx(
            tmp.path(),
            CtxOpts {
                injection_mode: Some("log"),
                ..Default::default()
            },
        );
        record_injection_hit("echo a; echo b", &ctx, "chaining", "chat");
        let log_path = data_dir.join("logs").join("sdk_bash_injection.jsonl");
        assert!(log_path.is_file());
        let content = fs::read_to_string(&log_path).unwrap();
        let event: Value =
            serde_json::from_str(content.lines().last().expect("last line")).unwrap();
        assert_eq!(event["pattern_name"], "chaining");
        assert_eq!(event["trigger"], "chat");
        assert_eq!(
            event["anima"],
            ad.file_name().unwrap().to_string_lossy().into_owned()
        );
        assert_eq!(event["mode"], "log");
        assert!(event["timestamp"].is_string());
        assert_eq!(event["command"], "echo a; echo b");
    }

    #[test]
    fn test_shared_policy_decision_table() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ad = root.join("animas").join("natsume");
        fs::create_dir_all(ad.join("knowledge")).unwrap();
        fs::create_dir_all(ad.join("state")).unwrap();
        fs::create_dir_all(root.join("companies/fs/shared")).unwrap();
        fs::create_dir_all(root.join("animas/other")).unwrap();
        fs::write(
            ad.join("permissions.json"),
            json!({
                "commands": {
                    "allow_all": true,
                    "deny": ["docker run", r"re:\brm\s+(-w*[rR]|--recursive)"]
                }
            })
            .to_string(),
        )
        .unwrap();
        let gp = root.join("permissions.global.json");
        fs::write(
            &gp,
            json!({
                "version": 1,
                "injection_patterns": [{"name": "chaining", "pattern": r"[;\n]", "reason": "x"}],
                "sdk_bash_injection": {"mode": "log"},
                "commands": {
                    "deny": [
                        {"pattern": r"(?i)\brm\s+(-\S+\s+)*/(?!\w)", "reason": "rm / blocked"},
                        {"pattern": r"\bmkfs\b", "reason": "mkfs blocked"},
                        {"pattern": r"\bshutdown\b", "reason": "shutdown blocked"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = load_context(&ad, Some(&ad), Some(&gp)).unwrap();
        let data = root.display().to_string();
        let cases: Vec<(&str, bool)> = vec![
            ("ls -la", true),
            ("echo hi", true),
            ("grep -n foo state/task_queue.jsonl", true),
            ("grep -rn foo knowledge/", true),
            ("grep -R x {data}", false),
            ("rm -rf /", false),
            ("mkfs.ext4 /dev/sda", false),
            ("shutdown now", false),
            ("docker run nginx", false),
            ("rm -r knowledge", false),
            ("FOO=1 docker run nginx", false),
            ("echo ok; rm -rf x", false),
            ("echo $(docker run nginx)", false),
            ("cp ../other-anima/report.txt ./a", false),
            ("cp {data}/animas/other/IDENTITY.md ./stolen.md", false),
        ];
        for (template, expected) in cases {
            let command = template.replace("{data}", &data);
            let decision = evaluate(&command, &ctx);
            assert_eq!(
                decision.allowed,
                expected,
                "command {command:?} layer {} reason {}",
                decision.layer,
                reason_of(&decision)
            );
        }
    }

    fn hook_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let ad = root.join("animas").join("natsume");
        fs::create_dir_all(ad.join("state")).unwrap();
        fs::create_dir_all(ad.join("knowledge")).unwrap();
        fs::write(
            ad.join("permissions.json"),
            json!({
                "commands": {
                    "allow_all": true,
                    "deny": ["docker run", r"re:\brm\s+(-\w*[rR]|--recursive)"]
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::create_dir_all(root.join("companies/fs/shared/task_results")).unwrap();
        (tmp, root, ad)
    }

    #[test]
    fn test_recursive_search_over_data_tree_is_denied() {
        let (_tmp, root, ad) = hook_fixture();
        let data = root.display().to_string();
        let ctx = load_context(&ad, Some(&ad), None).unwrap();
        let commands = [
            "grep -RIl foo {data}",
            "grep -R -n --fixed-strings abc {data}/animas/natsume {data}/shared",
            "grep -r foo .",
            "rg foo {data}/companies/fs/shared",
            "find {data}/companies/fs/shared -type f -iname '*5119*'",
            "grep -n foo state/task_queue.jsonl && grep -RIl bar activity_log",
            "cd {data}/animas && grep -rn foo natsume",
            "set -o pipefail\nprintf '%s\\n' '--- x ---'\ngrep -RniE 'abc' {data}/animas/natsume {data}/shared",
            "printf x\ngrep -R -n 5213 {data}/animas/natsume/state",
            "f=$(find {data}/animas/natsume {data}/companies/fs -path '*checklist*' -print -quit); echo $f",
            "out=`grep -RIl foo {data}/shared`",
        ];
        for template in commands {
            let command = template.replace("{data}", &data);
            let decision = evaluate(&command, &ctx);
            assert!(
                !decision.allowed && decision.reason.contains("Recursive search"),
                "command {command:?} decision {:?}",
                decision
            );
        }
    }

    #[test]
    fn test_narrow_commands_are_allowed() {
        let (_tmp, root, ad) = hook_fixture();
        let data = root.display().to_string();
        let ctx = load_context(&ad, Some(&ad), None).unwrap();
        let commands = [
            "grep -n 5127 state/task_queue.jsonl",
            "grep -rn foo knowledge/",
            "rg foo {data}/companies/fs/shared/task_results/pr-5127.md",
            "find knowledge -name '*.md'",
            "gh pr view 5127 --json state",
            "ls -la state",
        ];
        for template in commands {
            let command = template.replace("{data}", &data);
            let decision = evaluate(&command, &ctx);
            assert!(
                decision.allowed,
                "command {command:?} denied: {} {}",
                decision.layer, decision.reason
            );
        }
    }

    #[test]
    fn test_per_anima_and_global_deny_lists_apply() {
        let (_tmp, root, ad) = hook_fixture();
        let ctx = load_context(&ad, Some(&ad), None).unwrap();
        let decision = evaluate("rm -r knowledge", &ctx);
        assert!(!decision.allowed);
        assert!(decision.reason.contains("denied list"));
        let gp = root.join("permissions.global.json");
        fs::write(
            &gp,
            json!({
                "commands": {
                    "deny": [{"pattern": r"\bmkfs\b", "reason": "Filesystem creation is blocked"}]
                }
            })
            .to_string(),
        )
        .unwrap();
        let ctx = load_context(&ad, Some(&ad), Some(&gp)).unwrap();
        let decision = evaluate("mkfs.ext4 /dev/sda", &ctx);
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "Filesystem creation is blocked");
    }
}
