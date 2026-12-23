//! `run_cycle` end to end with the LiteLLM engine (Mode A) against a local fake endpoint.

use super::*;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::json;

/// Points `ANIMAWORKS_DATA_DIR` at the test DATA (model mode resolution and models.json still
/// read the process DATA) and restores it afterwards. Holds the crate-wide env lock.
struct DataEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    old: Option<String>,
}

impl DataEnv {
    fn new(data_dir: &Path) -> Self {
        let guard = crate::rt::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old = std::env::var("ANIMAWORKS_DATA_DIR").ok();
        // SAFETY: tests that touch the process env hold TEST_ENV_LOCK.
        unsafe { std::env::set_var("ANIMAWORKS_DATA_DIR", data_dir) };
        Self { _guard: guard, old }
    }
}

impl Drop for DataEnv {
    fn drop(&mut self) {
        // SAFETY: still holding TEST_ENV_LOCK.
        unsafe {
            match &self.old {
                Some(value) => std::env::set_var("ANIMAWORKS_DATA_DIR", value),
                None => std::env::remove_var("ANIMAWORKS_DATA_DIR"),
            }
        }
    }
}

async fn spawn(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

fn sse_text(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
    )
}

/// Fake chat completions: 429 for `rate_limited_model`, else streams `"<model> says hi"`.
pub(crate) async fn fake_llm(rate_limited_model: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let model = body["model"].as_str().unwrap_or("").to_string();
                seen.lock().unwrap().push(body);
                if model.ends_with(rate_limited_model) {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(RETRY_AFTER, "0")],
                        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit"}})
                            .to_string(),
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/event-stream")],
                    sse_text(&format!("{model} says hi")),
                )
                    .into_response()
            }
        }),
    );
    (spawn(app).await, bodies)
}

pub(crate) struct Fixture {
    _tmp: tempfile::TempDir,
    pub(crate) data: PathBuf,
    pub(crate) anima_dir: PathBuf,
}

