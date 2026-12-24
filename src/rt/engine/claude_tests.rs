//! Engine tests: fake `claude` executable E2E, golden SDK argv/env parity,
//! session/resume, idle timeout and failure classification.

use super::*;
use crate::rt::engine::{Event, McpLaunch, Mode, RunRequest, claude_options, claude_session};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[derive(Clone)]
struct Capture {
    args: PathBuf,
    env: PathBuf,
    stdin: PathBuf,
    counter: PathBuf,
}

impl Capture {
    fn new(dir: &Path) -> Self {
        let capture = dir.join("capture");
        fs::create_dir_all(&capture).expect("capture dir");
        Self {
            args: capture.join("args.txt"),
            env: capture.join("env.txt"),
            stdin: capture.join("stdin.txt"),
            counter: capture.join("counter.txt"),
        }
    }

    fn arg_sets(&self) -> Vec<Vec<String>> {
        let text = fs::read_to_string(&self.args).unwrap_or_default();
        let mut sets = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for line in text.lines() {
            if line == "BEGIN" {
                current = Some(Vec::new());
            } else if line == "END" {
                if let Some(set) = current.take() {
                    sets.push(set);
                }
            } else if let Some(set) = current.as_mut() {
                set.push(line.to_string());
            }
        }
        sets
    }

    fn env_map(&self) -> BTreeMap<String, String> {
        let text = fs::read_to_string(&self.env).unwrap_or_default();
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn stdin(&self) -> String {
        fs::read_to_string(&self.stdin).unwrap_or_default()
    }
}

struct EngineFixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    anima: PathBuf,
    project: PathBuf,
    workspace: PathBuf,
    req: RunRequest,
    capture: Capture,
}

impl EngineFixture {
    fn new(body: &str) -> Self {
        let tmp = tempdir().expect("temp dir");
        let root = tmp.path().canonicalize().expect("canonical temp");
        let data = root.join("data");
        let anima = data.join("animas").join("alice");
        let project = root.join("project");
        let workspace = root.join("workspace");
        for dir in [&anima, &anima.join("state"), &project, &workspace] {
            fs::create_dir_all(dir).expect("fixture dir");
        }
        fs::write(anima.join("status.json"), "{}\n").expect("status");
        let capture = Capture::new(&root);
        let cli = root.join("fake-claude");
        let script = format!(
            r#"#!/bin/sh
if [ -n "${{ANIMAWORKS_FAKE_ARGS:-}}" ]; then
  printf 'BEGIN\n' >> "$ANIMAWORKS_FAKE_ARGS"
  printf '%s\n' "$@" >> "$ANIMAWORKS_FAKE_ARGS"
  printf 'END\n' >> "$ANIMAWORKS_FAKE_ARGS"
fi
if [ -n "${{ANIMAWORKS_FAKE_ENV:-}}" ]; then
  env > "$ANIMAWORKS_FAKE_ENV"
fi
if [ -n "${{ANIMAWORKS_FAKE_STDIN:-}}" ]; then
  cat > "$ANIMAWORKS_FAKE_STDIN"
else
  cat > /dev/null
fi
if [ -n "${{ANIMAWORKS_FAKE_COUNTER:-}}" ]; then
  n=0
  if [ -f "$ANIMAWORKS_FAKE_COUNTER" ]; then n=$(cat "$ANIMAWORKS_FAKE_COUNTER"); fi
  n=$((n + 1))
  echo "$n" > "$ANIMAWORKS_FAKE_COUNTER"
fi
{body}
"#
        );
        fs::write(&cli, &script).expect("write fake cli");
        let mut perms = fs::metadata(&cli).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&cli, perms).expect("chmod fake cli");
        let req = RunRequest {
            effort_override: false,
            anima: "alice".to_string(),
            anima_dir: anima.clone(),
            data_dir: data.clone(),
            mode: Mode::S,
            model: "claude-opus-4-6".to_string(),
            credential: None,
            thinking_effort: None,
            system_prompt: "You are Alice.".to_string(),
            user_prompt: "hello".to_string(),
            cwd: workspace.clone(),
            trigger: "chat".to_string(),
            session_type: "chat".to_string(),
            thread_id: "default".to_string(),
            resume: false,
            streaming: false,
            worker_slot: None,
            // Give the fake CLI room to start under load; timeout tests override this.
            idle_timeout: Duration::from_secs(30),
            prior_messages: Vec::new(),
            images: Vec::new(),
            deadline: None,
            interrupt: None,
            mcp: McpLaunch {
                command: PathBuf::from("/Users/user/dev/animaworks/.venv/bin/python"),
                args: vec!["-m".to_string(), "core.mcp.server".to_string()],
                env: Vec::new(),
            },
            env: vec![
                (
                    "ANIMAWORKS_CLAUDE_CLI".to_string(),
                    cli.display().to_string(),
                ),
                (
                    "ANIMAWORKS_PROJECT_DIR".to_string(),
                    project.display().to_string(),
                ),
                (
                    "ANIMAWORKS_FAKE_ARGS".to_string(),
                    capture.args.display().to_string(),
                ),
                (
                    "ANIMAWORKS_FAKE_ENV".to_string(),
                    capture.env.display().to_string(),
                ),
                (
                    "ANIMAWORKS_FAKE_STDIN".to_string(),
                    capture.stdin.display().to_string(),
                ),
                (
                    "ANIMAWORKS_FAKE_COUNTER".to_string(),
                    capture.counter.display().to_string(),
                ),
            ],
        };
        Self {
            _tmp: tmp,
            root,
            data,
            anima,
            project,
            workspace,
            req,
            capture,
        }
    }
}

fn activity_lines_without_ts(anima_dir: &Path) -> Vec<Value> {
    let dir = anima_dir.join("activity_log");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("activity_log dir")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 1, "expected one activity log file");
    fs::read_to_string(&files[0])
        .expect("activity log")
        .lines()
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).expect("activity json");
            value.as_object_mut().expect("activity object").remove("ts");
            value
        })
        .collect()
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|idx| args.get(idx + 1))
        .map(String::as_str)
}

fn result_lines(session_id: &str, text: &str) -> String {
    let assistant = json!({
        "type": "assistant",
        "message": {"content": [{"type": "text", "text": text}]},
        "session_id": session_id
    });
    let result = json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": text,
        "session_id": session_id,
        "usage": {"input_tokens": 7, "output_tokens": 3}
    });
    format!("{assistant}\n{result}")
}

