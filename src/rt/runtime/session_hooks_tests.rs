//! Unit tests for the chat-session hooks (CY4d): engine-session clearing,
//! clean starts, Mode S compaction/guard, and short-term handoff.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, TimeZone};
use serde_json::{Value, json};

use super::session_hooks;
use crate::rt::config::ModelConfig;
use crate::rt::engine::claude_session;
use crate::rt::engine::litellm::context::ContextTracker;
use crate::rt::engine::litellm::shortterm::ShortTermMemory;

struct TempAnima {
    _tmp: tempfile::TempDir,
    anima_dir: PathBuf,
}

impl TempAnima {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let anima_dir = root.join("data/animas/hina");
        fs::create_dir_all(&anima_dir).unwrap();
        Self {
            _tmp: tmp,
            anima_dir,
        }
    }
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn fixed_now() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 12, 20, 10, 0, 0)
        .unwrap()
}

fn seed_all_engine_sessions(anima_dir: &Path, session_type: &str, thread_id: &str) {
    let state_name = if thread_id.is_empty() || thread_id == "default" {
        format!("current_session_{session_type}.json")
    } else {
        format!("current_session_{session_type}_{thread_id}.json")
    };
    write_file(
        &anima_dir.join("state").join(state_name),
        &json!({"session_id": "sdk-session"}).to_string(),
    );
    let base = anima_dir.join("shortterm").join(session_type);
    let codex_path = if thread_id.is_empty() || thread_id == "default" {
        base.join("codex_thread_id.txt")
    } else {
        base.join(thread_id).join("codex_thread_id.txt")
    };
    write_file(&codex_path, "codex-thread");
    let cursor_path = if thread_id.is_empty() || thread_id == "default" {
        base.join("cursor_chat_id.txt")
    } else {
        base.join(thread_id).join("cursor_chat_id.txt")
    };
    write_file(&cursor_path, "cursor-chat");
    write_file(
        &base.join(thread_id).join("grok_session_id.txt"),
        "grok-session",
    );
    write_file(
        &base.join(thread_id).join("agy_session_id.txt"),
        "agy-session",
    );
}

#[test]
fn clear_all_engine_sessions_clears_every_engine_file_for_the_thread() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    seed_all_engine_sessions(anima, "chat", "default");
    seed_all_engine_sessions(anima, "chat", "thr-1");

    session_hooks::clear_all_engine_sessions(anima, "chat", "default");

    assert!(!anima.join("state/current_session_chat.json").exists());
    assert!(!anima.join("shortterm/chat/codex_thread_id.txt").exists());
    assert!(!anima.join("shortterm/chat/cursor_chat_id.txt").exists());
    assert!(
        !anima
            .join("shortterm/chat/default/grok_session_id.txt")
            .exists()
    );
    assert!(
        !anima
            .join("shortterm/chat/default/agy_session_id.txt")
            .exists()
    );

    // Other threads stay intact.
    assert!(anima.join("state/current_session_chat_thr-1.json").exists());
    assert!(
        anima
            .join("shortterm/chat/thr-1/codex_thread_id.txt")
            .exists()
    );
    assert!(
        anima
            .join("shortterm/chat/thr-1/cursor_chat_id.txt")
            .exists()
    );
    assert!(
        anima
            .join("shortterm/chat/thr-1/grok_session_id.txt")
            .exists()
    );
    assert!(
        anima
            .join("shortterm/chat/thr-1/agy_session_id.txt")
            .exists()
    );

    // Empty thread_id normalizes to "default".
    seed_all_engine_sessions(anima, "chat", "default");
    session_hooks::clear_all_engine_sessions(anima, "chat", "");
    assert!(!anima.join("state/current_session_chat.json").exists());
    assert!(!anima.join("shortterm/chat/codex_thread_id.txt").exists());
    assert!(!anima.join("shortterm/chat/cursor_chat_id.txt").exists());
    assert!(
        !anima
            .join("shortterm/chat/default/grok_session_id.txt")
            .exists()
    );
    assert!(
        !anima
            .join("shortterm/chat/default/agy_session_id.txt")
            .exists()
    );
}

