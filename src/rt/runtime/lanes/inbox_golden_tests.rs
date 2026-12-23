//! Replays `scripts/golden/inbox_lane.py`: the v1 inbox runs on the
//! prompt-trigger DATA with frozen time and a fake cycle, compared file by file
//! with what v1 wrote.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::*;
use crate::rt::runtime::cycle::CycleSpec;
use crate::rt::runtime::journal::capture;
use crate::rt::runtime::lanes::LaneCtx;
use crate::rt::runtime::lanes::testing::recording_run_cycle;
use crate::rt::triggers::golden_tests::{fixed_now, prepare_fixture};

const ANIMA: &str = "hana";

fn expected_dir(scenario: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/rt/inbox_lane/expected")
        .join(scenario)
}

/// v1's path normalization, longest form first, for both the resolved and the given paths.
fn normalize(text: &str, tmp_root: &Path, data: &Path, anima: &Path) -> String {
    let mut pairs: Vec<(String, &str)> = Vec::new();
    for (path, token) in [
        (anima.to_path_buf(), "<ANIMA>"),
        (data.join("shared"), "<SHARED>"),
        (data.to_path_buf(), "<DATA>"),
        (tmp_root.to_path_buf(), "<TMP>"),
    ] {
        if let Ok(resolved) = path.canonicalize() {
            pairs.push((resolved.display().to_string(), token));
        }
        pairs.push((path.display().to_string(), token));
    }
    pairs.sort_by_key(|(raw, _)| std::cmp::Reverse(raw.len()));
    let mut out = text.to_string();
    for (raw, token) in pairs {
        out = out.replace(&raw, token);
    }
    out
}

fn file_names(dir: &Path) -> String {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().map(|t| t.is_file()).unwrap_or(false))
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    if names.is_empty() {
        String::new()
    } else {
        names.join("\n") + "\n"
    }
}

/// Seed the same `board_mention` message as the generator: an inbox message
/// from mika with the board writer's legacy reply prefix and board metadata.
fn seed_board_mention(data: &Path) {
    let content = "[board_reply:channel=general,from=mika]\n\
mikaさんがボード #general であなたをメンションしました:\n\n\
ボードでメンションされました\n\n\
返信するには `animaworks-tool board post general -` を実行し、本文を標準入力で渡してください。";
    let message = json!({
        "id": "20260102_030405_123456",
        "thread_id": "20260102_030405_123456",
        "reply_to": "",
        "from_person": "mika",
        "to_person": ANIMA,
        "type": "board_mention",
        "content": content,
        "attachments": [],
        "intent": "",
        "timestamp": "2026-01-02T03:04:05.123456+09:00",
        "source": "anima",
        "source_message_id": "",
        "external_user_id": "",
        "external_channel_id": "",
        "external_thread_ts": "",
        "origin_chain": [],
        "meta": {
            "board_channel": "general",
            "board_post_id": "post-board-mention-1",
        },
    });
    let inbox_dir = data.join("shared/inbox").join(ANIMA);
    std::fs::create_dir_all(&inbox_dir).unwrap();
    std::fs::write(
        inbox_dir.join("20260102_030405_123456.json"),
        serde_json::to_string_pretty(&message).unwrap(),
    )
    .unwrap();
}

const DELEGATION_TASK_IDS: [(&str, &str); 4] = [
    ("done", "aaaaaaaaaaaa"),
    ("cancelled", "bbbbbbbbbbbb"),
    ("in_progress", "cccccccccccc"),
    ("pending", "dddddddddddd"),
];
const MISSING_TASK_ID: &str = "eeeeeeeeeeee";

fn scenario_message(
    idx: usize,
    from_person: &str,
    content: &str,
    source: &str,
    intent: &str,
    meta: Value,
) -> Value {
    scenario_message_ex(
        idx,
        from_person,
        content,
        source,
        intent,
        meta,
        ("", "", "", ""),
    )
}

