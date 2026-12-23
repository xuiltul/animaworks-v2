//! Golden tests for v1 trigger prompts against `tests/fixtures/rt/triggers/`.

use super::chat::{chat_history, chat_prompt};
use super::cron::cron_prompt;
use super::heartbeat::heartbeat_prompt;
use super::inbox::{Env, inbox_prompt};
use super::task::{task_prompt, task_prompt_with_completed_results};
use crate::rt::model::Message;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("triggers")
}

fn load_messages(inbox_dir: &Path) -> Vec<Message> {
    let mut files: Vec<PathBuf> = fs::read_dir(inbox_dir)
        .expect("read inbox fixture directory")
        .map(|entry| entry.expect("inbox dir entry").path())
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|path| {
            let raw =
                fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
        })
        .collect()
}

/// Empty dirs the v1 generator creates; git does not keep empty dirs, so recreate them.
const EMPTY_DIRS: &[&str] = &[
    "animas/hana/activity_log",
    "animas/hana/episodes",
    "animas/hana/knowledge",
    "animas/hana/procedures",
    "animas/hana/shortterm",
    "animas/hana/skills",
    "animas/hana/state/background_notifications",
    "animas/hana/state/pending/failed",
    "animas/hana/state/pending/processing",
    "animas/hana/state/task_results",
    "common_knowledge",
    "common_skills",
    "shared/channels",
    "shared/users",
    "tmp/attachments",
];

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create fixture copy dir");
    for entry in fs::read_dir(src).expect("read fixture dir") {
        let entry = entry.expect("fixture entry");
        let target = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy fixture file");
        }
    }
}

pub(crate) fn prepare_fixture() -> (TempDir, PathBuf) {
    let root = fixture_root();
    let tmp = tempfile::tempdir().expect("temp dir");
    let data_dir = tmp.path().join("data");
    copy_dir(&root.join("data"), &data_dir);
    for dir in EMPTY_DIRS {
        fs::create_dir_all(data_dir.join(dir)).expect("create empty fixture dir");
    }
    // `*.sqlite3` is gitignored, so the fixture keeps the v1 task board as a SQL dump.
    let board = data_dir.join("shared").join("taskboard.sqlite3");
    let _ = fs::remove_file(&board);
    let dump = fs::read_to_string(data_dir.join("shared").join("taskboard.sql"))
        .expect("read task board dump");
    rusqlite::Connection::open(&board)
        .and_then(|conn| conn.execute_batch(&dump))
        .expect("rebuild task board from dump");
    (tmp, data_dir)
}

fn apply_p3_task_sql(data_dir: &Path) {
    let shared = data_dir.join("shared");
    let sql = fs::read_to_string(shared.join("taskboard_p3.sql")).expect("read P3 task board SQL");
    rusqlite::Connection::open(shared.join("taskboard.sqlite3"))
        .and_then(|conn| conn.execute_batch(&sql))
        .expect("apply P3 task board SQL");
}

pub(crate) fn fixed_now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.123456+09:00")
        .expect("fixed timestamp")
}

fn env_for<'a>(data_dir: &'a Path, anima_dir: &'a Path) -> Env<'a> {
    Env {
        data_dir,
        anima_dir,
        now: fixed_now(),
    }
}

fn golden(root: &Path, case: &str) -> String {
    fs::read_to_string(root.join("golden").join(format!("{case}.txt")))
        .unwrap_or_else(|e| panic!("read {case} golden: {e}"))
}

fn assert_archived_matches(anima_dir: &Path, archived: &[PathBuf]) {
    let root = fixture_root();
    let raw = fs::read_to_string(root.join("golden").join("heartbeat__archived.json"))
        .expect("read heartbeat archived golden");
    let expected: Vec<String> = serde_json::from_str(&raw).expect("parse archived golden");
    let actual: Vec<String> = archived
        .iter()
        .map(|path| {
            path.strip_prefix(anima_dir)
                .unwrap_or_else(|e| {
                    panic!("archived path {} not under anima dir: {e}", path.display())
                })
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(actual, expected, "archived paths differ from v1 golden");
}

#[test]
fn inbox_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let golden = golden(&root, "inbox__mixed");

    let messages = load_messages(&data_dir.join("shared").join("inbox").join("hana"));
    assert_eq!(messages.len(), 16, "fixture should include overflow path");

    let env = env_for(&data_dir, &anima_dir);

    let result = inbox_prompt(&env, &messages).expect("inbox prompt builds");
    assert_eq!(result.prompt, golden, "inbox prompt differs from v1 golden");
    assert_eq!(result.presented_ids.len(), 14);
    assert!(
        !result
            .presented_ids
            .contains(&"20260102_010000_000006".to_string())
    );
    assert!(
        !result
            .presented_ids
            .contains(&"20260102_010000_000007".to_string())
    );
    assert_eq!(result.delegation_items.len(), 1);
    assert_eq!(result.delegation_items[0].task_id, "a1b2c3d4e5f6");
    assert_eq!(result.delegation_items[0].state, "pending");
    assert!(!result.delegation_items[0].unresolved);
}

#[test]
fn heartbeat_plain_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let prep = heartbeat_prompt(&env, None, None).expect("heartbeat prompt builds");
    assert_eq!(
        prep.prompt,
        golden(&root, "heartbeat__plain"),
        "heartbeat plain prompt differs from v1 golden"
    );
    assert_archived_matches(&anima_dir, &prep.archived);
}

