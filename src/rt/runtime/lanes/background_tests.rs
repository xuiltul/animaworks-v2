use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::json;

use super::*;
use crate::rt::runtime::lanes::testing::{lane_data, recording_run_cycle};
use crate::rt::runtime::lanes::{LaneCtx, RunCycleFn};

fn activity_entries(anima_dir: &Path) -> Vec<Value> {
    let path = anima_dir.join("activity_log").join("2026-12-20.jsonl");
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    raw.lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("activity json"))
        .collect()
}

fn set_heartbeat_config(ctx: &LaneCtx, key: &str, value: Value) {
    let path = ctx.data_dir.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("config")).expect("json");
    config["heartbeat"][key] = value;
    std::fs::write(&path, serde_json::to_string_pretty(&config).expect("json"))
        .expect("write config");
}

#[tokio::test]
async fn heartbeat_happy_path_writes_prompt_activity_episode_outcome_and_next_wake() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    std::fs::write(
        ctx.data_dir.join("models.json"),
        json!({"openai/primary-model": {"harness_profile": "lean"}}).to_string(),
    )
    .unwrap();
    let anima_dir = ctx.anima_dir.clone();
    let journal_seen = Arc::new(AtomicBool::new(false));
    let journal_seen_in_fake = journal_seen.clone();
    let anima_for_fake = anima_dir.clone();
    let (run, seen) = recording_run_cycle(move |spec| {
        let checkpoint = anima_for_fake.join("state/heartbeat_checkpoint.json");
        assert!(
            checkpoint.exists(),
            "checkpoint must exist during the cycle"
        );
        let journal = anima_for_fake.join("shortterm/streaming_journal_heartbeat.jsonl");
        let journal_text = std::fs::read_to_string(&journal).unwrap_or_default();
        if journal_text.contains("\"ev\"") && journal_text.contains("\"start\"") {
            journal_seen_in_fake.store(true, Ordering::SeqCst);
        }
        assert_eq!(spec.trigger, "heartbeat");
        std::fs::write(
            anima_for_fake.join("state/heartbeat_done.json"),
            json!({
                "ts": "2026-12-20T10:00:00+09:00",
                "outcome": "act",
                "next_wake_minutes": 25,
                "wake_reason": "test wake"
            })
            .to_string(),
        )
        .unwrap();
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "responded".into(),
            summary: "did useful work".into(),
            duration_ms: 5,
            ..Default::default()
        })
    });
    ctx.run_cycle = run;
    let lane = BackgroundLane::new(
        ctx.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
        LaneHooks::default(),
    );

    let result = lane
        .run_heartbeat(HeartbeatContext::default())
        .await
        .unwrap();
    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "did useful work");
    assert!(
        journal_seen.load(Ordering::SeqCst),
        "journal must be open during the cycle"
    );

    let specs = seen.lock().unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].trigger, "heartbeat");
    assert_eq!(specs[0].thread_id, "default");
    assert!(!specs[0].prompt.is_empty(), "heartbeat prompt must be sent");
    assert!(
        !anima_dir
            .join("shortterm/streaming_journal_heartbeat.jsonl")
            .exists()
    );

    let entries = activity_entries(&anima_dir);
    let types: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry.get("type").and_then(Value::as_str))
        .collect();
    assert!(types.contains(&"heartbeat_start"), "types: {types:?}");
    assert!(types.contains(&"heartbeat_end"), "types: {types:?}");
    let end = entries
        .iter()
        .rev()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("heartbeat_end"))
        .expect("heartbeat_end");
    assert_eq!(end["summary"], "did useful work");
    let outcome = &end["meta"]["outcome"];
    assert_eq!(outcome["outcome"], "act");
    assert_eq!(outcome["profile"], "lean");
    assert_eq!(outcome["next_wake_minutes"], 25);

    let episode = std::fs::read_to_string(anima_dir.join("episodes/2026-12-20.md"))
        .expect("episode appended");
    assert!(episode.contains("did useful work"));

    let next = std::fs::read_to_string(anima_dir.join("state/heartbeat_next.json"))
        .expect("next wake written");
    let next: Value = serde_json::from_str(&next).unwrap();
    assert_eq!(next["minutes"], 25);
    assert_eq!(next["requested_minutes"], 25);
    assert_eq!(next["due_at"], "2026-12-20T10:25:00+09:00");
}

