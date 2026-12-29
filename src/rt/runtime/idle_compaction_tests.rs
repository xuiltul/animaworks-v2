use super::*;

use std::os::unix::fs::PermissionsExt;

use crate::rt::runtime::chat::{ChatMessage, ChatSender, process_message_stream_with};
use crate::rt::runtime::cycle::tests::{Fixture, fake_llm, fixture, spec, test_deps};

const COMPACTED: &str = r#"{"type":"system","subtype":"compact_boundary","session_id":"sdk-1","compact_metadata":{"trigger":"manual","pre_tokens":120000,"post_tokens":4000}}"#;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn update_json(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    edit(&mut value);
    fs::write(path, value.to_string()).unwrap();
}

/// A Claude-mode anima whose fake CLI logs its input and prints `compact_line` for `/compact`.
async fn claude_fixture(compact_line: &str) -> (Fixture, ChatContext) {
    let (base, _bodies) = fake_llm("never-limited").await;
    let fx = fixture(&base, "claude-opus-5-6", &[]);
    update_json(&fx.data.join("models.json"), |models| {
        models["claude-opus-5-6"] = json!({"context_window": 200000, "mode": "S"});
    });
    let cli = fx.data.join("fake-claude");
    let log = fx.data.join("calls.log");
    write(
        &cli,
        &format!(
            r#"#!/bin/sh
IFS= read -r line
for arg in "$@"; do case "$arg" in --resume=*) printf '%s ' "$arg" >> '{log}';; esac; done
printf '%s\n' "$line" >> '{log}'
case "$line" in
*/compact*)
  printf '%s\n' '{compact_line}'
  printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"","session_id":"sdk-1"}}' ;;
*)
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"hello"}}}},"session_id":"sdk-1"}}'
  printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"hello","session_id":"sdk-1","num_turns":1}}' ;;
esac
"#,
            log = log.display()
        ),
    );
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let mut spec = spec(&fx, "message:alice");
    spec.extra_env = vec![(
        "ANIMAWORKS_CLAUDE_CLI".to_string(),
        cli.to_string_lossy().into_owned(),
    )];
    let ctx = ChatContext::from_spec(spec);
    (fx, ctx)
}

fn write_session(fx: &Fixture, tokens: i64, ratio: f64) {
    // `created_at` is compared with the fixture's clock (2026-12-20 10:00 JST).
    write(
        &fx.anima_dir.join("state/current_session_chat.json"),
        &json!({
            "session_id": "sdk-1", "timestamp": "2026-12-20T00:00:00+00:00",
            "created_at": "2026-12-20T00:00:00+00:00", "updated_at": "2026-12-20T00:00:00+00:00",
            "baseline_tokens": 20000, "last_tokens": tokens, "last_ratio": ratio,
            "model": "claude-opus-5-6", "swept_at": ""
        })
        .to_string(),
    );
}

fn session(fx: &Fixture) -> claude_session::SessionState {
    claude_session::load_state(&fx.anima_dir, "chat", "default").expect("session kept")
}

fn calls(fx: &Fixture) -> String {
    fs::read_to_string(fx.data.join("calls.log")).unwrap_or_default()
}

fn mark(mode: &str, model: &str, last: &str) -> ThreadMark {
    ThreadMark {
        last_response_at: last.to_string(),
        mode: mode.to_string(),
        model: model.to_string(),
        credential: Some("proxy".to_string()),
        trigger: "message:alice".to_string(),
        handled: String::new(),
    }
}

fn idle_claude_mark() -> ThreadMark {
    mark("s", "claude-opus-5-6", "2026-12-20T09:05:00+09:00")
}

fn activity(fx: &Fixture, kind: &str) -> Vec<Value> {
    fs::read_dir(fx.anima_dir.join("activity_log"))
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>()
        })
        .filter(|entry| entry["type"] == kind)
        .collect()
}

fn write_history(fx: &Fixture, turns: usize) -> PathBuf {
    let turns: Vec<Value> = (0..turns)
        .map(|i| {
            json!({"role": if i % 2 == 0 { "human" } else { "assistant" },
                   "content": format!("turn {i}"), "timestamp": "2026-12-20T09:00:00+09:00"})
        })
        .collect();
    let path = fx.anima_dir.join("state/conversation.json");
    write(
        &path,
        &json!({"anima_name": "hina", "turns": turns, "compressed_summary": "older"}).to_string(),
    );
    path
}

/// The conversation helper answers from the fake endpoint.
fn use_fake_helper(fx: &Fixture) {
    update_json(&fx.data.join("config.json"), |config| {
        config["helper_models"] =
            json!({"episode_summary": {"model": "openai/primary-model", "credential": "proxy"}});
    });
}

