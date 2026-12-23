use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, FixedOffset, TimeZone};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::bridge::Bridge;
use super::cron_log::CronLogger;
use super::exec::{ExecuteOptions, build_cron_environment_from, cron_thread_id, execute_command};
use super::followup::{
    command_followup_output, fingerprint_cron_followup_output, read_fingerprint_state_text,
    should_suppress_cron_followup,
};
use super::{
    CommandCronOptions, CommandResult, CronRunOutcome, CronTask, DEFAULT_BRIDGE_TIMEOUT,
    run_cron_task, run_cron_task_interruptible,
};

fn fixed_clock() -> Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync> {
    let fixed = FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 7, 21, 9, 30, 15)
        .unwrap();
    Arc::new(move || fixed)
}

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/command_cron")
}

fn normalize_text(text: &str, root: &Path, bridge: &Path) -> String {
    text.replace(&root.to_string_lossy().into_owned(), "<DATA>")
        .replace(&bridge.to_string_lossy().into_owned(), "<BRIDGE>")
}

fn normalize_result(
    result: Option<&CommandResult>,
    root: &Path,
    bridge: &Path,
) -> anyhow::Result<Value> {
    let Some(result) = result else {
        return Ok(Value::Null);
    };
    let mut value = serde_json::to_value(result)?;
    value["duration_ms"] = json!(0);
    for key in ["stdout", "stderr"] {
        let text = value[key].as_str().map(str::to_string);
        if let Some(text) = text {
            value[key] = json!(normalize_text(&text, root, bridge));
        }
    }
    Ok(value)
}

fn activity_lines(anima_dir: &Path, root: &Path, bridge: &Path) -> anyhow::Result<Vec<String>> {
    let dir = anima_dir.join("activity_log");
    let mut paths = Vec::new();
    if dir.is_dir() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    let mut lines = Vec::new();
    for path in paths {
        for line in fs::read_to_string(path)?.lines() {
            lines.push(normalize_text(line, root, bridge));
        }
    }
    Ok(lines)
}

