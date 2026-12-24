//! Golden SDK argv/env parity, hook settings, session helpers, failure classification,
//! and large system-prompt file tests.

use super::*;
use crate::rt::engine::{
    McpLaunch, Mode, RunRequest, claude_failure, claude_options, claude_session,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::tempdir;

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|idx| args.get(idx + 1))
        .map(String::as_str)
}

#[test]
fn golden_sdk_argv_env_and_settings_parity() {
    // The launch env copies the process PATH, which other tests change under this lock.
    let _env_guard = crate::rt::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture: Value =
        serde_json::from_str(include_str!("../../../tests/golden/claude_argv.json"))
            .expect("golden fixture json");
    let tmp = tempdir().expect("golden temp");
    let root = tmp.path().canonicalize().expect("canonical golden root");
    let data = root.join("data");
    let anima = data.join("animas").join("alice");
    let project = root.join("project");
    let workspace = root.join("workspace");
    for dir in [&anima, &project, &workspace, &data.join("cache")] {
        fs::create_dir_all(dir).expect("golden dir");
    }
    fs::write(
        data.join("config.json"),
        json!({
            "anima_defaults": {
                "model": "anthropic/claude-opus-4-6",
                "thinking": true,
                "thinking_effort": "max",
                "extra_mcp_servers": {
                    "extra": {
                        "command": "/bin/extra",
                        "args": ["--x"],
                        "env": {"A": "1"}
                    }
                }
            }
        })
        .to_string(),
    )
    .expect("golden config");
    fs::write(anima.join("status.json"), "{}\n").expect("golden status");
    fs::create_dir_all(anima.join("scratch")).expect("scratch");
    let root_text = root.to_string_lossy().into_owned();
    fn replace_tokens(value: Value, root: &str) -> Value {
        match value {
            Value::String(s) => Value::String(
                s.replace("${ROOT_RESOLVED}", root)
                    .replace("${ROOT_RAW}", root),
            ),
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|v| replace_tokens(v, root)).collect())
            }
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, replace_tokens(v, root)))
                    .collect(),
            ),
            other => other,
        }
    }
    let fixture = replace_tokens(fixture, &root_text);
    let expected_argv: Vec<String> = fixture["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|v| v.as_str().expect("argv str").to_string())
        .collect();
    let expected_env = fixture["env"].as_object().expect("env object");

    let req = RunRequest {
        effort_override: false,
        anima: "alice".to_string(),
        anima_dir: anima.clone(),
        data_dir: data.clone(),
        mode: Mode::S,
        model: "anthropic/claude-opus-4-6".to_string(),
        credential: None,
        thinking_effort: None,
        system_prompt: "You are Alice, a synthetic golden anima.\n".to_string(),
        user_prompt: "golden".to_string(),
        cwd: workspace,
        trigger: "chat".to_string(),
        session_type: "chat".to_string(),
        thread_id: "default".to_string(),
        resume: false,
        streaming: false,
        worker_slot: None,
        idle_timeout: Duration::from_secs(30),
        prior_messages: Vec::new(),
        images: Vec::new(),
        deadline: None,
        interrupt: None,
        mcp: McpLaunch {
            command: PathBuf::from("/Users/user/dev/animaworks/.venv/bin/python"),
            args: vec!["-m".to_string(), "core.mcp.server".to_string()],
            env: vec![
                (
                    "ANIMAWORKS_REQUEST_ID".to_string(),
                    "0123456789abcdef0123456789abcdef".to_string(),
                ),
                ("ANIMAWORKS_SESSION_TYPE".to_string(), "chat".to_string()),
                ("ANIMAWORKS_THREAD_ID".to_string(), "default".to_string()),
                ("ANIMAWORKS_TRIGGER".to_string(), "chat".to_string()),
                (
                    "ANIMAWORKS_TOOL_SESSION_ID".to_string(),
                    "abcdef012345".to_string(),
                ),
                ("ANIMAWORKS_TASK_IDENTITY".to_string(), String::new()),
            ],
        },
        env: vec![
            (
                "ANIMAWORKS_CLAUDE_CLI".to_string(),
                "/fake/claude".to_string(),
            ),
            (
                "ANIMAWORKS_PROJECT_DIR".to_string(),
                project.to_string_lossy().into_owned(),
            ),
            (
                "ANIMAWORKS_REQUEST_ID".to_string(),
                "0123456789abcdef0123456789abcdef".to_string(),
            ),
            ("ANIMAWORKS_SESSION_TYPE".to_string(), "chat".to_string()),
            ("ANIMAWORKS_THREAD_ID".to_string(), "default".to_string()),
            ("ANIMAWORKS_TRIGGER".to_string(), "chat".to_string()),
            (
                "ANIMAWORKS_TOOL_SESSION_ID".to_string(),
                "abcdef012345".to_string(),
            ),
            ("ANIMAWORKS_TASK_IDENTITY".to_string(), String::new()),
        ],
    };
    let config = claude_config::load(&req);
    let launch = claude_options::build(&req, &config, None).expect("build launch");
    assert_eq!(launch.cli, PathBuf::from("/fake/claude"));
    // Rust adds --settings (hooks) which v1 configured through the SDK initialize
    // control protocol; every other argv element must match SDK order exactly.
    let settings_pos = launch
        .args
        .iter()
        .position(|a| a == "--settings")
        .expect("settings arg");
    assert_eq!(
        launch.args[settings_pos + 1],
        claude_options::settings_json(&req)
    );
    let expected_mcp_pos = expected_argv
        .iter()
        .position(|a| a == "--mcp-config")
        .expect("expected mcp pos");
    let mut expected_argv = expected_argv;
    let mut actual_mcp: Value =
        serde_json::from_str(arg_value(&launch.args, "--mcp-config").expect("actual mcp"))
            .expect("actual mcp json");
    let mut expected_mcp: Value =
        serde_json::from_str(&expected_argv[expected_mcp_pos + 1]).expect("expected mcp json");
    // Intentional Rust omissions: runtime MCP env is supplied by req.mcp.env.
    for key in [
        "ANIMAWORKS_SERVER_URL",
        "ANIMAWORKS_INTERNAL_AUTH",
        "ANIMAWORKS_MCP_TOOLS",
    ] {
        if let Some(env) = actual_mcp["mcpServers"]["aw"]["env"].as_object_mut() {
            env.remove(key);
        }
        if let Some(env) = expected_mcp["mcpServers"]["aw"]["env"].as_object_mut() {
            env.remove(key);
        }
    }
    // PATH is inherited from the process environment by the Rust CLI launch.
    if let Some(env) = actual_mcp["mcpServers"]["aw"]["env"].as_object_mut() {
        env.remove("PATH");
    }
    if let Some(env) = expected_mcp["mcpServers"]["aw"]["env"].as_object_mut() {
        env.remove("PATH");
    }
    // The CLI parses this JSON, so key order is irrelevant; compare with sorted keys.
    expected_argv[expected_mcp_pos + 1] =
        serde_json::to_string(&sorted_keys(&expected_mcp)).expect("expected mcp serialized");
    let mut actual_argv: Vec<String> = vec![launch.cli.to_string_lossy().into_owned()];
    let mut i = 0;
    while i < launch.args.len() {
        if launch.args[i] == "--settings" {
            i += 2;
            continue;
        }
        if launch.args[i] == "--mcp-config" {
            actual_argv.push("--mcp-config".to_string());
            actual_argv.push(
                serde_json::to_string(&sorted_keys(&actual_mcp)).expect("actual mcp serialized"),
            );
            i += 2;
            continue;
        }
        actual_argv.push(launch.args[i].clone());
        i += 1;
    }
    assert_eq!(actual_argv, expected_argv);

    let actual_env: BTreeMap<String, String> = launch.env.clone().into_iter().collect();
    for (key, value) in expected_env {
        let expected = value.as_str().expect("env value");
        if key == "PATH" {
            // Remove v1's Python interpreter directory from the expected PATH.
            let launcher = "/opt/homebrew/Cellar/python@3.12/3.12.13_1/Frameworks/Python.framework/Versions/3.12/bin";
            let normalized = expected
                .split(':')
                .filter(|part| *part != launcher)
                .collect::<Vec<_>>()
                .join(":");
            assert_eq!(
                actual_env.get(key).map(String::as_str),
                Some(normalized.as_str()),
                "PATH divergence"
            );
        } else {
            assert_eq!(
                actual_env.get(key).map(String::as_str),
                Some(expected),
                "env key {key}"
            );
        }
    }
    let expected_settings = &fixture["settings"];
    assert!(expected_settings.is_null());
}

