//! `process_message_stream` normal path against the local fake LiteLLM endpoint.

use super::*;

use std::os::unix::fs::PermissionsExt;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::json;
use tokio::sync::{Barrier, Notify, mpsc};

use crate::rt::engine::StdinCommand;
use crate::rt::runtime::cycle::tests::{Fixture, fake_llm, fixture, spec, test_deps};

fn context(fx: &Fixture, thread_id: &str) -> ChatContext {
    let mut spec = spec(fx, "message:alice");
    spec.thread_id = thread_id.to_string();
    ChatContext::from_spec(spec)
}

fn message(content: &str, thread_id: &str) -> ChatMessage {
    ChatMessage {
        content: content.to_string(),
        display_message: None,
        from_person: "alice".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files: Vec::new(),
        intent: String::new(),
        thread_id: thread_id.to_string(),
        source: String::new(),
        voice_mode: false,
        model: None,
        effort: None,
    }
}

fn chat() -> Arc<AnimaChat> {
    Arc::new(AnimaChat::new(Arc::new(tokio::sync::Mutex::new(()))))
}

fn state_path(fx: &Fixture, thread_id: &str) -> PathBuf {
    fx.anima_dir
        .join("state")
        .join("conversations")
        .join(format!("{thread_id}.json"))
}

fn activity_entries(fx: &Fixture) -> Vec<Value> {
    let day = std::fs::read_dir(fx.anima_dir.join("activity_log"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<String>();
    day.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

async fn run_stream(
    fx: &Fixture,
    content: &str,
    thread_id: &str,
) -> (Vec<Value>, ChatContext, Arc<AnimaChat>) {
    let ctx = context(fx, thread_id);
    let chat = chat();
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let task_chat = chat.clone();
    let task_ctx = ctx.clone();
    let task_msg = message(content, thread_id);
    let handle = tokio::spawn(async move {
        process_message_stream_with(&task_chat, &task_ctx, task_msg, tx, test_deps(), false).await
    });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("chat stream timed out")
        .expect("chat task panicked");
    result.expect("chat stream succeeded");
    (chunks, ctx, chat)
}

fn set_server_config(fx: &Fixture, keepalive_interval: i64, chat_max_concurrency: i64) {
    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["server"] = json!({
        "keepalive_interval": keepalive_interval,
        "chat_max_concurrency": chat_max_concurrency,
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

/// Fake LiteLLM where the first request waits for `release` before streaming; later requests
/// answer immediately.
async fn gated_llm() -> (String, Arc<Notify>, Arc<Notify>) {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let entered_route = entered.clone();
    let release_route = release.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let entered = entered_route.clone();
            let release = release_route.clone();
            let calls = calls.clone();
            async move {
                if calls.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    entered.notify_one();
                    release.notified().await;
                }
                let model = body["model"].as_str().unwrap_or("").to_string();
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":format!("{model} says hi")},"finish_reason":"stop"}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
                    ),
                )
            }
        }),
    );
    (spawn_router(app).await, entered, release)
}

async fn collect_stream(
    mut rx: mpsc::Receiver<Value>,
    handle: tokio::task::JoinHandle<Result<()>>,
    already_collected: Vec<Value>,
) -> Vec<Value> {
    let mut chunks = already_collected;
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    let result = tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("chat stream timed out")
        .expect("chat task panicked");
    result.expect("chat stream succeeded");
    chunks
}

/// Fake LiteLLM for compression tests: non-streaming requests (helper one-shot calls) return a
/// JSON completion, while streaming requests answer like `fake_llm`.
async fn fake_compression_llm() -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    let bodies: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body.clone());
                if body["stream"].as_bool() == Some(true) {
                    let model = body["model"].as_str().unwrap_or("").to_string();
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({"choices":[{"delta":{"content":format!("{model} says hi")},"finish_reason":"stop"}]}),
                            json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
                        ),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {"role": "assistant", "content": "COMPRESSED SUMMARY"}
                            }],
                            "usage": {"prompt_tokens": 30, "completion_tokens": 4}
                        })),
                    )
                        .into_response()
                }
            }
        }),
    );
    (spawn_router(app).await, bodies)
}

#[tokio::test]
async fn chat_compresses_history_with_helper_llm_before_prompting() {
    let (base, bodies) = fake_compression_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let thread_id = "compress-thread";
    let state_file = state_path(&fx, thread_id);
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    let turns: Vec<Value> = (0..20)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "human" } else { "assistant" },
                "content": format!("old turn {i}"),
                "timestamp": format!("2026-12-20T09:{:02}:00+09:00", i),
                "token_estimate": 2000,
                "attachments": [],
                "tool_records": []
            })
        })
        .collect();
    std::fs::write(
        &state_file,
        json!({
            "anima_name": "hina",
            "turns": turns,
            "compressed_summary": "",
            "compressed_turn_count": 0,
            "last_finalized_turn_index": 8
        })
        .to_string(),
    )
    .unwrap();

    let (chunks, _ctx, _chat) = run_stream(&fx, "compress me", thread_id).await;
    let types: Vec<&str> = chunks
        .iter()
        .map(|chunk| chunk["type"].as_str().unwrap_or(""))
        .collect();
    let start = types
        .iter()
        .position(|t| *t == "compression_start")
        .unwrap();
    let end = types.iter().position(|t| *t == "compression_end").unwrap();
    let text = types.iter().position(|t| *t == "text_delta").unwrap();
    assert!(start < end, "{types:?}");
    assert!(end < text, "{types:?}");
    assert_eq!(types.last(), Some(&"cycle_done"), "{types:?}");

    let bodies = bodies.lock().unwrap().clone();
    let compression_calls: Vec<&Value> = bodies
        .iter()
        .filter(|body| body["stream"].as_bool() != Some(true))
        .collect();
    assert_eq!(compression_calls.len(), 1, "{bodies:?}");
    assert_eq!(compression_calls[0]["messages"][1]["role"], "user");
    assert!(
        compression_calls[0]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("old turn 0"),
        "{:?}",
        compression_calls[0]
    );

    let raw = std::fs::read_to_string(&state_file).unwrap();
    let saved: Value = serde_json::from_str(&raw).unwrap();
    let keys: Vec<&str> = saved
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec![
            "anima_name",
            "turns",
            "compressed_summary",
            "compressed_turn_count",
            "last_finalized_turn_index"
        ],
        "{raw}"
    );
    assert_eq!(saved["compressed_summary"], "COMPRESSED SUMMARY");
    assert_eq!(saved["compressed_turn_count"], 5);
    assert_eq!(saved["last_finalized_turn_index"], 3);
    let kept = saved["turns"].as_array().unwrap();
    assert_eq!(kept.len(), 17, "{}", saved["turns"]);
    assert_eq!(kept[0]["content"], "old turn 5");
    assert_eq!(kept[14]["content"], "old turn 19");
    assert_eq!(kept[15]["role"], "human");
    assert_eq!(kept[15]["content"], "compress me");
    assert_eq!(kept[16]["role"], "assistant");
    assert_eq!(kept[16]["content"], "primary-model says hi");
    let turn_keys: Vec<&str> = kept[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        turn_keys,
        vec![
            "role",
            "content",
            "timestamp",
            "token_estimate",
            "attachments",
            "tool_records"
        ]
    );
}

#[test]
fn chat_max_concurrency_clamps_to_v1_valid_integer_range() {
    for value in [1, 2, 10] {
        assert_eq!(normalize_chat_max_concurrency(value), value as usize);
    }
    for value in [i64::MIN, -1, 0, 11, i64::MAX] {
        assert_eq!(normalize_chat_max_concurrency(value), 1);
    }
}

#[tokio::test]
async fn chat_emits_quiet_keepalive_while_slot_is_quiet() {
    let (base, entered, release) = gated_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_server_config(&fx, 1, 1);
    let ctx = context(&fx, "quiet-thread");
    let chat = chat();
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let task_chat = chat.clone();
    let task_ctx = ctx.clone();
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &task_chat,
            &task_ctx,
            message("quiet request", "quiet-thread"),
            tx,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("chat cycle reached fake llm");
    let keepalive = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("quiet keepalive within interval")
        .expect("chat channel open");
    assert_eq!(keepalive["type"], "keepalive", "{keepalive}");
    assert!(keepalive.get("queued").is_none(), "{keepalive}");
    assert!(
        keepalive["elapsed_s"].as_f64().unwrap() >= 0.9,
        "{keepalive}"
    );
    release.notify_one();
    let chunks = collect_stream(rx, handle, vec![keepalive]).await;
    assert_eq!(chunks.last().unwrap()["type"], "cycle_done", "{chunks:?}");
    assert!(
        chunks.iter().any(|chunk| chunk["type"] == "text_delta"),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn chat_queues_with_keepalive_on_the_animas_slot() {
    let (base, entered, release) = gated_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_server_config(&fx, 1, 1);

    let chat_a = chat();
    let chat_b = Arc::clone(&chat_a);
    let ctx_a = context(&fx, "slot-a");
    let (tx_a, rx_a) = mpsc::channel::<Value>(32);
    let handle_a = tokio::spawn(async move {
        process_message_stream_with(
            &chat_a,
            &ctx_a,
            message("first request", "slot-a"),
            tx_a,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("first chat reached fake llm");

    // Another thread of the same anima waits for the anima's one slot and emits the
    // supervisor's queued keepalive.
    let ctx_b = context(&fx, "slot-b");
    let (tx_b, mut rx_b) = mpsc::channel::<Value>(32);
    let handle_b = tokio::spawn(async move {
        process_message_stream_with(
            &chat_b,
            &ctx_b,
            message("second request", "slot-b"),
            tx_b,
            test_deps(),
            false,
        )
        .await
    });
    let waiting = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
        .await
        .expect("slot wait notice")
        .expect("chat channel open");
    assert_eq!(waiting, json!({"type": "slot_wait", "waiting": true}));
    let queued = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
        .await
        .expect("queued keepalive within interval")
        .expect("chat channel open");
    assert_eq!(queued["type"], "keepalive", "{queued}");
    assert_eq!(queued["queued"], true, "{queued}");
    assert!(queued["elapsed_s"].as_f64().unwrap() >= 0.9, "{queued}");

    release.notify_one();
    let (chunks_a, chunks_b) = tokio::join!(
        collect_stream(rx_a, handle_a, Vec::new()),
        collect_stream(rx_b, handle_b, vec![queued.clone()])
    );
    assert_eq!(
        chunks_a.last().unwrap()["type"],
        "cycle_done",
        "{chunks_a:?}"
    );
    assert_eq!(
        chunks_b.last().unwrap()["type"],
        "cycle_done",
        "{chunks_b:?}"
    );
    assert!(
        !chunks_a
            .iter()
            .any(|chunk| chunk["type"] == "keepalive" && chunk["queued"] == true),
        "first slot holder must not see queued keepalives: {chunks_a:?}"
    );
    assert!(chunks_b.contains(&json!({"type": "slot_wait", "waiting": false})));
    assert!(!chunks_a.iter().any(|chunk| chunk["type"] == "slot_wait"));
}

#[tokio::test]
async fn chat_max_concurrency_two_runs_two_threads_concurrently() {
    let barrier = Arc::new(Barrier::new(2));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                let model = body["model"].as_str().unwrap_or("").to_string();
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":format!("{model} says hi")},"finish_reason":"stop"}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
                    ),
                )
            }
        }),
    );
    let base = spawn_router(app).await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_server_config(&fx, 1, 2);

    let mut joins = Vec::new();
    for thread in ["parallel-a", "parallel-b"] {
        let chat = chat();
        let ctx = context(&fx, thread);
        let (tx, mut rx) = mpsc::channel::<Value>(32);
        let handle = tokio::spawn(async move {
            process_message_stream_with(
                &chat,
                &ctx,
                message("parallel request", thread),
                tx,
                test_deps(),
                false,
            )
            .await
        });
        let collect = tokio::spawn(async move {
            let mut chunks = Vec::new();
            while let Some(chunk) = rx.recv().await {
                chunks.push(chunk);
            }
            handle.await.expect("chat task panicked").expect("chat ok");
            chunks
        });
        joins.push(collect);
    }
    for join in joins {
        let chunks = tokio::time::timeout(Duration::from_secs(30), join)
            .await
            .expect("parallel chat timed out")
            .expect("collect task panicked");
        assert_eq!(chunks.last().unwrap()["type"], "cycle_done", "{chunks:?}");
    }
}