#[tokio::test]
async fn prepare_clean_start_clears_shortterm_and_engine_sessions_for_non_chat() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let shortterm_dir = anima.join("shortterm/heartbeat");
    write_file(&shortterm_dir.join("session_state.json"), "{}");
    write_file(&shortterm_dir.join("session_state.md"), "old");
    write_file(&shortterm_dir.join("stream_checkpoint.json"), "{}");
    seed_all_engine_sessions(anima, "heartbeat", "default");

    session_hooks::prepare_clean_start(anima, "heartbeat", "heartbeat", "default").await;

    assert!(!shortterm_dir.join("session_state.json").exists());
    assert!(!shortterm_dir.join("session_state.md").exists());
    assert!(!shortterm_dir.join("stream_checkpoint.json").exists());
    assert!(!anima.join("state/current_session_heartbeat.json").exists());
    assert!(
        !anima
            .join("shortterm/heartbeat/codex_thread_id.txt")
            .exists()
    );
    assert!(
        !anima
            .join("shortterm/heartbeat/cursor_chat_id.txt")
            .exists()
    );
    assert!(
        !anima
            .join("shortterm/heartbeat/grok_session_id.txt")
            .exists()
    );
    assert!(
        !anima
            .join("shortterm/heartbeat/agy_session_id.txt")
            .exists()
    );

    // Chat is not a clean-start trigger.
    let chat_dir = anima.join("shortterm/chat/default");
    write_file(&chat_dir.join("session_state.json"), "{}");
    seed_all_engine_sessions(anima, "chat", "default");
    session_hooks::prepare_clean_start(anima, "chat", "chat", "default").await;
    assert!(chat_dir.join("session_state.json").exists());
    assert!(anima.join("state/current_session_chat.json").exists());
    assert!(anima.join("shortterm/chat/codex_thread_id.txt").exists());
    assert!(
        anima
            .join("shortterm/chat/default/grok_session_id.txt")
            .exists()
    );
    assert!(
        anima
            .join("shortterm/chat/default/agy_session_id.txt")
            .exists()
    );
}