#[test]
fn hook_command_quotes_paths_with_spaces() {
    let root = PathBuf::from("/tmp/aw golden data");
    let req = RunRequest {
        effort_override: false,
        anima: "a".to_string(),
        anima_dir: root.join("animas/alice space"),
        data_dir: root.clone(),
        mode: Mode::S,
        model: String::new(),
        credential: None,
        thinking_effort: None,
        system_prompt: String::new(),
        user_prompt: String::new(),
        cwd: root.clone(),
        trigger: String::new(),
        session_type: String::new(),
        thread_id: String::new(),
        resume: false,
        streaming: false,
        worker_slot: None,
        idle_timeout: Duration::from_secs(1),
        prior_messages: Vec::new(),
        images: Vec::new(),
        deadline: None,
        interrupt: None,
        mcp: McpLaunch::default(),
        env: Vec::new(),
    };
    let command = claude_options::hook_command(&req);
    let tokens = shlex::split(&command).expect("shell parse");
    assert!(tokens.contains(&"claude-hook".to_string()));
    assert!(tokens.contains(&req.anima_dir.to_string_lossy().into_owned()));
    assert!(
        tokens.contains(
            &req.data_dir
                .join("permissions.global.json")
                .to_string_lossy()
                .into_owned()
        )
    );
    let settings: Value =
        serde_json::from_str(&claude_options::settings_json(&req)).expect("settings json");
    assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], ".*");
    assert!(settings["hooks"]["PostToolUse"][0].get("matcher").is_none());
    let post_tokens = shlex::split(&claude_options::post_hook_command(&req)).expect("post split");
    assert!(post_tokens.iter().any(|t| t == "post"));
}