#[tokio::test]
async fn plain_chat_streams_text_and_persists_both_turns() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let thread_id = "thread-1";
    let journal = StreamingJournal::with_clock_arc(
        &fx.anima_dir,
        "chat",
        thread_id,
        Arc::new(|| chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00+09:00").unwrap()),
    );
    let journal_path = journal.journal_path().to_path_buf();
    let _ = crate::rt::runtime::journal::capture::take_finalized();

    let (chunks, _ctx, chat) = run_stream(&fx, "hello hina", thread_id).await;
    let types: Vec<&str> = chunks
        .iter()
        .map(|chunk| chunk["type"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        types,
        vec!["text_delta", "context_update", "cycle_done"],
        "{chunks:?}"
    );
    let text: String = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "text_delta")
        .map(|chunk| chunk["text"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(text, "primary-model says hi");
    let done = chunks.last().unwrap();
    assert_eq!(done["cycle_result"]["summary"], "primary-model says hi");
    assert!(chat.active_conversation(thread_id).await.is_none());

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[0]["role"], "human");
    assert_eq!(turns[0]["content"], "hello hina");
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], "primary-model says hi");

    let entries = activity_entries(&fx);
    let types: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["type"].as_str())
        .collect();
    let received = types
        .iter()
        .position(|entry_type| *entry_type == "message_received")
        .expect("message_received");
    let sent = types
        .iter()
        .position(|entry_type| *entry_type == "response_sent")
        .expect("response_sent");
    assert!(received < sent, "{types:?}");
    let received_entry = entries
        .iter()
        .find(|entry| entry["type"] == "message_received")
        .unwrap();
    assert_eq!(received_entry["origin"], "human");
    assert_eq!(received_entry["meta"]["from_type"], "human");
    assert_eq!(received_entry["meta"]["thread_id"], thread_id);
    let response_entry = entries
        .iter()
        .find(|entry| entry["type"] == "response_sent")
        .unwrap();
    assert_eq!(response_entry["channel"], "chat");
    assert_eq!(response_entry["meta"]["thread_id"], thread_id);

    assert!(!journal_path.exists(), "journal removed after finalize");
    let finalized = crate::rt::runtime::journal::capture::take_finalized();
    assert_eq!(finalized.len(), 1);
    assert!(finalized[0].contains("\"ev\":\"done\""), "{}", finalized[0]);
    assert!(
        finalized[0].contains("primary-model says hi"),
        "{}",
        finalized[0]
    );
}

async fn spawn_router(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}/v1")
}

async fn fake_tool_llm(path: PathBuf) -> String {
    let args = serde_json::to_string(&json!({"path": path.to_string_lossy()})).unwrap();
    let tool_body = format!(
        "data: {}\n\n",
        json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"call_read","type":"function",
            "function":{"name":"Read","arguments":args}
        }]},"finish_reason":"tool_calls"}]})
    ) + &format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}})
    );
    let final_body = [
        format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":"final "},"finish_reason":null}]})
        ),
        format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]})
        ),
        format!(
            "data: {}\n\n",
            json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7}})
        ),
        "data: [DONE]\n\n".to_string(),
    ]
    .join("");
    let calls = Arc::new(AtomicUsize::new(0));
    let handler_calls = calls.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let calls = handler_calls.clone();
            let tool_body = tool_body.clone();
            let final_body = final_body.clone();
            async move {
                let index = calls.fetch_add(1, AtomicOrdering::SeqCst);
                let body = if index == 0 { tool_body } else { final_body };
                (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], body)
            }
        }),
    );
    spawn_router(app).await
}

#[tokio::test]
async fn tool_call_streams_tool_chunks_and_stores_tool_record() {
    // Create the fixture first, but point its fake server at a tool-call endpoint.
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    std::fs::write(fx.anima_dir.join("permissions.md"), "# Permissions\n").unwrap();
    let tool_file = fx.anima_dir.join("hello.txt");
    std::fs::write(&tool_file, "hello from chat tool").unwrap();
    let tool_base = fake_tool_llm(tool_file).await;
    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["credentials"]["proxy"]["base_url"] = json!(tool_base.clone());
    config["credentials"]["openai"]["base_url"] = json!(tool_base);
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let thread_id = "tool-thread";
    let journal = StreamingJournal::with_clock_arc(
        &fx.anima_dir,
        "chat",
        thread_id,
        Arc::new(|| chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00+09:00").unwrap()),
    );
    let journal_path = journal.journal_path().to_path_buf();
    let _ = crate::rt::runtime::journal::capture::take_finalized();

    let (chunks, _ctx, _chat) = run_stream(&fx, "read the file", thread_id).await;
    let tool_start = chunks
        .iter()
        .find(|chunk| chunk["type"] == "tool_start")
        .expect("tool_start chunk");
    assert_eq!(tool_start["tool_name"], "Read");
    let tool_end = chunks
        .iter()
        .find(|chunk| chunk["type"] == "tool_end")
        .expect("tool_end chunk");
    assert_eq!(tool_end["tool_name"], "Read");
    let start_index = chunks
        .iter()
        .position(|c| c["type"] == "tool_start")
        .unwrap();
    let end_index = chunks.iter().position(|c| c["type"] == "tool_end").unwrap();
    let done_index = chunks
        .iter()
        .position(|c| c["type"] == "cycle_done")
        .unwrap();
    assert!(start_index < end_index && end_index < done_index);
    let text: String = chunks
        .iter()
        .filter(|chunk| chunk["type"] == "text_delta")
        .map(|chunk| chunk["text"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(text, "final answer");
    let done = chunks.last().unwrap();
    assert_eq!(done["cycle_result"]["summary"], "final answer");

    assert!(!journal_path.exists(), "journal removed after finalize");
    let finalized = crate::rt::runtime::journal::capture::take_finalized();
    assert_eq!(finalized.len(), 1);
    assert!(
        finalized[0].contains("\"ev\":\"tool_start\"")
            && finalized[0].contains("\"tool\":\"Read\""),
        "{}",
        finalized[0]
    );
    assert!(
        finalized[0].contains("\"ev\":\"tool_end\"") && finalized[0].contains("\"ev\":\"done\""),
        "{}",
        finalized[0]
    );

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    let records = turns[1]["tool_records"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{saved}");
    assert_eq!(records[0]["tool_name"], "Read");
    assert_eq!(records[0]["tool_id"], "call_read");
    assert_eq!(records[0]["is_error"], false);
}

#[test]
fn chat_context_from_lane_ctx_carries_v1_chat_child_env_without_root() {
    let auth = Arc::new(InternalAuth::from_secret([7; 32]));
    let lane = LaneCtx {
        anima: "hina".to_string(),
        anima_dir: PathBuf::from("/tmp/aw-chat-test/animas/hina"),
        data_dir: PathBuf::from("/tmp/aw-chat-test"),
        clock: Arc::new(crate::rt::state::now_local),
        run_cycle: Arc::new(|_| {
            Box::pin(async {
                Ok::<_, anyhow::Error>(crate::rt::runtime::cycle::CycleResult::default())
            })
        }),
        internal_auth: Some(Arc::clone(&auth)),
    };
    let role_key = crate::rt::settings_store::PROCESS_ROLE_ENV;
    let ctx = ChatContext::from_lane_ctx(&lane);
    assert!(ctx.internal_auth.is_some());
    assert_eq!(
        ctx.spec.extra_env,
        vec![
            (
                crate::rt::internal_auth::ENV.to_string(),
                auth.token_for_anima("hina")
            ),
            (role_key.to_string(), "anima".to_string()),
        ]
    );
    assert_eq!(
        ctx.spec
            .extra_env
            .iter()
            .filter(|(key, _)| key == role_key)
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>(),
        vec!["anima"]
    );

    let mut no_auth = lane.clone();
    no_auth.internal_auth = None;
    let ctx = ChatContext::from_lane_ctx(&no_auth);
    assert_eq!(
        ctx.spec.extra_env,
        vec![(role_key.to_string(), "anima".to_string())]
    );

    // A chat run clones the lane spec for the cycle; the child env stays attached.
    let mut run_spec = ctx.spec.clone();
    run_spec.prompt = "hello".to_string();
    run_spec.thread_id = "thread-1".to_string();
    assert_eq!(
        run_spec.extra_env,
        vec![(role_key.to_string(), "anima".to_string())]
    );
}

#[tokio::test]
async fn dropped_receiver_still_finishes_and_writes_conversation() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let thread_id = "dropped-thread";
    let ctx = context(&fx, thread_id);
    let chat = chat();
    let (tx, rx) = mpsc::channel::<Value>(1);
    drop(rx);
    let task_chat = chat.clone();
    let task_ctx = ctx.clone();
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &task_chat,
            &task_ctx,
            message("anyone there?", thread_id),
            tx,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("dropped receiver stream timed out")
        .expect("chat task panicked")
        .expect("chat stream succeeded");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[0]["content"], "anyone there?");
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], "primary-model says hi");
    assert!(
        activity_entries(&fx)
            .iter()
            .any(|entry| entry["type"] == "response_sent")
    );
}

fn set_model_mode(fx: &Fixture, mode: &str) {
    let path = fx.data.join("models.json");
    let mut models: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    models["openai/primary-model"]["mode"] = json!(mode);
    std::fs::write(&path, serde_json::to_string(&models).unwrap()).unwrap();
}

#[tokio::test]
async fn compact_session_mode_a_saves_shortterm_and_logs_v1_result() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let conversation = fx.anima_dir.join("state/conversation.json");
    std::fs::create_dir_all(conversation.parent().unwrap()).unwrap();
    std::fs::write(
        &conversation,
        json!({
            "anima_name": "hina",
            "turns": [
                {"role": "human", "content": "first question", "timestamp": "2026-12-20T09:50:00+09:00"},
                {"role": "assistant", "content": "first answer", "timestamp": "2026-12-20T09:51:00+09:00"},
                {"role": "human", "content": "second question", "timestamp": "2026-12-20T09:52:00+09:00"},
                {"role": "assistant", "content": "second answer", "timestamp": "2026-12-20T09:53:00+09:00"}
            ],
            "compressed_summary": "earlier compacted context",
            "compressed_turn_count": 2,
            "last_finalized_turn_index": 0
        })
        .to_string(),
    )
    .unwrap();
    let chat = chat();
    let (mode, ok) = chat
        .compact_session(&context(&fx, "default"), "default")
        .await;
    assert_eq!((mode.as_str(), ok), ("a", true));

    let shortterm: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.anima_dir.join("shortterm/chat/session_state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        shortterm["accumulated_response"],
        "earlier compacted context\nassistant: first answer\nhuman: second question\nassistant: second answer"
    );
    assert_eq!(shortterm["trigger"], "manual_compaction");
    assert_eq!(shortterm["notes"], "Saved during manual compaction");
    assert_eq!(shortterm["timestamp"], "2026-12-20T10:00:00+09:00");

    let entry = activity_entries(&fx)
        .into_iter()
        .find(|entry| entry["type"] == "manual_compaction")
        .expect("manual_compaction activity");
    assert_eq!(
        entry["summary"],
        "Session compaction completed (mode=a, thread=default)"
    );
    let meta = &entry["meta"];
    assert_eq!(meta["mode"], "a");
    assert_eq!(meta["thread_id"], "default");
    assert_eq!(meta["session_type"], "chat");
    assert_eq!(meta["compression_performed"], false);
    assert_eq!(meta["compression_status"], "skipped");
    assert_eq!(meta["raw_turns_before"], 4);
    assert_eq!(meta["raw_turns_after"], 4);
    assert_eq!(meta["shortterm_saved"], true);
    assert_eq!(meta["engine_session_cleared"], false);
    assert_eq!(meta["engine"], Value::Null);
    assert_eq!(meta["finalized"], false);
}

#[tokio::test]
async fn compact_session_clears_engine_session_by_resolved_mode() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_model_mode(&fx, "c");
    let conversation = state_path(&fx, "thread-1");
    std::fs::create_dir_all(conversation.parent().unwrap()).unwrap();
    std::fs::write(
        &conversation,
        json!({
            "anima_name": "hina",
            "turns": [],
            "compressed_summary": "thread summary",
            "compressed_turn_count": 1,
            "last_finalized_turn_index": 0
        })
        .to_string(),
    )
    .unwrap();
    let codex = fx
        .anima_dir
        .join("shortterm/chat/thread-1/codex_thread_id.txt");
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    std::fs::write(&codex, "codex-session").unwrap();
    let chat = chat();
    let (mode, ok) = chat
        .compact_session(&context(&fx, "thread-1"), "thread-1")
        .await;
    assert_eq!((mode.as_str(), ok), ("c", true));
    assert!(!codex.exists(), "codex session cleared");
    let entry = activity_entries(&fx)
        .into_iter()
        .find(|entry| entry["type"] == "manual_compaction")
        .expect("manual_compaction activity");
    assert_eq!(
        entry["summary"],
        "Session compaction completed (mode=c, thread=thread-1)"
    );
    assert_eq!(entry["meta"]["engine"], "codex");
    assert_eq!(entry["meta"]["engine_session_cleared"], true);
    assert_eq!(entry["meta"]["shortterm_saved"], true);
    assert_eq!(entry["meta"]["compression_status"], "skipped");
    assert_eq!(
        serde_json::from_str::<Value>(
            &std::fs::read_to_string(
                fx.anima_dir
                    .join("shortterm/chat/thread-1/session_state.json")
            )
            .unwrap()
        )
        .unwrap()["accumulated_response"],
        "thread summary"
    );
    assert_eq!(engine_for_mode("d"), Some("cursor"));
    assert_eq!(engine_for_mode("s"), Some("agent_sdk"));
    assert_eq!(engine_for_mode("x"), Some("grok"));
    assert_eq!(engine_for_mode("y"), Some("agy"));
    assert_eq!(engine_for_mode("a"), None);
}