pub(crate) fn fixture(base: &str, primary: &str, fallback_models: &[&str]) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().canonicalize().unwrap().join("data");
    let anima_dir = data.join("animas").join("hina");
    std::fs::create_dir_all(&anima_dir).unwrap();
    std::fs::write(anima_dir.join("IDENTITY.md"), "# hina\n").unwrap();
    std::fs::write(anima_dir.join("status.json"), r#"{"enabled": true}"#).unwrap();
    let config = json!({
        "locale": "ja",
        "credentials": {
            "proxy": {"type": "api_key", "api_key": "test-key", "base_url": base},
            // Fallback entries take the credential named after their provider (v1).
            "openai": {"type": "api_key", "api_key": "test-key", "base_url": base}
        },
        "animas": {"hina": {}},
        "anima_defaults": {
            "model": primary,
            "credential": "proxy",
            "max_tokens": 1024,
            "fallback_models": fallback_models,
        },
        "human_notification": {"enabled": false, "channels": [], "web_ui": false}
    });
    std::fs::write(
        data.join("config.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    std::fs::write(
        data.join("models.json"),
        json!({
            "openai/primary-model": {"context_window": 64000},
            "hosted_vllm/primary-model": {"context_window": 64000},
            "openai/fallback-model": {"context_window": 64000}
        })
        .to_string(),
    )
    .unwrap();
    Fixture {
        _tmp: tmp,
        data,
        anima_dir,
    }
}

pub(crate) fn spec(fx: &Fixture, trigger: &str) -> CycleSpec {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00+09:00").unwrap();
    CycleSpec {
        anima_dir: fx.anima_dir.clone(),
        data_dir: fx.data.clone(),
        prompt: "Check the board.".to_string(),
        trigger: trigger.to_string(),
        thread_id: "default".to_string(),
        prior_messages: Vec::new(),
        images: Vec::new(),
        message_intent: String::new(),
        model_config_override: None,
        idle_timeout: std::time::Duration::from_secs(120),
        deadline: None,
        interrupt: None,
        clock: None,
        fixed_now: Some(now),
        extra_env: Vec::new(),
    }
}

pub(crate) fn test_deps() -> CycleDeps {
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

fn prompt_log_lines(anima_dir: &Path) -> Vec<Value> {
    let raw = std::fs::read_to_string(anima_dir.join("prompt_logs/2026-12-20.jsonl")).unwrap();
    raw.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn heartbeat_cycle_runs_the_engine_and_logs_the_prompt() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let _env = DataEnv::new(&fx.data);

    let result = run_cycle_with(spec(&fx, "heartbeat"), test_deps())
        .await
        .unwrap();

    assert_eq!(result.action, "responded");
    assert_eq!(result.stop_kind, "normal");
    assert_eq!(result.reason, "");
    assert_eq!(result.summary, "primary-model says hi");
    assert_eq!(result.trigger, "heartbeat");
    assert_eq!(result.context_window, 64000);
    let usage = result.usage.expect("usage");
    assert_eq!(usage["input_tokens"], 120);
    assert_eq!(usage["output_tokens"], 7);

    let sent = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["messages"][0]["role"], "system");
    assert_eq!(
        sent[0]["messages"][0]["content"],
        "SYSTEM mode=a trigger=heartbeat"
    );

    let lines = prompt_log_lines(&fx.anima_dir);
    assert_eq!(lines.len(), 2, "request_start and request_end");
    assert_eq!(lines[0]["type"], "request_start");
    assert_eq!(lines[1]["type"], "request_end");
    assert_eq!(lines[0]["trigger"], "heartbeat");
    assert_eq!(lines[0]["model"], "openai/primary-model");
    assert_eq!(lines[0]["system_prompt"], "SYSTEM mode=a trigger=heartbeat");
    assert_eq!(lines[0]["user_message"], "Check the board.");
    assert_eq!(lines[0]["request_id"], lines[1]["request_id"]);
    assert!(!lines[0]["request_id"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn rate_limited_primary_retries_once_with_the_runtime_fallback_model() {
    let (base, bodies) = fake_llm("primary-model").await;
    // A 429 blocks the whole provider family (v1 rate guard), so the fallback must be another
    // family: a local OpenAI-compatible server falling back to the OpenAI family.
    let fx = fixture(
        &base,
        "hosted_vllm/primary-model",
        &["a:openai/fallback-model"],
    );
    let _env = DataEnv::new(&fx.data);

    let result = run_cycle_with(spec(&fx, "cron:daily"), test_deps())
        .await
        .unwrap();

    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "fallback-model says hi");
    let models: Vec<String> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|body| body["model"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(models.first().unwrap().ends_with("primary-model"));
    assert!(models.last().unwrap().ends_with("fallback-model"));

    let day = std::fs::read_dir(fx.anima_dir.join("activity_log"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<String>();
    let fallback_entry = day
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|entry| entry["type"] == "model_fallback")
        .expect("model_fallback activity entry");
    assert_eq!(fallback_entry["meta"]["phase"], "runtime_retry");
    assert_eq!(
        fallback_entry["meta"]["primary"],
        "hosted_vllm/primary-model"
    );
}

#[tokio::test]
async fn production_builder_sends_the_composed_system_prompt_end_to_end() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    std::fs::write(
        fx.anima_dir.join("IDENTITY.md"),
        "# hina\n\nI keep the team's release notes.\n",
    )
    .unwrap();
    let _env = DataEnv::new(&fx.data);
    let mut deps = CycleDeps::production();
    deps.mcp_launch = Some(McpLaunch::default());

    let result = run_cycle_with(spec(&fx, "heartbeat"), deps.clone())
        .await
        .unwrap();
    assert_eq!(result.action, "responded", "{result:?}");

    // The engine got exactly what the v1-compatible builder composes for this cycle.
    let sp = spec(&fx, "heartbeat");
    let expected = (deps.system_prompt)(&SystemPromptRequest {
        anima_dir: sp.anima_dir.clone(),
        data_dir: sp.data_dir.clone(),
        execution_mode: "a".to_string(),
        message: sp.prompt.clone(),
        trigger: sp.trigger.clone(),
        context_window: 64000,
        thread_id: sp.thread_id.clone(),
        shortterm_text: String::new(),
        clock: cycle_clock(&sp),
    })
    .unwrap();
    assert!(
        expected.contains("release notes"),
        "identity is in the prompt"
    );
    let sent = bodies.lock().unwrap();
    assert_eq!(sent.len(), 1);
    let messages = sent[0]["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], expected.as_str());

    // The prompt log recorded the same system prompt.
    let log_dir = fx.anima_dir.join("prompt_logs");
    let mut texts = Vec::new();
    for entry in std::fs::read_dir(&log_dir).unwrap() {
        texts.push(std::fs::read_to_string(entry.unwrap().path()).unwrap());
    }
    let start: Value = texts
        .iter()
        .flat_map(|t| t.lines())
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "request_start")
        .expect("request_start");
    assert_eq!(start["system_prompt"], expected.as_str());
}

#[test]
fn channel_and_sender_follow_v1() {
    assert_eq!(cycle_fallback_channel(""), "cycle");
    assert_eq!(cycle_fallback_channel("cron:daily"), "cron");
    assert_eq!(cycle_fallback_channel(":x"), "cycle");
    assert_eq!(cycle_fallback_channel("custom:thing"), "custom");
    assert_eq!(extract_sender("message:aoi"), "aoi");
    assert_eq!(extract_sender("heartbeat"), "heartbeat");
}

#[test]
fn run_request_maps_each_mode() {
    let fx = fixture("http://127.0.0.1:9/v1", "openai/primary-model", &[]);
    let spec = spec(&fx, "heartbeat");
    let deps = test_deps();
    for (letter, mode) in [
        ("a", Mode::A),
        ("s", Mode::S),
        ("c", Mode::C),
        ("x", Mode::X),
        ("y", Mode::Y),
    ] {
        let prepared = PreparedCyclePrompt {
            prompt: "p".into(),
            system_prompt: "s".into(),
            uses_chat_session: false,
            session_type: "heartbeat".into(),
            mode: letter.into(),
            context_window: 1000,
            tracker: crate::rt::engine::litellm::context::ContextTracker::new(
                "m", 0.5, 0.9, 0, 1000,
            ),
            prompt_log: new_session_context("heartbeat", "heartbeat", "default"),
            shortterm: crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
                &fx.anima_dir,
                "heartbeat",
                "default",
            ),
            shortterm_text: String::new(),
        };
        let model = ModelConfig {
            model: "m".into(),
            ..Default::default()
        };
        let mut spec = spec.clone();
        spec.prior_messages = vec![json!({"role": "user", "content": "earlier"})];
        spec.extra_env = vec![(
            crate::rt::internal_auth::ENV.to_string(),
            "anima-token".to_string(),
        )];
        let req = build_run_request(&spec, &model, &prepared, &deps).unwrap();
        assert_eq!(req.mode, mode);
        assert_eq!(req.cwd, fx.anima_dir);
        assert_eq!(req.anima, "hina");
        assert_eq!(req.prior_messages.len(), usize::from(mode == Mode::A));
        let env: std::collections::BTreeMap<_, _> = req.env.iter().cloned().collect();
        assert_eq!(env["ANIMAWORKS_REQUEST_ID"], prepared.prompt_log.request_id);
        assert_eq!(
            env["ANIMAWORKS_TOOL_SESSION_ID"],
            prepared.prompt_log.tool_session_id
        );
        assert_eq!(env[crate::rt::internal_auth::ENV], "anima-token");
    }
}

#[tokio::test]
async fn cycle_logs_one_token_usage_line_with_fake_usage() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let _env = DataEnv::new(&fx.data);

    let result = run_cycle_with(spec(&fx, "heartbeat"), test_deps())
        .await
        .unwrap();
    assert_eq!(result.action, "responded");

    let raw = std::fs::read_to_string(fx.anima_dir.join("token_usage/2026-12-20.jsonl")).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), 1);
    let entry: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(entry["ts"], "2026-12-20T10:00:00+09:00");
    assert_eq!(entry["model"], "openai/primary-model");
    assert_eq!(entry["trigger"], "heartbeat");
    assert_eq!(entry["mode"], "a");
    assert_eq!(entry["input_tokens"], 120);
    assert_eq!(entry["output_tokens"], 7);
    assert_eq!(entry["total_tokens"], 127);
    assert_eq!(entry["turns"], 0);
    assert!(entry["duration_ms"].as_i64().unwrap() >= 0);
    assert_eq!(entry["pricing_status"], "unknown");
    assert_eq!(entry["input_includes_cache"], false);
    for omitted in ["auth", "cache_read_tokens", "cache_write_tokens", "chains"] {
        assert!(
            !entry.as_object().unwrap().contains_key(omitted),
            "{omitted}"
        );
    }

    let prompt_lines = prompt_log_lines(&fx.anima_dir);
    let tools = prompt_lines[0]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool == "call_human"));
    let schemas = prompt_lines[0]["tool_schemas"].as_array().unwrap();
    assert!(
        schemas
            .iter()
            .any(|schema| schema["name"] == "meeting_board"
                && schema["description"].is_string()
                && schema["parameters"].is_object())
    );
    assert_eq!(bodies.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cycle_skips_when_monthly_token_budget_is_exceeded() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let _env = DataEnv::new(&fx.data);

    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["anima_defaults"]["token_budget_monthly"] = json!(100);
    std::fs::write(config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let usage_dir = fx.anima_dir.join("token_usage");
    std::fs::create_dir_all(&usage_dir).unwrap();
    std::fs::write(
        usage_dir.join("2026-12-19.jsonl"),
        "{\"ts\": \"2026-12-19T09:00:00+09:00\", \"model\": \"x\", \"trigger\": \"heartbeat\", \"mode\": \"a\", \"input_tokens\": 200, \"output_tokens\": 0, \"total_tokens\": 200}\n",
    )
    .unwrap();

    let result = run_cycle_with(spec(&fx, "heartbeat"), test_deps())
        .await
        .unwrap();
    assert_eq!(result.action, "skipped");
    assert_eq!(result.stop_kind, "budget_skipped");
    assert_eq!(
        result.summary,
        "Monthly token budget reached; LLM cycle skipped"
    );
    assert_eq!(result.trigger, "heartbeat");
    assert!(
        bodies.lock().unwrap().is_empty(),
        "no engine request is made"
    );
    assert!(
        !fx.anima_dir.join("prompt_logs/2026-12-20.jsonl").exists(),
        "prompt log is not written when skipped"
    );

    let activity =
        std::fs::read_to_string(fx.anima_dir.join("activity_log/2026-12-20.jsonl")).unwrap();
    let entry: Value = activity
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|entry| entry["type"] == "budget_exceeded")
        .expect("budget_exceeded activity");
    assert_eq!(entry["meta"]["budget"], 100);
    assert_eq!(entry["meta"]["consumed"], 200);
    assert_eq!(entry["meta"]["month"], "2026-12");
    assert_eq!(entry["meta"]["trigger"], "heartbeat");
    assert_eq!(
        std::fs::read_to_string(
            fx.anima_dir
                .join("state/token_budget_notifications/2026-12.notified")
        )
        .unwrap(),
        "2026-12-20T10:00:00+09:00\n"
    );
    let notification = std::fs::read_to_string(
        fx.anima_dir
            .join("state/background_notifications/token_budget_exceeded_2026-12.md"),
    )
    .unwrap();
    assert!(notification.contains("- budget: 100"));
    assert!(notification.contains("- consumed: 200"));
    assert!(notification.contains("- trigger: heartbeat"));
}

