//! Golden and cross-compatibility tests for prompt logs and streaming
//! journals against v1 fixtures under `tests/fixtures/rt/cycle_logs/`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, FixedOffset, TimeZone};
use serde_json::{Value, json};

use super::journal::{JournalRecovery, StreamingJournal, persist_recovery_at, recover_orphans_at};
use super::prompt_log::{PromptLog, PromptLogEnd, PromptLogStart, rotate_all_prompt_logs};

fn fixture(parts: &[&str]) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/fixtures/rt/cycle_logs");
    for part in parts {
        path.push(part);
    }
    path
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(
        &fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display())),
    )
    .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

fn fixed_now() -> DateTime<FixedOffset> {
    FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 7, 21, 9, 30, 15)
        .unwrap()
}

fn collect_files(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    if !dir.exists() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            collect_files(base, &path, out);
        } else {
            let relative = path.strip_prefix(base).unwrap().to_string_lossy();
            out.insert(relative.replace('\\', "/"), fs::read(&path).unwrap());
        }
    }
}

fn write_prompt_fixture(
    hana: &Path,
    beta: &Path,
    animas: &Path,
    fixed: DateTime<FixedOffset>,
) -> (String, usize, BTreeMap<String, usize>) {
    let hana_logs = hana.join("prompt_logs");
    fs::create_dir_all(&hana_logs).unwrap();
    fs::write(hana_logs.join("2026-07-17.jsonl"), "old 17\n").unwrap();
    fs::write(hana_logs.join("2026-07-18.jsonl"), "old 18\n").unwrap();
    fs::write(hana_logs.join("2026-07-17.txt"), "keep\n").unwrap();
    fs::create_dir_all(animas.join("alpha")).unwrap();

    let log = PromptLog::with_clock(hana, move || fixed);
    log.rotate().unwrap();
    assert!(!hana_logs.join("2026-07-17.jsonl").exists());
    assert!(hana_logs.join("2026-07-18.jsonl").exists());
    assert!(hana_logs.join("2026-07-17.txt").exists());

    let mut start = PromptLogStart::new(
        "chat",
        "tester",
        "model-normal",
        "S",
        "You are テスト。",
        "こんにちは",
        "sess-1",
    );
    start.tools = vec!["tool_a".into(), "tool_b".into()];
    start.context_window = 200_000;
    start.prior_messages = Some(vec![json!({"role": "human", "content": "hi"})]);
    start.tool_schemas = Some(vec![
        json!({"name": "tool_a", "input_schema": {"type": "object"}}),
    ]);
    start.request_id = "req-1".into();
    start.session_type = "chat".into();
    start.thread_id = "default".into();
    start.tool_session_id = "tool-1".into();
    start.sdk_session_id = "sdk-1".into();
    let path = log.log_request_start(&start, None).unwrap();
    assert_eq!(
        path.strip_prefix(animas.parent().unwrap()).unwrap(),
        Path::new("animas/hana/prompt_logs/2026-07-21.jsonl")
    );

    let mut end = PromptLogEnd::new("sess-1");
    end.final_messages = Some(vec![json!({"role": "assistant", "content": "こんにちは!"})]);
    end.tool_call_count = 2;
    end.total_tokens_estimate = 123;
    end.request_id = "req-1".into();
    end.session_type = "chat".into();
    end.thread_id = "default".into();
    end.trigger = "chat".into();
    end.tool_session_id = "tool-1".into();
    end.sdk_session_id = "sdk-1".into();
    log.log_request_end(&end, None).unwrap();

    let mut big_start = PromptLogStart::new(
        "manual-big",
        "",
        "model-big",
        "A",
        "x".repeat(1_200_001),
        "oversize",
        "sess-big",
    );
    big_start.context_window = 128_000;
    big_start.prior_messages = Some(vec![]);
    big_start.tool_schemas = Some(vec![]);
    big_start.request_id = "req-big".into();
    big_start.session_type = "chat".into();
    big_start.thread_id = "default".into();
    log.log_request_start(&big_start, None).unwrap();

    let mut big_end = PromptLogEnd::new("sess-big");
    big_end.final_messages = Some(vec![]);
    big_end.request_id = "req-big".into();
    big_end.session_type = "chat".into();
    big_end.thread_id = "default".into();
    big_end.trigger = "manual-big".into();
    log.log_request_end(&big_end, None).unwrap();

    let line_count = fs::read_to_string(hana_logs.join("2026-07-21.jsonl"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(line_count, 4);

    let beta_logs = beta.join("prompt_logs");
    fs::create_dir_all(&beta_logs).unwrap();
    fs::write(beta_logs.join("2026-07-16.jsonl"), "beta 16\n").unwrap();
    fs::write(beta_logs.join("2026-07-17.jsonl"), "beta 17\n").unwrap();
    fs::write(beta_logs.join("2026-07-19.jsonl"), "beta 19\n").unwrap();
    let rotate_all = rotate_all_prompt_logs(animas, 3, fixed).unwrap();

    (
        "animas/hana/prompt_logs/2026-07-21.jsonl".to_string(),
        line_count,
        rotate_all,
    )
}

fn write_interrupted_journal(hana: &Path, fixed: DateTime<FixedOffset>) -> PathBuf {
    let mut orphan = StreamingJournal::with_clock(hana, "chat", "thr-7", move || fixed);
    orphan.open("message:bob", "bob", "sess-2").unwrap();
    orphan.write_text("partial ").unwrap();
    orphan.write_tool_start("read", "path=a", "t1").unwrap();
    orphan.write_tool_end("read", "found", "t1").unwrap();
    orphan.write_text("中間 ").unwrap();
    orphan
        .write_tool_start("write", &"あ".repeat(205), "t2")
        .unwrap();
    orphan
        .write_tool_end("write", &"い".repeat(205), "t2")
        .unwrap();
    orphan
        .write_tool_end("orphan_tool", "fallback", "")
        .unwrap();
    orphan
        .write_tool_start("pending", "still running", "t3")
        .unwrap();
    orphan.write_text("tail").unwrap();
    orphan.close().unwrap();
    orphan.journal_path().to_path_buf()
}

#[test]
fn cycle_logs_match_v1_golden() {
    let root = fixture(&[]);
    let temp = tempfile::tempdir().unwrap();
    let temp_root = temp.path();
    let animas = temp_root.join("animas");
    let hana = animas.join("hana");
    let beta = animas.join("beta");
    let fixed = fixed_now();

    let (prompt_path, prompt_lines, rotate_all) =
        write_prompt_fixture(&hana, &beta, &animas, fixed);

    let mut full = StreamingJournal::with_clock(&hana, "chat", "default", move || fixed);
    full.open("chat", "tester", "full-sess").unwrap();
    full.write_text("full streaming body").unwrap();
    full.write_tool_start("search", "query=rust", "full-t1")
        .unwrap();
    full.write_tool_end("search", "found", "full-t1").unwrap();
    full.finalize("all done").unwrap();
    let full_has_orphan = StreamingJournal::has_orphan(&hana, "chat");
    let full_recover = StreamingJournal::recover(&hana, "chat", "default").unwrap();

    let orphan_path = write_interrupted_journal(&hana, fixed);
    let actual_interrupted = fs::read(&orphan_path).unwrap();
    let expected_interrupted = fs::read(fixture(&["expected/interrupted_journal.jsonl"])).unwrap();
    assert_eq!(actual_interrupted, expected_interrupted);

    let has_orphan_before = StreamingJournal::has_orphan(&hana, "chat");
    let orphan_threads = StreamingJournal::list_orphan_thread_ids(&hana, "chat");
    let recovery = StreamingJournal::recover(&hana, "chat", "thr-7")
        .unwrap()
        .unwrap();
    let episode_path = persist_recovery_at(&hana, &recovery, fixed).unwrap();
    StreamingJournal::confirm_recovery(&hana, "chat", "thr-7").unwrap();
    let confirmed_has_orphan = StreamingJournal::has_orphan(&hana, "chat");

    let relative = |path: &Path| {
        path.strip_prefix(temp_root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    };
    assert!(hana.join("prompt_logs/2026-07-17.txt").exists());
    assert!(hana.join("prompt_logs/2026-07-18.jsonl").exists());

    let actual_results = json!({
        "prompt_log_paths": {
            "normal_and_oversized": relative(&temp_root.join(&prompt_path)),
        },
        "prompt_line_count": prompt_lines,
        "prompt_rotation_survivors": [
            relative(&hana.join("prompt_logs/2026-07-17.txt")),
            relative(&hana.join("prompt_logs/2026-07-18.jsonl")),
        ],
        "rotate_all": rotate_all,
        "journal_full_lifecycle": {
            "has_orphan_after_finalize": full_has_orphan,
            "recover_after_finalize": full_recover.map(|r| r.to_value()),
        },
        "journal_has_orphan_before": has_orphan_before,
        "journal_orphan_thread_ids": orphan_threads,
        "journal_recovery": recovery.to_value(),
        "journal_has_orphan_after_confirm": confirmed_has_orphan,
        "episode_path": relative(&episode_path),
    });
    let expected_results = read_json(&root.join("expected/results.json"));
    assert_eq!(actual_results, expected_results);

    let mut actual_files = BTreeMap::new();
    collect_files(temp_root, temp_root, &mut actual_files);
    let expected_files_root = root.join("expected/files");
    let mut expected_files = BTreeMap::new();
    collect_files(
        &expected_files_root,
        &expected_files_root,
        &mut expected_files,
    );
    assert_eq!(actual_files, expected_files);

    let absent = read_json(&root.join("expected/absent.json"));
    for path in absent.as_array().unwrap() {
        let path = path.as_str().unwrap();
        assert!(
            !temp_root.join(path).exists(),
            "expected absent path exists: {path}"
        );
    }
}

#[test]
fn reverse_cross_v1_journal_is_recovered_by_rust() {
    let root = fixture(&[]);
    let temp = tempfile::tempdir().unwrap();
    let hana = temp.path().join("animas/hana");
    let fixed = fixed_now();
    let journal_path = hana.join("shortterm/chat/thr-7/streaming_journal.jsonl");
    fs::create_dir_all(journal_path.parent().unwrap()).unwrap();
    fs::copy(
        root.join("expected/interrupted_journal.jsonl"),
        &journal_path,
    )
    .unwrap();

    let recovery = StreamingJournal::recover(&hana, "chat", "thr-7")
        .unwrap()
        .expect("v1 journal recovers");
    let expected_results = read_json(&root.join("expected/results.json"));
    assert_eq!(recovery.to_value(), expected_results["journal_recovery"]);
    let episode = persist_recovery_at(&hana, &recovery, fixed).unwrap();
    let expected_episode =
        fs::read(root.join("expected/files/animas/hana/episodes/2026-07-21_recovered-093015.md"))
            .unwrap();
    assert_eq!(fs::read(&episode).unwrap(), expected_episode);
}

#[test]
fn forward_cross_rust_journal_is_recovered_by_v1() {
    let root = fixture(&[]);
    let temp = tempfile::tempdir().unwrap();
    let hana = temp.path().join("animas/hana");
    let fixed = fixed_now();
    let journal_path = write_interrupted_journal(&hana, fixed);
    assert_eq!(
        fs::read(&journal_path).unwrap(),
        fs::read(root.join("expected/interrupted_journal.jsonl")).unwrap()
    );

    let v1_root = PathBuf::from(
        std::env::var("ANIMAWORKS_V1_DIR")
            .unwrap_or_else(|_| "/Users/user/dev/animaworks".to_string()),
    );
    let python = v1_root.join(".venv/bin/python");
    if !python.exists() {
        eprintln!(
            "skipping v1 cross-recovery subprocess: {} is missing",
            python.display()
        );
        return;
    }
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/golden/cycle_logs.py");
    let output = Command::new(&python)
        .arg(&script)
        .arg("--recover")
        .arg(&hana)
        .arg("chat")
        .arg("thr-7")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("ANIMAWORKS_V1_DIR", &v1_root)
        .env("ANIMAWORKS_DATA_DIR", temp.path())
        .output()
        .expect("run v1 recovery helper");
    assert!(
        output.status.success(),
        "v1 recovery helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let v1_result: Value =
        serde_json::from_slice(&output.stdout).expect("parse v1 recovery helper output");
    let expected_results = read_json(&root.join("expected/results.json"));
    assert_eq!(v1_result["recovery"], expected_results["journal_recovery"]);

    let episode = hana.join("episodes/2026-07-21_recovered-093015.md");
    assert_eq!(
        fs::read(&episode).unwrap(),
        fs::read(root.join("expected/files/animas/hana/episodes/2026-07-21_recovered-093015.md"))
            .unwrap()
    );
}

#[test]
fn recover_orphans_golden_behavior_with_fixed_clock() {
    let temp = tempfile::tempdir().unwrap();
    let hana = temp.path().join("animas/hana");
    let fixed = fixed_now();
    let mut journal = StreamingJournal::with_clock(&hana, "heartbeat", "default", fixed_now);
    journal.open("heartbeat", "", "hb-1").unwrap();
    journal.write_text("heartbeat partial").unwrap();
    journal.close().unwrap();
    let mut chat = StreamingJournal::with_clock(&hana, "chat", "default", fixed_now);
    chat.open("chat", "u", "chat-1").unwrap();
    chat.write_text("chat partial").unwrap();
    chat.close().unwrap();

    let recovered = recover_orphans_at(&hana, fixed).unwrap();
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].session_type, "chat");
    assert!(recovered[0].episode_path.is_some());
    assert_eq!(recovered[1].session_type, "heartbeat");
    assert!(recovered[1].episode_path.is_some());
    assert!(!StreamingJournal::has_orphan(&hana, "chat"));
    assert!(!StreamingJournal::has_orphan(&hana, "heartbeat"));
    let recovery = &recovered[0].recovery;
    assert_eq!(recovery.recovered_text, "chat partial");
    assert_eq!(recovery.trigger, "chat");
    let expected = JournalRecovery {
        trigger: "chat".into(),
        from_person: "u".into(),
        session_id: "chat-1".into(),
        started_at: "2026-07-21T09:30:15+09:00".into(),
        recovered_text: "chat partial".into(),
        tool_calls: Vec::new(),
        last_event_at: "2026-07-21T09:30:15+09:00".into(),
        is_complete: false,
    };
    assert_eq!(recovery, &expected);
}

fn copy_tree(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_tree(&path, &target);
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&target, fs::read(&path).unwrap()).unwrap();
        }
    }
}