#[tokio::test]
async fn compact_session_mode_s_extracts_context_and_clears_claude_session() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_model_mode(&fx, "s");
    let log = fx.anima_dir.join("activity_log/2026-12-20.jsonl");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let entries = [
        json!({
            "ts": "2026-12-20T09:00:00+09:00",
            "type": "message_received",
            "content": "mode s question",
            "channel": "chat",
            "meta": {"from_type": "human", "thread_id": "default"},
            "ctx": "chat"
        }),
        json!({
            "ts": "2026-12-20T09:00:03+09:00",
            "type": "response_sent",
            "content": "mode s answer",
            "channel": "chat",
            "meta": {"thread_id": "default"},
            "ctx": "chat"
        }),
    ];
    std::fs::write(
        &log,
        format!(
            "{}\n",
            entries
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        ),
    )
    .unwrap();
    let claude = fx.anima_dir.join("state/current_session_chat.json");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::fs::write(&claude, r#"{"session_id":"sdk-1"}"#).unwrap();
    let chat = chat();
    let (mode, ok) = chat
        .compact_session(&context(&fx, "default"), "default")
        .await;
    assert_eq!((mode.as_str(), ok), ("s", true));
    assert!(!claude.exists(), "claude session cleared");
    let shortterm: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.anima_dir.join("shortterm/chat/session_state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(shortterm["trigger"], "manual_compaction");
    assert_eq!(shortterm["original_prompt"], "mode s question");
    assert_eq!(
        shortterm["accumulated_response"],
        "user: mode s question\nassistant: mode s answer"
    );
    assert_eq!(
        shortterm["notes"],
        "Auto-extracted from activity_log (session discarded)"
    );
    let entry = activity_entries(&fx)
        .into_iter()
        .find(|entry| entry["type"] == "manual_compaction")
        .expect("manual_compaction activity");
    assert_eq!(
        entry["summary"],
        "Session compaction completed (mode=s, thread=default)"
    );
    assert_eq!(entry["meta"]["mode"], "s");
    assert_eq!(entry["meta"]["thread_id"], "default");
    assert_eq!(entry["meta"]["session_type"], "chat");
    assert_eq!(entry["meta"]["mode_s_ok"], true);
    assert!(entry["meta"].get("compression_status").is_none());
}

/// v1 has one `TaskRunnerSupervisor` (and `_chat_semaphore`) per anima runner process: another
/// anima's chat does not wait for this anima's slot.
#[tokio::test]
async fn chat_slot_is_per_anima() {
    let (base, entered, release) = gated_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    set_server_config(&fx, 1, 1);

    let chat_a = chat();
    let ctx_a = context(&fx, "slot-a");
    let (tx_a, rx_a) = mpsc::channel::<Value>(32);
    let handle_a = tokio::spawn(async move {
        process_message_stream_with(
            &chat_a,
            &ctx_a,
            message("first request", "slot-a"),
            tx_a,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("first chat reached fake llm");

    let chat_b = chat();
    let ctx_b = context(&fx, "slot-b");
    let (tx_b, rx_b) = mpsc::channel::<Value>(32);
    let handle_b = tokio::spawn(async move {
        process_message_stream_with(
            &chat_b,
            &ctx_b,
            message("second request", "slot-b"),
            tx_b,
            test_deps(),
            false,
        )
        .await
    });
    // The second anima finishes while the first still holds its own slot (the fake LLM only
    // gates the first call).
    let chunks_b = tokio::time::timeout(
        Duration::from_secs(30),
        collect_stream(rx_b, handle_b, Vec::new()),
    )
    .await
    .expect("second anima did not wait for the first anima's slot");
    assert!(
        !chunks_b
            .iter()
            .any(|chunk| chunk["type"] == "keepalive" && chunk["queued"] == true),
        "second anima queued: {chunks_b:?}"
    );
    assert_eq!(
        chunks_b.last().unwrap()["type"],
        "cycle_done",
        "{chunks_b:?}"
    );
    release.notify_one();
    let chunks_a = collect_stream(rx_a, handle_a, Vec::new()).await;
    assert_eq!(
        chunks_a.last().unwrap()["type"],
        "cycle_done",
        "{chunks_a:?}"
    );
}

/// v1 `resolve_chat_max_concurrency` (`core/config/schemas.py` 593-637).
#[test]
fn chat_limit_resolves_status_override_like_v1() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let anima = data.join("animas").join("a");
    std::fs::create_dir_all(&anima).unwrap();
    let resolve = || crate::rt::runtime::chat::resolve_chat_max_concurrency(&anima, &data);
    // No config.json, no status.json: 1.
    assert_eq!(resolve(), 1);
    std::fs::write(
        data.join("config.json"),
        r#"{"server": {"chat_max_concurrency": 3}}"#,
    )
    .unwrap();
    assert_eq!(resolve(), 3);
    for (status, want) in [
        (r#"{"chat_max_concurrency": 2}"#, 2),
        (r#"{"chat_max_concurrency": 10}"#, 10),
        (r#"{"chat_max_concurrency": 11}"#, 3),
        (r#"{"chat_max_concurrency": 0}"#, 3),
        (r#"{"chat_max_concurrency": 2.0}"#, 3),
        (r#"{"chat_max_concurrency": true}"#, 3),
        (r#"{"chat_max_concurrency": "2"}"#, 3),
        (r#"{"enabled": true}"#, 3),
        (r#"[1, 2]"#, 3),
        ("not json", 3),
    ] {
        std::fs::write(anima.join("status.json"), status).unwrap();
        assert_eq!(resolve(), want, "{status}");
    }
}

#[test]
fn interrupted_turn_text_follows_v1() {
    assert_eq!(
        interrupted_assistant_text(""),
        t("anima.response_interrupted", &[])
    );
    assert_eq!(
        interrupted_assistant_text("partial"),
        format!("partial{}", t("anima.response_interrupted_prefix", &[]))
    );
    assert!(t("anima.response_interrupted_prefix", &[]).starts_with('\n'));
}

#[tokio::test]
async fn failure_inside_the_run_answers_error_chunk_and_saves_interrupted_turn() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let thread_id = "thread-err";
    // A directory where the journal file goes makes the journal open fail inside the run
    // (v1 `journal.open` raising inside the `try`).
    let journal = StreamingJournal::with_clock_arc(
        &fx.anima_dir,
        "chat",
        thread_id,
        Arc::new(|| chrono::DateTime::parse_from_rfc3339("2026-12-20T10:00:00+09:00").unwrap()),
    );
    std::fs::create_dir_all(journal.journal_path()).unwrap();

    let (chunks, _ctx, chat) = run_stream(&fx, "hello hina", thread_id).await;
    assert_eq!(
        chunks,
        vec![json!({"type": "error", "code": "STREAM_ERROR", "message": "Internal error"})],
        "{chunks:?}"
    );
    assert!(chat.active_conversation(thread_id).await.is_none());

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], t("anima.response_interrupted", &[]));

    let entries = activity_entries(&fx);
    let error = entries
        .iter()
        .find(|entry| entry["type"] == "error")
        .expect("error activity");
    let keys: Vec<&str> = error["meta"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["phase", "error_code", "error", "thread_id"]);
    assert_eq!(error["meta"]["phase"], "process_message_stream");
    assert_eq!(error["meta"]["error_code"], "STREAM_ERROR");
    assert_eq!(error["meta"]["thread_id"], thread_id);
    assert_eq!(
        error["summary"],
        t("anima.process_stream_error", &[("exc", "OSError")])
    );
}

#[test]
fn chat_cycle_isolated_follows_v1() {
    let result = |v: Value| v.as_object().unwrap().clone();
    let (ok, meta) = chat_cycle_isolated(
        &result(
            json!({"trigger": "message:alice", "session_type": "chat", "thread_id": "t1", "request_id": "r", "tool_session_id": ""}),
        ),
        "message:alice",
        "t1",
    );
    assert!(ok);
    assert_eq!(
        Value::Object(meta),
        json!({"expected_trigger": "message:alice", "actual_trigger": "message:alice", "actual_session_type": "chat", "expected_thread_id": "t1", "actual_thread_id": "t1", "request_id": "r", "tool_session_id": ""})
    );
    // Missing session type resolves from the trigger; missing thread id falls back to ours.
    let (ok, meta) = chat_cycle_isolated(
        &result(json!({"trigger": "message:alice"})),
        "message:alice",
        "t1",
    );
    assert!(ok, "{meta:?}");
    for (cycle, why) in [
        (
            json!({"trigger": "heartbeat", "thread_id": "t1"}),
            "heartbeat trigger",
        ),
        (
            json!({"trigger": "message:alice", "thread_id": "t2"}),
            "other thread",
        ),
        (
            json!({"trigger": "message:alice", "session_type": "task", "thread_id": "t1"}),
            "task session",
        ),
        (
            json!({"trigger": "message:bob", "thread_id": "t1"}),
            "other person",
        ),
    ] {
        let (ok, meta) = chat_cycle_isolated(&result(cycle), "message:alice", "t1");
        assert!(!ok, "{why}: {meta:?}");
    }
    let (_, meta) = chat_cycle_isolated(
        &result(json!({"trigger": "heartbeat"})),
        "message:alice",
        "t1",
    );
    assert_eq!(meta["actual_session_type"], "heartbeat");
    assert_eq!(meta["actual_thread_id"], "t1");
}

#[tokio::test]
async fn chat_answers_bootstrap_busy_while_bootstrap_runs() {
    let (base, entered, release) = gated_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let state_file = fx.anima_dir.join("state/bootstrap_state.json");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    std::fs::write(
        &state_file,
        json!({"version": 1, "state": "running", "mode": "interactive"}).to_string(),
    )
    .unwrap();

    let chat = chat();
    let ctx = context(&fx, "boot-thread");
    let (tx_first, rx_first) = mpsc::channel::<Value>(32);
    let first_chat = chat.clone();
    let first_ctx = ctx.clone();
    let first = tokio::spawn(async move {
        process_message_stream_with(
            &first_chat,
            &first_ctx,
            message("first", "boot-thread"),
            tx_first,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("first chat reached fake llm");

    let second_chat = chat.clone();
    let second_ctx = ctx.clone();
    let (tx_second, mut rx_second) = mpsc::channel::<Value>(32);
    let second = tokio::spawn(async move {
        process_message_stream_with(
            &second_chat,
            &second_ctx,
            message("second", "boot-thread"),
            tx_second,
            test_deps(),
            false,
        )
        .await
    });
    let busy = tokio::time::timeout(Duration::from_secs(5), rx_second.recv())
        .await
        .expect("bootstrap busy chunk arrives without waiting for the lock")
        .expect("stream has a chunk");
    assert_eq!(busy["type"], "bootstrap_busy", "{busy}");
    assert_eq!(busy["message"], t("anima.initializing", &[]), "{busy}");
    assert!(
        tokio::time::timeout(Duration::from_secs(5), rx_second.recv())
            .await
            .expect("stream ends")
            .is_none(),
        "bootstrap_busy is the only chunk"
    );
    tokio::time::timeout(Duration::from_secs(30), second)
        .await
        .expect("second chat finishes")
        .expect("second chat task")
        .expect("second chat ok");

    release.notify_one();
    let chunks = collect_stream(rx_first, first, Vec::new()).await;
    assert_eq!(chunks.last().unwrap()["type"], "cycle_done", "{chunks:?}");
    assert!(
        !chunks.iter().any(|chunk| chunk["interrupted"] == true),
        "{chunks:?}"
    );
}

#[tokio::test]
async fn chat_sync_compat_waits_for_bootstrap_lock() {
    let (base, entered, release) = gated_llm().await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let state_file = fx.anima_dir.join("state/bootstrap_state.json");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    std::fs::write(
        &state_file,
        json!({"version": 1, "state": "running", "mode": "interactive"}).to_string(),
    )
    .unwrap();

    let chat = chat();
    let ctx = context(&fx, "sync-boot");
    let first_chat = chat.clone();
    let first_ctx = ctx.clone();
    let first = tokio::spawn(async move {
        super::process_message_with_deps(
            &first_chat,
            &first_ctx,
            message("first", "sync-boot"),
            test_deps(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("first sync chat reached fake llm");

    let second_chat = chat.clone();
    let second_ctx = ctx.clone();
    let second = tokio::spawn(async move {
        super::process_message_with_deps(
            &second_chat,
            &second_ctx,
            message("second", "sync-boot"),
            test_deps(),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !second.is_finished(),
        "sync-compatible chat must wait for the bootstrap lock instead of bootstrap_busy"
    );
    release.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(30), first)
        .await
        .expect("first finished")
        .expect("first task")
        .expect("first result");
    let second = tokio::time::timeout(Duration::from_secs(30), second)
        .await
        .expect("second finished")
        .expect("second task")
        .expect("second result");
    assert_eq!(first["summary"], "primary-model says hi");
    assert_eq!(second["summary"], "primary-model says hi");
}

#[tokio::test]
async fn chat_syncs_interactive_bootstrap_state_after_chat() {
    let anima_dir_cell: Arc<std::sync::Mutex<Option<PathBuf>>> =
        Arc::new(std::sync::Mutex::new(None));
    let write_dir = anima_dir_cell.clone();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_body): Json<Value>| {
            let write_dir = write_dir.clone();
            async move {
                if let Some(dir) = write_dir.lock().unwrap().clone() {
                    let state_file = dir.join("state/bootstrap_state.json");
                    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
                    std::fs::write(
                        &state_file,
                        json!({
                            "version": 1,
                            "state": "completed",
                            "mode": "interactive",
                            "updated_at": "2026-12-20T09:00:00+09:00",
                        })
                        .to_string(),
                    )
                    .unwrap();
                }
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":"bootstrapped"},"finish_reason":"stop"}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}})
                    ),
                )
            }
        }),
    );
    let base = spawn_router(app).await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    *anima_dir_cell.lock().unwrap() = Some(fx.anima_dir.clone());
    let state_file = fx.anima_dir.join("state/bootstrap_state.json");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    std::fs::write(
        &state_file,
        json!({
            "version": 1,
            "state": "running",
            "mode": "interactive",
            "updated_at": "2026-12-20T08:00:00+09:00",
        })
        .to_string(),
    )
    .unwrap();

    let (chunks, _ctx, _chat) = run_stream(&fx, "first message", "boot-sync").await;
    assert_eq!(chunks.last().unwrap()["type"], "cycle_done", "{chunks:?}");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(saved["state"], "completed", "{saved}");
    assert!(
        !saved
            .as_object()
            .unwrap()
            .keys()
            .any(|key| key.starts_with("needs_")),
        "{saved}"
    );
    assert_eq!(saved["version"], 1, "{saved}");
    assert_ne!(
        saved["updated_at"], "2026-12-20T08:00:00+09:00",
        "sync updates updated_at: {saved}"
    );
}

fn default_state_path(fx: &Fixture) -> PathBuf {
    fx.anima_dir.join("state").join("conversation.json")
}

/// Fake LiteLLM returning one fixed reply text (for greet emotion/prompt tests).
async fn fake_reply_llm(text: &str) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    let bodies: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = bodies.clone();
    let reply = text.to_string();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            let reply = reply.clone();
            async move {
                seen.lock().unwrap().push(body);
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":reply},"finish_reason":"stop"}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7}})
                    ),
                )
            }
        }),
    );
    (spawn_router(app).await, bodies)
}

async fn fake_slack_llm(ok: bool) -> (String, Arc<std::sync::Mutex<Vec<Value>>>) {
    let posts: Arc<std::sync::Mutex<Vec<Value>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = posts.clone();
    let app = Router::new().route(
        "/api/chat.postMessage",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body);
                Json(json!({"ok": ok}))
            }
        }),
    );
    let base = spawn_router(app).await.trim_end_matches("/v1").to_string();
    (base, posts)
}

async fn set_external_config(fx: &Fixture, ok: bool) {
    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["credentials"]["slack"] = json!({"type": "api_key", "api_key": "test-slack-token"});
    config["external_messaging"] = json!({
        "chat_dm_redirect": true,
        "preferred_channel": "slack",
        "user_aliases": {
            "alice": {"slack_user_id": "U12345678", "outbound_dm": true}
        },
        "slack": {"enabled": ok}
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
}

async fn run_stream_with_ctx(ctx: &ChatContext, msg: ChatMessage) -> (Vec<Value>, Arc<AnimaChat>) {
    let chat = chat();
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let task_chat = chat.clone();
    let task_ctx = ctx.clone();
    let handle = tokio::spawn(async move {
        process_message_stream_with(&task_chat, &task_ctx, msg, tx, test_deps(), false).await
    });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    tokio::time::timeout(Duration::from_secs(30), handle)
        .await
        .expect("chat stream timed out")
        .expect("chat task panicked")
        .expect("chat stream succeeded");
    (chunks, chat)
}

#[tokio::test]
async fn chat_display_message_files_and_images_follow_v1() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let ctx = context(&fx, "attachments");
    let mut msg = message("augmented prompt", "attachments");
    let files = vec![json!({
        "name": "note.txt",
        "path": "/tmp/note.txt",
        "size": 12
    })];
    msg.display_message = Some("shown text".to_string());
    msg.files = files.clone();
    msg.images = vec![json!({
        "data": "aGVsbG8=",
        "media_type": "image/png"
    })];
    let (chunks, _chat) = run_stream_with_ctx(&ctx, msg).await;
    assert_eq!(chunks.last().unwrap()["type"], "cycle_done");

    let sent = bodies.lock().unwrap().clone();
    let request = sent
        .iter()
        .find(|body| body["stream"].as_bool() == Some(true))
        .expect("streaming model request");
    let messages = request["messages"].as_array().unwrap();
    let last_user = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .expect("user request");
    let parts = last_user["content"].as_array().expect("multimodal content");
    assert_eq!(
        parts[0],
        json!({
            "type": "image_url",
            "image_url": {"url": "data:image/png;base64,aGVsbG8="}
        })
    );
    assert_eq!(
        parts[1],
        json!({"type": "text", "text": "augmented prompt"})
    );

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, "attachments")).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    let human = turns
        .iter()
        .find(|turn| turn["role"] == "human")
        .expect("human turn");
    assert_eq!(human["content"], "shown text");
    let received = activity_entries(&fx)
        .into_iter()
        .find(|entry| entry["type"] == "message_received")
        .expect("message_received activity");
    assert_eq!(received["content"], "shown text");
    assert_eq!(
        received["meta"],
        json!({
            "from_type": "human",
            "thread_id": "attachments",
            "files": files
        })
    );
}

#[tokio::test]
async fn chat_sync_wrapper_returns_cycle_result_and_summary() {
    let (base, _bodies) = fake_reply_llm("sync reply").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let ctx = context(&fx, "sync-thread");
    let chat = chat();
    let result = super::process_message_with_deps(
        &chat,
        &ctx,
        message("sync hello", "sync-thread"),
        test_deps(),
    )
    .await
    .expect("sync cycle result");
    assert_eq!(result["summary"], "sync reply");
    assert_eq!(result["trigger"], "message:alice");
    let summary =
        super::process_message_with_deps(&chat, &ctx, message("again", "sync-thread"), test_deps())
            .await
            .expect("second sync cycle result");
    assert_eq!(summary["summary"], "sync reply");
}

#[tokio::test]
async fn chat_external_recipient_replaces_summary_and_suppresses_text_delta() {
    let (base, _bodies) = fake_reply_llm("external answer").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let (slack_base, posts) = fake_slack_llm(true).await;
    set_external_config(&fx, true).await;
    let mut ctx = context(&fx, "external-thread");
    ctx.spec.extra_env = vec![
        ("ANIMAWORKS_SLACK_BASE_URL".to_string(), slack_base.clone()),
        ("SLACK_BOT_TOKEN".to_string(), "test-token".to_string()),
    ];
    let msg = message("call alice", "external-thread");
    let (chunks, _chat) = run_stream_with_ctx(&ctx, msg).await;
    let types: Vec<&str> = chunks
        .iter()
        .filter_map(|chunk| chunk["type"].as_str())
        .collect();
    assert!(!types.contains(&"text_delta"), "{types:?}");
    let done = chunks.last().unwrap();
    assert_eq!(done["type"], "cycle_done");
    let notice = super::t(
        "anima.chat_reply_sent_via_external",
        &[
            ("to", "alice"),
            ("via", &super::t("anima.delivery_via_slack", &[])),
        ],
    );
    assert_eq!(done["cycle_result"]["summary"], notice);
    assert_eq!(posts.lock().unwrap().len(), 1);
    assert_eq!(posts.lock().unwrap()[0]["channel"], "U12345678");
    assert_eq!(posts.lock().unwrap()[0]["text"], "[hina] external answer");

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, "external-thread")).unwrap())
            .unwrap();
    let assistant = state["turns"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|turn| turn["role"] == "assistant")
        .expect("assistant turn");
    assert_eq!(assistant["content"], notice);
    let response = activity_entries(&fx)
        .into_iter()
        .rev()
        .find(|entry| entry["type"] == "response_sent")
        .expect("response activity");
    assert_eq!(response["content"], notice);
    assert_eq!(response["meta"]["delivery_via"], "slack");
    assert_eq!(response["meta"]["delivery_target"], "alice");
    assert_eq!(response["meta"]["delivery_status"], "sent");
    assert_eq!(response["meta"]["display_only"], true);
}

