//! Bash under `file_roots_denied`: run the command the hook hands back to Claude
//! and check what it can really read. Synthetic files only.
#![cfg(target_os = "macos")]

use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const SECRET: &str = "SYNTHETIC-SECRET";

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    anima: PathBuf,
    denied: PathBuf,
}

fn fixture(permissions: impl Fn(&Path) -> Value) -> Fixture {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path().canonicalize().expect("canonical");
    let anima = root.join("data/animas/alice");
    let denied = root.join("pri vate's \"dir\"");
    fs::create_dir_all(&anima).expect("anima");
    fs::create_dir_all(&denied).expect("denied");
    fs::write(denied.join("f"), SECRET).expect("secret");
    fs::write(root.join("open"), "OPEN").expect("open");
    std::os::unix::fs::symlink(denied.join("f"), root.join("link")).expect("link");
    fs::write(root.join("data/permissions.global.json"), "{}").expect("global");
    fs::write(
        anima.join("permissions.json"),
        permissions(&denied).to_string(),
    )
    .expect("permissions");
    Fixture {
        _tmp: tmp,
        root,
        anima,
        denied,
    }
}

fn denied_policy(denied: &Path) -> Value {
    json!({"commands": {"allow_all": true}, "file_roots": ["/"], "file_roots_denied": [denied]})
}

fn hook(f: &Fixture, tool: &str, input: Value, env: &[(&str, &str)]) -> Value {
    serde_json::from_str(&hook_stdout(f, tool, input, env)).expect("hook json")
}

fn hook_stdout(f: &Fixture, tool: &str, input: Value, env: &[(&str, &str)]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_animaworks-v2"))
        .args(["claude-hook", "--anima-dir"])
        .arg(&f.anima)
        .arg("--global-permissions")
        .arg(f.root.join("data/permissions.global.json"))
        .env_remove("ANIMAWORKS_TRIGGER")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let payload = json!({"tool_name": tool, "tool_input": input, "cwd": f.anima});
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.to_string().as_bytes())
        .expect("payload");
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success());
    String::from_utf8(out.stdout).expect("text")
}

fn updated_command(f: &Fixture, command: &str) -> String {
    let out = hook(f, "Bash", json!({"command": command}), &[]);
    assert_eq!(
        out["hookSpecificOutput"]["permissionDecision"], "allow",
        "{out}"
    );
    out["hookSpecificOutput"]["updatedInput"]["command"]
        .as_str()
        .expect("updated command")
        .to_string()
}

fn run(shell: &str, command: &str) -> Output {
    Command::new(shell)
        .args(["-c", command])
        .output()
        .expect("run command")
}

#[test]
fn denied_roots_hold_for_every_child_and_open_files_stay_readable() {
    let f = fixture(denied_policy);
    let quoted = shlex::try_quote(f.denied.to_str().unwrap())
        .unwrap()
        .into_owned();
    let root = f.root.to_str().unwrap();
    let blocked = [
        format!("cat {quoted}/f"),
        format!("cat {root}/link"),
        format!("ls {quoted} && cat {quoted}/*"),
        format!("cd {root} && grep -r SYNTHETIC . "),
        format!("python3 -c 'import sys;print(open(sys.argv[1]).read())' {quoted}/f"),
        format!("ln {quoted}/f {root}/hard; cat {root}/hard"),
        format!("cp {quoted}/f {root}/copy; cat {root}/copy"),
        // Closing the wrapper's brace must not leave the sandbox.
        format!("true; }}; cat {quoted}/f; {{ true"),
        format!("(cat {quoted}/f) & wait"),
        format!("/usr/bin/sandbox-exec -p '(version 1)(allow default)' /bin/cat {quoted}/f"),
    ];
    for shell in ["/bin/bash", "/bin/zsh"] {
        for command in &blocked {
            let out = run(shell, &updated_command(&f, command));
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!text.contains(SECRET), "{shell} leaked with: {command}");
        }
        for (command, expected) in [
            (format!("cat {root}/open"), "OPEN"),
            ("echo \"it's $((1+1))\" | cat".to_string(), "it's 2"),
            ("cat <<'X'\nhere doc\nX".to_string(), "here doc"),
        ] {
            let out = run(shell, &updated_command(&f, &command));
            assert!(out.status.success(), "{shell}: {command}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
        }
        let out = run(shell, &updated_command(&f, "(exit 7)"));
        assert_eq!(out.status.code(), Some(7));
    }
}

#[test]
fn sandbox_env_file_is_loaded_inside_the_sandbox() {
    let f = fixture(denied_policy);
    fs::create_dir_all(f.anima.join("bin")).expect("bin");
    let quoted = shlex::try_quote(f.denied.to_str().unwrap())
        .unwrap()
        .into_owned();
    fs::write(
        f.anima.join("bin/sandbox-env.sh"),
        format!("export FROM_ENV=yes\nLEAK=$(cat {quoted}/f 2>/dev/null)\nexport LEAK\n"),
    )
    .expect("env file");
    let out = run(
        "/bin/zsh",
        &updated_command(&f, "echo \"$FROM_ENV:$LEAK:\""),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "yes::");
}

#[test]
fn nothing_changes_without_configured_denied_roots() {
    for policy in [
        json!({"commands": {"allow_all": true}, "file_roots": ["/"]}),
        json!({"commands": {"allow_all": true}, "file_roots": ["/"], "file_roots_denied": []}),
    ] {
        let f = fixture(|_| policy.clone());
        assert_eq!(
            hook_stdout(&f, "Bash", json!({"command": "echo ok"}), &[]),
            ""
        );
    }
}

#[test]
fn a_broken_denied_root_blocks_bash() {
    for bad in ["relative/path", "/tmp/*"] {
        let f = fixture(|_| json!({"commands": {"allow_all": true}, "file_roots_denied": [bad]}));
        let out = hook(&f, "Bash", json!({"command": "echo ok"}), &[]);
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    }
}

#[test]
fn heartbeat_reminder_does_not_skip_the_checks() {
    let f = fixture(denied_policy);
    let state = f.root.join("hook-state.json");
    let state_path = state.to_str().unwrap().to_string();
    let env = [
        ("ANIMAWORKS_TRIGGER", "heartbeat"),
        ("ANIMAWORKS_CLAUDE_HOOK_STATE_FILE", state_path.as_str()),
        ("ANIMAWORKS_HB_SOFT_TIMEOUT", "1"),
    ];
    let overdue = json!({"start_time": 1.0, "hb_soft_warned": false}).to_string();

    fs::write(&state, &overdue).expect("state");
    let out = hook(&f, "Read", json!({"file_path": f.denied.join("f")}), &env);
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");

    fs::write(&state, &overdue).expect("state");
    let out = hook(&f, "Bash", json!({"command": "echo ok"}), &env);
    let inner = &out["hookSpecificOutput"];
    assert_eq!(inner["permissionDecision"], "allow");
    assert!(
        inner["additionalContext"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(
        inner["updatedInput"]["command"]
            .as_str()
            .is_some_and(|c| c.starts_with("/usr/bin/sandbox-exec "))
    );
}