#[tokio::test]
async fn stream_json_maps_events_usage_tools_session_and_stdin() {
    let body = r#"cat <<'JSON'
{"type":"system","subtype":"init","session_id":"sess-test"}
{"type":"stream_event","event":{"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":0}}},"session_id":"sess-test"}
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"Read","input":{}}},"session_id":"sess-test"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"/x\"}"}},"session_id":"sess-test"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-test"}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/x"}},{"type":"text","text":"hello"}]},"session_id":"sess-test"}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"contents","is_error":false}]},"session_id":"sess-test"}
{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-test","usage":{"input_tokens":12,"output_tokens":5}}
JSON"#;
    let fixture = EngineFixture::new(body);
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "hello");
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(
        activity_lines_without_ts(&fixture.anima),
        vec![json!({
            "type": "tool_result",
            "content": "contents",
            "tool": "Read",
            "meta": {"tool_use_id": "t1", "is_error": false}
        })]
    );
    assert_eq!(outcome.session_id.as_deref(), Some("sess-test"));
    assert_eq!((outcome.input_tokens, outcome.output_tokens), (12, 5));
    assert!(outcome.failure.is_none());
    assert_eq!(
        sink,
        vec![
            Event::Session("sess-test".to_string()),
            Event::Usage {
                input_tokens: 10,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            Event::ToolUse {
                id: "t1".to_string(),
                name: "Read".to_string(),
                input: json!({"file_path": "/x"}),
            },
            Event::ToolDetail {
                id: "t1".to_string(),
                name: "Read".to_string(),
                detail: "/x".to_string(),
            },
            Event::Text("hello".to_string()),
            Event::ToolResult {
                id: "t1".to_string(),
                name: "Read".to_string(),
                output: "contents".to_string(),
                is_error: false,
            },
            Event::Usage {
                input_tokens: 12,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
        ]
    );
    assert!(
        sink.iter()
            .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
            .all(|chunk| chunk["type"] != "usage")
    );
    let args = fixture.capture.arg_sets();
    assert_eq!(args.len(), 1);
    let stdin = fixture.capture.stdin();
    assert!(stdin.ends_with('\n'));
    let message: Value = serde_json::from_str(stdin.trim()).expect("stdin json");
    assert_eq!(message["type"], "user");
    assert_eq!(message["message"]["role"], "user");
    assert_eq!(message["message"]["content"], "hello");
    assert_eq!(message["parent_tool_use_id"], Value::Null);
    assert_eq!(message["session_id"], "");
    // Chat session is persisted from the result session id.
    let saved = claude_session::load_session_id(&fixture.anima, "chat", "default");
    assert_eq!(saved.as_deref(), Some("sess-test"));
}

#[tokio::test]
async fn stdin_uses_image_content_blocks_when_images_are_present() {
    let fixture = EngineFixture::new(&format!(
        "cat <<'JSON'\n{}\nJSON",
        result_lines("sess-images", "ok")
    ));
    let mut req = fixture.req.clone();
    req.images = vec![json!({"data": "aGVsbG8=", "media_type": "image/png"})];
    let mut sink = Vec::<Event>::new();
    run(&req, &mut sink).await.expect("run");
    let stdin = fixture.capture.stdin();
    let message: Value = serde_json::from_str(stdin.trim()).expect("stdin json");
    assert_eq!(
        message["message"]["content"],
        json!([
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "aGVsbG8="
                }
            },
            {"type": "text", "text": "hello"}
        ])
    );
    assert_eq!(message["parent_tool_use_id"], Value::Null);
}