fn normalize_cron_line(line: &str, root: &Path, bridge: &Path) -> anyhow::Result<String> {
    let normalized = normalize_text(line, root, bridge);
    let re = regex::Regex::new(r#""duration_ms":\s*\d+"#)?;
    Ok(re
        .replace_all(&normalized, "\"duration_ms\":0")
        .into_owned())
}

fn cron_log_lines(anima_dir: &Path, root: &Path, bridge: &Path) -> anyhow::Result<Vec<String>> {
    let path = anima_dir
        .join("state")
        .join("cron_logs")
        .join("2026-07-21.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut lines = Vec::new();
    for line in fs::read_to_string(path)?.lines() {
        lines.push(normalize_cron_line(line, root, bridge)?);
    }
    Ok(lines)
}

fn bridge_calls(root: &Path, bridge: &Path) -> anyhow::Result<Value> {
    let path = root.join("fake-bridge-calls.jsonl");
    if !path.exists() {
        return Ok(Value::Array(Vec::new()));
    }
    let mut calls = Vec::new();
    for line in fs::read_to_string(path)?.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut value: Value = serde_json::from_str(line)?;
        if let Some(argv) = value.get_mut("argv").and_then(Value::as_array_mut) {
            for item in argv {
                if let Some(text) = item.as_str() {
                    *item = Value::String(normalize_text(text, root, bridge));
                }
            }
        }
        let stdin = value
            .get("stdin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        value
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("bridge call is not an object"))?
            .insert(
                "stdin".to_string(),
                Value::String(normalize_text(&stdin, root, bridge)),
            );
        calls.push(value);
    }
    Ok(Value::Array(calls))
}

#[tokio::test]
async fn golden_command_cron_matches_v1_fixture() -> anyhow::Result<()> {
    let fixture_root = fixture_root();
    let fixture_path = fixture_root.join("expected/command_cron.json");
    let bridge_path = fixture_root.join("fake_bridge.py");
    assert!(bridge_path.is_file(), "missing fake bridge fixture");
    let fixture: Value = serde_json::from_str(&fs::read_to_string(&fixture_path)?)?;
    let t0 = DateTime::parse_from_rfc3339(
        fixture["fixed_now"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("fixed_now missing"))?,
    )?;

    for case in fixture["cases"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("cases array missing"))?
    {
        let name = case["name"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("case name missing"))?;
        let tmp = TempDir::new()?;
        let root = fs::canonicalize(tmp.path())?;
        let anima_dir = root.join("animas").join("worker");
        fs::create_dir_all(&anima_dir)?;
        if case["bridge_enabled"].as_bool().unwrap_or(false) {
            let marker = root
                .join("run")
                .join("cron-v2")
                .join("enabled")
                .join("worker");
            fs::create_dir_all(
                marker
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("marker parent missing"))?,
            )?;
            fs::write(&marker, "")?;
            fs::write(
                root.join("fake-bridge-config.json"),
                serde_json::to_string(&case["bridge_config"])?,
            )?;
        }

        let task: CronTask = serde_json::from_value(case["task"].clone())?;
        let rerun = case["rerun"].as_bool().unwrap_or(false);
        let timeout = case["timeout_seconds"]
            .as_f64()
            .map(Duration::from_secs_f64)
            .unwrap_or(Duration::from_secs(600));
        let options = CommandCronOptions {
            bridge_binary: Some(bridge_path.clone()),
            command_timeout: timeout,
            bridge_timeout: DEFAULT_BRIDGE_TIMEOUT,
            clock: fixed_clock(),
            root_epoch: "00000000-0000-4000-8000-000000000001".to_string(),
            env: None,
            followup_suppress_hours: Some(6.0),
            background_lock: None,
            serialize: false,
        };

        let outcome = if let Some(marker_name) = case["cancel_marker"].as_str() {
            let (tx, rx) = oneshot::channel();
            let marker_path = root.join(marker_name);
            let watcher = tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !marker_path.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let _ = tx.send(());
            });
            let outcome =
                run_cron_task_interruptible(&anima_dir, &task, rerun, &options, Some(rx)).await?;
            watcher.await?;
            outcome
        } else {
            run_cron_task(&anima_dir, &task, rerun, &options).await?
        };

        let CronRunOutcome {
            state,
            result,
            followup,
            success,
            pending,
        } = outcome;
        assert_eq!(
            serde_json::to_value(state)?,
            case["state"],
            "case {name}: state"
        );
        assert_eq!(
            success,
            case["success"]
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("case {name}: success missing"))?,
            "case {name}: success"
        );
        assert_eq!(
            normalize_result(result.as_ref(), &root, &bridge_path)?,
            case["result"],
            "case {name}: result"
        );
        let actual_followup = followup.as_ref().map(|request| {
            json!({
                "task": request.task.name,
                "command_output": normalize_text(&request.command_output, &root, &bridge_path),
            })
        });
        let expected_followup = if case["followup"].is_null() {
            None
        } else {
            Some(case["followup"].clone())
        };
        assert_eq!(actual_followup, expected_followup, "case {name}: followup");

        if let Some(pending) = pending {
            assert!(
                actual_followup.is_some(),
                "case {name}: pending finish without followup"
            );
            pending.complete(true).await;
        }

        assert_eq!(
            activity_lines(&anima_dir, &root, &bridge_path)?,
            case["activity_lines"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("case {name}: activity_lines missing"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("activity line not a string"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            "case {name}: activity lines"
        );
        assert_eq!(
            cron_log_lines(&anima_dir, &root, &bridge_path)?,
            case["cron_log_lines"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("case {name}: cron_log_lines missing"))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("cron log line not a string"))
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
            "case {name}: cron log lines"
        );
        let expected_fingerprint = if case["fingerprint_state"].is_null() {
            None
        } else {
            Some(case["fingerprint_state"].as_str().unwrap_or("").to_string())
        };
        assert_eq!(
            read_fingerprint_state_text(&anima_dir),
            expected_fingerprint,
            "case {name}: fingerprint state"
        );
        assert_eq!(
            bridge_calls(&root, &bridge_path)?,
            case["bridge_calls"],
            "case {name}: bridge calls"
        );
    }

    let sequence = &fixture["followup_sequence"];
    let output = sequence["output"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("followup output missing"))?;
    let task_name = sequence["task"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("followup task missing"))?;
    let tmp = TempDir::new()?;
    let root = fs::canonicalize(tmp.path())?;
    let anima_dir = root.join("animas").join("worker");
    fs::create_dir_all(&anima_dir)?;
    let decisions = sequence["decisions"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("followup decisions missing"))?;
    let states = sequence["fingerprint_states"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("followup states missing"))?;
    for (index, hours) in [0i64, 2, 7].into_iter().enumerate() {
        let now = t0 + chrono::Duration::hours(hours);
        let decision =
            should_suppress_cron_followup(&anima_dir, task_name, output, Some(6.0), Some(now));
        assert_eq!(
            json!(decision),
            decisions[index],
            "sequence {index}: decision"
        );
        let state = read_fingerprint_state_text(&anima_dir);
        let actual = state.map(Value::String).unwrap_or(Value::Null);
        assert_eq!(actual, states[index], "sequence {index}: state");
    }

    for policy in fixture["followup_policy"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("followup_policy missing"))?
    {
        let name = policy["name"].as_str().unwrap_or("");
        let task: CronTask = serde_json::from_value(policy["task"].clone())?;
        let result = &policy["result"];
        let command_result = CommandResult {
            task: task.name.clone(),
            exit_code: result["exit_code"].as_i64().unwrap_or(1) as i32,
            stdout: result["stdout"].as_str().unwrap_or("").to_string(),
            stderr: result["stderr"].as_str().unwrap_or("").to_string(),
            duration_ms: 0,
        };
        let actual = command_followup_output(&task, &command_result)
            .map(Value::String)
            .unwrap_or(Value::Null);
        assert_eq!(actual, policy["expected"], "policy {name}");
    }
    Ok(())
}

