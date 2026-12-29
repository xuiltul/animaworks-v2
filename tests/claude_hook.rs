//! Integration tests for the `claude-hook` subcommand (v1 Mode S PreToolUse hooks).

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn run_hook(args: &[&str], input: &str) -> std::process::Output {
    run_hook_with_tmpdir(args, input, None)
}

fn run_hook_with_tmpdir(args: &[&str], input: &str, tmpdir: Option<&Path>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_animaworks-v2"));
    command
        .arg("claude-hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(tmpdir) = tmpdir {
        command.env("TMPDIR", tmpdir);
    }
    let mut child = command.spawn().expect("spawn claude-hook");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(input.as_bytes()).expect("write payload");
    }
    child.wait_with_output().expect("wait claude-hook")
}

fn deny_reason_for(output: &std::process::Output, context: &str) -> String {
    assert!(
        output.status.success(),
        "{context}: hook must exit 0, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{context}: expected deny json, stdout={:?}, err={err}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "deny");
    parsed["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .expect("reason string")
        .to_string()
}

fn deny_reason(output: &std::process::Output) -> String {
    assert!(
        output.status.success(),
        "hook must exit 0, stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("deny json");
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "deny");
    parsed["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .expect("reason string")
        .to_string()
}

fn assert_allow(output: &std::process::Output) {
    assert!(output.status.success(), "hook must exit 0");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return;
    }
    let parsed: Value = serde_json::from_str(trimmed).unwrap_or_else(|err| {
        panic!("allow must print nothing or allow json, got {trimmed:?}, err={err}")
    });
    assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(parsed["hookSpecificOutput"]["permissionDecision"], "allow");
}

struct Fixture {
    _tmp: tempfile::TempDir,
    _roots_tmp: tempfile::TempDir,
    root: PathBuf,
    anima: PathBuf,
    allowed: PathBuf,
    readonly: PathBuf,
    workspace: PathBuf,
    system_tmp: PathBuf,
    args: Vec<String>,
}

fn file_fixture() -> Fixture {
    let tmp = tempdir().expect("temp dir");
    let root = tmp.path().canonicalize().expect("canonical temp");
    let roots_tmp = tempdir().expect("roots temp dir");
    let roots = roots_tmp.path().canonicalize().expect("canonical roots");
    let allowed = roots.join("allowed");
    let readonly = roots.join("readonly-out");
    let workspace = roots.join("workspace");
    let system_tmp = root.join("system-tmp");
    let anima = root.join("animas").join("alice");
    for dir in [
        anima.clone(),
        anima.join("knowledge"),
        anima.join("state"),
        root.join("animas").join("bob").join("state").join("plans"),
        root.join("animas").join("bob").join("activity_log"),
        root.join("animas").join("dave").join("activity_log"),
        root.join("private"),
        root.join("shared"),
        system_tmp.clone(),
        allowed.clone(),
        readonly.clone(),
        workspace.clone(),
    ] {
        fs::create_dir_all(dir).expect("create fixture dir");
    }
    fs::write(anima.join("IDENTITY.md"), "alice identity").expect("identity");
    fs::write(anima.join("BOOTSTRAP.md"), "bootstrap").expect("bootstrap");
    fs::write(anima.join("SOUL.md"), "soul").expect("soul");
    fs::write(anima.join("AGENTS.md"), "agents").expect("agents");
    fs::write(anima.join("status.json"), "{}\n").expect("status");
    fs::write(
        anima.join("permissions.json"),
        json!({
            "commands": {"allow_all": true, "deny": ["docker run"]},
            "file_roots": [allowed.display().to_string()],
            "file_roots_readonly": [readonly.display().to_string()],
            "file_roots_denied": [root.join("private").display().to_string()]
        })
        .to_string(),
    )
    .expect("write permissions");
    fs::write(
        root.join("config.json"),
        json!({
            "animas": {
                "alice": {"supervisor": null},
                "bob": {"supervisor": "alice"},
                "carol": {"supervisor": "bob"},
                "dave": {"supervisor": null}
            }
        })
        .to_string(),
    )
    .expect("write config");
    fs::write(root.join("private").join("secret.txt"), "secret").expect("secret");
    fs::write(root.join("shared").join("public.md"), "public").expect("public");
    fs::write(readonly.join("ref.md"), "ref").expect("readonly");
    fs::write(root.join("animas").join("bob").join("status.json"), "{}\n").expect("bob status");
    fs::write(
        root.join("animas").join("bob").join("AGENTS.md"),
        "bob agents",
    )
    .expect("bob agents");
    fs::write(
        root.join("animas").join("bob").join("IDENTITY.md"),
        "bob identity",
    )
    .expect("bob identity");
    fs::write(
        root.join("animas")
            .join("bob")
            .join("state")
            .join("plans")
            .join("plan.md"),
        "plan",
    )
    .expect("bob plan");
    fs::write(
        root.join("animas")
            .join("bob")
            .join("activity_log")
            .join("today.jsonl"),
        "{}\n",
    )
    .expect("bob activity");
    fs::write(
        root.join("animas")
            .join("dave")
            .join("activity_log")
            .join("today.jsonl"),
        "{}\n",
    )
    .expect("dave activity");
    let args = vec![
        "--anima-dir".to_string(),
        anima.display().to_string(),
        "--global-permissions".to_string(),
        root.join("permissions.global.json").display().to_string(),
    ];
    Fixture {
        _tmp: tmp,
        _roots_tmp: roots_tmp,
        root,
        anima,
        allowed,
        readonly,
        workspace,
        system_tmp,
        args,
    }
}

fn run_file_hook(
    fixture: &Fixture,
    tool: &str,
    file_path: &Path,
    cwd: Option<&Path>,
) -> std::process::Output {
    let mut payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": {"file_path": file_path.display().to_string()}
    });
    if let Some(cwd) = cwd {
        payload["cwd"] = json!(cwd.display().to_string());
    }
    let args: Vec<&str> = fixture.args.iter().map(String::as_str).collect();
    run_hook_with_tmpdir(&args, &payload.to_string(), Some(&fixture.system_tmp))
}