#[tokio::test]
async fn streaming_message_start_tracks_context_cache_persists_measurement_and_emits_chunks() {
    let body = r#"cat <<'JSON'
{"type":"system","subtype":"init","session_id":"sess-stream"}
{"type":"stream_event","event":{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":0,"cache_read_input_tokens":2000,"cache_creation_input_tokens":300}}},"session_id":"sess-stream"}
{"type":"stream_event","event":{"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":0,"cache_read_input_tokens":3000,"cache_creation_input_tokens":500}}},"session_id":"sess-stream"}
{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]},"session_id":"sess-stream"}
{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-stream","usage":{"input_tokens":120,"output_tokens":5,"cache_read_input_tokens":3000,"cache_creation_input_tokens":500}}
JSON"#;
    let fixture = EngineFixture::new(body);
    let mut req = fixture.req.clone();
    req.streaming = true;
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "ok");
    assert_eq!((outcome.input_tokens, outcome.output_tokens), (120, 5));

    let usage: Vec<_> = sink
        .iter()
        .filter_map(|event| match event {
            Event::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
            } => Some((
                *input_tokens,
                *output_tokens,
                *cache_read_tokens,
                *cache_write_tokens,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        vec![(100, 0, 2000, 300), (50, 0, 5000, 800), (120, 5, 3000, 500),]
    );
    let chunks: Vec<Value> = sink
        .iter()
        .filter_map(crate::rt::runtime::cycle_stream::event_chunk)
        .collect();
    assert_eq!(
        chunks,
        vec![
            json!({
                "type": "context_update",
                "context_usage_ratio": 2400.0 / 128000.0,
                "input_tokens": 2400,
                "context_window": 128000,
                "threshold": 0.6728,
            }),
            json!({
                "type": "context_update",
                "context_usage_ratio": 3550.0 / 128000.0,
                "input_tokens": 3550,
                "context_window": 128000,
                "threshold": 0.6728,
            }),
            json!({"type": "text_delta", "text": "ok"}),
        ]
    );

    let session_path = fixture
        .anima
        .join("state")
        .join("current_session_chat.json");
    let raw = fs::read_to_string(&session_path).expect("measurement state");
    let state: Value = serde_json::from_str(&raw).expect("state json");
    let timestamp = state["timestamp"].as_str().expect("timestamp");
    let created_at = state["created_at"].as_str().expect("created_at");
    let updated_at = state["updated_at"].as_str().expect("updated_at");
    assert!(!timestamp.is_empty());
    assert!(!created_at.is_empty());
    assert!(!updated_at.is_empty());
    assert_eq!(state["session_id"], "sess-stream");
    assert_eq!(state["baseline_tokens"], 2400);
    assert_eq!(state["last_tokens"], 3550);
    assert_eq!(state["last_ratio"], 3550.0 / 128000.0);
    assert_eq!(state["model"], "claude-opus-4-6");
    assert_eq!(state["swept_at"], "");
    let expected = format!(
        "{{\"session_id\": \"sess-stream\", \"timestamp\": \"{timestamp}\", \"created_at\": \"{created_at}\", \"updated_at\": \"{updated_at}\", \"baseline_tokens\": 2400, \"last_tokens\": 3550, \"last_ratio\": 0.027734375, \"model\": \"claude-opus-4-6\", \"swept_at\": \"\"}}\n"
    );
    assert_eq!(raw, expected);
}

#[tokio::test]
async fn blocking_message_start_skips_context_tracker_and_measurement() {
    let body = r#"cat <<'JSON'
{"type":"stream_event","event":{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":0,"cache_read_input_tokens":2000,"cache_creation_input_tokens":300}}},"session_id":"sess-block"}
{"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]},"session_id":"sess-block"}
{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-block","usage":{"input_tokens":120,"output_tokens":5}}
JSON"#;
    let fixture = EngineFixture::new(body);
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!((outcome.input_tokens, outcome.output_tokens), (120, 5));
    assert!(
        sink.iter()
            .all(|event| !matches!(event, Event::ContextUpdate { .. }))
    );
    assert!(sink.iter().any(|event| matches!(
        event,
        Event::Usage {
            input_tokens: 100,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    )));
    let session_path = fixture
        .anima
        .join("state")
        .join("current_session_chat.json");
    let raw = fs::read_to_string(&session_path).expect("session state");
    let state: Value = serde_json::from_str(&raw).expect("state json");
    assert_eq!(state["session_id"], "sess-block");
    assert_eq!(state["baseline_tokens"], 0);
    assert_eq!(state["last_tokens"], 0);
    assert_eq!(state["last_ratio"], 0.0);
    assert_eq!(state["model"], "");
    assert_eq!(state["swept_at"], "");
    assert!(raw.contains("\"last_ratio\": 0.0"));
}

#[tokio::test]
async fn cli_argv_env_hooks_mcp_and_scratch_contract() {
    let fixture = EngineFixture::new(&format!(
        "if [ -n \"$ANIMAWORKS_CLAUDE_HOOK_STATE_FILE\" ]; then\n  cp \"$ANIMAWORKS_CLAUDE_HOOK_STATE_FILE\" \"$(dirname \"$ANIMAWORKS_FAKE_ARGS\")/hook_state.json\"\nfi\ncat <<'JSON'\n{}\nJSON",
        result_lines("sess-env", "ok")
    ));
    let mut req = fixture.req.clone();
    req.mcp.command = PathBuf::from("/opt/aw/bin/python");
    req.mcp.args = vec!["-m".to_string(), "aw.mcp".to_string()];
    req.mcp.env = vec![(
        "ANIMAWORKS_SERVER_URL".to_string(),
        "http://127.0.0.1:9999".to_string(),
    )];
    req.env.push((
        "ANIMAWORKS_BOARD_REPLY_CHANNELS".to_string(),
        "general".to_string(),
    ));
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "ok");

    let sets = fixture.capture.arg_sets();
    assert_eq!(sets.len(), 1);
    let args = &sets[0];
    assert_eq!(args[0], "--output-format");
    assert_eq!(arg_value(args, "--output-format"), Some("stream-json"));
    assert_eq!(arg_value(args, "--input-format"), Some("stream-json"));
    assert_eq!(arg_value(args, "--permission-prompt-tool"), Some("stdio"));
    let prompt_idx = args
        .iter()
        .position(|a| a == "--permission-prompt-tool")
        .expect("prompt tool");
    let mode_idx = args
        .iter()
        .position(|a| a == "--permission-mode")
        .expect("mode");
    assert!(prompt_idx < mode_idx);
    assert_eq!(
        arg_value(args, "--permission-mode"),
        Some("bypassPermissions")
    );
    assert_eq!(arg_value(args, "--model"), Some("claude-opus-4-6"));
    assert!(args.iter().any(|a| a == "--setting-sources="));
    assert_eq!(
        arg_value(args, "--tools"),
        Some(claude_options::BUILTIN_TOOLS)
    );

    let settings_raw = arg_value(args, "--settings").expect("settings");
    let settings: Value = serde_json::from_str(settings_raw).expect("settings json");
    let hooks = settings["hooks"]["PreToolUse"]
        .as_array()
        .expect("PreToolUse hooks array");
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["matcher"], ".*");
    let post_hooks = settings["hooks"]["PostToolUse"]
        .as_array()
        .expect("PostToolUse hooks array");
    assert_eq!(post_hooks.len(), 1);
    assert!(post_hooks[0].get("matcher").is_none());
    for (hook_group, expect_post) in [(hooks[0].clone(), false), (post_hooks[0].clone(), true)] {
        let hook = &hook_group["hooks"][0];
        assert_eq!(hook["type"], "command");
        assert_eq!(hook["timeout"], 30);
        let command = hook["command"].as_str().expect("command");
        assert!(command.contains("claude-hook"));
        if expect_post {
            assert!(command.contains("claude-hook post"));
        } else {
            assert!(!command.contains("claude-hook post"));
        }
        assert!(command.contains(fixture.anima.to_string_lossy().as_ref()));
        assert!(command.contains("permissions.global.json"));
        let tokens = shlex::split(command).expect("shell split");
        assert!(tokens.contains(&"claude-hook".to_string()));
        assert!(tokens.contains(&fixture.anima.to_string_lossy().into_owned()));
        if expect_post {
            assert!(tokens.iter().any(|t| t == "post"));
        }
    }

    let mcp_raw = arg_value(args, "--mcp-config").expect("mcp config");
    let mcp: Value = serde_json::from_str(mcp_raw).expect("mcp json");
    assert_eq!(mcp["mcpServers"]["aw"]["command"], "/opt/aw/bin/python");
    assert_eq!(mcp["mcpServers"]["aw"]["args"], json!(["-m", "aw.mcp"]));
    let mcp_env = &mcp["mcpServers"]["aw"]["env"];
    assert_eq!(
        mcp_env["ANIMAWORKS_ANIMA_DIR"],
        fixture.anima.to_string_lossy().as_ref()
    );
    assert_eq!(
        mcp_env["ANIMAWORKS_PROJECT_DIR"],
        fixture.project.to_string_lossy().as_ref()
    );
    assert_eq!(
        mcp_env["PYTHONPATH"],
        fixture.project.to_string_lossy().as_ref()
    );
    assert_eq!(mcp_env["ANIMAWORKS_SERVER_URL"], "http://127.0.0.1:9999");
    assert_eq!(mcp_env["ANIMAWORKS_SESSION_TYPE"], "chat");

    let env = fixture.capture.env_map();
    assert_eq!(
        env["ANIMAWORKS_ANIMA_DIR"],
        fixture.anima.to_string_lossy().as_ref()
    );
    assert_eq!(
        env["ANIMAWORKS_PROJECT_DIR"],
        fixture.project.to_string_lossy().as_ref()
    );
    assert_eq!(env["CLAUDECODE"], "");
    assert_eq!(env["CLAUDE_CODE_DISABLE_SKILL_IMPROVEMENT"], "true");
    assert_eq!(env["ENABLE_TOOL_SEARCH"], "false");
    assert_eq!(env["BASH_DEFAULT_TIMEOUT_MS"], "1200000");
    assert_eq!(env["BASH_MAX_TIMEOUT_MS"], "1200000");
    assert_eq!(env["ANTHROPIC_API_KEY"], "");
    assert_eq!(env["ANIMAWORKS_BOARD_REPLY_CHANNELS"], "general");
    assert_eq!(env["ANIMAWORKS_RUN_TRIGGERS"], "[]");
    assert_eq!(env["ANIMAWORKS_HB_SOFT_TIMEOUT"], "300");
    let state_file = PathBuf::from(
        env.get("ANIMAWORKS_CLAUDE_HOOK_STATE_FILE")
            .expect("hook state file env"),
    );
    assert_eq!(
        state_file.parent(),
        Some(fixture.data.join("run").as_path())
    );
    assert!(
        state_file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("claude-hook-") && name.ends_with(".json"))
    );
    assert!(!state_file.exists(), "launch must clean up hook state file");
    let captured_state: Value = serde_json::from_str(
        &fs::read_to_string(
            fixture
                .capture
                .args
                .parent()
                .unwrap()
                .join("hook_state.json"),
        )
        .expect("captured initial hook state"),
    )
    .expect("hook state json");
    assert!(captured_state["start_time"].as_f64().is_some());
    assert_eq!(captured_state["hb_soft_warned"], false);
    assert_eq!(env["ANIMAWORKS_TRIGGER"], "chat");
    assert_eq!(env["ANIMAWORKS_REQUEST_ID"].len(), 32);
    assert_eq!(env["ANIMAWORKS_TOOL_SESSION_ID"].len(), 12);
    assert_eq!(
        env["ANIMAWORKS_SCRATCH_DIR"],
        fixture
            .anima
            .join("scratch/chat")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        env["UV_CACHE_DIR"],
        fixture.data.join("cache/uv").to_string_lossy().as_ref()
    );
    assert!(env.contains_key("ANIMAWORKS_FAKE_ARGS"));
    assert_eq!(
        env["ANIMAWORKS_FAKE_ARGS"],
        fixture.capture.args.to_string_lossy().as_ref()
    );
    assert_eq!(
        env["ANIMAWORKS_REQUEST_ID"],
        mcp_env["ANIMAWORKS_REQUEST_ID"]
            .as_str()
            .expect("mcp req id")
    );
}

#[tokio::test]
async fn resume_loads_session_and_preserves_existing_state_fields() {
    let fixture = EngineFixture::new(&format!(
        "cat <<'JSON'\n{}\nJSON",
        result_lines("new-session", "resumed")
    ));
    let state_dir = fixture.anima.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let state_path = state_dir.join("current_session_chat.json");
    let existing = json!({
        "session_id": "old-session",
        "timestamp": "2025-01-01T00:00:00",
        "created_at": "2025-01-01T00:00:00",
        "updated_at": "2025-01-01T00:00:00",
        "baseline_tokens": 10,
        "last_tokens": 20,
        "last_ratio": 0.5,
        "model": "claude-opus-4-6",
        "swept_at": "2025-01-02T00:00:00"
    });
    fs::write(&state_path, existing.to_string()).expect("state file");
    let mut req = fixture.req.clone();
    req.resume = true;
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "resumed");
    assert_eq!(outcome.session_id.as_deref(), Some("new-session"));
    let sets = fixture.capture.arg_sets();
    assert_eq!(sets.len(), 1);
    assert!(sets[0].iter().any(|a| a == "--resume=old-session"));
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path).expect("state read"))
        .expect("state json");
    assert_eq!(state["session_id"], "new-session");
    assert_eq!(state["created_at"], "2025-01-01T00:00:00");
    assert_eq!(state["updated_at"], "2025-01-01T00:00:00");
    assert_eq!(state["baseline_tokens"], 10);
    assert_eq!(state["last_tokens"], 20);
    assert_eq!(state["last_ratio"], 0.5);
    assert_eq!(state["model"], "claude-opus-4-6");
    assert_eq!(state["swept_at"], "2025-01-02T00:00:00");
    assert!(state["timestamp"].as_str().is_some());
}

