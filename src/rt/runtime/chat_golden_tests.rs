//! v1 chat runtime golden tests against `tests/fixtures/rt/chat_run/`.
//!
//! Stream cases drive `process_message_stream_with` through the real Mode S fake Claude CLI
//! and compare every chunk plus every DATA file written against the recorded v1 fixture.
//! Greet cases drive `process_greet_with` and compare the returned dict and written files.
//! Only per-run ids, paths, timestamps and durations are masked.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::rt::engine::McpLaunch;
use crate::rt::runtime::cycle::{CycleDeps, CycleSpec, SystemPromptRequest};

const STREAM_CASES: [&str; 4] = ["plain", "tool", "terminal_error", "files"];
const GREET_CASES: [&str; 2] = ["greet_visit", "greet_first"];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("chat_run")
}

struct Fixture {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    anima_dir: PathBuf,
    cli: PathBuf,
    project: PathBuf,
    case: String,
}

impl Fixture {
    fn new(case: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let data = root.join("data");
        let anima_dir = data.join("animas").join("hana");
        for dir in [
            &anima_dir.join("state"),
            &anima_dir.join("episodes"),
            &anima_dir.join("knowledge"),
            &anima_dir.join("procedures"),
            &anima_dir.join("skills"),
            &anima_dir.join("shortterm"),
            &anima_dir.join("activity_log"),
            &anima_dir.join("state").join("pending").join("processing"),
            &anima_dir.join("state").join("pending").join("failed"),
            &anima_dir.join("state").join("task_results"),
            &data.join("shared").join("inbox").join("hana"),
            &data.join("shared").join("users"),
            &data.join("shared").join("channels"),
            &data.join("company"),
            &data.join("common_skills"),
            &data.join("common_knowledge"),
            &data.join("tmp").join("attachments"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(
            anima_dir.join("IDENTITY.md"),
            "# Hana\nSynthetic test anima.",
        )
        .unwrap();
        fs::write(anima_dir.join("AGENTS.md"), "Test injection").unwrap();
        fs::write(anima_dir.join("permissions.md"), "").unwrap();
        fs::write(
            anima_dir.join("state").join("current_state.md"),
            "status: idle\n",
        )
        .unwrap();
        fs::write(anima_dir.join("state").join("pending.md"), "").unwrap();
        fs::write(
            data.join("company").join("vision.md"),
            "# Company Vision\nTest company.",
        )
        .unwrap();
        let config = json!({
            "version": 1,
            "locale": "ja",
            "system": {"mode": "server", "log_level": "DEBUG", "timezone": "Asia/Tokyo"},
            "credentials": {
                "anthropic": {"api_key": "test-key", "base_url": null},
                "openai": {"api_key": "", "base_url": null},
                "ollama": {"api_key": "", "base_url": "http://localhost:11434"}
            },
            "anima_defaults": {
                "model": "claude-sonnet-4-6",
                "max_tokens": 1024,
                "credential": "anthropic",
                "context_threshold": 0.50,
                "conversation_history_threshold": 0.30
            },
            "animas": {"hana": {}, "mika": {}, "sora": {}},
            "skills": {"external_roots": []},
            "external_messaging": {
                "slack": {"enabled": true, "auto_response": false},
                "discord": {"enabled": true, "auto_response": false},
                "chatwork": {"enabled": true}
            },
            "server": {
                "stream_checkpoint_enabled": true,
                "stream_retry_max": 2,
                "stream_retry_delay_s": 0.0
            }
        });
        fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        fs::write(
            anima_dir.join("status.json"),
            serde_json::to_string_pretty(&json!({
                "model": "claude-sonnet-4-6",
                "context_threshold": 0.50,
                "conversation_history_threshold": 0.30
            }))
            .unwrap(),
        )
        .unwrap();

        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let cli = root.join("fake-claude");
        let cli_body = match case {
            "plain" | "files" => script_text("Hello world"),
            "greet_visit" | "greet_first" => script_text("Welcome."),
            "tool" => r#"cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool-1","name":"Read","input":{}}},"session_id":"sess-tool"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"/x\"}"}},"session_id":"sess-tool"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-tool"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/x"}}]},"session_id":"sess-tool"}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"hello","is_error":false}]},"session_id":"sess-tool"}
{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}},"session_id":"sess-tool"}
{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"The file says hi."}},"session_id":"sess-tool"}
{"type":"stream_event","event":{"type":"content_block_stop","index":1},"session_id":"sess-tool"}
{"type":"result","subtype":"success","is_error":false,"result":"The file says hi.","session_id":"sess-tool","num_turns":2}
JSON"#
                .to_string(),
            "terminal_error" => r#"cat <<'JSON'
{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 529 overloaded","session_id":"sess-err","num_turns":0}
JSON"#
                .to_string(),
            other => panic!("unknown case {other}"),
        };
        let script = format!("#!/bin/sh\nIFS= read -r _line\n{cli_body}\n");
        fs::write(&cli, script).unwrap();
        let mut perms = fs::metadata(&cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&cli, perms).unwrap();
        Self {
            _tmp: tmp,
            data,
            anima_dir,
            cli,
            project,
            case: case.to_string(),
        }
    }

    fn spec(&self) -> CycleSpec {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00").unwrap();
        CycleSpec {
            anima_dir: self.anima_dir.clone(),
            data_dir: self.data.clone(),
            prompt: "chat input".to_string(),
            trigger: "message:alice".to_string(),
            thread_id: "default".to_string(),
            prior_messages: Vec::new(),
            images: Vec::new(),
            message_intent: String::new(),
            model_config_override: None,
            idle_timeout: std::time::Duration::from_secs(5),
            deadline: None,
            interrupt: None,
            clock: None,
            fixed_now: Some(now),
            extra_env: vec![
                (
                    "ANIMAWORKS_CLAUDE_CLI".to_string(),
                    self.cli.display().to_string(),
                ),
                (
                    "ANIMAWORKS_PROJECT_DIR".to_string(),
                    self.project.display().to_string(),
                ),
                (
                    "ANIMAWORKS_ANIMA_DIR".to_string(),
                    self.anima_dir.display().to_string(),
                ),
            ],
        }
    }

    fn ctx(&self) -> ChatContext {
        ChatContext::from_spec(self.spec())
    }

    fn deps() -> CycleDeps {
        CycleDeps {
            system_prompt: Arc::new(|req: &SystemPromptRequest| {
                Ok(format!(
                    "SYSTEM mode={} trigger={}",
                    req.execution_mode, req.trigger
                ))
            }),
            mcp_launch: Some(McpLaunch::default()),
        }
    }
}