#[tokio::test]
async fn chat_external_recipient_failure_shows_failed_notice() {
    let (base, _bodies) = fake_reply_llm("external answer").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let (slack_base, _posts) = fake_slack_llm(false).await;
    set_external_config(&fx, false).await;
    let mut ctx = context(&fx, "external-fail");
    ctx.spec.extra_env = vec![
        ("ANIMAWORKS_SLACK_BASE_URL".to_string(), slack_base.clone()),
        ("SLACK_BOT_TOKEN".to_string(), "test-token".to_string()),
    ];
    let (chunks, _chat) = run_stream_with_ctx(&ctx, message("call alice", "external-fail")).await;
    let done = chunks.last().unwrap();
    let notice = super::t(
        "anima.chat_reply_delivery_failed",
        &[
            ("to", "alice"),
            ("via", &super::t("anima.delivery_via_slack", &[])),
        ],
    );
    assert_eq!(done["cycle_result"]["summary"], notice);
    let response = activity_entries(&fx)
        .into_iter()
        .rev()
        .find(|entry| entry["type"] == "response_sent")
        .expect("response activity");
    assert_eq!(response["meta"]["delivery_status"], "failed");
}

#[tokio::test]
async fn mode_s_compression_branch_injects_pending_shortterm_into_engine_prompt() {
    let (base, bodies) = fake_compression_llm().await;
    let fx = fixture(&base, "claude-sonnet-4-6", &[]);
    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["credentials"]["anthropic"] =
        json!({"type": "api_key", "api_key": "test-key", "base_url": base});
    config["anima_defaults"]["model"] = json!("claude-sonnet-4-6");
    config["anima_defaults"]["credential"] = json!("anthropic");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let models_path = fx.data.join("models.json");
    let mut models: Value =
        serde_json::from_str(&std::fs::read_to_string(&models_path).unwrap()).unwrap();
    models["claude-sonnet-4-6"] = json!({"context_window": 64000, "mode": "s"});
    std::fs::write(&models_path, serde_json::to_string_pretty(&models).unwrap()).unwrap();

    let project = fx.data.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cli = fx.data.join("fake-claude");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" > "$ANIMAWORKS_PROJECT_DIR/args.txt"
IFS= read -r _line
printf '%s\n' "$_line" > "$ANIMAWORKS_PROJECT_DIR/stdin.json"
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-compress"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Mode S compressed answer"}},"session_id":"sess-compress"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-compress"}
{"type":"result","subtype":"success","is_error":false,"result":"Mode S compressed answer","session_id":"sess-compress","num_turns":1}
JSON
"#;
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

    let thread_id = "mode-s-compress";
    let state_file = state_path(&fx, thread_id);
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    let turns: Vec<Value> = (0..20)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "human" } else { "assistant" },
                "content": format!("old turn {i}"),
                "timestamp": format!("2026-12-20T09:{:02}:00+09:00", i),
                "token_estimate": 2000,
                "attachments": [],
                "tool_records": []
            })
        })
        .collect();
    std::fs::write(
        &state_file,
        json!({
            "anima_name": "hina",
            "turns": turns,
            "compressed_summary": "",
            "compressed_turn_count": 0,
            "last_finalized_turn_index": 8
        })
        .to_string(),
    )
    .unwrap();
    let shortterm_path = fx
        .anima_dir
        .join("shortterm/chat")
        .join(thread_id)
        .join("session_state.json");
    std::fs::create_dir_all(shortterm_path.parent().unwrap()).unwrap();
    std::fs::write(
        &shortterm_path,
        json!({
            "session_id": "sdk-old",
            "timestamp": "2026-12-20T09:45:00+09:00",
            "trigger": "chat",
            "original_prompt": "compression earlier question",
            "accumulated_response": "compression earlier answer",
            "tool_uses": [],
            "context_usage_ratio": 0.25,
            "turn_count": 1,
            "notes": ""
        })
        .to_string(),
    )
    .unwrap();

    let mut ctx = context(&fx, thread_id);
    ctx.spec.extra_env = vec![
        (
            "ANIMAWORKS_CLAUDE_CLI".to_string(),
            cli.to_string_lossy().into_owned(),
        ),
        (
            "ANIMAWORKS_PROJECT_DIR".to_string(),
            project.to_string_lossy().into_owned(),
        ),
    ];
    let deps = CycleDeps {
        system_prompt: Arc::new(|req: &crate::rt::runtime::cycle::SystemPromptRequest| {
            Ok(format!(
                "SYSTEM mode={} trigger={}\nSHORTTERM_BEGIN\n{}\nSHORTTERM_END",
                req.execution_mode, req.trigger, req.shortterm_text
            ))
        }),
        mcp_launch: Some(crate::rt::engine::McpLaunch::default()),
    };
    let chat = chat();
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let task = tokio::spawn(async move {
        process_message_stream_with(
            &chat,
            &ctx,
            message("mode s compress me", thread_id),
            tx,
            deps,
            false,
        )
        .await
    });
    let mut chunks = Vec::new();
    while let Some(chunk) = rx.recv().await {
        chunks.push(chunk);
    }
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("chat stream timed out")
        .expect("chat task panicked")
        .expect("chat stream succeeded");
    let types: Vec<&str> = chunks
        .iter()
        .map(|chunk| chunk["type"].as_str().unwrap_or(""))
        .collect();
    let start = types
        .iter()
        .position(|t| *t == "compression_start")
        .unwrap();
    let end = types.iter().position(|t| *t == "compression_end").unwrap();
    let text = types.iter().position(|t| *t == "text_delta").unwrap();
    assert!(start < end && end < text, "{types:?}");
    assert_eq!(chunks[text]["text"], "Mode S compressed answer");
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    assert_ne!(bodies[0]["stream"].as_bool(), Some(true));

    let args = std::fs::read_to_string(project.join("args.txt")).unwrap();
    assert!(args.contains("mode=s trigger=message:alice"), "{args}");
    assert!(args.contains("compression earlier question"), "{args}");
    assert!(args.contains("compression earlier answer"), "{args}");
    let stdin = std::fs::read_to_string(project.join("stdin.json")).unwrap();
    let stdin: Value = serde_json::from_str(stdin.trim()).unwrap();
    assert_eq!(stdin["message"]["content"], "mode s compress me");
}