#[tokio::test]
async fn non_chat_session_clears_state_and_never_resumes() {
    let fixture = EngineFixture::new(&format!(
        "cat <<'JSON'\n{}\nJSON",
        result_lines("hb-session", "beat")
    ));
    let state_dir = fixture.anima.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let state_path = state_dir.join("current_session_heartbeat.json");
    fs::write(&state_path, json!({"session_id": "old-hb"}).to_string()).expect("state");
    let mut req = fixture.req.clone();
    req.session_type = "heartbeat".to_string();
    req.resume = true;
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "beat");
    let sets = fixture.capture.arg_sets();
    assert_eq!(sets.len(), 1);
    assert!(!sets[0].iter().any(|a| a.starts_with("--resume=")));
    assert!(!state_path.exists());
    // Non-chat runs do not write a new session file.
    assert!(!state_dir.join("current_session_heartbeat.json").exists());
}

#[tokio::test]
async fn resume_empty_result_falls_back_to_fresh_attempt() {
    let fixture = EngineFixture::new(&format!(
        r#"resume=0
for a in "$@"; do
  case "$a" in --resume=*) resume=1;; esac
done
if [ "$resume" = 1 ]; then
  exit 0
fi
cat <<'JSON'
{}
JSON"#,
        result_lines("fresh-session", "fresh")
    ));
    let state_dir = fixture.anima.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let state_path = state_dir.join("current_session_chat.json");
    fs::write(
        &state_path,
        json!({"session_id": "old-session"}).to_string(),
    )
    .expect("state");
    let mut req = fixture.req.clone();
    req.resume = true;
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "fresh");
    assert_eq!(outcome.session_id.as_deref(), Some("fresh-session"));
    let sets = fixture.capture.arg_sets();
    assert_eq!(sets.len(), 2);
    assert!(sets[0].iter().any(|a| a == "--resume=old-session"));
    assert!(!sets[1].iter().any(|a| a.starts_with("--resume=")));
    assert!(sink.contains(&Event::Session("fresh-session".to_string())));
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_path).expect("state read"))
        .expect("state json");
    assert_eq!(state["session_id"], "fresh-session");
}