fn script_text(text: &str) -> String {
    format!(
        r#"cat <<'JSON'
{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}},"session_id":"sess-chat"}}
{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{text}"}}}},"session_id":"sess-chat"}}
{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}},"session_id":"sess-chat"}}
{{"type":"result","subtype":"success","is_error":false,"result":"{text}","session_id":"sess-chat","num_turns":2}}
JSON"#
    )
}

fn snapshot_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn normalize_written(
    raw: &[u8],
    data_dir: &Path,
    request_id: &str,
    tool_session_id: &str,
) -> String {
    let mut text = String::from_utf8(raw.to_vec()).unwrap();
    let mut paths = vec![
        data_dir.to_string_lossy().to_string(),
        data_dir
            .canonicalize()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    ];
    paths.sort_by_key(|path| std::cmp::Reverse(path.len()));
    paths.dedup();
    for path in paths.iter().filter(|path| !path.is_empty()) {
        text = text.replace(path, "<DATA>");
    }
    if !tool_session_id.is_empty() {
        text = text.replace(tool_session_id, "<TOOL_SESSION_ID>");
    }
    if !request_id.is_empty() {
        text = text.replace(request_id, "<REQUEST_ID>");
    }
    for (pattern, placeholder) in [
        (
            r#"("request_id"\s*:\s*")[0-9a-f]{12,32}(")"#,
            "<REQUEST_ID>",
        ),
        (
            r#"("tool_session_id"\s*:\s*")[0-9a-f]{12,32}(")"#,
            "<TOOL_SESSION_ID>",
        ),
        (
            r#"("session_id"\s*:\s*")[0-9a-f]{12,32}(")"#,
            "<SESSION_ID>",
        ),
    ] {
        let re = Regex::new(pattern).unwrap();
        text = re
            .replace_all(&text, |caps: &regex::Captures| {
                format!("{}{}{}", &caps[1], placeholder, &caps[2])
            })
            .into_owned();
    }
    text
}