#[test]
fn status_slots_follow_v1_priority() {
    let chat = chat();
    assert_eq!(chat.primary_status(), "idle");
    assert_eq!(chat.primary_task(), "");

    chat.set_slot_pair("background", "working", "background task");
    assert_eq!(chat.primary_status(), "working");
    assert_eq!(chat.primary_task(), "background task");

    chat.set_slot_pair("inbox", "thinking", "inbox task");
    assert_eq!(chat.primary_status(), "thinking");
    assert_eq!(chat.primary_task(), "inbox task");

    chat.set_slot_pair("conversation:t1", "typing", "reply task");
    chat.set_slot_pair("conversation:t2", "greeting", "Greeting user");
    assert_eq!(chat.primary_status(), "typing");
    assert_eq!(chat.primary_task(), "reply task");

    chat.set_slot_pair("conversation:t1", "idle", "");
    assert_eq!(chat.primary_status(), "greeting");
    assert_eq!(chat.primary_task(), "Greeting user");
}

#[tokio::test]
async fn greet_visit_prompt_uses_status_slots_and_restores_slot() {
    let (base, bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let ctx = context(&fx, "default");
    let chat = chat();
    chat.set_slot_pair("background", "working", "Writing docs");

    let result = process_greet_with(&chat, &ctx, "visit", "", "", test_deps())
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({
            "response": "primary-model says hi",
            "emotion": "neutral",
            "cached": false,
        })
    );
    assert_eq!(chat.slot_status("conversation:default", "idle"), "idle");
    assert_eq!(chat.slot_task("conversation:default", ""), "");
    assert_eq!(chat.primary_status(), "working");
    assert_eq!(chat.primary_task(), "Writing docs");

    let sent = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let expected = crate::rt::assets::prompt(
        "greet",
        &[("status", "working"), ("active_label", "Writing docs")],
    )
    .unwrap();
    assert_eq!(sent[0]["messages"][1]["role"], "user");
    assert_eq!(sent[0]["messages"][1]["content"], expected.as_str());

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(default_state_path(&fx)).unwrap()).unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[0]["role"], "system");
    assert_eq!(turns[0]["content"], t("anima.visit_desk", &[]));
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], "primary-model says hi");
    let activity_dir = fx.anima_dir.join("activity_log");
    assert!(
        !activity_dir.exists()
            || !activity_entries(&fx)
                .iter()
                .any(|entry| entry["type"] == "response_sent"),
        "visit greetings do not log response_sent in v1"
    );
}

#[tokio::test]
async fn greet_first_meeting_prompts_records_activity_and_reuses_answer() {
    let (base, bodies) =
        fake_reply_llm("はじめまして <!--emotion: {\"emotion\": \"smile\"} -->").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let ctx = context(&fx, "default");
    let chat = chat();

    let result = process_greet_with(&chat, &ctx, "first_meeting", "Alice", "user-1", test_deps())
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({
            "response": "はじめまして",
            "emotion": "smile",
            "cached": false,
        })
    );
    assert_eq!(chat.slot_status("conversation:default", "idle"), "idle");
    assert_eq!(chat.slot_task("conversation:default", ""), "");

    let sent = bodies.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let expected = crate::rt::assets::prompt("first_meeting", &[("user_name", "Alice")]).unwrap();
    assert_eq!(sent[0]["messages"][1]["role"], "user");
    assert_eq!(sent[0]["messages"][1]["content"], expected.as_str());

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(default_state_path(&fx)).unwrap()).unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[0]["role"], "system");
    assert_eq!(turns[0]["content"], t("anima.first_meeting_marker", &[]));
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], "はじめまして");

    let entries = activity_entries(&fx);
    let response_sent: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "response_sent")
        .collect();
    assert_eq!(response_sent.len(), 1, "{entries:?}");
    let response = response_sent[0];
    assert_eq!(response["content"], "はじめまして");
    assert_eq!(response["to"], "user-1");
    assert_eq!(response["channel"], "chat");
    assert_eq!(response["summary"], "はじめまして");
    let meta_keys: Vec<&str> = response["meta"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(meta_keys, ["thread_id", "greet_mode", "request_id"]);
    assert_eq!(response["meta"]["thread_id"], "default");
    assert_eq!(response["meta"]["greet_mode"], "first_meeting");
    assert!(
        !response["meta"]["request_id"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );

    // v1 first-meeting reuse: return the last assistant turn before appending a marker.
    let second = process_greet_with(&chat, &ctx, "first_meeting", "Bob", "user-2", test_deps())
        .await
        .unwrap();
    assert_eq!(
        second,
        json!({
            "response": "はじめまして",
            "emotion": "neutral",
            "cached": true,
        })
    );
    assert_eq!(bodies.lock().unwrap().len(), 1, "cached call skips the LLM");
    let saved_again: Value =
        serde_json::from_str(&std::fs::read_to_string(default_state_path(&fx)).unwrap()).unwrap();
    assert_eq!(saved_again["turns"], saved["turns"]);
    assert_eq!(
        activity_entries(&fx)
            .iter()
            .filter(|entry| entry["type"] == "response_sent")
            .count(),
        1
    );
}

#[tokio::test]
async fn greet_error_saves_greeting_error_and_restores_slot() {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let ctx = context(&fx, "default");
    let chat = chat();
    let deps = CycleDeps {
        system_prompt: Arc::new(|_req: &crate::rt::runtime::cycle::SystemPromptRequest| {
            Err(anyhow::anyhow!("greet boom"))
        }),
        mcp_launch: None,
    };

    let err = process_greet_with(&chat, &ctx, "visit", "", "", deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("greet boom"), "{err}");
    assert_eq!(chat.slot_status("conversation:default", "idle"), "idle");
    assert_eq!(chat.slot_task("conversation:default", ""), "");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(default_state_path(&fx)).unwrap()).unwrap();
    let turns = saved["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{saved}");
    assert_eq!(turns[0]["role"], "system");
    assert_eq!(turns[0]["content"], t("anima.visit_desk", &[]));
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], t("anima.greeting_error", &[]));
}

fn transcript_entries(fx: &Fixture) -> Vec<Value> {
    let dir = fx.anima_dir.join("transcripts");
    let mut raw = String::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                raw.push_str(&text);
            }
        }
    }
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

async fn mode_s_fixture(script: &str, thread_id: &str) -> (Fixture, PathBuf, ChatContext) {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "claude-sonnet-4-6", &[]);
    let config_path = fx.data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["credentials"]["anthropic"] =
        json!({"type": "api_key", "api_key": "test-key", "base_url": base});
    config["anima_defaults"]["model"] = json!("claude-sonnet-4-6");
    config["anima_defaults"]["credential"] = json!("anthropic");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let models_path = fx.data.join("models.json");
    let mut models: Value =
        serde_json::from_str(&std::fs::read_to_string(&models_path).unwrap()).unwrap();
    models["claude-sonnet-4-6"] = json!({"context_window": 64000, "mode": "s"});
    std::fs::write(&models_path, serde_json::to_string_pretty(&models).unwrap()).unwrap();

    let project = fx.data.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cli = fx.data.join("fake-claude");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut ctx = context(&fx, thread_id);
    ctx.spec.extra_env = vec![
        (
            "ANIMAWORKS_CLAUDE_CLI".to_string(),
            cli.to_string_lossy().into_owned(),
        ),
        (
            "ANIMAWORKS_PROJECT_DIR".to_string(),
            project.to_string_lossy().into_owned(),
        ),
    ];
    (fx, project, ctx)
}