#[tokio::test]
async fn resume_idle_timeout_falls_back_to_fresh_attempt() {
    let fixture = EngineFixture::new(&format!(
        r#"resume=0
for a in "$@"; do
  case "$a" in --resume=*) resume=1;; esac
done
if [ "$resume" = 1 ]; then
  exec sleep 60
fi
cat <<'JSON'
{}
JSON"#,
        result_lines("fresh-after-timeout", "fresh-after-timeout")
    ));
    let state_dir = fixture.anima.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    fs::write(
        state_dir.join("current_session_chat.json"),
        json!({"session_id": "old-session"}).to_string(),
    )
    .expect("state");
    let mut req = fixture.req.clone();
    req.resume = true;
    // Both attempts share this timeout; 10 s lets the fresh attempt start and answer on a
    // loaded machine, while the resumed attempt would stay alive for 60 s.
    req.idle_timeout = Duration::from_secs(10);
    let started = Instant::now();
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    // The resumed attempt would run for 60 s; finishing well before that shows the idle
    // timeout killed it.
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!(outcome.text, "fresh-after-timeout");
    assert_eq!(outcome.failure, None);
    let sets = fixture.capture.arg_sets();
    assert_eq!(sets.len(), 2);
    assert!(sets[0].iter().any(|a| a == "--resume=old-session"));
    assert!(!sets[1].iter().any(|a| a.starts_with("--resume=")));
}

#[tokio::test]
async fn idle_timeout_kills_process_and_reports_timeout() {
    let fixture = EngineFixture::new(
        r#"cat <<'JSON'
{"type":"system","subtype":"init","session_id":"slow-session"}
JSON
exec sleep 60"#,
    );
    let mut req = fixture.req.clone();
    // 10 s lets the fake CLI print its init line before the timeout on a loaded machine.
    req.idle_timeout = Duration::from_secs(10);
    let started = Instant::now();
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    // The CLI would sleep 60 s; ending well before shows the idle timeout killed it.
    assert!(started.elapsed() < Duration::from_secs(40));
    assert_eq!(outcome.failure, Some(Failure::Timeout));
    assert_eq!(outcome.text, "(no response)");
    assert_eq!(outcome.session_id.as_deref(), Some("slow-session"));
    assert_eq!(sink, vec![Event::Session("slow-session".to_string())]);
}

#[tokio::test]
async fn result_error_classifies_rate_limit_and_saves_session_even_on_failure() {
    let fixture = EngineFixture::new(
        r#"cat <<'JSON'
{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 429 Please retry after 3 seconds","session_id":"err-session"}
JSON"#,
    );
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "(no response)");
    assert_eq!(outcome.session_id.as_deref(), Some("err-session"));
    assert_eq!(
        outcome.failure,
        Some(Failure::RateLimited {
            retry_after: Some(Duration::from_secs(3))
        })
    );
    assert_eq!(
        claude_session::load_session_id(&fixture.anima, "chat", "default").as_deref(),
        Some("err-session")
    );
}

#[tokio::test]
async fn stderr_exit_error_is_classified_without_retry() {
    let fixture = EngineFixture::new(
        r#"echo 'API Error: 529 Overloaded' >&2
exit 1"#,
    );
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "(no response)");
    assert_eq!(outcome.failure, Some(Failure::Busy));
    assert_eq!(fixture.capture.arg_sets().len(), 1);
}

#[tokio::test]
async fn auth_failure_retries_fresh_once_without_first_attempt_events() {
    let fixture = EngineFixture::new(&format!(
        r#"n=$(cat "$ANIMAWORKS_FAKE_COUNTER")
if [ "$n" = 1 ]; then
  cat <<'JSON'
{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Failed to authenticate. API Error: 401 invalid authentication credentials","session_id":"first-session"}}
JSON
else
  cat <<'JSON'
{}
JSON
fi"#,
        result_lines("second-session", "ok")
    ));
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "ok");
    assert_eq!(outcome.session_id.as_deref(), Some("second-session"));
    assert_eq!(outcome.failure, None);
    assert_eq!(fixture.capture.arg_sets().len(), 2);
    assert!(!sink.contains(&Event::Session("first-session".to_string())));
    assert_eq!(
        claude_session::load_session_id(&fixture.anima, "chat", "default").as_deref(),
        Some("second-session")
    );
}

#[tokio::test]
async fn auth_failure_does_not_retry_after_assistant_text_event() {
    let fixture = EngineFixture::new(&format!(
        r#"n=$(cat "$ANIMAWORKS_FAKE_COUNTER")
if [ "$n" = 1 ]; then
  cat <<'JSON'
{{"type":"assistant","message":{{"content":[{{"type":"text","text":"auth text"}}]}},"session_id":"first-session"}}
{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"Failed to authenticate. API Error: 401 invalid authentication credentials","session_id":"first-session"}}
JSON
else
  cat <<'JSON'
{}
JSON
fi"#,
        result_lines("second-session", "ok")
    ));
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.text, "auth text");
    assert_eq!(outcome.session_id.as_deref(), Some("first-session"));
    assert!(outcome.failure.is_some());
    assert_eq!(fixture.capture.arg_sets().len(), 1);
    assert!(sink.contains(&Event::Session("first-session".to_string())));
    assert!(sink.contains(&Event::Text("auth text".to_string())));
    assert!(!sink.contains(&Event::Text("ok".to_string())));
}

