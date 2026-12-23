//! v1 streaming-cycle golden tests against `tests/fixtures/rt/cycle_stream/`.
//!
//! Each case drives `run_cycle_streaming_with` through a fake Claude CLI that emits the same
//! SDK stream messages the v1 fake executor's chunks represent, then compares every emitted
//! chunk's JSON text and every file the run wrote with the recorded v1 fixture. Only per-run
//! values are masked.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;
use crate::rt::config::ModelConfig;
use crate::rt::engine::McpLaunch;
use crate::rt::runtime::cycle::{CycleDeps, CycleSpec, SystemPromptRequest};

const CASES: [&str; 5] = ["text", "thinking", "tool", "terminal_error", "fallback"];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("cycle_stream")
}

struct Fixture {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    anima_dir: PathBuf,
    cli: PathBuf,
    counter: PathBuf,
    project: PathBuf,
    fallback: bool,
}

impl Fixture {
    fn new(case: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let data = root.join("data");
        let anima_dir = data.join("animas").join("hana");
        for dir in [
            &anima_dir,
            &anima_dir.join("state"),
            &anima_dir.join("shortterm"),
            &anima_dir.join("prompt_logs"),
            &anima_dir.join("activity_log"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(anima_dir.join("IDENTITY.md"), "# hana\n").unwrap();
        fs::write(anima_dir.join("status.json"), r#"{"enabled": true}"#).unwrap();
        let config = json!({
            "locale": "ja",
            "credentials": {
                "anthropic": {"type": "api_key", "api_key": "test-key"}
            },
            "animas": {"hana": {}},
            "anima_defaults": {
                "model": "claude-sonnet-4-6",
                "credential": "anthropic",
                "context_threshold": 0.50,
                "max_tokens": 1024
            },
            "server": {
                "stream_checkpoint_enabled": true,
                "stream_retry_max": 2,
                "stream_retry_delay_s": 0.0
            },
            "external_messaging": {
                "slack": {"enabled": true},
                "chatwork": {"enabled": true},
                "discord": {"enabled": true}
            },
            "human_notification": {"enabled": false, "channels": [], "web_ui": false}
        });
        fs::write(
            data.join("config.json"),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let project = root.join("project");
        fs::create_dir_all(&project).unwrap();
        let cli = root.join("fake-claude");
        let counter = root.join("counter");
        let body = match case {
            "text" => {
                r#"cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-text"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}},"session_id":"sess-text"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}},"session_id":"sess-text"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-text"}
{"type":"result","subtype":"success","is_error":false,"result":"Hello world","session_id":"sess-text","num_turns":2}
JSON"#
            }
            "thinking" => {
                r#"cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think."}},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Answer."}},"session_id":"sess-thinking"}
{"type":"stream_event","event":{"type":"content_block_stop","index":1},"session_id":"sess-thinking"}
{"type":"result","subtype":"success","is_error":false,"result":"Answer.","session_id":"sess-thinking","num_turns":1}
JSON"#
            }
            "tool" => {
                r#"cat <<'JSON'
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
            }
            "terminal_error" => {
                r#"cat <<'JSON'
{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 529 overloaded","session_id":"sess-err","num_turns":0}
JSON"#
            }
            "terminal_cause" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
printf '\377\n'
printf 'API Error: 400 invalid_request_error\n' >&2"#
            }
            "fallback_cause" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
if [ "$n" -eq 1 ]; then
  printf '\377\n'
  printf 'API Error: 429 rate_limit_error\n' >&2
else
  cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-fallback-cause"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Fallback done."}},"session_id":"sess-fallback-cause"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-fallback-cause"}
{"type":"result","subtype":"success","is_error":false,"result":"Fallback done.","session_id":"sess-fallback-cause","num_turns":1}
JSON
fi"#
            }
            "fallback" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
if [ "$n" -eq 1 ]; then
cat <<'JSON'
{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 529 overloaded","session_id":"sess-err","num_turns":0}
JSON
else
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-fallback"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Recovered."}},"session_id":"sess-fallback"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-fallback"}
{"type":"result","subtype":"success","is_error":false,"result":"Recovered.","session_id":"sess-fallback","num_turns":1}
JSON
fi"#
            }
            "retry" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
cat > "$ANIMAWORKS_PROJECT_DIR/stdin-$n.json"
if [ "$n" -eq 1 ]; then
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool-1","name":"Read","input":{}}},"session_id":"sess-retry"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"/x\"}"}},"session_id":"sess-retry"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-retry"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/x"}}]},"session_id":"sess-retry"}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"hello","is_error":false}]},"session_id":"sess-retry"}
JSON
printf '\377\n'
else
if [ -f "$ANIMAWORKS_ANIMA_DIR/shortterm/chat/stream_checkpoint.json" ]; then
  cp "$ANIMAWORKS_ANIMA_DIR/shortterm/chat/stream_checkpoint.json" "$ANIMAWORKS_PROJECT_DIR/checkpoint-at-retry.json"