#[test]
fn cron_thread_id_matches_v1_rules() {
    assert_eq!(cron_thread_id("smoke"), "cron-smoke");
    assert_eq!(cron_thread_id("a-b_c"), "cron-a-b_c");

    assert_eq!(cron_thread_id("テスト"), "cron-63b560db88");
    let long_name = "a".repeat(40);
    assert_eq!(
        cron_thread_id(&long_name),
        format!("cron-{}-a56559418d", "a".repeat(20))
    );
    assert_eq!(cron_thread_id("___longname___"), "cron-___longname___");
}

#[test]
fn build_cron_environment_from_matches_v1_rules() {
    let mut base = BTreeMap::new();
    base.insert("PATH".to_string(), "/usr/bin".to_string());
    base.insert(
        "ANIMAWORKS_FOO_URL".to_string(),
        "  https://foo  ".to_string(),
    );
    base.insert("ANIMAWORKS_EMPTY_URL".to_string(), "   ".to_string());
    base.insert("ANIMAWORKS_PLAIN".to_string(), "keep".to_string());
    base.insert("OTHER_URL".to_string(), " https://other  ".to_string());

    let env = build_cron_environment_from(Path::new("/tmp/data/animas/worker"), "epoch-1", &base);
    assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert_eq!(
        env.get("ANIMAWORKS_FOO_URL").map(String::as_str),
        Some("https://foo")
    );
    assert_eq!(env.get("ANIMAWORKS_EMPTY_URL"), None);
    assert_eq!(
        env.get("ANIMAWORKS_PLAIN").map(String::as_str),
        Some("keep")
    );
    assert_eq!(
        env.get("OTHER_URL").map(String::as_str),
        Some(" https://other  ")
    );
    assert_eq!(
        env.get("ANIMAWORKS_DATA_DIR").map(String::as_str),
        Some("/tmp/data")
    );
    assert_eq!(
        env.get("ANIMAWORKS_ANIMA_NAME").map(String::as_str),
        Some("worker")
    );
    assert_eq!(
        env.get("ANIMAWORKS_ANIMA_DIR").map(String::as_str),
        Some("/tmp/data/animas/worker")
    );
    assert_eq!(
        env.get("ANIMAWORKS_TASK_IPC_PATH").map(String::as_str),
        Some("/tmp/data/run/sockets/worker.task-v2.sock")
    );
    assert_eq!(
        env.get("ANIMAWORKS_TASK_ROOT_EPOCH").map(String::as_str),
        Some("epoch-1")
    );
    assert_eq!(
        env.get("ANIMAWORKS_TASK_ATTEMPT").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        env.get("ANIMAWORKS_TASK_DISPLAY_LANE").map(String::as_str),
        Some("background")
    );
    let expected_pid = std::process::id().to_string();
    assert_eq!(
        env.get("ANIMAWORKS_TASK_ROOT_PID").map(String::as_str),
        Some(expected_pid.as_str())
    );
}