#[tokio::test]
async fn spawn_failure_reports_unavailable() {
    let fixture = EngineFixture::new("");
    let mut req = fixture.req.clone();
    req.env.push((
        "ANIMAWORKS_CLAUDE_CLI".to_string(),
        fixture
            .root
            .join("missing-claude")
            .to_string_lossy()
            .into_owned(),
    ));
    let mut sink = Vec::<Event>::new();
    let outcome = run(&req, &mut sink).await.expect("run");
    assert_eq!(outcome.failure, Some(Failure::Unavailable));
    assert_eq!(outcome.text, "(no response)");
    assert!(sink.is_empty());
}

#[tokio::test]
async fn missing_tool_result_is_finalized_as_error() {
    let fixture = EngineFixture::new(
        r#"cat <<'JSON'
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"ls"}}]},"session_id":"s1"}
{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1"}
JSON"#,
    );
    let mut sink = Vec::<Event>::new();
    let outcome = run(&fixture.req, &mut sink).await.expect("run");
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.text, "(no response)");
    assert!(sink.contains(&Event::ToolUse {
        id: "t2".to_string(),
        name: "Bash".to_string(),
        input: json!({"command": "ls"}),
    }));
    assert!(sink.contains(&Event::ToolResult {
        id: "t2".to_string(),
        name: "Bash".to_string(),
        output: String::new(),
        is_error: true,
    }));
}

struct InjectionSink {
    events: Vec<Event>,
    injector: std::sync::Arc<crate::rt::engine::MessageInjector>,
}

impl EventSink for InjectionSink {
    fn event(&mut self, event: Event) {
        self.events.push(event);
    }

    fn message_injection(&self) -> Option<std::sync::Arc<crate::rt::engine::MessageInjector>> {
        Some(self.injector.clone())
    }
}

#[tokio::test]
async fn injected_message_is_answered_in_the_same_turn_and_the_run_ends_at_its_result() {
    // The real CLI replays the message it read before emitting the result that answers it.
    let fixture = EngineFixture::new("");
    let ready = fixture.root.join("ready.txt");
    let stdin_capture = fixture.capture.stdin.clone();
    let script = format!(
        r#"#!/bin/sh
IFS= read -r first
printf '%s\n' "$first" >> "{stdin}"
printf 'ready\n' > "{ready}"
IFS= read -r second
printf '%s\n' "$second" >> "{stdin}"
uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
printf '{{"type":"user","isReplay":true,"uuid":"%s","message":{{"role":"user","content":"later"}}}}\n' "$uuid"
printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"first answer and later"}}}},"session_id":"sess-steer"}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"first answer and later","session_id":"sess-steer"}}'
# exec, not a forked sleep: macOS killpg can miss a child forked at the same moment, and a
# stray sleep would hold stderr open.
exec sleep 30
"#,
        stdin = stdin_capture.display(),
        ready = ready.display()
    );
    let cli = fixture.root.join("fake-claude");
    fs::write(&cli, script).expect("write steering cli");
    let mut perms = fs::metadata(&cli).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&cli, perms).expect("chmod steering cli");

    let injector = std::sync::Arc::new(crate::rt::engine::MessageInjector::new());
    let mut sink = InjectionSink {
        events: Vec::new(),
        injector: injector.clone(),
    };
    let inject = async {
        loop {
            if fs::metadata(&ready).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(injector.inject("later"));
    };
    let started = std::time::Instant::now();
    let (outcome, _) = tokio::join!(run(&fixture.req, &mut sink), inject);
    let outcome = outcome.expect("run");
    // The replay clears the pending steer, so it neither waits for a second result nor the sleep.
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.session_id.as_deref(), Some("sess-steer"));
    assert_eq!(outcome.text, "first answer and later");
    // After the result the writer is gone: a late injection is refused.
    assert!(!injector.inject("too late"));

    let captured = fixture.capture.stdin();
    let lines: Vec<&str> = captured.lines().collect();
    assert_eq!(lines.len(), 2, "{captured}");
    let first: Value = serde_json::from_str(lines[0]).expect("stdin line json");
    let second: Value = serde_json::from_str(lines[1]).expect("stdin line json");
    assert_eq!(first["message"]["content"], "hello");
    assert_eq!(second["message"]["content"], "later");
}

struct ProgressSink {
    events: Vec<Event>,
    notify: std::sync::Arc<tokio::sync::Notify>,
    injector: Option<std::sync::Arc<crate::rt::engine::MessageInjector>>,
}

impl ProgressSink {
    fn new(injector: Option<std::sync::Arc<crate::rt::engine::MessageInjector>>) -> Self {
        Self {
            events: Vec::new(),
            notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            injector,
        }
    }
}

impl EventSink for ProgressSink {
    fn event(&mut self, event: Event) {
        if matches!(
            event,
            Event::Text(_)
                | Event::ToolUse { .. }
                | Event::ToolResult { .. }
                | Event::ToolDetail { .. }
        ) {
            self.notify.notify_one();
        }
        self.events.push(event);
    }

    fn message_injection(&self) -> Option<std::sync::Arc<crate::rt::engine::MessageInjector>> {
        self.injector.clone()
    }
}

fn install_fake_claude(fixture: &EngineFixture, script: &str) {
    let cli = fixture.root.join("fake-claude");
    fs::write(&cli, script).expect("write fake cli");
    let mut perms = fs::metadata(&cli).expect("meta").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&cli, perms).expect("chmod fake cli");
}

async fn wait_pid_gone(pid: i32) {
    for _ in 0..100 {
        // SAFETY: signal 0 only probes existence of the recorded child pid.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("process {pid} still alive after interrupt");
}

#[tokio::test]
async fn interrupt_flag_returns_partial_text_without_leaving_children() {
    let fixture = EngineFixture::new("");
    let child = fixture.root.join("child.pid");
    install_fake_claude(
        &fixture,
        &format!(
            r#"#!/bin/sh
sleep 30 &
echo $! > "{child}"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"partial"}}]}},"session_id":"sess-interrupt"}}'
exec sleep 30
"#,
            child = child.display()
        ),
    );
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut req = fixture.req.clone();
    req.interrupt = Some(flag.clone());
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut sink = ProgressSink::new(None);
    sink.notify = notify.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let outcome = run(&req, &mut sink).await;
        (outcome, sink)
    });
    notify.notified().await;
    assert!(!task.is_finished(), "interrupt must fire while the CLI is waiting");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let (outcome, sink) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt returns promptly")
        .expect("join");
    assert!(started.elapsed() < Duration::from_secs(5));
    let outcome = outcome.expect("run");
    assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.text, "partial");
    assert_eq!(outcome.session_id.as_deref(), Some("sess-interrupt"));
    assert!(sink.events.contains(&Event::Text("partial".to_string())));
    let pid: i32 = fs::read_to_string(&child)
        .expect("child pid")
        .trim()
        .parse()
        .expect("pid");
    wait_pid_gone(pid).await;
}