fn normalize_actual(value: &Value) -> String {
    let mut value = value.clone();
    if value.get("type").and_then(Value::as_str) == Some("cycle_done")
        && let Some(result) = value.get_mut("cycle_result").and_then(Value::as_object_mut)
    {
        result.insert("timestamp".into(), json!("<TIMESTAMP>"));
        result.insert("duration_ms".into(), json!(0));
        result.insert("request_id".into(), json!("<REQUEST_ID>"));
        result.insert("tool_session_id".into(), json!("<TOOL_SESSION_ID>"));
    }
    serde_json::to_string(&value).unwrap()
}

fn describe_written_diff(rel: &str, expected: &str, actual: &str) -> String {
    let expected_chars: Vec<char> = expected.chars().collect();
    let actual_chars: Vec<char> = actual.chars().collect();
    let index = expected_chars
        .iter()
        .zip(actual_chars.iter())
        .position(|(a, b)| a != b)
        .unwrap_or(expected_chars.len().min(actual_chars.len()));
    let start = index.saturating_sub(80);
    let exp_end = (index + 120).min(expected_chars.len());
    let act_end = (index + 120).min(actual_chars.len());
    format!(
        "{rel} differs first at char {index}\n  expected: {:?}\n  actual:   {:?}",
        expected_chars[start..exp_end].iter().collect::<String>(),
        actual_chars[start..act_end].iter().collect::<String>()
    )
}

fn expected_written_files(case: &str) -> BTreeMap<String, Vec<u8>> {
    snapshot_files(&fixture_dir().join(case))
}

fn expected_static_chunks(case: &str) -> Vec<String> {
    fs::read_to_string(fixture_dir().join(format!("{case}.jsonl")))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn is_ignored_engine_file(rel: &str, bytes: &[u8]) -> bool {
    // Rust only: when the thread last answered, for idle compaction.
    if rel.contains("/state/chat_idle/") {
        return true;
    }
    if rel.contains("/state/current_session_") {
        return true;
    }
    if !rel.contains("/activity_log/") {
        return false;
    }
    if rel.ends_with(".lock") {
        return true;
    }
    if rel.ends_with(".jsonl") {
        let text = String::from_utf8_lossy(bytes);
        return text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| {
                line.contains("\"type\":\"tool_result\"")
                    || line.contains("\"type\": \"tool_result\"")
            });
    }
    false
}

fn message(case: &str) -> ChatMessage {
    let files = if case == "files" {
        vec![json!({
            "name": "report.txt",
            "path": "attachments/report.txt",
            "bytes": 12
        })]
    } else {
        Vec::new()
    };
    ChatMessage {
        content: if case == "files" {
            "shown input".to_string()
        } else {
            "chat input".to_string()
        },
        display_message: Some(if case == "files" {
            "shown input".to_string()
        } else {
            "chat input".to_string()
        }),
        from_person: "alice".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files,
        intent: String::new(),
        thread_id: "default".to_string(),
        source: "human".to_string(),
        voice_mode: false,
        model: None,
        effort: None,
        sender: ChatSender::Human,
    }
}