#[test]
fn bash_hook_allow_deny_and_errors_match_codex_parity() {
    let fixture = file_fixture();
    let args: Vec<&str> = fixture.args.iter().map(String::as_str).collect();
    let cwd = fixture.root.display().to_string();

    assert_allow(&run_hook(
        &args,
        &json!({"tool_name": "Bash", "tool_input": {"command": "ls -la"}, "cwd": cwd}).to_string(),
    ));
    assert_allow(&run_hook(
        &args,
        &json!({"tool_name": "Bash", "tool_input": {"command": "   "}, "cwd": cwd}).to_string(),
    ));

    let denied = run_hook(
        &args,
        &json!({"tool_name": "Bash", "tool_input": {"command": "docker run nginx"}, "cwd": cwd})
            .to_string(),
    );
    assert!(deny_reason(&denied).contains("denied list"));

    let broken = run_hook(&args, "not json");
    let reason = deny_reason(&broken);
    assert!(reason.starts_with("Command policy check failed:"));
    assert!(reason.contains("JSONDecodeError"));
}

#[test]
fn a_subagent_runs_in_the_foreground_under_the_same_rules_and_does_not_nest() {
    let fixture = file_fixture();
    let anima = fixture.anima.display().to_string();
    let args = ["--anima-dir", anima.as_str()];
    let input = json!({
        "description": "look", "prompt": "look at a", "subagent_type": "general-purpose",
        "run_in_background": true, "isolation": "remote"
    });
    let started = run_hook(
        &args,
        &json!({"tool_name": "Agent", "tool_input": input}).to_string(),
    );
    let output: Value = serde_json::from_slice(&started.stdout).unwrap();
    let output = &output["hookSpecificOutput"];
    assert_eq!(output["permissionDecision"], "allow");
    assert_eq!(
        output["updatedInput"],
        json!({
            "description": "look", "prompt": "look at a", "subagent_type": "general-purpose",
            "run_in_background": false
        })
    );

    let nested = run_hook(
        &args,
        &json!({"tool_name": "Agent", "tool_input": input, "agent_id": "a1"}).to_string(),
    );
    assert!(deny_reason(&nested).contains("BLOCKED"));
    let write = run_hook(
        &args,
        &json!({
            "tool_name": "Write", "agent_id": "a1",
            "tool_input": {
                "file_path": fixture.root.join("animas/bob/IDENTITY.md"), "content": "x"
            }
        })
        .to_string(),
    );
    deny_reason(&write);
}