fi
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-retry-2"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}},"session_id":"sess-retry-2"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-retry-2"}
{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"sess-retry-2","num_turns":1}
JSON
fi"#
            }
            "exhausted" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
cat > "$ANIMAWORKS_PROJECT_DIR/stdin-$n.json"
printf '\377\n'"#
            }
            "empty_response" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
cat > "$ANIMAWORKS_PROJECT_DIR/stdin-$n.json"
cat <<'JSON'
{"type":"result","subtype":"success","is_error":false,"result":"","session_id":"sess-empty","num_turns":0}
JSON"#
            }
            "dropped" => {
                r#"n=0
if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
cat > "$ANIMAWORKS_PROJECT_DIR/stdin-$n.json"
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-dropped"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Background."}},"session_id":"sess-dropped"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-dropped"}
{"type":"result","subtype":"success","is_error":false,"result":"Background.","session_id":"sess-dropped","num_turns":1}
JSON"#
            }
            other => panic!("unknown case {other}"),
        };
        let consumes_stdin = !matches!(case, "retry" | "exhausted" | "empty_response" | "dropped");
        let script = if consumes_stdin {
            format!("#!/bin/sh\ncat > /dev/null\n{body}\n")
        } else {
            format!("#!/bin/sh\n{body}\n")
        };
        fs::write(&cli, script).unwrap();
        let mut perms = fs::metadata(&cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&cli, perms).unwrap();
        Self {
            _tmp: tmp,
            data,
            anima_dir,
            cli,
            counter,
            project,
            fallback: matches!(case, "fallback" | "fallback_cause"),
        }
    }

    fn model_override(&self) -> ModelConfig {
        ModelConfig {
            model: if self.fallback {
                "claude-opus-4-6".to_string()
            } else {
                "claude-sonnet-4-6".to_string()
            },
            credential: Some("anthropic".to_string()),
            api_key: Some("test-key".to_string()),
            context_threshold: 0.50,
            resolved_mode: Some("S".to_string()),
            fallback_models: if self.fallback {
                vec!["s:claude-sonnet-4-6".to_string()]
            } else {
                Vec::new()
            },
            ..Default::default()
        }
    }

    fn spec(&self) -> CycleSpec {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00").unwrap();
        CycleSpec {
            anima_dir: self.anima_dir.clone(),
            data_dir: self.data.clone(),
            prompt: "stream test prompt".to_string(),
            trigger: "chat".to_string(),
            thread_id: "default".to_string(),
            prior_messages: Vec::new(),
            images: Vec::new(),
            message_intent: String::new(),
            model_config_override: Some(self.model_override()),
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
                    "ANIMAWORKS_FAKE_COUNTER".to_string(),
                    self.counter.display().to_string(),
                ),
                (
                    "ANIMAWORKS_ANIMA_DIR".to_string(),
                    self.anima_dir.display().to_string(),
                ),
            ],
        }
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
    text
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