fn compare_written(
    case: &str,
    fx: &Fixture,
    before: &BTreeMap<String, Vec<u8>>,
    request_id: &str,
    tool_session_id: &str,
    failures: &mut Vec<String>,
) {
    let expected_files_raw = expected_written_files(case);
    let after = snapshot_files(&fx.data);
    let actual_files: BTreeMap<String, String> = after
        .into_iter()
        .filter(|(rel, bytes)| before.get(rel) != Some(bytes))
        .filter(|(rel, _)| !rel.starts_with("run/events/"))
        .filter(|(rel, bytes)| {
            expected_files_raw.contains_key(rel) || !is_ignored_engine_file(rel, bytes)
        })
        .map(|(rel, bytes)| {
            (
                rel,
                normalize_written(&bytes, &fx.data, request_id, tool_session_id),
            )
        })
        .collect();
    let expected_files: BTreeMap<String, String> = expected_files_raw
        .into_iter()
        .map(|(rel, bytes)| (rel, String::from_utf8(bytes).unwrap()))
        .collect();
    if actual_files != expected_files {
        let mut diffs = Vec::new();
        let keys: std::collections::BTreeSet<&String> =
            expected_files.keys().chain(actual_files.keys()).collect();
        for key in keys {
            match (expected_files.get(key), actual_files.get(key)) {
                (Some(expected_text), Some(actual_text)) => {
                    if expected_text != actual_text {
                        diffs.push(describe_written_diff(key, expected_text, actual_text));
                    }
                }
                (Some(expected_text), None) => {
                    diffs.push(format!("{key} missing; expected {expected_text:?}"));
                }
                (None, Some(actual_text)) => {
                    diffs.push(format!("{key} unexpected; actual {actual_text:?}"));
                }
                (None, None) => {}
            }
        }
        failures.push(format!(
            "{case}: written files mismatch\n{}",
            diffs.join("\n")
        ));
    }
}

#[test]
fn chat_run_chunks_and_files_match_v1_golden() {
    let _env_guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(chat_run_chunks_and_files_match_v1_golden_inner());
}

async fn chat_run_chunks_and_files_match_v1_golden_inner() {
    let mut failures = Vec::new();
    for case in STREAM_CASES {
        let fx = Fixture::new(case);
        let ctx = fx.ctx();
        let chat = Arc::new(AnimaChat::new());
        let before = snapshot_files(&fx.data);
        let (tx, mut rx) = mpsc::channel::<Value>(64);
        let task = tokio::spawn({
            let chat = chat.clone();
            let ctx = ctx.clone();
            let msg = message(case);
            async move {
                process_message_stream_with(&chat, &ctx, msg, tx, Fixture::deps(), false).await
            }
        });
        let mut actual = Vec::new();
        while let Some(chunk) = rx.recv().await {
            actual.push(normalize_actual(&chunk));
        }
        let result = task.await.unwrap();
        if let Err(err) = result {
            failures.push(format!("{case}: stream failed: {err:#}"));
            continue;
        }
        let expected = expected_static_chunks(case);
        if actual != expected {
            failures.push(format!(
                "{case}: chunk mismatch\n  expected:\n{}\n  actual:\n{}",
                expected.join("\n"),
                actual.join("\n")
            ));
        }
        let request_id = actual
            .iter()
            .find_map(|line| {
                let value: Value = serde_json::from_str(line).ok()?;
                if value.get("type").and_then(Value::as_str) == Some("cycle_done") {
                    Some(
                        value["cycle_result"]["request_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_string(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default();
        // The normalized chunk has the placeholder; get the real ids from DATA logs below.
        let _ = request_id;
        compare_written(case, &fx, &before, "", "", &mut failures);
    }
    for case in GREET_CASES {
        let fx = Fixture::new(case);
        let ctx = fx.ctx();
        let chat = Arc::new(AnimaChat::new());
        let before = snapshot_files(&fx.data);
        let mode = if case == "greet_first" {
            "first_meeting"
        } else {
            "visit"
        };
        let result = process_greet_with(&chat, &ctx, mode, "alice", "", Fixture::deps()).await;
        let actual = match result {
            Ok(value) => value,
            Err(err) => {
                failures.push(format!("{case}: greet failed: {err:#}"));
                continue;
            }
        };
        let expected: Value = serde_json::from_str(
            &fs::read_to_string(fixture_dir().join(format!("{case}.json"))).unwrap(),
        )
        .unwrap();
        if actual != expected {
            failures.push(format!(
                "{case}: greet result mismatch\n  expected: {expected}\n  actual:   {actual}"
            ));
        }
        compare_written(case, &fx, &before, "", "", &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