#[tokio::test]
async fn mode_s_second_message_is_injected_into_active_stream() {
    let script = r#"#!/bin/sh
IFS= read -r first
printf '%s\n' "$first" > "$ANIMAWORKS_PROJECT_DIR/first.json"
IFS= read -r second
printf '%s\n' "$second" > "$ANIMAWORKS_PROJECT_DIR/second.json"
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"first"}},"session_id":"sess-steer"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"second"}},"session_id":"sess-steer"}
{"type":"result","subtype":"success","is_error":false,"result":"first\n\nsecond","session_id":"sess-steer"}
JSON
"#;
    let thread_id = "steer-thread";
    let (fx, project, ctx) = mode_s_fixture(script, thread_id).await;
    let chat = chat();
    let (tx1, mut rx1) = mpsc::channel::<Value>(32);
    let active_chat = chat.clone();
    let active_ctx = ctx.clone();
    let active_msg = message("first", thread_id);
    let active = tokio::spawn(async move {
        process_message_stream_with(
            &active_chat,
            &active_ctx,
            active_msg,
            tx1,
            test_deps(),
            false,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if project.join("first.json").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("active engine did not consume first line");

    let (tx2, mut rx2) = mpsc::channel::<Value>(32);
    let second_chat = chat.clone();
    let second_ctx = ctx.clone();
    let second_msg = message("steer", thread_id);
    let second = tokio::spawn(async move {
        process_message_stream_with(
            &second_chat,
            &second_ctx,
            second_msg,
            tx2,
            test_deps(),
            false,
        )
        .await
    });
    let mut second_chunks: Vec<Value> = Vec::new();
    loop {
        let item = tokio::time::timeout(Duration::from_secs(10), rx2.recv())
            .await
            .expect("second chunk timeout");
        match item {
            Some(chunk) => second_chunks.push(chunk),
            None => break,
        }
    }
    let mut active_chunks: Vec<Value> = Vec::new();
    loop {
        let item = tokio::time::timeout(Duration::from_secs(10), rx1.recv())
            .await
            .expect("active chunk timeout");
        match item {
            Some(chunk) => active_chunks.push(chunk),
            None => break,
        }
    }
    second.await.expect("second join").expect("second ok");
    active.await.expect("active join").expect("active ok");

    let first_stdin: Value =
        serde_json::from_str(&std::fs::read_to_string(project.join("first.json")).unwrap())
            .unwrap();
    let second_stdin: Value =
        serde_json::from_str(&std::fs::read_to_string(project.join("second.json")).unwrap())
            .unwrap();
    assert_eq!(first_stdin["message"]["content"], "first");
    assert_eq!(second_stdin["message"]["content"], "steer");

    assert!(
        active_chunks
            .iter()
            .any(|chunk| chunk["type"] == "text_delta" && chunk["text"] == "first")
    );
    assert!(
        active_chunks
            .iter()
            .any(|chunk| chunk["type"] == "text_delta" && chunk["text"] == "second")
    );
    assert!(
        active_chunks
            .iter()
            .any(|chunk| chunk["type"] == "cycle_done")
    );
    assert!(
        second_chunks
            .iter()
            .any(|chunk| chunk["type"] == "text_delta" && chunk["text"] == "second")
    );
    assert_eq!(second_chunks.last().unwrap()["type"], "cycle_done");

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["role"], "human");
    assert_eq!(turns[0]["content"], "first");
    assert_eq!(turns[1]["role"], "human");
    assert_eq!(turns[1]["content"], "steer");
    assert_eq!(turns[2]["role"], "assistant");

    let received = activity_entries(&fx)
        .into_iter()
        .find(|entry| entry["type"] == "message_received" && entry["content"] == "steer")
        .expect("steer message_received activity");
    assert_eq!(received["meta"]["steer"], true);
    assert_eq!(received["meta"]["from_type"], "human");
    assert_eq!(received["meta"]["thread_id"], thread_id);
    assert!(received["meta"].get("files").is_none());
    assert_eq!(received["channel"], "chat");
    assert_eq!(received["origin"], ORIGIN_HUMAN);

    let transcript = transcript_entries(&fx);
    assert!(
        transcript
            .iter()
            .any(|entry| entry["role"] == "human" && entry["content"] == "steer")
    );
}

#[tokio::test]
async fn declined_steer_rolls_back_persisted_human_turn() {
    let fx = fixture("http://127.0.0.1:1", "claude-sonnet-4-6", &[]);
    let model_config: ModelConfig =
        serde_json::from_value(json!({"model": "claude-sonnet-4-6"})).unwrap();
    let helper: HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let fixed: DateTime<FixedOffset> =
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap();
    let clock: Clock = Arc::new(move || fixed);
    let thread_id = "steer-rollback";
    let conversation = Arc::new(
        ConversationMemory::new(&fx.anima_dir, model_config, thread_id, helper)
            .with_clock(clock.clone())
            .with_data_dir(&fx.data),
    );
    conversation.append_turn("human", "first", None, None);
    conversation.asave().await.unwrap();

    let chat = chat();
    let (steer_chunk_tx, _steer_chunk_rx) = mpsc::channel(4);
    let steer = Arc::new(ActiveChatSteer {
        // Never registered, so `inject` returns false before a query is accepted.
        injector: Arc::new(MessageInjector::new()),
        inject_lock: Mutex::new(()),
        conversation,
        subscribers: Arc::new(std::sync::Mutex::new(Vec::new())),
        activity: ActivityLogger::with_clock(&fx.anima_dir, move || fixed),
        anima_dir: fx.anima_dir.clone(),
        data_dir: fx.data.clone(),
        clock,
        chunk_tx: steer_chunk_tx,
    });
    chat.set_active_chat_steer(thread_id, steer).await;
    let (tx, _rx) = mpsc::channel(4);
    let accepted = try_inject_active_chat(&chat, &message("steer", thread_id), &tx).await;
    assert!(!accepted);
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let contents: Vec<&str> = state["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, vec!["first"]);
}

#[tokio::test]
async fn steer_with_images_is_declined_without_appending_turn() {
    let fx = fixture("http://127.0.0.1:1", "claude-sonnet-4-6", &[]);
    let model_config: ModelConfig =
        serde_json::from_value(json!({"model": "claude-sonnet-4-6"})).unwrap();
    let helper: HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let fixed: DateTime<FixedOffset> =
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap();
    let clock: Clock = Arc::new(move || fixed);
    let thread_id = "steer-images";
    let conversation = Arc::new(
        ConversationMemory::new(&fx.anima_dir, model_config, thread_id, helper)
            .with_clock(clock.clone())
            .with_data_dir(&fx.data),
    );
    conversation.append_turn("human", "first", None, None);
    conversation.asave().await.unwrap();

    let injector = Arc::new(MessageInjector::new());
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    injector.register(stdin_tx);
    let chat = chat();
    let (steer_chunk_tx, _steer_chunk_rx) = mpsc::channel(4);
    let steer = Arc::new(ActiveChatSteer {
        injector,
        inject_lock: Mutex::new(()),
        conversation,
        subscribers: Arc::new(std::sync::Mutex::new(Vec::new())),
        activity: ActivityLogger::with_clock(&fx.anima_dir, move || fixed),
        anima_dir: fx.anima_dir.clone(),
        data_dir: fx.data.clone(),
        clock,
        chunk_tx: steer_chunk_tx,
    });
    chat.set_active_chat_steer(thread_id, steer).await;
    let mut msg = message("with image", thread_id);
    msg.images = vec![json!("img.png")];
    let (tx, _rx) = mpsc::channel(4);
    let accepted = try_inject_active_chat(&chat, &msg, &tx).await;
    assert!(!accepted);
    assert!(stdin_rx.try_recv().is_err());
    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let contents: Vec<&str> = state["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, vec!["first"]);
}

async fn wait_for_file(path: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake claude did not reach ready marker");
}

async fn collect_after_first_text_delta(
    rx: &mut mpsc::Receiver<Value>,
    handle: tokio::task::JoinHandle<Result<()>>,
    chat: &Arc<AnimaChat>,
    thread_id: &str,
) -> Vec<Value> {
    let mut chunks = Vec::new();
    loop {
        let item = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("chat chunk timeout");
        let Some(chunk) = item else {
            break;
        };
        let is_partial = chunk["type"] == "text_delta" && chunk["text"] == "partial";
        chunks.push(chunk);
        if is_partial {
            chat.interrupt(thread_id);
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("chat task timeout")
        .expect("chat task join");
    result.expect("chat stream ok");
    chunks
}

#[tokio::test]
async fn interrupted_turn_saves_partial_once_with_interrupted_meta_and_done_flag() {
    let script = r#"#!/bin/sh
IFS= read -r first
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}},"session_id":"sess-chat-interrupt"}'
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success"}}'
      printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}'
      printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"interrupted","session_id":"sess-chat-interrupt"}'
      exit 0
      ;;
  esac
done
"#;
    let thread_id = "interrupt-partial";
    let (fx, _project, ctx) = mode_s_fixture(script, thread_id).await;
    let chat = chat();
    let (tx, mut rx) = mpsc::channel::<Value>(32);
    let active_chat = chat.clone();
    let active_ctx = ctx.clone();
    let active_msg = message("prompt partial", thread_id);
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &active_chat,
            &active_ctx,
            active_msg,
            tx,
            test_deps(),
            false,
        )
        .await
    });
    let chunks = collect_after_first_text_delta(&mut rx, handle, &chat, thread_id).await;
    let expected = interrupted_assistant_text("partial");
    assert_eq!(chunks.iter().filter(|c| c["type"] == "cycle_done").count(), 1);
    assert!(!chunks.iter().any(|c| c["type"] == "error"), "{chunks:?}");
    let done = chunks
        .iter()
        .find(|c| c["type"] == "cycle_done")
        .expect("cycle_done");
    assert_eq!(done["cycle_result"]["stop_kind"], "interrupted");
    assert_eq!(done["cycle_result"]["summary"], expected);

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{state}");
    assert_eq!(turns[0]["content"], "prompt partial");
    assert_eq!(turns[1]["role"], "assistant");
    assert_eq!(turns[1]["content"], expected);

    let entries = activity_entries(&fx);
    let sent: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "response_sent")
        .collect();
    assert_eq!(sent.len(), 1, "{entries:?}");
    assert_eq!(sent[0]["content"], expected);
    assert_eq!(sent[0]["meta"]["interrupted"], true);
    assert!(entries.iter().all(|entry| entry["type"] != "error"));

    let transcript = transcript_entries(&fx);
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "assistant" && entry["content"] == expected)
            .count(),
        1
    );
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "human" && entry["content"] == "prompt partial")
            .count(),
        1
    );
    assert!(chat.active_conversation(thread_id).await.is_none());
}

#[tokio::test]
async fn interrupted_empty_reply_is_saved_without_empty_response_error() {
    let script = r#"#!/bin/sh
IFS= read -r first
printf 'ready\n' > "$ANIMAWORKS_PROJECT_DIR/ready"
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      printf '%s\n' '{"type":"control_response","response":{"subtype":"success"}}'
      printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"interrupted","session_id":"sess-chat-empty"}'
      exit 0
      ;;
  esac
done
"#;
    let thread_id = "interrupt-empty";
    let (fx, project, ctx) = mode_s_fixture(script, thread_id).await;
    let chat = chat();
    let (tx, rx) = mpsc::channel::<Value>(32);
    let active_chat = chat.clone();
    let active_ctx = ctx.clone();
    let active_msg = message("prompt empty", thread_id);
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &active_chat,
            &active_ctx,
            active_msg,
            tx,
            test_deps(),
            false,
        )
        .await
    });
    wait_for_file(&project.join("ready")).await;
    chat.interrupt(thread_id);
    let chunks = collect_stream(rx, handle, Vec::new()).await;
    let expected = interrupted_assistant_text("");
    assert_eq!(chunks.iter().filter(|c| c["type"] == "cycle_done").count(), 1);
    assert!(!chunks.iter().any(|c| c["type"] == "error"), "{chunks:?}");
    assert!(!chunks.iter().any(|c| c["code"] == "empty_response"), "{chunks:?}");
    let done = chunks
        .iter()
        .find(|c| c["type"] == "cycle_done")
        .expect("cycle_done");
    assert_eq!(done["cycle_result"]["stop_kind"], "interrupted");
    assert_eq!(done["cycle_result"]["summary"], expected);

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2, "{state}");
    assert_eq!(turns[0]["content"], "prompt empty");
    assert_eq!(turns[1]["content"], expected);
    let entries = activity_entries(&fx);
    assert!(entries.iter().all(|entry| entry["type"] != "error"), "{entries:?}");
    let sent: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "response_sent")
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["meta"]["interrupted"], true);
    assert_eq!(sent[0]["content"], expected);
}

#[tokio::test]
async fn tool_time_steer_keeps_one_result_and_saves_message_then_reply_once() {
    let script = r#"#!/bin/sh
IFS= read -r first
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}]},"session_id":"sess-g1"}'
printf 'ready\n' > "$ANIMAWORKS_PROJECT_DIR/ready"
IFS= read -r second
uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
printf '{"type":"user","isReplay":true,"uuid":"%s","message":{"role":"user","content":"steer"}}\n' "$uuid"
printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"hi"}]},"session_id":"sess-g1"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"both answers"}]},"session_id":"sess-g1"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"both answers","session_id":"sess-g1","usage":{"input_tokens":5,"output_tokens":2},"num_turns":1}'
exec sleep 30
"#;
    let thread_id = "steer-tool";
    let (fx, project, ctx) = mode_s_fixture(script, thread_id).await;
    let chat = chat();
    let (tx, rx) = mpsc::channel::<Value>(32);
    let active_chat = chat.clone();
    let active_ctx = ctx.clone();
    let active_msg = message("first", thread_id);
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &active_chat,
            &active_ctx,
            active_msg,
            tx,
            test_deps(),
            false,
        )
        .await
    });
    wait_for_file(&project.join("ready")).await;
    let steer = chat.steer_message(&message("steer", thread_id)).await;
    assert_eq!(steer["status"], "steered", "{steer}");
    let ts = steer["ts"].as_str().expect("steer ts").to_string();
    let chunks = collect_stream(rx, handle, Vec::new()).await;
    assert_eq!(chunks.iter().filter(|c| c["type"] == "cycle_done").count(), 1);
    assert!(!chunks.iter().any(|c| c["type"] == "error"), "{chunks:?}");
    assert!(
        chunks
            .iter()
            .any(|c| c["type"] == "steered" && c["message"] == "steer" && c["ts"] == ts),
        "{chunks:?}"
    );
    assert!(
        chunks
            .iter()
            .any(|c| c["type"] == "steer_read" && c["ts"] == ts),
        "{chunks:?}"
    );
    assert!(
        chunks
            .iter()
            .any(|c| c["type"] == "text_delta" && c["text"] == "both answers"),
        "{chunks:?}"
    );
    let done = chunks
        .iter()
        .find(|c| c["type"] == "cycle_done")
        .expect("cycle_done");
    assert_eq!(done["cycle_result"]["stop_kind"], "normal");
    assert_eq!(done["cycle_result"]["summary"], "both answers");
    assert_eq!(done["cycle_result"]["total_turns"], 1);

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    let contents: Vec<&str> = turns
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, vec!["first", "steer", "both answers"]);
    assert_eq!(turns[2]["role"], "assistant");

    let entries = activity_entries(&fx);
    let received = entries
        .iter()
        .find(|entry| entry["type"] == "message_received" && entry["content"] == "steer")
        .expect("steer message_received");
    assert_eq!(received["meta"]["steer"], true);
    assert_eq!(received["ts"], ts);
    let sent: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "response_sent")
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["content"], "both answers");
    assert!(sent[0]["meta"].get("interrupted").is_none());
    let transcript = transcript_entries(&fx);
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "assistant" && entry["content"] == "both answers")
            .count(),
        1
    );
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "human" && entry["content"] == "steer")
            .count(),
        1
    );
}

#[tokio::test]
async fn writing_time_steer_spans_two_results_with_blank_line_and_one_done() {
    let script = r#"#!/bin/sh
IFS= read -r first
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]},"session_id":"sess-g2"}'
printf 'ready\n' > "$ANIMAWORKS_PROJECT_DIR/ready"
IFS= read -r second
uuid=$(printf '%s\n' "$second" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"partial","session_id":"sess-g2","usage":{"input_tokens":5,"output_tokens":2},"num_turns":1}'
printf '{"type":"user","isReplay":true,"uuid":"%s","message":{"role":"user","content":"steer"}}\n' "$uuid"
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"later"}]},"session_id":"sess-g2"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"later","session_id":"sess-g2","usage":{"input_tokens":7,"output_tokens":3},"num_turns":2}'
exec sleep 30
"#;
    let thread_id = "steer-writing";
    let (fx, project, ctx) = mode_s_fixture(script, thread_id).await;
    let chat = chat();
    let (tx, rx) = mpsc::channel::<Value>(32);
    let active_chat = chat.clone();
    let active_ctx = ctx.clone();
    let active_msg = message("first", thread_id);
    let handle = tokio::spawn(async move {
        process_message_stream_with(
            &active_chat,
            &active_ctx,
            active_msg,
            tx,
            test_deps(),
            false,
        )
        .await
    });
    wait_for_file(&project.join("ready")).await;
    let steer = chat.steer_message(&message("steer", thread_id)).await;
    assert_eq!(steer["status"], "steered", "{steer}");
    let ts = steer["ts"].as_str().expect("steer ts").to_string();
    let chunks = collect_stream(rx, handle, Vec::new()).await;
    assert_eq!(chunks.iter().filter(|c| c["type"] == "cycle_done").count(), 1);
    assert!(!chunks.iter().any(|c| c["type"] == "error"), "{chunks:?}");
    assert!(
        chunks
            .iter()
            .any(|c| c["type"] == "steered" && c["message"] == "steer" && c["ts"] == ts),
        "{chunks:?}"
    );
    assert!(
        chunks
            .iter()
            .any(|c| c["type"] == "steer_read" && c["ts"] == ts),
        "{chunks:?}"
    );
    let deltas: Vec<&str> = chunks
        .iter()
        .filter(|c| c["type"] == "text_delta")
        .filter_map(|c| c["text"].as_str())
        .collect();
    assert_eq!(deltas, vec!["partial", "\n\n", "later"], "{chunks:?}");
    let done = chunks
        .iter()
        .find(|c| c["type"] == "cycle_done")
        .expect("cycle_done");
    assert_eq!(done["cycle_result"]["stop_kind"], "normal");
    assert_eq!(done["cycle_result"]["summary"], "partial\n\nlater");
    assert_eq!(done["cycle_result"]["total_turns"], 3);

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    let contents: Vec<&str> = turns
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, vec!["first", "steer", "partial\n\nlater"]);
    assert_eq!(turns[2]["role"], "assistant");

    let entries = activity_entries(&fx);
    let received = entries
        .iter()
        .find(|entry| entry["type"] == "message_received" && entry["content"] == "steer")
        .expect("steer message_received");
    assert_eq!(received["ts"], ts);
    let sent: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "response_sent")
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["content"], "partial\n\nlater");
    let transcript = transcript_entries(&fx);
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "assistant" && entry["content"] == "partial\n\nlater")
            .count(),
        1
    );
    assert_eq!(
        transcript
            .iter()
            .filter(|entry| entry["role"] == "human" && entry["content"] == "steer")
            .count(),
        1
    );
}

