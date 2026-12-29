//! Shell commands the operator has denied, checked the same way in every engine.
//!
//! What a command may do is each engine's own business: its sandbox, limits and defaults
//! apply unchanged. This adds only the deny lists of `permissions.global.json` and an
//! anima's `permissions.json`, which no engine can express for all the others. Claude,
//! Codex, Grok and Antigravity call it as a hook before a shell command; the LiteLLM
//! engine calls [`evaluate`] directly.

use crate::policy;
use anyhow::{Result, anyhow, bail};
use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
};

const SEGMENT_SPLIT_PATTERN: &str = r"\|(?!\|)|&&|\|\||;|\n|\$\(|`|<\(|\)";
static SEGMENT_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(SEGMENT_SPLIT_PATTERN).expect("segment split regex is valid"));

#[derive(Debug, Clone)]
pub struct Decision {
    pub allowed: bool,
    pub layer: &'static str,
    pub reason: String,
}

impl Decision {
    fn deny(layer: &'static str, reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            layer,
            reason: reason.into(),
        }
    }
}

#[derive(Debug)]
pub struct Context {
    pub allow_all: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub blocked: Vec<(Regex, String)>,
}

#[derive(Debug, Deserialize)]
struct PatternDef {
    pattern: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct GlobalConfig {
    #[serde(default)]
    commands: GlobalCommands,
}

#[derive(Debug, Default, Deserialize)]
struct GlobalCommands {
    #[serde(default)]
    deny: Vec<PatternDef>,
}

pub fn load_context(anima_dir: &Path, global: Option<&Path>) -> Result<Context> {
    let anima_dir = policy::resolve(anima_dir);
    let default_global = anima_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/"))
        .join("permissions.global.json");
    let global_path = global.unwrap_or(&default_global);
    let mut blocked = Vec::new();
    if global_path.is_file() {
        let config: GlobalConfig = serde_json::from_str(&fs::read_to_string(global_path)?)?;
        for item in config.commands.deny {
            if let Ok(pattern) = Regex::new(&item.pattern) {
                blocked.push((pattern, item.reason));
            }
        }
    }
    let rules = policy::load_command_permissions(&anima_dir)?.commands;
    Ok(Context {
        allow_all: rules.allow_all,
        allow: rules.allow,
        deny: rules.deny,
        blocked,
    })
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

fn split_segments(command: &str) -> Vec<(Option<Vec<String>>, String)> {
    SEGMENT_SPLIT
        .split(command)
        .filter_map(|part| part.ok())
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(|segment| (parse_argv(segment), segment.to_string()))
        .collect()
}

fn deny_matches(denied: &str, segment: &str) -> bool {
    match denied.strip_prefix("re:") {
        Some(pattern) => {
            Regex::new(pattern).is_ok_and(|regex| regex.is_match(segment).unwrap_or(false))
        }
        None => segment.contains(denied),
    }
}

pub fn evaluate(command: &str, ctx: &Context) -> Decision {
    if command.trim().is_empty() {
        return Decision::deny("empty", "Empty command");
    }
    for (pattern, reason) in &ctx.blocked {
        if pattern.is_match(command).unwrap_or(false) {
            return Decision::deny("global_deny", reason.clone());
        }
    }
    let segments = split_segments(command);
    for (argv, raw) in &segments {
        for denied in &ctx.deny {
            if deny_matches(denied, raw) {
                let name = argv
                    .as_ref()
                    .and_then(|argv| argv.first())
                    .map_or(raw.as_str(), String::as_str);
                return Decision::deny(
                    "anima_deny",
                    format!("Command '{name}' is in denied list ('{denied}')"),
                );
            }
        }
    }
    if !ctx.allow_all {
        if ctx.allow.is_empty() {
            return Decision::deny("allowlist", "Command execution not enabled in permissions");
        }
        for (argv, _) in &segments {
            let Some(argv) = argv else {
                return Decision::deny("syntax", "Invalid command syntax");
            };
            if let Some(name) = argv.first().filter(|name| !ctx.allow.contains(name)) {
                return Decision::deny(
                    "allowlist",
                    format!("Command '{name}' not in allowed list"),
                );
            }
        }
    }
    Decision {
        allowed: true,
        layer: "ok",
        reason: String::new(),
    }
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

/// The shell line that runs the check for *anima_dir* as an engine hook.
pub(crate) fn hook_command_line(anima_dir: &Path, data_dir: &Path) -> Result<String> {
    let exe = std::env::current_exe()?;
    let anima_dir = policy::resolve(anima_dir);
    let global = data_dir.join("permissions.global.json");
    let parts = [
        exe.to_string_lossy(),
        "codex-hook".into(),
        "--anima-dir".into(),
        anima_dir.to_string_lossy(),
        "--global-permissions".into(),
        global.to_string_lossy(),
    ];
    Ok(shlex::try_join(parts.iter().map(AsRef::as_ref))?)
}

/// The shell command in a hook payload: Claude and Codex, then Grok, then Antigravity.
fn payload_command(payload: &Value) -> Result<&str> {
    for pointer in [
        "/tool_input/command",
        "/toolInput/command",
        "/toolCall/args/CommandLine",
    ] {
        match payload.pointer(pointer) {
            None | Some(Value::Null) => {}
            Some(Value::String(command)) => return Ok(command),
            Some(_) => bail!("the command is not text"),
        }
    }
    Ok("")
}

/// The reason to refuse the command in *input*, or `None` to let the engine decide.
pub(crate) fn run_hook_payload(input: &str, args: &HookArgs) -> Result<Option<String>> {
    let payload: Value = serde_json::from_str(input)?;
    if !payload.is_object() {
        bail!("invalid payload");
    }
    let command = payload_command(&payload)?;
    if command.trim().is_empty() {
        return Ok(None);
    }
    let ctx = load_context(&args.anima_dir, args.global.as_deref())?;
    let decision = evaluate(command, &ctx);
    Ok((!decision.allowed).then_some(decision.reason))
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
    print_json(&json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    }));
}

fn print_json(output: &Value) {
    let _ = writeln!(std::io::stdout().lock(), "{output}");
}

pub fn codex_hook() {
    let mut input = String::new();
    let outcome = (|| -> Result<Option<String>> {
        let args = parse_hook_args(std::env::args_os().skip(2))?;
        std::io::stdin().read_to_string(&mut input)?;
        run_hook_payload(&input, &args)
    })();
    let reason = match outcome {
        Ok(None) => return,
        Ok(Some(reason)) => reason,
        Err(err) => format!("Command policy check failed: {}", hook_error_kind(&err)),
    };
    // Antigravity and Grok read a plain decision; Claude and Codex the nested one.
    if input.contains("\"toolCall\"") || input.contains("\"toolInput\"") {
        print_json(&json!({"decision": "deny", "reason": reason}));
    } else {
        print_deny(&reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(deny: &[&str]) -> Context {
        Context {
            allow_all: true,
            allow: Vec::new(),
            deny: deny.iter().map(|s| s.to_string()).collect(),
            blocked: vec![(
                Regex::new(r"\bmkfs\b").expect("regex"),
                "mkfs blocked".to_string(),
            )],
        }
    }

    fn layer(command: &str, ctx: &Context) -> &'static str {
        evaluate(command, ctx).layer
    }

    #[test]
    fn only_listed_commands_are_denied() {
        let ctx = ctx(&["docker run", r"re:\brm\s+-r"]);
        for command in [
            "docker run nginx",
            "FOO=1 docker run nginx",
            "echo ok; rm -rf x",
            "echo $(docker run nginx)",
            "ls && docker run nginx",
            "bash -c 'docker run nginx'",
            // An unclosed quote must not hide the command from the list.
            "docker run 'nginx",
        ] {
            assert_eq!(layer(command, &ctx), "anima_deny", "{command}");
        }
        assert_eq!(layer("mkfs.ext4 /dev/sda", &ctx), "global_deny");
        assert_eq!(layer("  ", &ctx), "empty");
        for command in [
            "grep -R x /",
            "cat ../../x | python3",
            "cp a ../bob/state/a",
            "curl -d x http://localhost",
            "rm file",
        ] {
            assert_eq!(layer(command, &ctx), "ok", "{command}");
        }
    }

    #[test]
    fn an_allow_list_admits_only_its_commands() {
        let mut ctx = ctx(&[]);
        ctx.allow_all = false;
        assert_eq!(layer("echo hi", &ctx), "allowlist");
        ctx.allow = vec!["echo".to_string()];
        assert_eq!(layer("echo hi", &ctx), "ok");
        assert_eq!(layer("echo hi | sh", &ctx), "allowlist");
        assert_eq!(layer("echo 'unclosed", &ctx), "syntax");
    }

    #[test]
    fn lists_come_from_both_files_and_a_broken_one_is_an_error() {
        let tmp = tempfile::tempdir().expect("tmp");
        let anima = tmp.path().join("animas/a");
        fs::create_dir_all(&anima).expect("anima");
        fs::write(
            anima.join("permissions.json"),
            r#"{"commands":{"allow_all":true,"deny":["docker run"]}}"#,
        )
        .expect("permissions");
        assert!(load_context(&anima, None).expect("ctx").blocked.is_empty());
        let global = tmp.path().join("permissions.global.json");
        fs::write(
            &global,
            r#"{"version":1,"injection_patterns":[{"pattern":";","reason":"x"}],
                "commands":{"deny":[{"pattern":"\\bmkfs\\b","reason":"no mkfs"}]}}"#,
        )
        .expect("global");
        let ctx = load_context(&anima, None).expect("ctx");
        assert_eq!(evaluate("mkfs x", &ctx).reason, "no mkfs");
        assert_eq!(layer("docker run x", &ctx), "anima_deny");
        assert_eq!(layer("echo a; echo b", &ctx), "ok");
        fs::write(&global, "not json").expect("broken");
        assert!(load_context(&anima, None).is_err());
    }

    #[test]
    fn every_engine_payload_carries_its_command() {
        for payload in [
            json!({"tool_name": "Bash", "tool_input": {"command": "x"}}),
            json!({"toolName": "run_terminal_command", "toolInput": {"command": "x"}}),
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "x"}}}),
        ] {
            assert_eq!(payload_command(&payload).expect("command"), "x");
        }
        assert_eq!(payload_command(&json!({})).expect("none"), "");
        assert!(payload_command(&json!({"tool_input": {"command": ["x"]}})).is_err());
    }
}