fn scenario_message_ex(
    idx: usize,
    from_person: &str,
    content: &str,
    source: &str,
    intent: &str,
    meta: Value,
    external: (&str, &str, &str, &str),
) -> Value {
    let (external_user_id, external_channel_id, external_thread_ts, source_message_id) = external;
    json!({
        "id": format!("20260102_020000_{idx:06}"),
        "thread_id": "",
        "reply_to": "",
        "from_person": from_person,
        "to_person": ANIMA,
        "type": "message",
        "content": content,
        "attachments": [],
        "intent": intent,
        "timestamp": format!("2026-01-02T02:{idx:02}:05.123456+09:00"),
        "source": source,
        "source_message_id": source_message_id,
        "external_user_id": external_user_id,
        "external_channel_id": external_channel_id,
        "external_thread_ts": external_thread_ts,
        "origin_chain": [],
        "meta": meta,
    })
}

fn seed_delegation_tasks(anima_dir: &Path) {
    use crate::rt::board::queue::TaskQueueManager;
    let manager = TaskQueueManager::new(anima_dir, false).expect("open task queue");
    let mut meta = Map::new();
    meta.insert("executor".into(), json!("taskexec"));
    for (status, task_id) in DELEGATION_TASK_IDS {
        let initial = if status == "in_progress" {
            "in_progress"
        } else {
            "pending"
        };
        manager
            .add_task(
                "anima",
                &format!("委譲タスク {status}"),
                ANIMA,
                &format!("{status} task"),
                None,
                Some(task_id),
                Some(&meta),
                initial,
            )
            .expect("seed delegation task");
        if status == "done" || status == "cancelled" {
            manager
                .update_status(task_id, status, None)
                .expect("set delegation task state");
        }
    }
}