#[tokio::test]
async fn explicit_steer_saves_images_turn_activity_and_ts_atomically() {
    let fx = fixture("http://127.0.0.1:1", "claude-sonnet-4-6", &[]);
    let model_config: ModelConfig =
        serde_json::from_value(json!({"model": "claude-sonnet-4-6"})).unwrap();
    let helper: HelperLlm =
        Arc::new(|_| Box::pin(async { Ok::<String, anyhow::Error>(String::new()) }));
    let fixed: DateTime<FixedOffset> =
        DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").unwrap();
    let clock: Clock = Arc::new(move || fixed);
    let thread_id = "steer-explicit-images";
    let conversation = Arc::new(
        ConversationMemory::new(&fx.anima_dir, model_config, thread_id, helper)
            .with_clock(clock.clone())
            .with_data_dir(&fx.data),
    );
    conversation.append_turn("human", "first", None, None);
    conversation.asave().await.unwrap();

    let injector = Arc::new(MessageInjector::new());
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    injector.register(stdin_tx);
    let chat = chat();
    chat.set_active_mode(thread_id, "s");
    let (steer_chunk_tx, mut steer_chunk_rx) = mpsc::channel(4);
    let steer = Arc::new(ActiveChatSteer {
        injector,
        inject_lock: Mutex::new(()),
        conversation,
        subscribers: Arc::new(std::sync::Mutex::new(Vec::new())),
        activity: ActivityLogger::with_clock(&fx.anima_dir, move || fixed),
        anima_dir: fx.anima_dir.clone(),
        data_dir: fx.data.clone(),
        clock,
        chunk_tx: steer_chunk_tx,
    });
    chat.set_active_chat_steer(thread_id, steer).await;
    let mut msg = message("with image", thread_id);
    msg.images = vec![json!({"data": "aGVsbG8=", "media_type": "image/png"})];
    let response = chat.steer_message(&msg).await;
    assert_eq!(response["status"], "steered", "{response}");
    let ts = response["ts"].as_str().expect("ts").to_string();
    assert_eq!(ts, "2026-01-02T03:04:05+09:00");

    let command = stdin_rx.try_recv().expect("stdin line sent");
    let line = match command {
        StdinCommand::Line(line) => line,
        _ => panic!("unexpected stdin command"),
    };
    let stdin_json: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        stdin_json["message"]["content"],
        json!([
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "aGVsbG8="
                }
            },
            {"type": "text", "text": "with image"}
        ])
    );
    assert!(stdin_json["uuid"].as_str().is_some_and(|uuid| !uuid.is_empty()));

    let chunk = steer_chunk_rx.try_recv().expect("steered chunk");
    assert_eq!(chunk["type"], "steered");
    assert_eq!(chunk["message"], "with image");
    assert_eq!(chunk["ts"], ts);

    let state: Value =
        serde_json::from_str(&std::fs::read_to_string(state_path(&fx, thread_id)).unwrap())
            .unwrap();
    let turns = state["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["content"], "with image");
    let attachments = turns[1]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    let attachment = attachments[0].as_str().unwrap();
    assert_eq!(attachment, "attachments/20260102_030405_0.png");
    assert_eq!(
        std::fs::read(fx.anima_dir.join(attachment)).unwrap(),
        b"hello"
    );

    let entries = activity_entries(&fx);
    let received = entries
        .iter()
        .find(|entry| entry["type"] == "message_received" && entry["content"] == "with image")
        .expect("message_received");
    assert_eq!(received["ts"], ts);
    assert_eq!(received["meta"]["steer"], true);
    let transcript = transcript_entries(&fx);
    assert!(
        transcript
            .iter()
            .any(|entry| entry["role"] == "human" && entry["content"] == "with image")
    );
}

fn rewind_turn(role: &str, content: &str, timestamp: &str) -> Value {
    json!({
        "role": role,
        "content": content,
        "timestamp": timestamp,
        "token_estimate": content.chars().count() / 4,
        "attachments": [],
        "tool_records": []
    })
}

fn write_rewind_state(
    fx: &Fixture,
    thread_id: &str,
    turns: Vec<Value>,
    summary: &str,
    last_finalized: i64,
) {
    let path = if thread_id == "default" {
        default_state_path(fx)
    } else {
        state_path(fx, thread_id)
    };
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        json!({
            "anima_name": "hina",
            "turns": turns,
            "compressed_summary": summary,
            "compressed_turn_count": if summary.is_empty() { 0 } else { 1 },
            "last_finalized_turn_index": last_finalized
        })
        .to_string(),
    )
    .unwrap();
}

fn append_rewind_activity(fx: &Fixture, value: Value) {
    let day: String = value["ts"]
        .as_str()
        .unwrap()
        .chars()
        .take(10)
        .collect();
    let dir = fx.anima_dir.join("activity_log");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{day}.jsonl"));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    use std::io::Write as _;
    writeln!(file, "{value}").unwrap();
}

fn append_rewind_chat_pair(
    fx: &Fixture,
    thread_id: &str,
    human_ts: &str,
    reply_ts: &str,
    human_content: &str,
    reply_content: &str,
) {
    append_rewind_activity(
        fx,
        json!({
            "ts": human_ts,
            "type": "message_received",
            "content": human_content,
            "from": "alice",
            "channel": "chat",
            "meta": {"thread_id": thread_id, "from_type": "human"}
        }),
    );
    append_rewind_activity(
        fx,
        json!({
            "ts": reply_ts,
            "type": "response_sent",
            "content": reply_content,
            "to": "alice",
            "channel": "chat",
            "ctx": "chat",
            "meta": {"thread_id": thread_id}
        }),
    );
}

fn read_rewind_conversation(fx: &Fixture, thread_id: &str) -> Value {
    let path = if thread_id == "default" {
        default_state_path(fx)
    } else {
        state_path(fx, thread_id)
    };
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test]
async fn rewind_middle_removes_matching_turn_and_later_turns() {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let chat = chat();
    let ctx = context(&fx, "default");
    let turns = vec![
        rewind_turn("human", "first question", "2026-12-20T09:00:00+09:00"),
        rewind_turn("assistant", "first answer", "2026-12-20T09:00:02+09:00"),
        rewind_turn("human", "second question", "2026-12-20T09:00:05+09:00"),
        rewind_turn("assistant", "second answer", "2026-12-20T09:00:07+09:00"),
        rewind_turn("human", "third question", "2026-12-20T09:00:10+09:00"),
        rewind_turn("assistant", "third answer", "2026-12-20T09:00:12+09:00"),
    ];
    write_rewind_state(&fx, "default", turns, "older summary", 5);
    append_rewind_chat_pair(
        &fx,
        "default",
        "2026-12-20T09:00:00+09:00",
        "2026-12-20T09:00:02+09:00",
        "first question",
        "first answer",
    );
    append_rewind_chat_pair(
        &fx,
        "default",
        "2026-12-20T09:00:06+09:00",
        "2026-12-20T09:00:07+09:00",
        "second question",
        "second answer",
    );
    append_rewind_chat_pair(
        &fx,
        "default",
        "2026-12-20T09:00:11+09:00",
        "2026-12-20T09:00:12+09:00",
        "third question",
        "third answer",
    );

    let result = chat
        .rewind(
            &ctx,
            "default",
            "2026-12-20T09:00:06+09:00",
            "second question",
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"status": "ok", "removed": 4}));

    let state = read_rewind_conversation(&fx, "default");
    let remaining: Vec<&str> = state["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, vec!["first question", "first answer"]);
    assert_eq!(state["last_finalized_turn_index"], 2);
    assert_eq!(state["compressed_summary"], "older summary");
    assert!(!state_path(&fx, "default").exists());

    let rewinds: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.anima_dir.join("state/chat_rewinds.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rewinds["default"],
        json!({
            "from": "2026-12-20T09:00:06+09:00",
            "until": "2026-12-20T10:00:00+09:00",
            "needs_history": true
        })
    );
    let logged = activity_entries(&fx);
    let rewound = logged
        .iter()
        .find(|entry| entry["type"] == "conversation_rewound")
        .unwrap();
    assert_eq!(rewound["meta"]["thread_id"], "default");
    assert_eq!(rewound["meta"]["removed"], 4);
}