#[tokio::test]
async fn compact_mode_s_shared_extracts_activity_saves_shortterm_and_clears_session() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let now = fixed_now();
    let log = anima.join("activity_log/2026-12-20.jsonl");
    let entries = [
        json!({
            "ts": "2026-12-20T09:00:00+09:00",
            "type": "message_received",
            "content": "最初の依頼",
            "channel": "chat",
            "meta": {"from_type": "human", "thread_id": "default"},
            "ctx": "chat"
        }),
        json!({
            "ts": "2026-12-20T09:00:01+09:00",
            "type": "tool_use",
            "content": "fallback input",
            "tool": "Read",
            "channel": "chat",
            "meta": {"args": {"path": "a.txt"}, "tool_use_id": "t1", "thread_id": "default"},
            "ctx": "chat"
        }),
        json!({
            "ts": "2026-12-20T09:00:02+09:00",
            "type": "tool_result",
            "content": "file body",
            "channel": "chat",
            "meta": {"tool_use_id": "t1", "thread_id": "default"},
            "ctx": "chat"
        }),
        json!({
            "ts": "2026-12-20T09:00:03+09:00",
            "type": "response_sent",
            "summary": "summary only",
            "content": "回答です",
            "channel": "chat",
            "meta": {"thread_id": "default"},
            "ctx": "chat"
        }),
    ];
    let text = entries
        .iter()
        .map(|entry| entry.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    write_file(&log, &(text + "\n"));
    write_file(
        &anima.join("state/current_session_chat.json"),
        &json!({"session_id": "sdk-1"}).to_string(),
    );

    let compacted = session_hooks::compact_mode_s_shared(
        anima,
        "default",
        "session_recycled",
        "Auto-saved before session recycling",
        now,
    )
    .await;
    assert!(compacted);
    assert!(!anima.join("state/current_session_chat.json").exists());

    let shortterm_dir = anima.join("shortterm/chat");
    let state: Value = serde_json::from_str(
        &fs::read_to_string(shortterm_dir.join("session_state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["session_id"], "");
    assert_eq!(state["timestamp"], "2026-12-20T10:00:00+09:00");
    assert_eq!(state["trigger"], "session_recycled");
    assert_eq!(state["original_prompt"], "最初の依頼");
    assert_eq!(
        state["accumulated_response"],
        "user: 最初の依頼\nassistant: 回答です"
    );
    assert_eq!(
        state["tool_uses"],
        json!([{"name": "Read", "input": "{'path': 'a.txt'}", "result": "file body"}])
    );
    assert_eq!(state["notes"], "Auto-saved before session recycling");
    assert_eq!(state["context_usage_ratio"].as_f64(), Some(0.0));
    assert_eq!(state["turn_count"], 0);
    assert!(shortterm_dir.join("session_state.md").exists());
}

fn seed_claude_state(anima: &Path, session_id: &str, created_at: &str, last_ratio: f64) {
    write_file(
        &anima.join("state/current_session_chat.json"),
        &json!({
            "session_id": session_id,
            "timestamp": "2026-12-20T09:00:00+09:00",
            "created_at": created_at,
            "updated_at": "2026-12-20T09:30:00+09:00",
            "baseline_tokens": 1000,
            "last_tokens": 50000,
            "last_ratio": last_ratio,
            "model": "claude-opus-4-6",
            "swept_at": ""
        })
        .to_string(),
    );
}

fn seed_recyclable_activity(anima: &Path) {
    let entries = [
        json!({
            "ts": "2026-12-20T09:30:00+09:00",
            "type": "message_received",
            "content": "こんにちは",
            "channel": "chat",
            "meta": {"from_type": "human", "thread_id": "default"},
            "ctx": "chat"
        }),
        json!({
            "ts": "2026-12-20T09:30:01+09:00",
            "type": "response_sent",
            "content": "やあ",
            "channel": "chat",
            "meta": {"thread_id": "default"},
            "ctx": "chat"
        }),
    ];
    let text = entries
        .iter()
        .map(|entry| entry.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    write_file(&anima.join("activity_log/2026-12-20.jsonl"), &(text + "\n"));
}

#[tokio::test]
async fn guard_recycles_over_ceiling_with_activity_and_shortterm() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let now = fixed_now();
    seed_claude_state(anima, "sdk-ceiling", "2026-12-20T09:00:00+00:00", 0.9);
    seed_recyclable_activity(anima);
    let model = ModelConfig {
        model: "claude-opus-4-6".into(),
        context_absolute_ceiling: 0.75,
        max_session_age_hours: 48.0,
        ..Default::default()
    };

    let kept = session_hooks::guard_chat_sdk_session(anima, "default", &model, now).await;
    assert!(kept.is_none());
    assert!(!anima.join("state/current_session_chat.json").exists());

    let shortterm_state: Value = serde_json::from_str(
        &fs::read_to_string(anima.join("shortterm/chat/session_state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(shortterm_state["trigger"], "session_recycled");
    assert_eq!(
        shortterm_state["accumulated_response"],
        "user: こんにちは\nassistant: やあ"
    );
    assert_eq!(
        shortterm_state["notes"],
        "Auto-saved before session recycling"
    );

    let log = fs::read_to_string(anima.join("activity_log/2026-12-20.jsonl")).unwrap();
    let recycled = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|entry| entry["type"] == "session_recycled")
        .expect("session_recycled entry");
    assert_eq!(recycled["summary"], "SDK chat session recycled (ceiling)");
    assert_eq!(recycled["ctx"], "chat");
    assert_eq!(recycled["meta"]["reason"], "ceiling");
    assert_eq!(recycled["meta"]["last_ratio"], 0.9);
    assert_eq!(recycled["meta"]["session_id"], "sdk-ceiling");
    assert_eq!(recycled["meta"]["thread_id"], "default");
    assert!(recycled["meta"]["age_hours"].as_f64().unwrap() < 48.0);
}

#[tokio::test]
async fn guard_recycles_over_max_age_with_activity_and_shortterm() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let now = fixed_now();
    // Naive timestamp is treated as UTC, matching v1 `fromisoformat` fallback.
    seed_claude_state(anima, "sdk-age", "2026-12-17T00:00:00", 0.1);
    seed_recyclable_activity(anima);
    let model = ModelConfig {
        model: "claude-opus-4-6".into(),
        context_absolute_ceiling: 0.75,
        max_session_age_hours: 48.0,
        ..Default::default()
    };

    let kept = session_hooks::guard_chat_sdk_session(anima, "default", &model, now).await;
    assert!(kept.is_none());
    assert!(!anima.join("state/current_session_chat.json").exists());
    assert!(anima.join("shortterm/chat/session_state.json").exists());
    let log = fs::read_to_string(anima.join("activity_log/2026-12-20.jsonl")).unwrap();
    let recycled = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|entry| entry["type"] == "session_recycled")
        .expect("session_recycled entry");
    assert_eq!(recycled["summary"], "SDK chat session recycled (max_age)");
    assert_eq!(recycled["meta"]["reason"], "max_age");
    assert!(recycled["meta"]["age_hours"].as_f64().unwrap() >= 48.0);
}

#[tokio::test]
async fn guard_keeps_session_under_both_limits() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let now = fixed_now();
    seed_claude_state(anima, "sdk-kept", "2026-12-20T08:00:00+00:00", 0.2);
    let model = ModelConfig {
        model: "claude-opus-4-6".into(),
        context_absolute_ceiling: 0.75,
        max_session_age_hours: 48.0,
        ..Default::default()
    };
    let kept = session_hooks::guard_chat_sdk_session(anima, "default", &model, now).await;
    let kept = kept.expect("state kept");
    assert_eq!(kept.session_id, "sdk-kept");
    assert!(anima.join("state/current_session_chat.json").exists());
    assert!(!anima.join("shortterm/chat/session_state.json").exists());
    assert!(!anima.join("activity_log/2026-12-20.jsonl").exists());
}

#[tokio::test]
async fn guard_clears_empty_session_id_state() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let now = fixed_now();
    seed_claude_state(anima, "", "2026-12-20T09:00:00+00:00", 0.9);
    let model = ModelConfig {
        model: "claude-opus-4-6".into(),
        ..Default::default()
    };
    assert!(
        session_hooks::guard_chat_sdk_session(anima, "default", &model, now)
            .await
            .is_none()
    );
    assert!(!anima.join("state/current_session_chat.json").exists());
}

#[tokio::test]
async fn save_handoff_shortterm_writes_state_and_markdown_at_frozen_now() {
    let tmp = TempAnima::new();
    let anima = &tmp.anima_dir;
    let shortterm = ShortTermMemory::new(anima, "chat", "default");
    shortterm.ensure_ready().await.unwrap();
    let mut tracker = ContextTracker::new("openai/m", 0.5, 0.75, 0, 200_000);
    tracker.update_from_usage(10_000, 1);
    tracker.update_from_usage(110_000, 1);
    assert!(tracker.threshold_exceeded());
    let tools = vec![
        json!({"tool_name": "Read", "tool_id": "t1", "input_summary": "a.txt", "result_summary": "ok", "is_error": false}),
    ];

    session_hooks::save_handoff_shortterm(
        &shortterm,
        &session_hooks::HandoffShortterm {
            result_text: "done text",
            tool_records: &tools,
            session_id: "sess-1",
            turn_count: 2,
            trigger: "chat",
            prompt: "prompt",
        },
        &tracker,
        fixed_now(),
    )
    .unwrap();

    let text = fs::read_to_string(anima.join("shortterm/chat/session_state.json")).unwrap();
    assert!(!text.ends_with('\n'));
    let state: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        state,
        json!({
            "session_id": "sess-1",
            "timestamp": "2026-12-20T10:00:00+09:00",
            "trigger": "chat",
            "original_prompt": "prompt",
            "accumulated_response": "done text",
            "tool_uses": tools,
            "context_usage_ratio": 0.55,
            "turn_count": 2,
            "notes": ""
        })
    );
    assert!(anima.join("shortterm/chat/session_state.md").exists());
}

#[test]
fn claude_state_loader_reads_seeded_fixture() {
    let tmp = TempAnima::new();
    seed_claude_state(
        &tmp.anima_dir,
        "sdk-loader",
        "2026-12-20T09:00:00+00:00",
        0.4,
    );
    let state = claude_session::load_state(&tmp.anima_dir, "chat", "default").unwrap();
    assert_eq!(state.session_id, "sdk-loader");
    assert_eq!(state.last_ratio, 0.4);
}