fn model_override(model: &str, mode: &str, credential: Option<&str>) -> ModelConfig {
    ModelConfig {
        model: model.to_string(),
        credential: credential.map(str::to_string),
        resolved_mode: Some(mode.to_string()),
        ..Default::default()
    }
}

fn deps_with_shortterm() -> CycleDeps {
    CycleDeps {
        system_prompt: Arc::new(|req: &SystemPromptRequest| {
            Ok(format!(
                "SYSTEM mode={} trigger={}\nSHORTTERM_BEGIN\n{}\nSHORTTERM_END",
                req.execution_mode, req.trigger, req.shortterm_text
            ))
        }),
        mcp_launch: Some(McpLaunch::default()),
    }
}

#[tokio::test]
async fn chat_cycle_injects_pending_shortterm_into_engine_system_prompt() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let state = json!({
        "session_id": "sdk-old",
        "timestamp": "2026-12-20T09:45:00+09:00",
        "trigger": "chat",
        "original_prompt": "earlier question",
        "accumulated_response": "earlier answer body",
        "tool_uses": [],
        "context_usage_ratio": 0.25,
        "turn_count": 1,
        "notes": ""
    });
    let shortterm_path = fx.anima_dir.join("shortterm/chat/session_state.json");
    std::fs::create_dir_all(shortterm_path.parent().unwrap()).unwrap();
    std::fs::write(&shortterm_path, state.to_string()).unwrap();
    let mut s = spec(&fx, "chat");
    s.model_config_override = Some(model_override("openai/primary-model", "A", Some("proxy")));

    let result = run_cycle_with(s, deps_with_shortterm()).await.unwrap();
    assert_eq!(result.action, "responded");
    let sent = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let system = sent[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("SHORTTERM_BEGIN"));
    assert!(system.contains("earlier question"));
    assert!(system.contains("earlier answer body"));
    assert!(system.contains("SHORTTERM_END"));

    let lines = prompt_log_lines(&fx.anima_dir);
    let logged_system = lines[0]["system_prompt"].as_str().unwrap();
    assert!(logged_system.contains("earlier answer body"));

    // Successful chat cycles archive the pending short-term state.
    assert!(!shortterm_path.exists());
    assert!(
        fx.anima_dir
            .join("shortterm/chat/archive/20261220_100000.json")
            .exists()
    );
}