#[tokio::test]
async fn heartbeat_hard_timeout_uses_the_cycle_deadline_and_writes_the_recovery_note() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    set_heartbeat_config(&ctx, "full_profile_hard_timeout_seconds", json!(7));
    let anima_dir = ctx.anima_dir.clone();
    let saw_deadline = Arc::new(AtomicBool::new(false));
    let saw_deadline_in_fake = saw_deadline.clone();
    let (run, seen) = recording_run_cycle(move |spec| {
        if spec.deadline.is_some() {
            saw_deadline_in_fake.store(true, Ordering::SeqCst);
        }
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "error".into(),
            stop_kind: "stream_error".into(),
            reason: "timeout".into(),
            summary: "deadline reached".into(),
            ..Default::default()
        })
    });
    ctx.run_cycle = run;
    let lane = BackgroundLane::new(
        ctx,
        Arc::new(tokio::sync::Mutex::new(())),
        LaneHooks::default(),
    );

    let result = lane
        .run_heartbeat(HeartbeatContext::default())
        .await
        .unwrap();
    assert!(
        saw_deadline.load(Ordering::SeqCst),
        "fake must see spec.deadline"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(result.action, "timeout");
    assert_eq!(result.summary, "Hard timeout after 7s");
    assert_eq!(result.duration_ms, 7000);

    let note =
        std::fs::read_to_string(anima_dir.join("state/recovery_note.md")).expect("recovery note");
    assert!(note.contains("7"), "note: {note}");
    assert!(note.contains("Heartbeat"), "note: {note}");

    let entries = activity_entries(&anima_dir);
    let end = entries
        .iter()
        .rev()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("heartbeat_end"))
        .expect("heartbeat_end");
    assert_eq!(end["meta"]["status"], "timeout");
    assert_eq!(end["meta"]["hard_timeout_s"], 7);
    assert!(
        !anima_dir
            .join("shortterm/streaming_journal_heartbeat.jsonl")
            .exists()
    );
}

#[tokio::test]
async fn heartbeat_failure_logs_failure_activity_and_returns_the_error() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    let anima_dir = ctx.anima_dir.clone();
    let (run, seen) = recording_run_cycle(|_spec| Err(anyhow::anyhow!("boom failure")));
    ctx.run_cycle = run;
    let lane = BackgroundLane::new(
        ctx,
        Arc::new(tokio::sync::Mutex::new(())),
        LaneHooks::default(),
    );

    let err = lane
        .run_heartbeat(HeartbeatContext::default())
        .await
        .expect_err("failure must propagate");
    assert!(err.to_string().contains("boom failure"));
    assert_eq!(seen.lock().unwrap().len(), 1);

    let entries = activity_entries(&anima_dir);
    let end = entries
        .iter()
        .rev()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("heartbeat_end"))
        .expect("heartbeat_end");
    assert_eq!(end["summary"], "[ERROR] Error: boom failure");
    assert_eq!(end["meta"]["status"], "failed");
    assert_eq!(end["meta"]["phase"], "run_heartbeat");
    assert_eq!(end["meta"]["error"], "boom failure");

    let note =
        std::fs::read_to_string(anima_dir.join("state/recovery_note.md")).expect("recovery note");
    assert!(note.contains("boom failure"), "note: {note}");
    assert!(note.contains("未処理メッセージ数: 0"), "note: {note}");
    assert!(
        !anima_dir
            .join("shortterm/streaming_journal_heartbeat.jsonl")
            .exists()
    );
    assert!(anima_dir.join("state/heartbeat_checkpoint.json").exists());
}