/// Engine-adapter side effects written by Rust's real Claude parser but not by v1's
/// fake executor, whose scripted chunks bypass the SDK stream adapters: chat session state
/// (`state/current_session_*.json`) and tool_result evidence activity entries. Runtime-owned
/// files (prompt log, checkpoint, fallback activity/rate guard, shortterm) are compared raw.
fn is_engine_only_activity_file(rel: &str, bytes: &[u8]) -> bool {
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

#[test]
fn cycle_stream_chunks_match_v1_golden() {
    // Other golden tests change the process env under this lock; hold it so nothing read
    // from the env (engine launch env, fallbacks) changes during the replay.
    let _env_guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(cycle_stream_chunks_match_v1_golden_inner());
}

async fn cycle_stream_chunks_match_v1_golden_inner() {
    let mut failures = Vec::new();
    for case in CASES {
        let fx = Fixture::new(case);
        let expected: Vec<String> = fs::read_to_string(fixture_dir().join(format!("{case}.jsonl")))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let before = snapshot_files(&fx.data);
        let (tx, mut rx) = mpsc::channel::<Value>(16);
        let spec = fx.spec();
        let task =
            tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
        let mut actual = Vec::new();
        while let Some(chunk) = rx.recv().await {
            actual.push(normalize_actual(&chunk));
        }
        let result = task.await.unwrap();
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                failures.push(format!("{case}: run failed: {err:#}"));
                continue;
            }
        };
        if actual != expected {
            failures.push(format!(
                "{case}: chunk mismatch\n  expected:\n{}\n  actual:\n{}",
                expected.join("\n"),
                actual.join("\n")
            ));
        }
        let expected_files_raw = expected_written_files(case);
        let after = snapshot_files(&fx.data);
        let actual_files: BTreeMap<String, String> = after
            .into_iter()
            .filter(|(rel, bytes)| before.get(rel) != Some(bytes))
            // Live events for engine-only tool results: v1's fake executor logs no
            // `tool_result` activity, so it emits no live event; the Rust engine does. The
            // transport is checked by the live-event tests, not here.
            .filter(|(rel, _)| !rel.starts_with("run/events/"))
            .filter(|(rel, bytes)| {
                expected_files_raw.contains_key(rel) || !is_engine_only_activity_file(rel, bytes)
            })
            .map(|(rel, bytes)| {
                (
                    rel,
                    normalize_written(
                        &bytes,
                        &fx.data,
                        &result.request_id,
                        &result.tool_session_id,
                    ),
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
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test]
async fn stream_disconnect_unknown_cause_retries_from_checkpoint_and_records_completed_tool() {
    let fx = Fixture::new("retry");
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let spec = fx.spec();
    let task =
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = task.await.unwrap().expect("retry cycle succeeds");
    assert_eq!(result.action, "responded");
    assert_eq!(result.stop_kind, "normal");
    assert_eq!(result.summary, "Done.");
    assert_eq!(result.total_turns, 1);
    assert_eq!(result.tool_call_records.len(), 1);
    assert_eq!(result.tool_call_records[0]["result_summary"], "hello");
    assert!(!result.fallback_safe);
    assert_eq!(fx.counter_text(), "2");
    let retry_starts: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "retry_start")
        .collect();
    assert_eq!(
        retry_starts,
        vec![&json!({"type": "retry_start", "retry": 1, "max_retries": 2})]
    );
    let captured: Value =
        serde_json::from_str(&fs::read_to_string(fx.project.join("stdin-2.json")).unwrap())
            .unwrap();
    let retry_prompt = captured["message"]["content"].as_str().unwrap();
    assert!(retry_prompt.contains("stream test prompt"));
    assert!(retry_prompt.contains("1. ✅ Read: hello"));
    assert!(!retry_prompt.contains("caution"));
    let checkpoint: Value = serde_json::from_str(
        &fs::read_to_string(fx.project.join("checkpoint-at-retry.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(checkpoint["original_prompt"], "stream test prompt");
    assert_eq!(checkpoint["completed_tools"][0]["tool_name"], "Read");
    assert_eq!(checkpoint["completed_tools"][0]["summary"], "hello");
    assert!(
        !fx.anima_dir
            .join("shortterm/chat/stream_checkpoint.json")
            .exists(),
        "successful retry clears the checkpoint"
    );
}

#[tokio::test]
async fn stream_disconnect_terminal_cause_is_terminal_error_with_reason() {
    let fx = Fixture::new("terminal_cause");
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let spec = fx.spec();
    let task =
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = task.await.unwrap().expect("terminal cause returns result");
    assert_eq!(fx.counter_text(), "1", "terminal cause must not retry");
    assert!(
        chunks.iter().all(|chunk| chunk["type"] != "retry_start"),
        "terminal cause must not emit retry_start: {chunks:?}"
    );
    let error_chunks: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "error")
        .collect();
    assert_eq!(error_chunks.len(), 1);
    assert_eq!(error_chunks[0].as_object().unwrap().len(), 2);
    let message = error_chunks[0]["message"].as_str().unwrap();
    assert!(message.contains("invalid_request_error"));
    assert_eq!(result.action, "error");
    assert_eq!(result.stop_kind, "stream_error");
    assert_eq!(result.reason, "invalid_request");
    assert_eq!(result.summary, message);
}

#[tokio::test]
async fn stream_disconnect_fallback_routable_cause_swaps_without_stream_retry() {
    let fx = Fixture::new("fallback_cause");
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let spec = fx.spec();
    let task =
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = task.await.unwrap().expect("fallback cause returns result");
    assert_eq!(fx.counter_text(), "2");
    assert_eq!(result.action, "responded");
    assert_eq!(result.stop_kind, "normal");
    assert_eq!(result.summary, "Fallback done.");
    let retry_starts: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "retry_start")
        .collect();
    assert_eq!(
        retry_starts,
        vec![&json!({
            "type": "retry_start",
            "retry": 0,
            "max_retries": 2,
            "fallback_model": "claude-sonnet-4-6"
        })]
    );
    assert!(chunks.iter().all(|chunk| chunk["type"] != "error"));
}

#[tokio::test]
async fn stream_disconnect_exhaustion_emits_message_only_error() {
    let fx = Fixture::new("exhausted");
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let spec = fx.spec();
    let task =
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = task.await.unwrap().expect("exhausted cycle returns result");
    assert_eq!(fx.counter_text(), "3");
    let retry_chunks: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "retry_start")
        .collect();
    assert_eq!(retry_chunks.len(), 2);
    assert_eq!(retry_chunks[0]["retry"], 1);
    assert_eq!(retry_chunks[1]["retry"], 2);
    let error_chunks: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "error")
        .collect();
    assert_eq!(error_chunks.len(), 1);
    assert_eq!(error_chunks[0].as_object().unwrap().len(), 2);
    let message = error_chunks[0]["message"].as_str().unwrap();
    assert!(message.contains("2"));
    assert_eq!(result.action, "error");
    assert_eq!(result.stop_kind, "stream_error");
    assert_eq!(result.reason, "");
    assert_eq!(result.summary, message);
    assert_eq!(result.error_category.as_deref(), Some("unknown"));
    assert!(result.fallback_safe);
}

#[tokio::test]
async fn empty_claude_response_is_incomplete_error() {
    let fx = Fixture::new("empty_response");
    let (tx, mut rx) = mpsc::channel::<Value>(64);
    let spec = fx.spec();
    let task =
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = task.await.unwrap().expect("empty response returns result");
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0]["type"], "cycle_done");
    assert_eq!(result.action, "error");
    assert_eq!(result.stop_kind, "empty_response");
    assert_eq!(result.reason, "empty_response");
    assert_eq!(result.error_category.as_deref(), Some("empty_response"));
    assert_eq!(result.summary, "(no response)");
    assert!(result.fallback_safe);
}