#[tokio::test]
async fn heartbeat_clears_shortterm_and_every_engine_session_file() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let anima = &fx.anima_dir;
    let shortterm_dir = anima.join("shortterm/heartbeat");
    std::fs::create_dir_all(&shortterm_dir).unwrap();
    std::fs::write(
        shortterm_dir.join("session_state.json"),
        serde_json::json!({
            "session_id": "old",
            "timestamp": "2026-12-20T09:00:00+09:00",
            "trigger": "heartbeat",
            "original_prompt": "old prompt",
            "accumulated_response": "old response",
            "tool_uses": [],
            "context_usage_ratio": 0.1,
            "turn_count": 1,
            "notes": ""
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(shortterm_dir.join("session_state.md"), "old md").unwrap();
    std::fs::write(shortterm_dir.join("stream_checkpoint.json"), "{}").unwrap();
    let state_file = anima.join("state/current_session_heartbeat.json");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    std::fs::write(&state_file, r#"{"session_id":"sdk"}"#).unwrap();
    let codex_file = anima.join("shortterm/heartbeat/codex_thread_id.txt");
    let cursor_file = anima.join("shortterm/heartbeat/cursor_chat_id.txt");
    std::fs::create_dir_all(codex_file.parent().unwrap()).unwrap();
    std::fs::write(&codex_file, "codex").unwrap();
    std::fs::write(&cursor_file, "cursor").unwrap();
    let grok_file = anima.join("shortterm/heartbeat/default/grok_session_id.txt");
    let agy_file = anima.join("shortterm/heartbeat/default/agy_session_id.txt");
    std::fs::create_dir_all(grok_file.parent().unwrap()).unwrap();
    std::fs::write(&grok_file, "grok").unwrap();
    std::fs::write(&agy_file, "agy").unwrap();
    let mut s = spec(&fx, "heartbeat");
    s.model_config_override = Some(model_override("openai/primary-model", "A", Some("proxy")));

    let result = run_cycle_with(s, test_deps()).await.unwrap();
    assert_eq!(result.action, "responded");
    assert_eq!(bodies.lock().unwrap().len(), 1);
    assert!(!shortterm_dir.join("session_state.json").exists());
    assert!(!shortterm_dir.join("session_state.md").exists());
    assert!(!shortterm_dir.join("stream_checkpoint.json").exists());
    assert!(!state_file.exists());
    assert!(!codex_file.exists());
    assert!(!cursor_file.exists());
    assert!(!grok_file.exists());
    assert!(!agy_file.exists());
}

#[tokio::test]
async fn threshold_on_codex_engine_saves_handoff_and_clears_engine_session() {
    use std::os::unix::fs::PermissionsExt;

    let fx = fixture("http://127.0.0.1:9/v1", "codex/gpt-5", &[]);
    let bin_dir = fx._tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let fake_codex = bin_dir.join("fake-codex");
    std::fs::write(
        &fake_codex,
        "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"codex-tid\"}'\nprintf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"id\":\"a1\",\"type\":\"agent_message\",\"text\":\"codex done\"}}'\nprintf '%s\\n' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":120000,\"output_tokens\":1}}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_codex).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_codex, perms).unwrap();

    let mut s = spec(&fx, "chat");
    s.model_config_override = Some(model_override("codex/gpt-5", "C", Some("proxy")));
    s.idle_timeout = std::time::Duration::from_secs(10);
    s.extra_env = vec![
        (
            "ANIMAWORKS_CODEX_PATH".to_string(),
            fake_codex.to_string_lossy().into_owned(),
        ),
        (
            "HOME".to_string(),
            fx._tmp.path().to_string_lossy().into_owned(),
        ),
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
    ];

    let result = run_cycle_with(s, test_deps()).await.unwrap();
    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "codex done");
    assert_eq!(result.session_id.as_deref(), Some("codex-tid"));

    let shortterm = fx.anima_dir.join("shortterm/chat/session_state.json");
    assert!(shortterm.exists(), "handoff short-term saved");
    let state: Value = serde_json::from_str(&std::fs::read_to_string(&shortterm).unwrap()).unwrap();
    assert_eq!(state["session_id"], "codex-tid");
    assert_eq!(state["accumulated_response"], "codex done");
    assert_eq!(state["original_prompt"], "Check the board.");
    assert_eq!(state["trigger"], "chat");
    assert_eq!(state["context_usage_ratio"], 120000.0 / 128000.0);

    let codex_thread = fx.anima_dir.join("shortterm/chat/codex_thread_id.txt");
    assert!(
        !codex_thread.exists(),
        "threshold handoff clears the codex engine session"
    );
}
