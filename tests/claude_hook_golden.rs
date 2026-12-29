//! Golden differential test for the `claude-hook` command against v1.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create dir");
    for entry in fs::read_dir(src).expect("read dir") {
        let entry = entry.expect("dir entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_dir(&from, &to);
        } else {
            fs::copy(&from, &to).expect("copy fixture file");
        }
    }
}

fn normalize(value: &mut Value, root: &str) {
    match value {
        Value::String(text) => *text = text.replace(root, "${ROOT}"),
        Value::Array(items) => {
            for item in items {
                normalize(item, root);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                normalize(item, root);
            }
        }
        _ => {}
    }
}

fn run_case(
    root: &Path,
    root_str: &str,
    case: &Value,
    fixed_iso: &str,
    fixed_epoch: f64,
    state_files: &mut HashMap<String, PathBuf>,
) -> (Value, String) {
    let payload = case["payload"].to_string().replace("${ROOT}", root_str);
    let mode = case["mode"].as_str().expect("mode");
    let anima = root.join("data").join("animas").join("alice");
    let global = root.join("data").join("permissions.global.json");
    let mut command = Command::new(env!("CARGO_BIN_EXE_animaworks-v2"));
    command.arg("claude-hook");
    if mode == "post" {
        command.arg("post");
    }
    command
        .arg("--anima-dir")
        .arg(&anima)
        .arg("--global-permissions")
        .arg(&global)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("ANIMAWORKS_DATA_DIR", root.join("data"))
        .env("ANIMAWORKS_NOW_ISO", fixed_iso)
        .env("ANIMAWORKS_TRIGGER", case["trigger"].as_str().unwrap_or(""))
        .env(
            "ANIMAWORKS_SESSION_TYPE",
            case["session_type"].as_str().unwrap_or(""),
        )
        .env(
            "ANIMAWORKS_HB_SOFT_TIMEOUT",
            case["hb_soft_timeout"].as_i64().unwrap_or(300).to_string(),
        );

    if let Some(group) = case["state_group"].as_str() {
        let state_path = state_files.entry(group.to_string()).or_insert_with(|| {
            let run_dir = root.join("run");
            fs::create_dir_all(&run_dir).expect("create run dir");
            let path = run_dir.join(format!("{group}.json"));
            let elapsed = case["state_elapsed"].as_f64().unwrap_or(0.0);
            fs::write(
                &path,
                json!({
                    "start_time": fixed_epoch - elapsed,
                    "hb_soft_warned": false,
                })
                .to_string(),
            )
            .expect("write state file");
            path
        });
        command.env("ANIMAWORKS_CLAUDE_HOOK_STATE_FILE", state_path);
    }

    let mut child = command.spawn().expect("spawn claude-hook");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(payload.as_bytes()).expect("write payload");
    }
    let output = child.wait_with_output().expect("wait claude-hook");
    assert!(
        output.status.success(),
        "case {} failed: stderr={}",
        case["name"].as_str().unwrap_or("<unknown>"),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let parsed = if stdout.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&stdout).unwrap_or_else(|err| {
            panic!(
                "case {} invalid JSON stdout={stdout:?}: {err}",
                case["name"].as_str().unwrap_or("<unknown>")
            )
        })
    };
    (parsed, stdout)
}

#[cfg(target_os = "macos")]
fn unwrap_sandbox(output: &mut Value, name: &str) {
    let Some(command) = output.pointer_mut("/hookSpecificOutput/updatedInput/command") else {
        return;
    };
    let args = shlex::split(command.as_str().expect("command")).expect("shell words");
    assert_eq!(args[0], "/usr/bin/sandbox-exec", "case {name}");
    assert_eq!(args.len(), 6, "case {name}");
    let (env_line, script) = args[5].split_once('\n').expect("env line");
    assert!(env_line.contains("/bin/sandbox-env.sh"), "case {name}");
    *command = json!(script);
}