#[tokio::test]
async fn cron_run_sends_the_cron_prompt_trigger_thread_id_activity_and_log() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    let anima_dir = ctx.anima_dir.clone();
    let (run, seen) = recording_run_cycle(|spec| {
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "responded".into(),
            summary: "cron done".into(),
            duration_ms: 12,
            ..Default::default()
        })
    });
    ctx.run_cycle = run;
    let released = Arc::new(AtomicUsize::new(0));
    let released_hook = released.clone();
    let wake = Arc::new(AtomicUsize::new(0));
    let wake_hook = wake.clone();
    let hooks = LaneHooks {
        lock_released: Arc::new(move || {
            released_hook.fetch_add(1, Ordering::SeqCst);
        }),
        wake_tasks: Arc::new(move || {
            wake_hook.fetch_add(1, Ordering::SeqCst);
        }),
    };
    let lane = BackgroundLane::new(ctx, Arc::new(tokio::sync::Mutex::new(())), hooks);

    let result = lane
        .run_cron_task("morning-brief", "Describe the morning", None, Vec::new())
        .await
        .unwrap();
    assert_eq!(result.action, "responded");
    assert_eq!(result.summary, "cron done");

    let specs = seen.lock().unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].trigger, "cron:morning-brief");
    assert_eq!(specs[0].thread_id, cron_thread_id("morning-brief"));
    assert_eq!(specs[0].thread_id, "cron-morning-brief");
    assert!(specs[0].prompt.contains("morning-brief"));
    assert!(specs[0].prompt.contains("Describe the morning"));

    let entries = activity_entries(&anima_dir);
    let cron_entry = entries
        .iter()
        .rev()
        .find(|entry| entry.get("type").and_then(Value::as_str) == Some("cron_executed"))
        .expect("cron_executed");
    assert_eq!(cron_entry["summary"], "タスク: morning-brief");
    assert_eq!(cron_entry["content"], "cron done");
    assert_eq!(cron_entry["meta"]["task_name"], "morning-brief");
    assert_eq!(cron_entry["meta"]["duration_ms"], 12);
    assert_eq!(cron_entry["meta"]["status"], "completed");
    assert_eq!(cron_entry["meta"]["skill_rejections"], json!([]));
    assert_eq!(cron_entry["meta"]["skill_warnings"], json!([]));

    let log = std::fs::read_to_string(anima_dir.join("state/cron_logs/2026-12-20.jsonl"))
        .expect("cron log");
    let line: Value = serde_json::from_str(log.lines().next().expect("log line")).unwrap();
    assert_eq!(line["timestamp"], "2026-12-20T10:00:00+09:00");
    assert_eq!(line["task"], "morning-brief");
    assert_eq!(line["summary"], "cron done");
    assert_eq!(line["duration_ms"], 12);
    assert_eq!(line["skill_rejections"], json!([]));

    assert_eq!(released.load(Ordering::SeqCst), 1);
    assert_eq!(wake.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn heartbeat_and_cron_are_serialized_by_the_shared_lock() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    let ordering = Arc::new(Mutex::new(Vec::<String>::new()));
    let ordering_for_run = ordering.clone();
    let run: RunCycleFn = Arc::new(move |spec: crate::rt::runtime::cycle::CycleSpec| {
        let log = ordering_for_run.clone();
        let trigger = spec.trigger.clone();
        let fut: BoxFuture<'static, Result<CycleResult>> = Box::pin(async move {
            log.lock().unwrap().push(format!("{trigger}:start"));
            tokio::task::yield_now().await;
            log.lock().unwrap().push(format!("{trigger}:end"));
            Ok(CycleResult {
                trigger,
                action: "responded".into(),
                summary: "ok".into(),
                ..Default::default()
            })
        });
        fut
    });
    ctx.run_cycle = run;
    let released = Arc::new(AtomicUsize::new(0));
    let released_hook = released.clone();
    let wake = Arc::new(AtomicUsize::new(0));
    let wake_hook = wake.clone();
    let ordering_release = ordering.clone();
    let ordering_wake = ordering.clone();
    let hooks = LaneHooks {
        lock_released: Arc::new(move || {
            released_hook.fetch_add(1, Ordering::SeqCst);
            ordering_release.lock().unwrap().push("released".into());
        }),
        wake_tasks: Arc::new(move || {
            wake_hook.fetch_add(1, Ordering::SeqCst);
            ordering_wake.lock().unwrap().push("wake".into());
        }),
    };
    let lane = BackgroundLane::new(ctx, Arc::new(tokio::sync::Mutex::new(())), hooks);

    let (hb, cron) = tokio::join!(
        lane.run_heartbeat(HeartbeatContext::default()),
        lane.run_cron_task("ordering-task", "Serialize me", None, Vec::new())
    );
    hb.unwrap();
    cron.unwrap();

    let log = ordering.lock().unwrap().clone();
    let cycle_events: Vec<&String> = log
        .iter()
        .filter(|entry| entry.ends_with(":start") || entry.ends_with(":end"))
        .collect();
    assert_eq!(cycle_events.len(), 4, "log: {log:?}");
    for pair in cycle_events.chunks(2) {
        let first = pair[0].trim_end_matches(":start");
        let second = pair[1].trim_end_matches(":end");
        assert!(pair[0].ends_with(":start"), "log: {log:?}");
        assert!(pair[1].ends_with(":end"), "log: {log:?}");
        assert_eq!(
            first, second,
            "heartbeat and cron must not overlap: {log:?}"
        );
    }
    assert_eq!(released.load(Ordering::SeqCst), 2);
    assert_eq!(wake.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn hooks_are_called_once_per_run() {
    let (_tmp, mut ctx, _) = lane_data("openai/primary-model", None, "http://127.0.0.1:9");
    let (run, _seen) = recording_run_cycle(|spec| {
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "responded".into(),
            summary: "ok".into(),
            ..Default::default()
        })
    });
    ctx.run_cycle = run;
    let released = Arc::new(AtomicUsize::new(0));
    let released_hook = released.clone();
    let wake = Arc::new(AtomicUsize::new(0));
    let wake_hook = wake.clone();
    let hooks = LaneHooks {
        lock_released: Arc::new(move || {
            released_hook.fetch_add(1, Ordering::SeqCst);
        }),
        wake_tasks: Arc::new(move || {
            wake_hook.fetch_add(1, Ordering::SeqCst);
        }),
    };
    let lane = BackgroundLane::new(ctx, Arc::new(tokio::sync::Mutex::new(())), hooks);

    lane.run_heartbeat(HeartbeatContext::default())
        .await
        .unwrap();
    assert_eq!(released.load(Ordering::SeqCst), 1);
    assert_eq!(wake.load(Ordering::SeqCst), 1);

    lane.run_cron_task("hook-task", "Hook test", None, Vec::new())
        .await
        .unwrap();
    assert_eq!(released.load(Ordering::SeqCst), 2);
    assert_eq!(wake.load(Ordering::SeqCst), 1);
}