#[test]
fn session_state_helpers_handle_threads_and_clear() {
    let tmp = tempdir().expect("session temp");
    let root = tmp.path().canonicalize().expect("canonical temp");
    let anima = root.join("animas/alice");
    fs::create_dir_all(&anima).expect("anima");
    claude_session::save_session_id(&anima, "chat", "default", "s-default").expect("save default");
    claude_session::save_session_id(&anima, "chat", "thread-2", "s-thread").expect("save thread");
    assert_eq!(
        claude_session::load_session_id(&anima, "chat", "default").as_deref(),
        Some("s-default")
    );
    assert_eq!(
        claude_session::load_session_id(&anima, "chat", "thread-2").as_deref(),
        Some("s-thread")
    );
    claude_session::clear_session(&anima, "chat", "thread-2");
    assert_eq!(
        claude_session::load_session_id(&anima, "chat", "thread-2"),
        None
    );
    assert_eq!(
        claude_session::load_session_id(&anima, "chat", "default").as_deref(),
        Some("s-default")
    );
    claude_session::clear_session(&anima, "chat", "default");
    assert_eq!(
        claude_session::load_session_id(&anima, "chat", "default"),
        None
    );
}

#[test]
fn failure_message_classification_covers_common_envelopes() {
    assert_eq!(
        claude_failure::failure_from_message("API Error: 429 Please retry after 2 seconds"),
        Failure::RateLimited {
            retry_after: Some(Duration::from_secs(2))
        }
    );
    assert_eq!(
        claude_failure::failure_from_message("API Error: 529 Overloaded"),
        Failure::Busy
    );
    assert_eq!(
        claude_failure::failure_from_message(
            "Failed to authenticate. API Error: 401 invalid authentication credentials"
        ),
        Failure::Unavailable
    );
    assert_eq!(
        claude_failure::failure_from_message("Request timed out"),
        Failure::Timeout
    );
    assert!(
        claude_failure::detect_sdk_auth_failure("Failed to authenticate. API Error: 401").is_some()
    );
    assert!(claude_failure::detect_sdk_auth_failure("normal answer").is_none());
}

#[test]
fn big_system_prompt_uses_early_empty_flag_and_late_temp_file() {
    let tmp = tempdir().expect("prompt temp");
    let root = tmp.path().canonicalize().expect("canonical temp");
    let data = root.join("data");
    let anima = data.join("animas/alice");
    fs::create_dir_all(&anima).expect("anima");
    fs::write(anima.join("status.json"), "{}\n").expect("status");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let system_prompt = "x".repeat(claude_options::PROMPT_FILE_THRESHOLD + 10);
    let req = RunRequest {
        effort_override: false,
        anima: "alice".to_string(),
        anima_dir: anima,
        data_dir: data,
        mode: Mode::S,
        model: "claude-opus-4-6".to_string(),
        credential: None,
        thinking_effort: None,
        system_prompt: system_prompt.clone(),
        user_prompt: "hello".to_string(),
        cwd: workspace,
        trigger: "chat".to_string(),
        session_type: "chat".to_string(),
        thread_id: "default".to_string(),
        resume: false,
        streaming: false,
        worker_slot: None,
        idle_timeout: Duration::from_secs(1),
        prior_messages: Vec::new(),
        images: Vec::new(),
        deadline: None,
        interrupt: None,
        mcp: McpLaunch::default(),
        env: Vec::new(),
    };
    let config = claude_config::load(&req);
    let launch = claude_options::build(&req, &config, None).expect("launch");
    let prompt_idx = launch
        .args
        .iter()
        .position(|a| a == "--system-prompt")
        .expect("system prompt");
    assert_eq!(launch.args[prompt_idx + 1], "");
    let file_idx = launch
        .args
        .iter()
        .position(|a| a == "--system-prompt-file")
        .expect("file flag");
    assert!(file_idx > prompt_idx);
    let file_path = PathBuf::from(&launch.args[file_idx + 1]);
    assert!(file_path.exists());
    assert_eq!(
        fs::read_to_string(&file_path).expect("read prompt"),
        system_prompt
    );
    assert_eq!(launch.args.last().map(String::as_str), Some("stream-json"));
    drop(launch);
    assert!(!file_path.exists());
}

fn sorted_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            serde_json::Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted_keys(&map[k])))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(sorted_keys).collect())
        }
        other => other.clone(),
    }
}