#[tokio::test]
async fn resume_streams_partial_text_before_run_finishes_and_keeps_session() {
    let fixture = EngineFixture::new("");
    let ready = fixture.root.join("ready.txt");
    let args = fixture.root.join("args.txt");
    install_fake_claude(
        &fixture,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{args}"
IFS= read -r first
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"partial resume"}}]}},"session_id":"sess-resumed"}}'
printf 'ready\n' > "{ready}"
exec sleep 30
"#,
            args = args.display(),
            ready = ready.display()
        ),
    );
    claude_session::save_session_id(
        &fixture.anima,
        "chat",
        "default",
        "old-session",
    )
    .expect("seed session");
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut req = fixture.req.clone();
    req.resume = true;
    req.interrupt = Some(flag.clone());
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut sink = ProgressSink::new(None);
    sink.notify = notify.clone();
    let task = tokio::spawn(async move {
        let outcome = run(&req, &mut sink).await;
        (outcome, sink)
    });
    loop {
        if fs::metadata(&ready).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    notify.notified().await;
    assert!(!task.is_finished(), "assistant text must arrive before finish");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let (outcome, _) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("interrupt returns promptly")
        .expect("join");
    let outcome = outcome.expect("run");
    assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
    assert_eq!(outcome.text, "partial resume");
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.session_id.as_deref(), Some("sess-resumed"));
    assert_eq!(
        claude_session::load_session_id(&fixture.anima, "chat", "default").as_deref(),
        Some("sess-resumed")
    );
    let invocations = fs::read_to_string(&args).expect("invocation log");
    let lines: Vec<&str> = invocations.lines().collect();
    assert_eq!(lines.len(), 1, "interrupted resume must not fall back");
    assert!(lines[0].contains("--resume=old-session"), "{invocations}");
}

#[tokio::test]
async fn control_request_interrupt_ends_at_result_without_killing_a_natural_exit() {
    let fixture = EngineFixture::new("");
    let control = fixture.root.join("control.txt");
    let marker = fixture.root.join("natural-exit.txt");
    install_fake_claude(
        &fixture,
        &format!(
            r#"#!/bin/sh
IFS= read -r first
ready=1
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      printf '%s\n' "$line" > "{control}"
      printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success"}}}}'
      printf '%s\n' '{{"type":"user","message":{{"role":"user","content":[{{"type":"text","text":"[Request interrupted by user]"}}]}}}}'
      printf '%s\n' '{{"type":"result","subtype":"error_during_execution","is_error":true,"result":"interrupted","session_id":"sess-control"}}'
      printf 'natural\n' > "{marker}"
      exit 0
      ;;
  esac
done
"#,
            control = control.display(),
            marker = marker.display()
        ),
    );
    let injector = std::sync::Arc::new(crate::rt::engine::MessageInjector::new());
    let mut sink = ProgressSink::new(Some(injector));
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut req = fixture.req.clone();
    req.interrupt = Some(flag.clone());
    let started = Instant::now();
    let task = tokio::spawn(async move {
        let outcome = run(&req, &mut sink).await;
        (outcome, sink)
    });
    loop {
        if fs::metadata(&control).is_ok() {
            break;
        }
        // The child is blocked on stdin; mark the flag only after the engine spawned it.
        if started.elapsed() > Duration::from_millis(20) && !flag.load(std::sync::atomic::Ordering::SeqCst) {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        if started.elapsed() > Duration::from_secs(2) {
            break;
        }
    }
    let (outcome, _) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("control-request interrupt returns promptly")
        .expect("join");
    let outcome = outcome.expect("run");
    assert_eq!(outcome.stop_kind.as_deref(), Some("interrupted"));
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.text, "");
    assert_eq!(outcome.session_id.as_deref(), Some("sess-control"));
    assert!(fs::metadata(&marker).is_ok(), "CLI exited naturally on its own");
    let line = fs::read_to_string(&control).expect("control request captured");
    let json: Value = serde_json::from_str(line.trim()).expect("control request json");
    assert_eq!(json["type"], "control_request");
    assert_eq!(json["request"]["subtype"], "interrupt");
    assert!(json["request_id"].as_str().is_some_and(|id| !id.is_empty()));
}

#[tokio::test]
async fn tool_time_steer_replay_keeps_one_result_and_hides_replay_lines() {
    let fixture = EngineFixture::new("");
    let ready = fixture.root.join("ready.txt");
    install_fake_claude(
        &fixture,
        &format!(
            r#"#!/bin/sh
IFS= read -r first
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"echo hi"}}}}]}},"session_id":"sess-tool"}}'
printf 'ready\n' > "{ready}"
IFS= read -r second
uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
printf '{{"type":"user","isReplay":true,"uuid":"%s","message":{{"role":"user","content":"later"}}}}\n' "$uuid"
printf '%s\n' '{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t1","content":"hi"}}]}},"session_id":"sess-tool"}}'
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"both answers"}}]}},"session_id":"sess-tool"}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"both answers","session_id":"sess-tool","usage":{{"input_tokens":5,"output_tokens":2}},"num_turns":1}}'
exec sleep 30
"#,
            ready = ready.display()
        ),
    );
    let injector = std::sync::Arc::new(crate::rt::engine::MessageInjector::new());
    let mut sink = ProgressSink::new(Some(injector.clone()));
    let inject = async {
        loop {
            if fs::metadata(&ready).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(injector.inject_with("later", &[], "ts-tool").is_some());
    };
    let (outcome, _) = tokio::join!(run(&fixture.req, &mut sink), inject);
    let outcome = outcome.expect("run");
    assert_eq!(outcome.text, "both answers");
    assert_eq!(outcome.stop_kind, None);
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.input_tokens, 5);
    assert_eq!(outcome.output_tokens, 2);
    assert_eq!(outcome.num_turns, 1);
    assert!(
        sink.events
            .contains(&Event::SteerRead { ts: "ts-tool".to_string() })
    );
    assert_eq!(
        sink.events
            .iter()
            .filter(|event| matches!(event, Event::Text(text) if text == "both answers"))
            .count(),
        1,
        "replay line must not emit a duplicate assistant response"
    );
    assert!(
        !sink
            .events
            .iter()
            .any(|event| matches!(event, Event::Text(text) if text == "later")),
        "replayed user line is not assistant text"
    );
}