/// `fake_llm` streams; the helper wants one JSON answer.
async fn json_llm() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen = bodies.clone();
    let app = axum::Router::new().fallback(move |body: String| {
        seen.lock().unwrap().push(body);
        async {
            axum::Json(json!({"choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "new summary"}}]}))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, bodies)
}

#[test]
fn a_thread_is_due_from_55_minutes_until_a_day_and_only_once() {
    let now = DateTime::parse_from_rfc3339("2026-12-20T10:00:00+09:00").unwrap();
    let due = |last: &str| is_due(&mark("s", "m", last), now);
    assert!(!due("2026-12-20T09:05:01+09:00"));
    assert!(due("2026-12-20T09:05:00+09:00"));
    assert!(due("2026-12-19T10:00:01+09:00"));
    assert!(!due("2026-12-19T10:00:00+09:00"));
    assert!(!due(""));
    let mut handled = idle_claude_mark();
    handled.handled = handled.last_response_at.clone();
    assert!(!is_due(&handled, now));
}

#[tokio::test]
async fn an_idle_claude_thread_is_compacted_in_its_session_once() {
    let (fx, ctx) = claude_fixture(COMPACTED).await;
    write_session(&fx, 120_000, 0.6);
    save_mark(&fx.anima_dir, "default", &idle_claude_mark());
    let chat = AnimaChat::new();
    assert_eq!(due_threads(&fx.anima_dir, ctx.now()), ["default"]);

    compact_idle_thread(&chat, &ctx, "default", &test_deps()).await;

    let calls_made = calls(&fx);
    assert_eq!(calls_made.lines().count(), 1, "{calls_made}");
    assert!(calls_made.starts_with("--resume=sdk-1 "), "{calls_made}");
    assert!(calls_made.contains("/compact"), "{calls_made}");
    let state = session(&fx);
    assert_eq!(
        (state.session_id.as_str(), state.last_tokens),
        ("sdk-1", 4000)
    );
    assert_eq!(state.last_ratio, 0.02);
    let logged = activity(&fx, IDLE);
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0]["meta"]["pre_tokens"], 120000);
    assert!(due_threads(&fx.anima_dir, ctx.now()).is_empty());
}

#[tokio::test]
async fn a_small_claude_session_is_left_alone() {
    let (fx, ctx) = claude_fixture(COMPACTED).await;
    write_session(&fx, 49_999, 0.25);
    save_mark(&fx.anima_dir, "default", &idle_claude_mark());
    compact_idle_thread(&AnimaChat::new(), &ctx, "default", &test_deps()).await;
    assert_eq!(calls(&fx), "");
    assert!(due_threads(&fx.anima_dir, ctx.now()).is_empty());
}

#[tokio::test]
async fn a_failed_compaction_keeps_the_session_and_is_not_repeated() {
    let (fx, ctx) = claude_fixture(r#"{"type":"system","subtype":"status"}"#).await;
    write_session(&fx, 120_000, 0.6);
    let before = session(&fx);
    save_mark(&fx.anima_dir, "default", &idle_claude_mark());
    let chat = AnimaChat::new();
    compact_idle_thread(&chat, &ctx, "default", &test_deps()).await;
    assert_eq!(session(&fx), before);
    assert!(activity(&fx, IDLE).is_empty());
    assert!(due_threads(&fx.anima_dir, ctx.now()).is_empty());

    let (mode, ok) = chat
        .compact_session_with(&ctx, "default", &test_deps())
        .await;
    assert_eq!((mode.as_str(), ok), ("s", false));
    assert_eq!(session(&fx), before);
}

#[tokio::test]
async fn a_thread_that_is_answering_is_tried_again_later() {
    let (fx, ctx) = claude_fixture(COMPACTED).await;
    write_session(&fx, 120_000, 0.6);
    save_mark(&fx.anima_dir, "default", &idle_claude_mark());
    let chat = AnimaChat::new();
    let lock = chat.thread_lock("default").await;
    let guard = lock.lock().await;
    compact_idle_thread(&chat, &ctx, "default", &test_deps()).await;
    assert_eq!(calls(&fx), "");
    drop(guard);
    assert_eq!(due_threads(&fx.anima_dir, ctx.now()), ["default"]);
}

#[tokio::test]
async fn manual_compaction_ignores_the_size_limit() {
    let (fx, ctx) = claude_fixture(COMPACTED).await;
    write_session(&fx, 10_000, 0.05);
    let (mode, ok) = AnimaChat::new()
        .compact_session_with(&ctx, "default", &test_deps())
        .await;
    assert_eq!((mode.as_str(), ok), ("s", true));
    assert_eq!(activity(&fx, MANUAL).len(), 1);
}

/// Every mode without a resumed session: the turns the prompt no longer shows are summarized.
#[tokio::test]
async fn idle_threads_of_the_other_modes_get_their_history_summarized() {
    for mode in ["a", "c", "x", "y"] {
        let (base, bodies) = json_llm().await;
        let fx = fixture(&base, "openai/primary-model", &[]);
        use_fake_helper(&fx);
        let path = write_history(&fx, 20);
        save_mark(
            &fx.anima_dir,
            "default",
            &mark(mode, "some/model", "2026-12-20T09:05:00+09:00"),
        );
        let ctx = ChatContext::from_spec(spec(&fx, "message:alice"));
        compact_idle_thread(&AnimaChat::new(), &ctx, "default", &test_deps()).await;

        let history: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            history["turns"].as_array().unwrap().len(),
            15,
            "mode {mode}"
        );
        assert_eq!(history["turns"][0]["content"], "turn 5");
        assert_eq!(history["compressed_summary"], "new summary");
        assert_eq!(history["compressed_turn_count"], 5);
        let sent = bodies.lock().unwrap()[0].clone();
        assert!(sent.contains("older") && sent.contains("turn 4") && !sent.contains("turn 5"));
        assert_eq!(activity(&fx, IDLE)[0]["meta"]["mode"], mode);
    }
}

#[tokio::test]
async fn a_failing_helper_keeps_the_history() {
    let (base, _bodies) = fake_llm("primary-model").await;
    let fx = fixture(&base, "openai/primary-model", &[]);
    use_fake_helper(&fx);
    let path = write_history(&fx, 20);
    let before = fs::read_to_string(&path).unwrap();
    let ctx = ChatContext::from_spec(spec(&fx, "message:alice"));
    let (mode, ok) = AnimaChat::new()
        .compact_session_with(&ctx, "default", &test_deps())
        .await;
    assert_eq!((mode.as_str(), ok), ("a", false));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn a_full_claude_session_is_compacted_before_the_message_and_marked_after_it() {
    let (fx, ctx) = claude_fixture(COMPACTED).await;
    write_session(&fx, 160_000, 0.8);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(64);
    let drain = tokio::spawn(async move {
        let mut types = Vec::new();
        while let Some(chunk) = rx.recv().await {
            types.push(chunk["type"].as_str().unwrap_or_default().to_string());
        }
        types
    });
    let message = ChatMessage {
        content: "next question".to_string(),
        display_message: None,
        from_person: "alice".to_string(),
        images: Vec::new(),
        attachment_paths: Vec::new(),
        files: Vec::new(),
        intent: String::new(),
        thread_id: "default".to_string(),
        source: String::new(),
        voice_mode: false,
        model: None,
        effort: None,
            sender: ChatSender::Human,
    };
    process_message_stream_with(&AnimaChat::new(), &ctx, message, tx, test_deps(), false)
        .await
        .unwrap();
    let types = drain.await.unwrap();
    assert!(
        types.contains(&"compression_start".to_string()),
        "{types:?}"
    );
    assert!(types.contains(&"cycle_done".to_string()), "{types:?}");

    let calls_made = calls(&fx);
    let lines: Vec<&str> = calls_made.lines().collect();
    assert_eq!(lines.len(), 2, "{calls_made}");
    assert!(lines[0].contains("/compact"));
    // The same session answers: it was not discarded.
    assert!(lines[1].starts_with("--resume=sdk-1 ") && lines[1].contains("next question"));
    assert_eq!(activity(&fx, CONTEXT_LIMIT).len(), 1);
    assert!(activity(&fx, "session_recycled").is_empty());

    let saved = load_mark(&fx.anima_dir, "default").unwrap();
    assert_eq!(saved.last_response_at, "2026-12-20T10:00:00+09:00");
    assert_eq!(
        (saved.mode.as_str(), saved.model.as_str()),
        ("s", "claude-opus-5-6")
    );
    assert_eq!(saved.trigger, "message:alice");
}

#[tokio::test]
async fn a_claude_session_is_large_at_200k_tokens_or_at_the_ceiling() {
    let (fx, _ctx) = claude_fixture(COMPACTED).await;
    let model = ModelConfig::default();
    for (tokens, ratio, expected) in [
        (199_999, 0.2, false),
        (200_000, 0.2, true),
        (150_000, 0.75, true),
    ] {
        write_session(&fx, tokens, ratio);
        assert_eq!(
            near_context_limit(&fx.anima_dir, "default", &model),
            expected,
            "{tokens} {ratio}"
        );
    }
}