#[tokio::test]
async fn dropped_receiver_does_not_stop_cycle_and_writes_logs() {
    let fx = Fixture::new("dropped");
    let (tx, rx) = mpsc::channel::<Value>(1);
    drop(rx);
    let spec = fx.spec();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::spawn(async move { run_cycle_streaming_with(spec, Fixture::deps(), tx).await }),
    )
    .await
    .expect("dropped receiver cycle should finish")
    .unwrap()
    .expect("cycle result");
    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "Background.");
    let log_dir = fx.anima_dir.join("prompt_logs");
    let logs: Vec<String> = fs::read_dir(&log_dir)
        .unwrap()
        .filter_map(|entry| fs::read_to_string(entry.ok()?.path()).ok())
        .collect();
    assert!(
        logs.iter().any(|text| text.contains("request_end")),
        "prompt log request_end written after dropped receiver; logs={logs:?}"
    );
}

#[tokio::test]
async fn mode_s_bootstrap_injects_pending_shortterm_into_engine_prompt() {
    let fx = Fixture::new("text");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" > "$ANIMAWORKS_PROJECT_DIR/args.txt"
cat > "$ANIMAWORKS_PROJECT_DIR/stdin.json"
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-boot"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Bootstrapped."}},"session_id":"sess-boot"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-boot"}
{"type":"result","subtype":"success","is_error":false,"result":"Bootstrapped.","session_id":"sess-boot","num_turns":1}
JSON
"#;
    fs::write(&fx.cli, script).unwrap();
    let state = json!({
        "session_id": "sdk-old",
        "timestamp": "2026-12-20T09:45:00+09:00",
        "trigger": "chat",
        "original_prompt": "bootstrap earlier question",
        "accumulated_response": "bootstrap earlier answer",
        "tool_uses": [],
        "context_usage_ratio": 0.25,
        "turn_count": 1,
        "notes": ""
    });
    let shortterm = fx.anima_dir.join("shortterm/chat/session_state.json");
    fs::create_dir_all(shortterm.parent().unwrap()).unwrap();
    fs::write(&shortterm, state.to_string()).unwrap();
    let mut spec = fx.spec();
    spec.trigger = "bootstrap".to_string();
    let deps = CycleDeps {
        system_prompt: Arc::new(|req: &SystemPromptRequest| {
            Ok(format!(
                "SYSTEM mode={} trigger={}\nSHORTTERM_BEGIN\n{}\nSHORTTERM_END",
                req.execution_mode, req.trigger, req.shortterm_text
            ))
        }),
        mcp_launch: Some(McpLaunch::default()),
    };
    let result = crate::rt::runtime::cycle::run_cycle_with(spec, deps)
        .await
        .unwrap();
    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "Bootstrapped.");
    let args = fs::read_to_string(fx.project.join("args.txt")).unwrap();
    assert!(args.contains("--system-prompt"), "{args}");
    assert!(args.contains("mode=s trigger=bootstrap"), "{args}");
    assert!(args.contains("bootstrap earlier question"), "{args}");
    assert!(args.contains("bootstrap earlier answer"), "{args}");
    let stdin = fs::read_to_string(fx.project.join("stdin.json")).unwrap();
    let stdin: Value = serde_json::from_str(stdin.trim()).unwrap();
    assert_eq!(stdin["message"]["content"], "stream test prompt");
}