fn collect_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    collect_files(dir, dir, &mut out);
    out
}

fn guard_state_value(state: Option<crate::rt::engine::claude_session::SessionState>) -> Value {
    match state {
        None => Value::Null,
        Some(state) => json!({
            "session_id": state.session_id,
            "timestamp": state.timestamp,
            "created_at": state.created_at,
            "updated_at": state.updated_at,
            "baseline_tokens": state.baseline_tokens,
            "last_tokens": state.last_tokens,
            "last_ratio": state.last_ratio,
            "model": state.model,
            "swept_at": state.swept_at,
        }),
    }
}

#[tokio::test]
async fn session_hooks_golden_matches_v1_files_and_results() {
    use super::session_hooks::{
        clear_all_engine_sessions, compact_mode_s_shared, guard_chat_sdk_session,
        save_handoff_shortterm,
    };
    use crate::rt::config::ModelConfig;
    use crate::rt::engine::litellm::context::ContextTracker;
    use crate::rt::engine::litellm::shortterm::ShortTermMemory;

    let root = fixture(&["..", "session_hooks"]);
    let temp = tempfile::tempdir().unwrap();
    let temp_root = temp.path();
    copy_tree(&root.join("inputs/files"), temp_root);

    let fixed = FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .with_ymd_and_hms(2026, 12, 20, 10, 0, 0)
        .unwrap();

    // 1a.
    let clear_root = temp_root.join("animas/clear");
    let before = collect_tree(&clear_root)
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    clear_all_engine_sessions(&clear_root, "chat", "default");
    let after_map = collect_tree(&clear_root);
    let after = after_map
        .keys()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let cleared: Vec<String> = before
        .difference(&after)
        .map(|rel| format!("animas/clear/{rel}"))
        .collect();
    let surviving: Vec<String> = after
        .iter()
        .map(|rel| format!("animas/clear/{rel}"))
        .collect();

    // 1c.
    let compact_root = temp_root.join("animas/compact");
    let compact_returned =
        compact_mode_s_shared(&compact_root, "default", "manual_compaction", "", fixed).await;

    // 1d.
    let model = ModelConfig {
        context_absolute_ceiling: 0.75,
        max_session_age_hours: 48.0,
        ..Default::default()
    };
    let guard_ceiling = guard_state_value(
        guard_chat_sdk_session(
            &temp_root.join("animas/guard_ceiling"),
            "default",
            &model,
            fixed,
        )
        .await,
    );
    let guard_age = guard_state_value(
        guard_chat_sdk_session(
            &temp_root.join("animas/guard_age"),
            "default",
            &model,
            fixed,
        )
        .await,
    );
    let guard_keep = guard_state_value(
        guard_chat_sdk_session(
            &temp_root.join("animas/guard_keep"),
            "default",
            &model,
            fixed,
        )
        .await,
    );

    // 1e.
    let handoff_root = temp_root.join("animas/handoff");
    let shortterm = ShortTermMemory::new(&handoff_root, "chat", "default");
    let mut tracker = ContextTracker::new("fixture", 0.5, 0.75, 0, 200_000);
    assert!(!tracker.update_from_usage(10_000, 1));
    assert!(tracker.update_from_usage(110_000, 1));
    let records = vec![
        json!({"name": "search", "input": "query=rust", "result": "found docs"}),
        json!({"name": "read", "input": "path=README.md"}),
    ];
    save_handoff_shortterm(
        &shortterm,
        &super::session_hooks::HandoffShortterm {
            result_text: "Handoff response\nline two",
            tool_records: &records,
            session_id: "sdk-handoff",
            turn_count: 4,
            trigger: "chat",
            prompt: "Please summarize the release notes.",
        },
        &tracker,
        fixed,
    )
    .unwrap();

    let actual_results = json!({
        "clear_all_engine_sessions": {
            "returned": Value::Null,
            "cleared": cleared,
            "surviving": surviving,
        },
        "compact_mode_s_shared": {"returned": compact_returned},
        "guard_chat_sdk_session": {
            "ceiling": {"returned": guard_ceiling},
            "max_age": {"returned": guard_age},
            "under_both": {"returned": guard_keep},
        },
        "save_handoff_shortterm": {"returned": Value::Null},
    });
    let expected_results = read_json(&root.join("expected/results.json"));
    assert_eq!(actual_results, expected_results);

    let expected_files = collect_tree(&root.join("expected/files"));
    let actual_files = collect_tree(temp_root);
    assert_eq!(
        actual_files.keys().collect::<Vec<_>>(),
        expected_files.keys().collect::<Vec<_>>()
    );
    for (relative, expected) in &expected_files {
        assert_eq!(
            actual_files.get(relative),
            Some(expected),
            "file mismatch: {relative}"
        );
    }

    let absent = read_json(&root.join("expected/absent.json"));
    for rel in absent.as_array().unwrap() {
        let rel = rel.as_str().unwrap();
        assert!(
            !temp_root.join(rel).exists(),
            "expected absent file exists: {rel}"
        );
    }
}