#[test]
fn cron_logger_rotates_old_logs_and_formats_preview() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let anima_dir = tmp.path().join("animas/worker");
    let log_dir = anima_dir.join("state/cron_logs");
    fs::create_dir_all(&log_dir)?;
    fs::write(log_dir.join("2026-07-06.jsonl"), "old\n")?;
    fs::write(log_dir.join("2026-07-07.jsonl"), "keep\n")?;
    fs::write(log_dir.join("2026-07-06.txt"), "keep txt\n")?;

    let logger = CronLogger::with_clock_arc(&anima_dir, fixed_clock());
    logger.append_cron_event("worker-task", "failed", "reason", "*/5 * * * *")?;
    assert!(!log_dir.join("2026-07-06.jsonl").exists());
    assert!(log_dir.join("2026-07-07.jsonl").exists());
    assert!(log_dir.join("2026-07-06.txt").exists());
    let lines = fs::read_to_string(log_dir.join("2026-07-21.jsonl"))?;
    let expected = "{\"timestamp\": \"2026-07-21T09:30:15+09:00\", \"task\": \"worker-task\", \"event\": \"failed\", \"reason\": \"reason\", \"schedule\": \"*/5 * * * *\"}";
    assert_eq!(lines.trim_end(), expected);

    let mut stdout = String::new();
    for i in 1..=12 {
        stdout.push_str(&format!("line-{i}\n"));
    }
    logger.append_cron_command_log("worker-task", 0, &stdout, "", 123)?;
    let last = fs::read_to_string(log_dir.join("2026-07-21.jsonl"))?
        .lines()
        .last()
        .unwrap_or("")
        .to_string();
    let value: Value = serde_json::from_str(&last)?;
    assert_eq!(value["stdout_lines"], 12);
    assert_eq!(
        value["stdout_preview"],
        "line-1\nline-2\nline-3\nline-4\nline-5\n...\nline-8\nline-9\nline-10\nline-11\nline-12"
    );
    Ok(())
}

#[test]
fn followup_state_edge_cases() -> anyhow::Result<()> {
    use sha2::Digest;

    let tmp = TempDir::new()?;
    let anima_dir = tmp.path().join("animas/worker");
    fs::create_dir_all(anima_dir.join("state"))?;
    let state_path = anima_dir.join("state/cron_followup_fingerprints.json");
    fs::write(&state_path, "{not json")?;

    let t0 = FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 7, 21, 9, 30, 15)
        .unwrap();
    assert!(!should_suppress_cron_followup(
        &anima_dir,
        "task",
        "same",
        Some(6.0),
        Some(t0),
    ));

    let fingerprint = fingerprint_cron_followup_output("same");
    assert_eq!(fingerprint.len(), 64);
    let digest = format!("{:x}", sha2::Sha256::digest(b"same"));
    assert_eq!(fingerprint, digest);
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json!({
            "task": {
                "sha256": fingerprint,
                "first_seen": "2026-07-21T09:30:15+09:00",
                "last_followup_at": "2026-07-21T09:30:15",
                "suppressed": true
            }
        }))?,
    )?;
    assert!(should_suppress_cron_followup(
        &anima_dir,
        "task",
        "same",
        Some(6.0),
        Some(t0 + chrono::Duration::hours(1)),
    ));
    let state: Value =
        serde_json::from_str(&read_fingerprint_state_text(&anima_dir).unwrap_or_default())?;
    assert_eq!(state["task"]["suppressed"], 1);

    assert!(!should_suppress_cron_followup(
        &anima_dir,
        "task",
        "same",
        Some(0.0),
        Some(t0 + chrono::Duration::hours(2)),
    ));
    let state: Value =
        serde_json::from_str(&read_fingerprint_state_text(&anima_dir).unwrap_or_default())?;
    assert_eq!(state["task"]["suppressed"], 1);
    assert_eq!(
        state["task"]["last_followup_at"],
        "2026-07-21T11:30:15+09:00"
    );
    Ok(())
}