fn write_scenario_inbox(data: &Path, messages: &[Value]) {
    let inbox_dir = data.join("shared/inbox").join(ANIMA);
    for entry in std::fs::read_dir(&inbox_dir).unwrap().flatten() {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("json") {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    for message in messages {
        let id = message.get("id").and_then(Value::as_str).unwrap();
        std::fs::write(
            inbox_dir.join(format!("{id}.json")),
            serde_json::to_string_pretty(message).unwrap(),
        )
        .unwrap();
    }
}

fn seed_scenario_inbox(data: &Path, anima_dir: &Path, scenario: &str) {
    let messages = match scenario {
        "delegation_states" => {
            seed_delegation_tasks(anima_dir);
            let done = DELEGATION_TASK_IDS[0].1;
            let cancelled = DELEGATION_TASK_IDS[1].1;
            let in_progress = DELEGATION_TASK_IDS[2].1;
            let pending = DELEGATION_TASK_IDS[3].1;
            vec![
                scenario_message(
                    1,
                    "mika",
                    &format!("[タスク委譲]\n完了したタスクの連絡\n\nタスクID: {done}"),
                    "anima",
                    "delegation",
                    json!({"task_id": done}),
                ),
                scenario_message(
                    2,
                    "mika",
                    &format!("[タスク委譲]\nキャンセルされたタスクの連絡\n\nタスクID: {cancelled}"),
                    "anima",
                    "delegation",
                    json!({"task_id": cancelled}),
                ),
                scenario_message(
                    3,
                    "mika",
                    &format!("[タスク委譲]\n進行中のタスクの連絡\n\nタスクID: {in_progress}"),
                    "anima",
                    "delegation",
                    json!({}),
                ),
                scenario_message(
                    4,
                    "mika",
                    &format!(
                        "[タスク委譲]\n待機中のタスクの連絡\n\nタスクID: {pending}\n詳細: {}",
                        "あ".repeat(1200)
                    ),
                    "anima",
                    "delegation",
                    json!({"task_id": pending}),
                ),
                scenario_message(
                    5,
                    "kaito",
                    "通常会話のメッセージです",
                    "human",
                    "",
                    json!({}),
                ),
            ]
        }
        "delegation_missing" => vec![
            scenario_message(
                1,
                "mika",
                &format!("[タスク委譲]\n未登録タスクの連絡\n\nタスクID: {MISSING_TASK_ID}"),
                "anima",
                "delegation",
                json!({"task_id": MISSING_TASK_ID}),
            ),
            scenario_message(
                2,
                "mika",
                "[タスク委譲]\nタスクIDのない委譲",
                "anima",
                "delegation",
                json!({}),
            ),
        ],
        "defer_self_notice" => {
            let mut slack =
                scenario_message(1, "kaito", "Slackからの依頼です。", "slack", "", json!({}));
            slack["external_user_id"] = json!("U1001");
            slack["external_channel_id"] = json!("C2002");
            slack["external_thread_ts"] = json!("1700000000.000100");
            slack["source_message_id"] = json!("slack-msg-1");
            vec![
                slack,
                scenario_message(
                    2,
                    "hana",
                    "タスク「aaaaaaaaaaaa」が完了しました。",
                    "anima",
                    "",
                    json!({"event": "task_completed"}),
                ),
                scenario_message(
                    3,
                    "hana",
                    "[Thread context]\ncontext line\n[/Thread context]\n\
                     タスク「bbbbbbbbbbbb」が完了しました。",
                    "anima",
                    "",
                    json!({}),
                ),
            ]
        }
        "self_notice_only" => vec![
            scenario_message(
                1,
                "hana",
                "タスク「aaaaaaaaaaaa」が完了しました。",
                "anima",
                "",
                json!({"event": "task_completed"}),
            ),
            scenario_message(
                2,
                "hana",
                "タスク「bbbbbbbbbbbb」が完了しました。",
                "anima",
                "",
                json!({}),
            ),
        ],
        "overflow" => (1..=12)
            .map(|idx| {
                scenario_message(
                    idx,
                    "mika",
                    &format!("溢れテストメッセージ {idx}"),
                    "anima",
                    "",
                    json!({}),
                )
            })
            .collect(),
        "stale_retries" => vec![
            scenario_message(
                1,
                "mika",
                "再試行上限を超えた古い未読です。",
                "anima",
                "",
                json!({}),
            ),
            scenario_message(
                2,
                "kaito",
                "まだ処理できる新しい未読です。",
                "human",
                "",
                json!({}),
            ),
        ],
        "external_senders" => vec![
            scenario_message_ex(
                1,
                "kaito",
                "Slackからの依頼です。",
                "slack",
                "",
                json!({}),
                ("U1001", "C2002", "1700000000.000100", "slack-msg-1"),
            ),
            scenario_message_ex(
                2,
                "kaito",
                "Slackの観察メモです。",
                "slack",
                "observe",
                json!({}),
                ("U1001", "C2003", "", "slack-msg-2"),
            ),
            scenario_message_ex(
                3,
                "kaito",
                "Chatworkからの依頼です。",
                "chatwork",
                "",
                json!({}),
                ("", "room-123", "", "chatwork-msg-1"),
            ),
            scenario_message_ex(
                4,
                "kaito",
                "Discordからの依頼です。",
                "discord",
                "",
                json!({}),
                ("D1001", "discord-channel-1", "", "discord-msg-1"),
            ),
            scenario_message(5, "kaito", "人間からの依頼です。", "human", "", json!({})),
            scenario_message(
                6,
                "mika",
                "エージェントからの連絡です。",
                "anima",
                "",
                json!({}),
            ),
        ],
        "external_auto_reply" => vec![scenario_message_ex(
            1,
            "kaito",
            "Slackからの依頼です。",
            "slack",
            "",
            json!({}),
            ("U1001", "C2002", "1700000000.000100", "slack-msg-1"),
        )],
        _ => unreachable!("unknown scenario {scenario}"),
    };
    write_scenario_inbox(data, &messages);
}

/// Seed one scenario inbox message over v1's retry limit, matching the
/// generator's `stale_retries` setup (compact JSON, no trailing newline).
fn seed_stale_retry_counts(data: &Path, anima_dir: &Path) {
    let inbox_dir = data.join("shared/inbox").join(ANIMA);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&inbox_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let first = files.first().expect("scenario inbox message");
    let mut counts = Map::new();
    counts.insert(
        first.file_name().unwrap().to_string_lossy().to_string(),
        json!(4),
    );
    let state_dir = anima_dir.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("inbox_read_counts.json"),
        serde_json::to_string(&Value::Object(counts)).unwrap(),
    )
    .unwrap();
}

fn enable_slack_auto_response(data: &Path) {
    let config_path = data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["external_messaging"]["slack"]["auto_response"] = json!(true);
    std::fs::write(
        config_path,
        serde_json::to_string_pretty(&config).unwrap() + "\n",
    )
    .unwrap();
}

/// Seed the same retry counts as the generator's `retry_limit` scenario: the
/// first 10 non-delegation inbox files at 3.
fn seed_retry_counts(data: &Path, anima_dir: &Path) {
    let inbox_dir = data.join("shared/inbox").join(ANIMA);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&inbox_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let mut counts = Map::new();
    for path in files {
        let raw = std::fs::read_to_string(&path).unwrap();
        let msg: Value = serde_json::from_str(&raw).unwrap();
        if msg.get("intent").and_then(Value::as_str) == Some("delegation") {
            continue;
        }
        counts.insert(
            path.file_name().unwrap().to_string_lossy().to_string(),
            json!(3),
        );
        if counts.len() == 10 {
            break;
        }
    }
    let state_dir = anima_dir.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("inbox_read_counts.json"),
        serde_json::to_string(&Value::Object(counts)).unwrap(),
    )
    .unwrap();
}