#[test]
fn claude_hooks_decision_text_activity_and_frontmatter_match_v1_golden() {
    let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/claude_hooks");
    let golden: Value = serde_json::from_str(
        &fs::read_to_string(fixture_root.join("expected/golden.json")).expect("read golden"),
    )
    .expect("parse golden");

    let tmp = tempdir().expect("temp dir");
    let root = tmp.path().canonicalize().expect("canonical tempdir");
    copy_dir(&fixture_root.join("input"), &root);
    let root_str = root.display().to_string();

    let fixed_iso = golden["fixed_iso"].as_str().expect("fixed_iso");
    let fixed = chrono::DateTime::parse_from_rfc3339(fixed_iso).expect("parse fixed_iso");
    let fixed_epoch =
        fixed.timestamp() as f64 + fixed.timestamp_subsec_nanos() as f64 / 1_000_000_000.0;

    let mut state_files = HashMap::new();
    let cases = golden["cases"].as_array().expect("cases");
    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let (mut actual, stdout) = run_case(
            &root,
            &root_str,
            case,
            fixed_iso,
            fixed_epoch,
            &mut state_files,
        );
        let mut expected = case["expected_output"].clone();
        // The fixture configures a deny root. On macOS Rust intentionally runs
        // Bash under Seatbelt there; what runs inside must still match v1.
        #[cfg(target_os = "macos")]
        unwrap_sandbox(&mut actual, name);
        // v1 rewrote these calls to cap their output and refused text holding its own
        // truncation notes. The engine's own limits apply now, so they pass unchanged.
        let v1_limit = [
            "task_output_deny",
            "agent_output_deny",
            "write_truncation_marker_denied",
            "edit_truncation_marker_denied",
            "read_default_limit",
            "read_null_limit",
            "grep_default_head_limit",
            "glob_default_head_limit",
            "glob_null_head_limit",
        ]
        .contains(&name);
        if v1_limit {
            expected = json!({});
        }
        if name == "bash_wrapped_allow" {
            if let Some(command) = expected.pointer_mut("/hookSpecificOutput/updatedInput/command")
            {
                *command = case["payload"]["tool_input"]["command"].clone();
            }
        }
        // Without Seatbelt nothing rewrites the command, so Bash calls pass unchanged.
        #[cfg(not(target_os = "macos"))]
        if expected
            .pointer("/hookSpecificOutput/updatedInput")
            .is_some_and(|input| *input == case["payload"]["tool_input"])
        {
            expected = json!({});
        }
        normalize(&mut actual, &root_str);
        normalize(&mut expected, &root_str);
        if case["divergence"].as_str() == Some("submit_tasks_intercepted") {
            // v1 intercepts submit_tasks and denies with its result text; Rust
            // intentionally lets the MCP tool run and returns a plain allow.
            assert_eq!(
                actual,
                json!({}),
                "case {name}: Rust should allow MCP submit"
            );
            assert!(
                stdout.is_empty(),
                "case {name}: expected empty allow stdout"
            );
        } else {
            assert_eq!(
                actual, expected,
                "case {name} output mismatch; stdout={stdout:?}"
            );
        }
    }

    let activity_path = root.join("data/animas/alice/activity_log/2026-04-05.jsonl");
    let activity_text = fs::read_to_string(&activity_path).expect("read activity log");
    let mut actual_activity: Vec<Value> = activity_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("parse activity line"))
        .collect();
    // The reminded call is checked now, so it also leaves one activity row.
    #[cfg(target_os = "macos")]
    {
        let id = &cases
            .iter()
            .find(|case| case["name"] == "heartbeat_soft_timeout_warn")
            .expect("reminder case")["payload"]["tool_use_id"];
        let before = actual_activity.len();
        actual_activity.retain(|row| !(row["tool"] == "Read" && &row["meta"]["tool_use_id"] == id));
        assert_eq!(before - actual_activity.len(), 1, "reminded call row");
    }
    for entry in &mut actual_activity {
        normalize(entry, &root_str);
    }
    let mut expected_activity = golden["activity"].as_array().expect("activity").clone();
    for entry in &mut expected_activity {
        normalize(entry, &root_str);
        let meta = entry["meta"].as_object_mut().expect("meta");
        if ["Agent/Task disabled", "truncation marker in content"]
            .iter()
            .any(|reason| meta.get("reason") == Some(&json!(reason)))
        {
            meta.remove("blocked");
            meta.remove("reason");
        }
    }
    assert_eq!(
        Value::Array(actual_activity),
        Value::Array(expected_activity),
        "activity log mismatch"
    );

    let expected_frontmatter = golden["frontmatter"].as_object().expect("frontmatter");
    for (rel, expected) in expected_frontmatter {
        let target = root.join("data").join(rel);
        match expected {
            Value::Null => assert!(!target.exists(), "{rel} should still be missing"),
            Value::String(text) => {
                assert!(target.exists(), "{rel} should exist");
                let actual = fs::read_to_string(&target).expect("read frontmatter file");
                let actual = actual.replace(&root_str, "${ROOT}");
                assert_eq!(&actual, text, "frontmatter mismatch for {rel}");
            }
            other => panic!("unexpected frontmatter expectation {rel}: {other:?}"),
        }
    }
}