#[tokio::test]
async fn rewind_beginning_uses_named_thread_file_and_defaults_empty_thread() {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let chat = chat();
    let thread_id = "named-rewind";
    let ctx = context(&fx, thread_id);
    write_rewind_state(
        &fx,
        "default",
        vec![
            rewind_turn("human", "default question", "2026-12-20T08:00:00+09:00"),
            rewind_turn("assistant", "default answer", "2026-12-20T08:00:02+09:00"),
        ],
        "",
        2,
    );
    write_rewind_state(
        &fx,
        thread_id,
        vec![
            rewind_turn("human", "named question", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "named answer", "2026-12-20T09:00:02+09:00"),
            rewind_turn("human", "named again", "2026-12-20T09:00:05+09:00"),
            rewind_turn("assistant", "named answer 2", "2026-12-20T09:00:07+09:00"),
        ],
        "named summary",
        4,
    );
    append_rewind_chat_pair(
        &fx,
        thread_id,
        "2026-12-20T09:00:00+09:00",
        "2026-12-20T09:00:02+09:00",
        "named question",
        "named answer",
    );

    let result = chat
        .rewind(
            &ctx,
            thread_id,
            "2026-12-20T09:00:00+09:00",
            "named question",
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"status": "ok", "removed": 4}));
    let state = read_rewind_conversation(&fx, thread_id);
    assert!(state["turns"].as_array().unwrap().is_empty());
    assert_eq!(state["last_finalized_turn_index"], 0);
    let default_state = read_rewind_conversation(&fx, "default");
    assert_eq!(default_state["turns"].as_array().unwrap().len(), 2);
    let rewinds: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.anima_dir.join("state/chat_rewinds.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rewinds[thread_id]["from"], "2026-12-20T09:00:00+09:00");
    assert_eq!(rewinds[thread_id]["needs_history"], true);
    let logged = activity_entries(&fx);
    let rewound = logged
        .iter()
        .find(|entry| entry["type"] == "conversation_rewound")
        .unwrap();
    assert_eq!(rewound["meta"]["thread_id"], thread_id);
    assert_eq!(rewound["meta"]["removed"], 4);

    let empty = chat
        .rewind(&ctx, "", "2026-12-20T08:00:00+09:00", "default question")
        .await
        .unwrap();
    assert_eq!(empty, json!({"status": "ok", "removed": 2}));
    let default_state = read_rewind_conversation(&fx, "default");
    assert!(default_state["turns"].as_array().unwrap().is_empty());
    let rewinds: Value = serde_json::from_str(
        &std::fs::read_to_string(fx.anima_dir.join("state/chat_rewinds.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rewinds["default"]["needs_history"], true);
}

#[tokio::test]
async fn rewind_distinguishes_same_text_twice_and_ambiguous_is_not_found() {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let chat = chat();
    let thread_id = "same-text";
    let ctx = context(&fx, thread_id);
    write_rewind_state(
        &fx,
        thread_id,
        vec![
            rewind_turn("human", "same text", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "first reply", "2026-12-20T09:00:02+09:00"),
            rewind_turn("human", "same text", "2026-12-20T09:00:05+09:00"),
            rewind_turn("assistant", "second reply", "2026-12-20T09:00:07+09:00"),
        ],
        "",
        4,
    );
    append_rewind_chat_pair(
        &fx,
        thread_id,
        "2026-12-20T09:00:01+09:00",
        "2026-12-20T09:00:02+09:00",
        "same text",
        "first reply",
    );
    append_rewind_chat_pair(
        &fx,
        thread_id,
        "2026-12-20T09:00:06+09:00",
        "2026-12-20T09:00:07+09:00",
        "same text",
        "second reply",
    );

    let result = chat
        .rewind(
            &ctx,
            thread_id,
            "2026-12-20T09:00:06+09:00",
            "same text",
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"status": "ok", "removed": 2}));
    let state = read_rewind_conversation(&fx, thread_id);
    let remaining: Vec<&str> = state["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["content"].as_str().unwrap())
        .collect();
    assert_eq!(remaining, vec!["same text", "first reply"]);

    let early_thread = "same-text-early";
    write_rewind_state(
        &fx,
        early_thread,
        vec![
            rewind_turn("human", "same text", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "first reply", "2026-12-20T09:00:02+09:00"),
            rewind_turn("human", "same text", "2026-12-20T09:00:30+09:00"),
            rewind_turn("assistant", "second reply", "2026-12-20T09:00:32+09:00"),
        ],
        "",
        4,
    );
    append_rewind_chat_pair(
        &fx,
        early_thread,
        "2026-12-20T09:00:00+09:00",
        "2026-12-20T09:00:02+09:00",
        "same text",
        "first reply",
    );
    let early_ctx = context(&fx, early_thread);
    let early = chat
        .rewind(
            &early_ctx,
            early_thread,
            "2026-12-20T09:00:00+09:00",
            "same text",
        )
        .await
        .unwrap();
    assert_eq!(early, json!({"status": "ok", "removed": 4}));

    let ambiguous_thread = "same-text-ambiguous";
    write_rewind_state(
        &fx,
        ambiguous_thread,
        vec![
            rewind_turn("human", "same text", "2026-12-20T09:00:00+09:00"),
            rewind_turn("human", "same text", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "reply", "2026-12-20T09:00:02+09:00"),
        ],
        "",
        3,
    );
    let ambiguous_ctx = context(&fx, ambiguous_thread);
    let ambiguous = chat
        .rewind(
            &ambiguous_ctx,
            ambiguous_thread,
            "2026-12-20T09:00:01+09:00",
            "same text",
        )
        .await
        .unwrap();
    assert_eq!(ambiguous, json!({"code": "not_found"}));
    assert_eq!(
        read_rewind_conversation(&fx, ambiguous_thread)["turns"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn rewind_reports_busy_not_found_and_too_old() {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let chat = chat();
    let thread_id = "errors";
    let ctx = context(&fx, thread_id);
    write_rewind_state(
        &fx,
        thread_id,
        vec![
            rewind_turn("human", "question", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "answer", "2026-12-20T09:00:02+09:00"),
        ],
        "",
        2,
    );

    let lock = chat.thread_lock(thread_id).await;
    let guard = lock.try_lock().unwrap();
    let busy = chat
        .rewind(&ctx, thread_id, "2026-12-20T09:00:00+09:00", "question")
        .await
        .unwrap();
    assert_eq!(busy, json!({"code": "busy"}));
    drop(guard);
    assert_eq!(
        read_rewind_conversation(&fx, thread_id)["turns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(!fx.anima_dir.join("state/chat_rewinds.json").exists());

    let not_found_text = chat
        .rewind(&ctx, thread_id, "2026-12-20T09:00:05+09:00", "different")
        .await
        .unwrap();
    assert_eq!(not_found_text, json!({"code": "not_found"}));
    let too_late = chat
        .rewind(&ctx, thread_id, "2026-12-20T09:00:20+09:00", "question")
        .await
        .unwrap();
    assert_eq!(too_late, json!({"code": "not_found"}));

    let old_thread = "folded";
    write_rewind_state(
        &fx,
        old_thread,
        vec![rewind_turn(
            "assistant",
            "summary only",
            "2026-12-20T08:00:00+09:00",
        )],
        "folded summary",
        1,
    );
    append_rewind_chat_pair(
        &fx,
        old_thread,
        "2026-12-20T09:00:00+09:00",
        "2026-12-20T09:00:02+09:00",
        "folded message",
        "folded reply",
    );
    let old_ctx = context(&fx, old_thread);
    let too_old = chat
        .rewind(
            &old_ctx,
            old_thread,
            "2026-12-20T08:59:58+09:00",
            "folded message",
        )
        .await
        .unwrap();
    assert_eq!(too_old, json!({"code": "too_old"}));
    assert_eq!(
        read_rewind_conversation(&fx, old_thread)["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn seed_engine_id_files(fx: &Fixture, thread_id: &str) {
    crate::rt::engine::claude_session::save_session_id(
        &fx.anima_dir,
        "chat",
        thread_id,
        "claude-session",
    )
    .unwrap();
    let base = fx.anima_dir.join("shortterm/chat");
    let codex_dir = if thread_id == "default" {
        base.clone()
    } else {
        base.join(thread_id)
    };
    std::fs::create_dir_all(&codex_dir).unwrap();
    for name in ["codex_thread_id.txt", "cursor_chat_id.txt"] {
        std::fs::write(codex_dir.join(name), "runtime-session").unwrap();
    }
    let grok_dir = base.join(thread_id);
    std::fs::create_dir_all(&grok_dir).unwrap();
    for name in ["grok_session_id.txt", "agy_session_id.txt"] {
        std::fs::write(grok_dir.join(name), "runtime-session").unwrap();
    }
}

fn assert_engine_ids_cleared(fx: &Fixture, thread_id: &str) {
    assert!(
        crate::rt::engine::claude_session::load_session_id(&fx.anima_dir, "chat", thread_id)
            .is_none()
    );
    let base = fx.anima_dir.join("shortterm/chat");
    let codex_dir = if thread_id == "default" {
        base.clone()
    } else {
        base.join(thread_id)
    };
    for name in ["codex_thread_id.txt", "cursor_chat_id.txt"] {
        assert!(!codex_dir.join(name).exists(), "{thread_id} {name}");
    }
    let grok_dir = base.join(thread_id);
    for name in ["grok_session_id.txt", "agy_session_id.txt"] {
        assert!(!grok_dir.join(name).exists(), "{thread_id} {name}");
    }
}

#[tokio::test]
async fn rewind_clears_engine_ids_evacuates_shortterm_and_clears_history_marker() {
    let (base, _) = fake_llm("never-limited").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    let chat = chat();
    for thread_id in ["default", "named-ids"] {
        let ctx = context(&fx, thread_id);
        write_rewind_state(
            &fx,
            thread_id,
            vec![
                rewind_turn("human", "question", "2026-12-20T09:00:00+09:00"),
                rewind_turn("assistant", "answer", "2026-12-20T09:00:02+09:00"),
            ],
            "",
            1,
        );
        seed_engine_id_files(&fx, thread_id);
        let shortterm = crate::rt::engine::litellm::shortterm::ShortTermMemory::new(
            &fx.anima_dir,
            "chat",
            thread_id,
        );
        shortterm
            .save_state_at(
                &crate::rt::engine::litellm::shortterm::SessionState {
                    accumulated_response: "old context".to_string(),
                    trigger: "chat".to_string(),
                    timestamp: "2026-12-20T09:00:00+09:00".to_string(),
                    ..Default::default()
                },
                "20261220_090000",
            )
            .unwrap();
        let checkpoint = shortterm.checkpoint_path();
        std::fs::write(&checkpoint, "{}").unwrap();

        let result = chat
            .rewind(&ctx, thread_id, "2026-12-20T09:00:00+09:00", "question")
            .await
            .unwrap();
        assert_eq!(result, json!({"status": "ok", "removed": 2}));
        assert_engine_ids_cleared(&fx, thread_id);
        assert!(!shortterm.shortterm_dir().join("session_state.json").exists());
        assert!(!shortterm.shortterm_dir().join("session_state.md").exists());
        assert!(!checkpoint.exists());
        let archived: Vec<_> = std::fs::read_dir(shortterm.archive_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(archived.iter().any(|name| name.ends_with(".json")), "{archived:?}");
        assert!(archived.iter().any(|name| name.ends_with(".md")), "{archived:?}");
        assert!(chat_rewinds::needs_history(&fx.anima_dir, thread_id));

        crate::rt::engine::claude_session::save_session_id(
            &fx.anima_dir,
            "chat",
            thread_id,
            "new-session",
        )
        .unwrap();
        chat_rewinds::clear_needs_history_if_session_created(&fx.anima_dir, thread_id);
        assert!(!chat_rewinds::needs_history(&fx.anima_dir, thread_id));
        assert!(chat_rewinds::hidden_range(&fx.anima_dir, thread_id).is_some());
    }
}

#[test]
fn clear_needs_history_recognizes_each_engine_session_file() {
    let dir = tempfile::tempdir().unwrap();
    let anima_dir = dir.path().join("animas/sora");
    std::fs::create_dir_all(&anima_dir).unwrap();
    for thread_id in ["default", "thread-7"] {
        crate::rt::chat_rewinds::record_rewind(
            &anima_dir,
            thread_id,
            "2026-12-20T09:00:00+09:00",
            "2026-12-20T09:00:05+09:00",
        )
        .unwrap();
        assert!(crate::rt::chat_rewinds::needs_history(&anima_dir, thread_id));
    }

    let base = anima_dir.join("shortterm/chat");
    let mut paths = vec![anima_dir.join("state/current_session_chat.json")];
    for thread_id in ["thread-7", "default"] {
        let codex_dir = if thread_id == "default" {
            base.clone()
        } else {
            base.join(thread_id)
        };
        paths.push(codex_dir.join("codex_thread_id.txt"));
        paths.push(codex_dir.join("cursor_chat_id.txt"));
        paths.push(base.join(thread_id).join("grok_session_id.txt"));
        paths.push(base.join(thread_id).join("agy_session_id.txt"));
    }
    paths.push(anima_dir.join("state/current_session_chat_thread-7.json"));

    for thread_id in ["default", "thread-7"] {
        for path in &paths {
            if !path.exists() {
                continue;
            }
            crate::rt::chat_rewinds::record_rewind(
                &anima_dir,
                thread_id,
                "2026-12-20T09:00:00+09:00",
                "2026-12-20T09:00:05+09:00",
            )
            .unwrap();
            std::fs::write(path, "engine-id").unwrap();
            crate::rt::chat_rewinds::clear_needs_history_if_session_created(&anima_dir, thread_id);
            assert!(
                !crate::rt::chat_rewinds::needs_history(&anima_dir, thread_id),
                "{thread_id} {path:?}"
            );
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[tokio::test]
async fn mode_s_prompt_after_rewind_uses_remaining_history_once() {
    let script = r#"#!/bin/sh
IFS= read -r line
printf '%s\n' "$*" >> "$ANIMAWORKS_PROJECT_DIR/args.txt"
if [ -f "$ANIMAWORKS_PROJECT_DIR/first.json" ]; then
  printf '%s\n' "$line" > "$ANIMAWORKS_PROJECT_DIR/second.json"
else
  printf '%s\n' "$line" > "$ANIMAWORKS_PROJECT_DIR/first.json"
fi
cat <<'JSON'
{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"sess-rewind"}
{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}},"session_id":"sess-rewind"}
{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"sess-rewind"}
{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"sess-rewind","num_turns":1}
JSON
"#;
    let thread_id = "mode-s-rewind";
    let (fx, project, ctx) = mode_s_fixture(script, thread_id).await;
    write_rewind_state(
        &fx,
        thread_id,
        vec![
            rewind_turn("human", "kept question", "2026-12-20T09:00:00+09:00"),
            rewind_turn("assistant", "kept answer", "2026-12-20T09:00:01+09:00"),
            rewind_turn("human", "wrong question", "2026-12-20T09:00:02+09:00"),
            rewind_turn("assistant", "wrong answer", "2026-12-20T09:00:04+09:00"),
        ],
        "",
        2,
    );
    append_rewind_chat_pair(
        &fx,
        thread_id,
        "2026-12-20T09:00:05+09:00",
        "2026-12-20T09:00:06+09:00",
        "wrong question",
        "wrong answer",
    );
    let chat = chat();
    let result = chat
        .rewind(
            &ctx,
            thread_id,
            "2026-12-20T09:00:05+09:00",
            "wrong question",
        )
        .await
        .unwrap();
    assert_eq!(result, json!({"status": "ok", "removed": 2}));
    assert!(chat_rewinds::needs_history(&fx.anima_dir, thread_id));

    for (content, file_name) in [
        ("next question", "first.json"),
        ("after rewind", "second.json"),
    ] {
        let (tx, mut rx) = mpsc::channel::<Value>(32);
        let task_chat = chat.clone();
        let task_ctx = ctx.clone();
        let task_msg = message(content, thread_id);
        let task = tokio::spawn(async move {
            process_message_stream_with(&task_chat, &task_ctx, task_msg, tx, test_deps(), false)
                .await
        });
        while rx.recv().await.is_some() {}
        tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("rewound chat timed out")
            .expect("rewound chat panicked")
            .expect("rewound chat ok");
        let stdin: Value = serde_json::from_str(
            &std::fs::read_to_string(project.join(file_name)).unwrap(),
        )
        .unwrap();
        let prompt = stdin["message"]["content"].as_str().unwrap();
        if file_name == "first.json" {
            assert!(prompt.contains("kept question"), "{prompt}");
            assert!(prompt.contains("kept answer"), "{prompt}");
            assert!(prompt.contains("next question"), "{prompt}");
            assert!(!prompt.contains("wrong question"), "{prompt}");
            assert!(!chat_rewinds::needs_history(&fx.anima_dir, thread_id));
        } else {
            assert_eq!(prompt, "after rewind");
        }
    }
    let args = std::fs::read_to_string(project.join("args.txt")).unwrap();
    let resumed: Vec<bool> = args
        .lines()
        .filter(|line| line.contains("--output-format"))
        .map(|line| line.contains("--resume=sess-rewind"))
        .collect();
    assert_eq!(resumed, vec![false, true], "the next message continues the same session");
}
