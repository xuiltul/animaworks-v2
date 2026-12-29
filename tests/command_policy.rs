//! Integration-style checks for the `codex-hook` subcommand protocol.

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn hook_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempdir().expect("temp dir");
    let root = tmp.path().canonicalize().expect("canonical temp");
    let ad = root.join("animas").join("natsume");
    fs::create_dir_all(ad.join("state")).expect("create state");
    fs::create_dir_all(ad.join("knowledge")).expect("create knowledge");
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
    .expect("write permissions");
    fs::create_dir_all(root.join("companies/fs/shared/task_results")).expect("create data dirs");
    (tmp, root, ad)
}

fn run_hook(args: &[&str], input: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_animaworks-v2"))
        .arg("codex-hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook binary");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(input.as_bytes()).expect("write payload");
    }
    child.wait_with_output().expect("wait hook binary")
}

fn deny_reason(output: &std::process::Output) -> String {
    assert!(output.status.success(), "hook must exit 0");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("deny json");
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "deny");
    parsed["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .expect("reason string")
        .to_string()
}

fn ad_arg(ad: &Path) -> String {
    ad.display().to_string()
}

#[test]
fn test_command_policy_codex_hook_protocol() {
    let (_tmp, root, ad) = hook_fixture();
    let ad_value = ad_arg(&ad);
    let args = ["--anima-dir", ad_value.as_str()];

    let allow_input = json!({
        "tool_input": {"command": "ls -la"},
        "cwd": ad.display().to_string()
    })
    .to_string();
    let allow = run_hook(&args, &allow_input);
    assert!(allow.status.success());
    assert!(String::from_utf8_lossy(&allow.stdout).trim().is_empty());

    let empty_input = json!({"tool_input": {"command": ""}}).to_string();
    let empty = run_hook(&args, &empty_input);
    assert!(empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stdout).trim().is_empty());

    // Anything the operator has not listed is the engine's own decision.
    let search = json!({
        "tool_input": {"command": format!("grep -R x {} | python3", root.display())},
        "cwd": ad.display().to_string()
    })
    .to_string();
    assert!(run_hook(&args, &search).stdout.is_empty());

    // Grok and Antigravity send the command, and read the answer, in their own form.
    for payload in [
        json!({"toolName": "run_terminal_command", "toolInput": {"command": "docker run x"}}),
        json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "docker run x"}}}),
    ] {
        let output = run_hook(&args, &payload.to_string());
        assert!(output.status.success());
        let answer: Value = serde_json::from_slice(&output.stdout).expect("deny json");
        assert_eq!(answer["decision"], "deny");
        assert!(answer["reason"].as_str().unwrap().contains("denied list"));
    }

    let denied_by_list = run_hook(
        &args,
        &json!({
            "tool_input": {"command": "docker run nginx"},
            "cwd": ad.display().to_string()
        })
        .to_string(),
    );
    assert!(deny_reason(&denied_by_list).contains("denied list"));

    let broken_reason = deny_reason(&run_hook(&args, "not json"));
    assert!(broken_reason.starts_with("Command policy check failed:"));
}