#[test]
fn superuser_hook_bypasses_bash_and_file_boundaries() {
    let fixture = file_fixture();
    fs::write(
        fixture.anima.join("status.json"),
        json!({"debug_superuser": true}).to_string(),
    )
    .expect("superuser status");
    let args: Vec<&str> = fixture.args.iter().map(String::as_str).collect();

    assert_allow(&run_hook(
        &args,
        &json!({"tool_name": "Bash", "tool_input": {"command": "docker run nginx"}}).to_string(),
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &fixture.root.join("shared/new.md"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &fixture.root.join("animas/bob/IDENTITY.md"),
        None,
    ));
    let denied = run_file_hook(&fixture, "Write", &fixture.anima.join("IDENTITY.md"), None);
    assert!(deny_reason(&denied).contains("protected file"));
}

#[test]
fn file_hook_own_and_protected_paths() {
    let fixture = file_fixture();
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &fixture.anima.join("knowledge/note.md"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &fixture.anima.join("knowledge/note.md"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Edit",
        &fixture.anima.join("knowledge/note.md"),
        None,
    ));
    // Empty file path is a no-op allow.
    let args: Vec<&str> = fixture.args.iter().map(String::as_str).collect();
    assert_allow(&run_hook(
        &args,
        &json!({"tool_name": "Read", "tool_input": {"file_path": ""}}).to_string(),
    ));

    let denied = run_file_hook(
        &fixture,
        "Write",
        &fixture.anima.join("permissions.md"),
        None,
    );
    let reason = deny_reason(&denied);
    assert!(reason.contains("permissions.md"));
    assert!(reason.contains("protected file"));

    let denied = run_file_hook(&fixture, "Write", &fixture.anima.join("IDENTITY.md"), None);
    let reason = deny_reason(&denied);
    assert!(reason.contains("IDENTITY.md"));
    assert!(reason.contains("write_memory_file"));

    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &fixture.anima.join("HEARTBEAT.md"),
        None,
    ));

    // Protected directories block writes but not reads.
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &fixture.anima.join("activity_log/today.jsonl"),
        None,
    ));
    let denied = run_file_hook(
        &fixture,
        "Write",
        &fixture.anima.join("activity_log/today.jsonl"),
        None,
    );
    let reason = deny_reason(&denied);
    assert!(reason.contains("activity_log/"));
    assert!(reason.contains("protected directory"));

    let denied = run_file_hook(
        &fixture,
        "Write",
        &fixture.anima.join("permissions.global.json"),
        None,
    );
    assert_eq!(
        deny_reason(&denied),
        "permissions.global.json cannot be modified via Mode S tools"
    );
}

#[test]
fn file_hook_other_anima_grants_denied_roots_and_write_roots() {
    let fixture = file_fixture();
    let bob = fixture.root.join("animas").join("bob");
    let dave = fixture.root.join("animas").join("dave");

    // Direct subordinate management files are readable; HEARTBEAT.md/cron.md
    // are also writable because protected write names block AGENTS/status/SOUL.
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("AGENTS.md"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("status.json"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &bob.join("HEARTBEAT.md"),
        None,
    ));
    let denied = run_file_hook(&fixture, "Write", &bob.join("AGENTS.md"), None);
    assert!(deny_reason_for(&denied, "bob AGENTS write").contains("protected file"));
    // Descendant read-only grants allow reads; protected names block writes.
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("IDENTITY.md"),
        None,
    ));
    let denied = run_file_hook(&fixture, "Write", &bob.join("IDENTITY.md"), None);
    assert!(deny_reason_for(&denied, "bob IDENTITY write").contains("protected file"));
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("state/plans/plan.md"),
        None,
    ));
    // Subordinate and peer activity logs are readable only.
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("activity_log/today.jsonl"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &dave.join("activity_log/today.jsonl"),
        None,
    ));
    assert_allow(&run_file_hook(
        &fixture,
        "Read",
        &bob.join("IDENTITY.md"),
        None,
    ));
    let denied_write = run_file_hook(
        &fixture,
        "Write",
        &bob.join("activity_log/today.jsonl"),
        None,
    );
    assert!(deny_reason_for(&denied_write, "bob activity write").contains("protected directory"));

    // Explicit denied root and .codex_home internal cache.
    let denied = run_file_hook(
        &fixture,
        "Read",
        &fixture.root.join("private/secret.txt"),
        None,
    );
    let reason = deny_reason_for(&denied, "private denied root");
    assert!(reason.contains("Access to denied directory is not allowed"));
    fs::create_dir_all(fixture.anima.join(".codex_home")).expect("codex home");
    fs::write(fixture.anima.join(".codex_home/auth.json"), "{}").expect("auth cache");
    let denied = run_file_hook(
        &fixture,
        "Read",
        &fixture.anima.join(".codex_home/auth.json"),
        None,
    );
    assert!(deny_reason_for(&denied, ".codex_home cache").contains("internal runtime cache"));

    // Configured write roots: anima and task cwd are writable, outside is not.
    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &fixture.allowed.join("new.md"),
        None,
    ));
    let denied = run_file_hook(&fixture, "Write", &fixture.readonly.join("new.md"), None);
    assert!(deny_reason_for(&denied, "readonly/shared").contains("read-only"));
    assert_allow(&run_file_hook(
        &fixture,
        "Write",
        &fixture.workspace.join("out.txt"),
        Some(&fixture.workspace),
    ));
    let denied = run_file_hook(&fixture, "Write", &fixture.root.join("shared/new.md"), None);
    let reason = deny_reason_for(&denied, "readonly/shared");
    assert!(reason.contains("Write access outside configured file roots"));
    assert!(
        run_file_hook(
            &fixture,
            "Read",
            &fixture.root.join("shared/public.md"),
            None
        )
        .status
        .success()
    );
}