#[test]
fn heartbeat_wake_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let wake = serde_json::json!({
        "kind": "self",
        "reason": "未完了タスクの確認",
        "due_at": "2026-01-02T03:04:05.123456+09:00",
    });
    let prep = heartbeat_prompt(&env, Some(&wake), None).expect("heartbeat prompt builds");
    assert_eq!(
        prep.prompt,
        golden(&root, "heartbeat__wake"),
        "heartbeat wake prompt differs from v1 golden"
    );
    assert_archived_matches(&anima_dir, &prep.archived);
}

#[test]
fn heartbeat_digest_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let wake = serde_json::json!({"kind": "interval", "minutes": 30});
    let digest_command = serde_json::json!({
        "command": "echo delta-report",
        "exit_code": 0,
        "output": "delta-report",
        "stderr": "",
        "changed": true,
        "checked_at": "2026-01-02T03:04:05.123456+09:00",
        "unchanged_since": "2026-01-02T03:04:05.123456+09:00",
    });
    let prep = heartbeat_prompt(&env, Some(&wake), Some(&digest_command))
        .expect("heartbeat prompt builds");
    assert_eq!(
        prep.prompt,
        golden(&root, "heartbeat__digest"),
        "heartbeat digest prompt differs from v1 golden"
    );
    assert_archived_matches(&anima_dir, &prep.archived);
}

#[test]
fn cron_plain_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let prompt_text = cron_prompt(&env, "daily_report", "今日のレポートを作成する", None, &[])
        .expect("cron prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "cron__plain"),
        "cron plain prompt differs from v1 golden"
    );
}

#[test]
fn cron_command_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let prompt_text = cron_prompt(
        &env,
        "daily_report",
        "前段コマンドの出力を確認して要約する",
        Some("command line 1\ncommand line 2"),
        &[],
    )
    .expect("cron prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "cron__command"),
        "cron command prompt differs from v1 golden"
    );
}

#[test]
fn cron_skills_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let skills = vec!["weekly-report".to_string()];
    let prompt_text = cron_prompt(
        &env,
        "weekly_report",
        "週次レポートのスキルを使って確認する",
        None,
        &skills,
    )
    .expect("cron prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "cron__skills"),
        "cron skills prompt differs from v1 golden"
    );
}

#[test]
fn task_basic_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let prompt_text = task_prompt(&env, "a1b2c3d4e5f6").expect("task basic prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "task__basic"),
        "task basic prompt differs from v1 golden"
    );
}

#[test]
fn task_full_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    apply_p3_task_sql(&data_dir);
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let mut completed = HashMap::new();
    completed.insert(
        "d1e2f3a4b5c6".to_string(),
        "先行タスクの結果: 集計データを shared/data.csv に保存した。".to_string(),
    );
    let prompt_text = task_prompt_with_completed_results(&env, "333333333333", Some(&completed))
        .expect("task full prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "task__full"),
        "task full prompt differs from v1 golden"
    );
}

#[test]
fn chat_plain_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let prompt_text = chat_prompt(&env, "kaito", "今日の進捗を共有してください", None)
        .expect("chat plain prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "chat__plain"),
        "chat plain prompt differs from v1 golden"
    );
}

#[test]
fn chat_history_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let env = env_for(&data_dir, &anima_dir);
    let history = chat_history(&env);
    assert!(
        !history.is_empty(),
        "fixture conversation history should be non-empty"
    );
    let prompt_text = chat_prompt(
        &env,
        "kaito",
        "では、その内容で進めてください",
        Some(&history),
    )
    .expect("chat history prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "chat__history"),
        "chat history prompt differs from v1 golden"
    );
}

#[test]
fn chat_bg_notice_prompt_matches_v1_golden() {
    let root = fixture_root();
    let (_tmp, data_dir) = prepare_fixture();
    let anima_dir = data_dir.join("animas").join("hana");
    let bg_dir = anima_dir.join("state").join("background_notifications");
    fs::create_dir_all(&bg_dir).expect("create background notifications dir");
    fs::write(
        bg_dir.join("task-bgdone01.md"),
        "バックグラウンドタスク task-bgdone01 が完了しました。\n結果: 週次レポートの下書きを docs/weekly.md に保存しました。\n",
    )
    .expect("write background notification fixture");
    let env = env_for(&data_dir, &anima_dir);
    let prompt_text = chat_prompt(&env, "kaito", "完了した内容を確認してください", None)
        .expect("chat background notice prompt builds");
    assert_eq!(
        prompt_text,
        golden(&root, "chat__bg_notice"),
        "chat background notice prompt differs from v1 golden"
    );
    assert!(
        !bg_dir.join("task-bgdone01.md").exists(),
        "background notification should be consumed"
    );
}