#[tokio::test]
async fn writing_time_steer_spans_two_results_with_blank_line_and_totals() {
    let fixture = EngineFixture::new("");
    let ready = fixture.root.join("ready.txt");
    let stdin_capture = fixture.capture.stdin.clone();
    install_fake_claude(
        &fixture,
        &format!(
            r#"#!/bin/sh
IFS= read -r first
printf '%s\n' "$first" >> "{stdin}"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"partial"}}]}},"session_id":"sess-write"}}'
printf 'ready\n' > "{ready}"
IFS= read -r second
printf '%s\n' "$second" >> "{stdin}"
uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"partial","session_id":"sess-write","usage":{{"input_tokens":5,"output_tokens":2}},"num_turns":1}}'
printf '{{"type":"user","isReplay":true,"uuid":"%s","message":{{"role":"user","content":"later"}}}}\n' "$uuid"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"later"}}]}},"session_id":"sess-write"}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"later","session_id":"sess-write","usage":{{"input_tokens":7,"output_tokens":3}},"num_turns":2}}'
exec sleep 30
"#,
            ready = ready.display(),
            stdin = stdin_capture.display()
        ),
    );
    let injector = std::sync::Arc::new(crate::rt::engine::MessageInjector::new());
    let mut sink = ProgressSink::new(Some(injector.clone()));
    let inject = async {
        loop {
            if fs::metadata(&ready).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(injector.inject_with("later", &[], "ts-write").is_some());
    };
    let (outcome, _) = tokio::join!(run(&fixture.req, &mut sink), inject);
    let outcome = outcome.expect("run");
    assert_eq!(outcome.text, "partial\n\nlater");
    assert_eq!(outcome.stop_kind, None);
    assert_eq!(outcome.failure, None);
    assert_eq!(outcome.input_tokens, 12);
    assert_eq!(outcome.output_tokens, 5);
    assert_eq!(outcome.num_turns, 3);
    assert!(
        sink.events
            .contains(&Event::SteerRead { ts: "ts-write".to_string() })
    );
    assert_eq!(
        sink.events
            .iter()
            .filter(|event| matches!(event, Event::Text(text) if text == "\n\n"))
            .count(),
        1
    );
    assert_eq!(
        sink.events
            .iter()
            .filter(|event| matches!(event, Event::Text(text) if text == "later"))
            .count(),
        1
    );
    let captured = fixture.capture.stdin();
    let lines: Vec<&str> = captured.lines().collect();
    assert_eq!(lines.len(), 2, "{captured}");
    let first: Value = serde_json::from_str(lines[0]).expect("first line json");
    let second: Value = serde_json::from_str(lines[1]).expect("second line json");
    assert_eq!(first["message"]["content"], "hello");
    assert_eq!(second["message"]["content"], "later");
    let first_uuid = first["uuid"].as_str().expect("first uuid");
    let second_uuid = second["uuid"].as_str().expect("second uuid");
    assert_ne!(first_uuid, second_uuid);
}

#[tokio::test]
async fn long_tool_keeps_an_unread_steer_until_silence_after_the_result() {
    tokio::time::pause();
    let injector = crate::rt::engine::MessageInjector::new();
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    injector.register(sender);
    let uuid = injector.inject_with("later", &[], "ts-long").expect("accepted");
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(injector.pending_deadline().is_none());
    assert!(injector.expire_pending(tokio::time::Instant::now()).is_empty());

    assert!(injector.on_result(), "keeps reading for the unread line");
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(injector.expire_pending(tokio::time::Instant::now()).is_empty());
    assert_eq!(injector.mark_replay(&uuid).as_deref(), Some("ts-long"));

    injector.inject_with("lost", &[], "ts-lost").expect("accepted");
    assert!(injector.on_result());
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(
        injector.expire_pending(tokio::time::Instant::now()),
        vec![("ts-lost".to_string(), "lost".to_string())]
    );
    assert!(!injector.on_result(), "nothing left to wait for");
}

#[tokio::test]
async fn result_versus_steer_race_never_accepts_without_a_replay_or_answer() {
    for iteration in 0..50 {
        let fixture = EngineFixture::new("");
        let ready = fixture.root.join("ready.txt");
        let stdin_capture = fixture.capture.stdin.clone();
        let delay = match iteration % 4 {
            0 => "0",
            1 => "0.01",
            2 => "0.02",
            _ => "0.03",
        };
        install_fake_claude(
            &fixture,
            &format!(
                r#"#!/bin/sh
IFS= read -r first
printf '%s\n' "$first" >> "{stdin}"
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"first"}}]}},"session_id":"sess-race"}}'
printf 'ready\n' > "{ready}"
sleep {delay}
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"first","session_id":"sess-race"}}'
if IFS= read -r second; then
  printf '%s\n' "$second" >> "{stdin}"
  uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
  printf '{{"type":"user","isReplay":true,"uuid":"%s","message":{{"role":"user","content":"later"}}}}\n' "$uuid"
  printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"later"}}]}},"session_id":"sess-race"}}'
  printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"later","session_id":"sess-race"}}'
fi
exec sleep 30
"#,
                ready = ready.display(),
                stdin = stdin_capture.display(),
                delay = delay
            ),
        );
        let injector = std::sync::Arc::new(crate::rt::engine::MessageInjector::new());
        let mut sink = ProgressSink::new(Some(injector.clone()));
        let inject = async {
            loop {
                if fs::metadata(&ready).is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            injector.inject_with("later", &[], "ts-race")
        };
        let (outcome, accepted_uuid) = tokio::join!(run(&fixture.req, &mut sink), inject);
        let outcome = outcome.expect("run");
        if accepted_uuid.is_some() {
            assert_eq!(outcome.text, "first\n\nlater", "iteration {iteration}");
            assert!(
                sink.events
                    .contains(&Event::SteerRead { ts: "ts-race".to_string() }),
                "accepted steer must be replayed at iteration {iteration}"
            );
        } else {
            assert_eq!(outcome.text, "first", "iteration {iteration}");
            assert!(
                !sink
                    .events
                    .contains(&Event::SteerRead { ts: "ts-race".to_string() }),
                "refused steer must not be replayed at iteration {iteration}"
            );
        }
    }
}