async fn replay(scenario: &str, seed_retries: bool) {
    let (tmp, data) = prepare_fixture();
    let anima_dir = data.join("animas").join(ANIMA);
    if scenario == "external_auto_reply" {
        enable_slack_auto_response(&data);
    }
    if scenario == "board_mention" {
        seed_board_mention(&data);
    } else if matches!(
        scenario,
        "delegation_states"
            | "delegation_missing"
            | "defer_self_notice"
            | "self_notice_only"
            | "overflow"
            | "stale_retries"
            | "external_senders"
            | "external_auto_reply"
    ) {
        seed_scenario_inbox(&data, &anima_dir, scenario);
    }
    if seed_retries {
        seed_retry_counts(&data, &anima_dir);
    }
    if scenario == "stale_retries" {
        seed_stale_retry_counts(&data, &anima_dir);
    }

    let scenario_owned = scenario.to_string();
    let (run, seen) = recording_run_cycle(move |spec| {
        if scenario_owned == "cycle_error" {
            return Err(anyhow::anyhow!("synthetic provider failure"));
        }
        let summary = if matches!(
            scenario_owned.as_str(),
            "answered"
                | "board_mention"
                | "delegation_states"
                | "delegation_missing"
                | "defer_self_notice"
                | "self_notice_only"
                | "overflow"
                | "stale_retries"
                | "external_senders"
                | "external_auto_reply"
        ) {
            "Inbox synthetic cycle".to_string()
        } else {
            String::new()
        };
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "responded".into(),
            summary,
            duration_ms: 100,
            ..Default::default()
        })
    });
    let ctx = LaneCtx {
        anima: ANIMA.into(),
        anima_dir: anima_dir.clone(),
        data_dir: data.clone(),
        clock: Arc::new(fixed_now),
        run_cycle: run,
        internal_auth: None,
    };
    let _ = capture::take_finalized();
    let lane = InboxLane::new(ctx, Arc::new(tokio::sync::Mutex::new(())));
    let result = lane.process_inbox_message().await.unwrap();

    let specs = seen.lock().unwrap().clone();
    assert_eq!(
        specs.len(),
        1,
        "{scenario}: expected exactly one cycle spec"
    );
    let spec: &CycleSpec = &specs[0];
    if scenario == "board_mention" {
        let env_value = |key: &str| {
            spec.extra_env
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(
            env_value("ANIMAWORKS_BOARD_REPLY_CHANNELS"),
            Some("general"),
            "{scenario}: only the triggering board channel suppresses replies"
        );
        let triggers: Value =
            serde_json::from_str(env_value("ANIMAWORKS_RUN_TRIGGERS").unwrap()).unwrap();
        let mention = triggers
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry.get("type").and_then(Value::as_str) == Some("board_mention"))
            .expect("board_mention run trigger");
        assert_eq!(
            mention.get("board_channel").and_then(Value::as_str),
            Some("general")
        );
        assert_eq!(
            mention.get("board_post_id").and_then(Value::as_str),
            Some("post-board-mention-1")
        );
    }
    let own_model = crate::rt::config::load_model_config_in(&data, &anima_dir)
        .unwrap()
        .model;
    let model = spec
        .model_config_override
        .as_ref()
        .map_or(own_model, |config| config.model.clone());
    let result_json = serde_json::to_string_pretty(&json!({
        "trigger": result.trigger,
        "thread_id": spec.thread_id,
        "model": model,
        "action": result.action,
        "stop_kind": result.stop_kind,
        "summary": result.summary,
    }))
    .unwrap()
        + "\n";

    let finalized = capture::take_finalized();
    assert_eq!(
        finalized.len(),
        1,
        "{scenario}: expected exactly one finalized journal"
    );
    let journal: String = finalized.concat();

    let mut activity_files: Vec<PathBuf> = std::fs::read_dir(anima_dir.join("activity_log"))
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    activity_files.retain(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"));
    activity_files.sort();
    let activity: String = activity_files
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap_or_default())
        .collect();

    // The env v1 exports to the engine for this run, in v1's order.
    let cycle_env: String = ["ANIMAWORKS_BOARD_REPLY_CHANNELS", "ANIMAWORKS_RUN_TRIGGERS"]
        .iter()
        .map(|key| {
            let value = spec
                .extra_env
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .map(|(_, value)| value.as_str())
                .unwrap_or("<missing>");
            format!("{key}={value}\n")
        })
        .collect();

    let inbox_dir = data.join("shared/inbox").join(ANIMA);
    let mut actual: Vec<(String, String)> = vec![
        ("prompt.txt".to_string(), spec.prompt.clone()),
        ("cycle_env.txt".to_string(), cycle_env),
        ("result.json".to_string(), result_json),
        ("journal.jsonl".to_string(), journal),
        ("activity.jsonl".to_string(), activity),
        ("inbox.txt".to_string(), file_names(&inbox_dir)),
        (
            "processed.txt".to_string(),
            file_names(&inbox_dir.join("processed")),
        ),
        (
            "overflow.txt".to_string(),
            file_names(&anima_dir.join("state/overflow_inbox")),
        ),
        (
            "state/inbox_read_counts.json".to_string(),
            std::fs::read_to_string(anima_dir.join("state/inbox_read_counts.json")).unwrap(),
        ),
    ];
    let reads_dir = data.join("shared/reads/board");
    if reads_dir.is_dir() {
        let mut reads_files: Vec<PathBuf> = std::fs::read_dir(&reads_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        reads_files.sort();
        for path in reads_files {
            let name = format!(
                "shared/reads/board/{}",
                path.file_name().unwrap().to_string_lossy()
            );
            actual.push((name, std::fs::read_to_string(&path).unwrap()));
        }
    }
    if matches!(scenario, "overflow" | "stale_retries") {
        let overflow_dir = anima_dir.join("state/overflow_inbox");
        let mut overflow_files: Vec<PathBuf> = std::fs::read_dir(&overflow_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        overflow_files.sort();
        for path in overflow_files {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            actual.push((
                format!("state/overflow_inbox/{name}"),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
    if matches!(
        scenario,
        "delegation_states" | "delegation_missing" | "external_senders"
    ) {
        actual.push((
            "episodes/2026-01-02.md".to_string(),
            std::fs::read_to_string(anima_dir.join("episodes/2026-01-02.md"))
                .expect("expected episode file"),
        ));
    }

    let expected = expected_dir(scenario);
    let mut failures = Vec::new();
    let mut expected_count = 0;
    for entry in walk(&expected) {
        expected_count += 1;
        let rel = entry
            .strip_prefix(&expected)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let want = std::fs::read_to_string(&entry).unwrap();
        match actual.iter().find(|(name, _)| *name == rel) {
            None => failures.push(format!("{scenario}/{rel}: not produced")),
            Some((_, text)) => {
                let got = normalize(text, tmp.path(), &data, &anima_dir);
                if let Ok(dump) = std::env::var("RT_GOLDEN_DUMP") {
                    let out = Path::new(&dump).join(scenario).join(&rel);
                    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
                    std::fs::write(out, &got).unwrap();
                }
                if got != want {
                    failures.push(format!(
                        "{scenario}/{rel}:\n--- v1\n{want}\n--- rust\n{got}"
                    ));
                }
            }
        }
    }
    assert_eq!(expected_count, actual.len(), "{scenario}: file sets differ");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[tokio::test]
async fn inbox_lane_answered_matches_v1_golden() {
    replay("answered", false).await;
}

#[tokio::test]
async fn inbox_lane_empty_response_matches_v1_golden() {
    replay("empty_response", false).await;
}

#[tokio::test]
async fn inbox_lane_cycle_error_matches_v1_golden() {
    replay("cycle_error", false).await;
}

#[tokio::test]
async fn inbox_lane_retry_limit_matches_v1_golden() {
    replay("retry_limit", true).await;
}

#[tokio::test]
async fn inbox_lane_board_mention_matches_v1_golden() {
    replay("board_mention", false).await;
}

#[tokio::test]
async fn inbox_lane_delegation_states_matches_v1_golden() {
    replay("delegation_states", false).await;
}

#[tokio::test]
async fn inbox_lane_delegation_missing_matches_v1_golden() {
    replay("delegation_missing", false).await;
}

#[tokio::test]
async fn inbox_lane_defer_self_notice_matches_v1_golden() {
    replay("defer_self_notice", false).await;
}

#[tokio::test]
async fn inbox_lane_self_notice_only_matches_v1_golden() {
    replay("self_notice_only", false).await;
}

#[tokio::test]
async fn inbox_lane_overflow_matches_v1_golden() {
    replay("overflow", false).await;
}

#[tokio::test]
async fn inbox_lane_stale_retries_matches_v1_golden() {
    replay("stale_retries", false).await;
}

#[tokio::test]
async fn inbox_lane_external_senders_matches_v1_golden() {
    replay("external_senders", false).await;
}

#[tokio::test]
async fn inbox_lane_external_auto_reply_matches_v1_golden() {
    replay("external_auto_reply", false).await;
}

#[test]
fn board_mention_channel_uses_meta_then_legacy_prefix() {
    let item = |kind: &str, meta: Value, content: &str| InboxItem {
        msg: serde_json::from_value(json!({
            "id": "m1",
            "from_person": "mika",
            "to_person": ANIMA,
            "type": kind,
            "content": content,
            "meta": meta,
        }))
        .unwrap(),
        path: PathBuf::from("m1.json"),
    };
    let meta_item = item(
        "board_mention",
        json!({"board_channel": "general", "board_post_id": "p1"}),
        "[board_reply:channel=legacy,from=mika]\nbody",
    );
    assert_eq!(board_mention_channel(&meta_item), "general");

    let legacy_item = item(
        "board_mention",
        json!({}),
        "[board_reply:channel=team,from=mika]\nbody",
    );
    assert_eq!(board_mention_channel(&legacy_item), "team");

    let ignored = item(
        "message",
        json!({"board_channel": "ignored"}),
        "[board_reply:channel=ignored,from=mika]\nbody",
    );
    assert_eq!(board_mention_channel(&ignored), "");

    let channels: Vec<String> =
        board_mention_suppression_channels(&[meta_item, legacy_item, ignored])
            .into_iter()
            .collect();
    assert_eq!(channels, vec!["general", "team"]);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out.sort();
    out
}