fn mask_engine_timestamps(text: &str) -> String {
    let mut masked = text.to_string();
    for key in ["timestamp", "created_at", "updated_at"] {
        let needle = format!("\"{key}\": \"");
        let mut search = 0;
        while let Some(relative) = masked[search..].find(&needle) {
            let start = search + relative + needle.len();
            let Some(end) = masked[start..].find('"') else {
                break;
            };
            masked.replace_range(start..start + end, "<TIMESTAMP>");
            search = start + "<TIMESTAMP>".len();
        }
    }
    let mut out = String::new();
    for segment in masked.split_inclusive('\n') {
        if let Some(detail) = segment.find("時刻: ") {
            let value_start = detail + "時刻: ".len();
            let value_end = segment.find('\n').unwrap_or(segment.len());
            let mut line = segment.to_string();
            line.replace_range(value_start..value_end, "<TIMESTAMP>");
            out.push_str(&line);
        } else {
            out.push_str(segment);
        }
    }
    out
}

#[test]
fn claude_sdk_parser_and_measurement_golden_matches_v1() {
    use crate::rt::engine::claude_session;
    use crate::rt::engine::claude_stream::StreamState;
    use crate::rt::engine::litellm::context::ContextTracker;

    let golden = fixture_dir().join("claude_context");
    let expected_chunks: Vec<Value> =
        fs::read_to_string(fixture_dir().join("claude_context.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let raw_input = fs::read_to_string(fixture_dir().join("claude_context.sdk.jsonl")).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let anima_dir = tmp.path().join("animas").join("hana");
    fs::create_dir_all(anima_dir.join("state")).unwrap();
    let mut tracker = ContextTracker::new("claude-sonnet-4-6", 0.50, 0.75, 0, 200_000);
    tracker.anima_dir = Some(anima_dir.clone());
    tracker.session_type = "chat".to_string();
    tracker.thread_id = "default".to_string();

    let mut state = StreamState::new().with_tracker(Some(tracker));
    for line in raw_input.lines() {
        if state.feed_line(line) {
            break;
        }
    }
    assert!(state.result_seen());
    let session_id = state.session_id.clone().expect("result session id");
    let events = state.finish();
    if !session_id.is_empty() {
        claude_session::save_session_id(&anima_dir, "chat", "default", &session_id).unwrap();
    }

    let actual_chunks: Vec<Value> = events.iter().filter_map(event_chunk).collect();
    assert_eq!(actual_chunks, expected_chunks);

    let raw_measurement =
        fs::read_to_string(anima_dir.join("state").join("current_session_chat.json")).unwrap();
    let expected_measurement = fs::read_to_string(
        golden
            .join("animas")
            .join("hana")
            .join("state")
            .join("current_session_chat.json"),
    )
    .unwrap();
    assert_eq!(
        mask_engine_timestamps(&raw_measurement),
        expected_measurement
    );
    let parsed: Value = serde_json::from_str(&raw_measurement).unwrap();
    assert_eq!(parsed["session_id"], "sess-golden");
    assert_eq!(parsed["baseline_tokens"], 8000);
    assert_eq!(parsed["last_tokens"], 11500);
    assert_eq!(parsed["last_ratio"], 0.0575);
    assert_eq!(parsed["model"], "claude-sonnet-4-6");
    assert_eq!(parsed["swept_at"], "");
}

impl Fixture {
    fn counter_text(&self) -> String {
        fs::read_to_string(&self.counter)
            .unwrap()
            .trim()
            .to_string()
    }
}