#[tokio::test]
async fn execute_command_error_and_tool_branches() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let anima_dir = tmp.path().join("animas/worker");
    fs::create_dir_all(&anima_dir)?;

    let options = ExecuteOptions {
        timeout: Duration::from_secs(2),
        clock: fixed_clock(),
        env: Some(BTreeMap::new()),
        dispatcher: Some(vec!["/nonexistent/aw-cmdcron-bridge".to_string()]),
        serialize: false,
        background_lock: None,
    };
    let result = execute_command(
        &anima_dir,
        "missing-dispatch",
        Some("ignored"),
        None,
        None,
        &options,
    )
    .await?;
    assert_eq!(result.exit_code, 1);
    assert!(result.stderr.starts_with("FileNotFoundError:"));
    let activity = fs::read_to_string(anima_dir.join("activity_log/2026-07-21.jsonl"))?;
    assert!(activity.contains("\"type\": \"error\""));
    assert!(activity.contains("\"phase\": \"run_cron_command\""));
    assert!(activity.contains("\"type\": \"cron_executed\""));

    let empty = ExecuteOptions {
        timeout: Duration::from_secs(2),
        clock: fixed_clock(),
        env: Some(BTreeMap::new()),
        dispatcher: None,
        serialize: false,
        background_lock: None,
    };
    let neither = execute_command(&anima_dir, "neither", None, None, None, &empty).await?;
    assert_eq!(neither.exit_code, 1);
    assert_eq!(neither.stderr, "Neither command nor tool specified");

    let unknown = execute_command(
        &anima_dir,
        "unknown-tool",
        None,
        Some("no-such-tool-xyz"),
        Some(&json!({"a": 1})),
        &empty,
    )
    .await?;
    assert_eq!(unknown.exit_code, 0);
    assert_eq!(unknown.stdout, "Unknown tool: no-such-tool-xyz");
    Ok(())
}

#[tokio::test]
async fn bridge_reserve_rejects_invalid_receipt_and_argv_matches_v1() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = fs::canonicalize(tmp.path())?;
    let anima_dir = root.join("animas/worker");
    fs::create_dir_all(&anima_dir)?;
    fs::write(
        root.join("fake-bridge-config.json"),
        r#"{"claim_id":"bad"}"#,
    )?;
    let bridge_path = fixture_root().join("fake_bridge.py");
    // Use the same fake bridge copy as the fixture (executable bit preserved).
    let marker = root.join("run/cron-v2/enabled/worker");
    fs::create_dir_all(marker.parent().unwrap())?;
    fs::write(&marker, "")?;
    let bridge = Bridge::for_owner(&anima_dir, &bridge_path, Duration::from_secs(5))
        .ok_or_else(|| anyhow::anyhow!("bridge should be enabled"))?;
    assert_eq!(bridge.root(), root.as_path());
    assert_eq!(bridge.owner(), "worker");
    assert!(
        bridge
            .reserve(&CronTask::command("t", "* * * * *", "echo hi"))
            .await
            .is_err()
    );
    assert_eq!(
        bridge.exec_argv("claim-1"),
        vec![
            bridge_path.to_string_lossy().into_owned(),
            "bridge".to_string(),
            "exec".to_string(),
            root.to_string_lossy().into_owned(),
            "worker".to_string(),
            "claim-1".to_string(),
        ]
    );
    Ok(())
}

#[test]
fn ensure_ascii_json_matches_python_payload() {
    use super::bridge::ensure_ascii_json;

    let payload = json!({
        "name": "日本語 😀",
        "type": "command",
        "schedule": "* * * * *",
        "command": null,
    });
    assert_eq!(
        ensure_ascii_json(&payload),
        "{\"name\": \"\\u65e5\\u672c\\u8a9e \\ud83d\\ude00\", \"type\": \"command\", \"schedule\": \"* * * * *\", \"command\": null}"
    );
}

#[test]
fn cron_tool_ctx_carries_the_system_origin_like_v1() {
    // v1 lifecycle.py 577-579: a `type: tool` cron binds its session, then
    // `set_session_origin(ORIGIN_SYSTEM)` with an empty chain.
    let tmp = tempfile::tempdir().unwrap();
    let anima_dir = tmp.path().join("animas").join("alice");
    std::fs::create_dir_all(&anima_dir).unwrap();
    let env = std::collections::BTreeMap::from([
        (
            "ANIMAWORKS_DATA_DIR".to_string(),
            tmp.path().to_string_lossy().into_owned(),
        ),
        ("ANIMAWORKS_ANIMA_NAME".to_string(), "alice".to_string()),
        (
            "ANIMAWORKS_ANIMA_DIR".to_string(),
            anima_dir.to_string_lossy().into_owned(),
        ),
        ("ANIMAWORKS_SESSION_TYPE".to_string(), "cron".to_string()),
        ("ANIMAWORKS_TRIGGER".to_string(), "cron:job".to_string()),
    ]);
    let ctx = super::exec::cron_tool_ctx(env).unwrap();
    assert_eq!(ctx.session_origin, "system");
    assert!(ctx.session_origin_chain.is_empty());
}
