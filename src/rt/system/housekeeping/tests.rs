use super::*;
use chrono::{DateTime, FixedOffset, NaiveDate};
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration as StdDuration, UNIX_EPOCH};

const EXPECTED_RULE_KEYS: [&str; 22] = [
    "prompt_logs",
    "daemon_log",
    "anima_logs",
    "frontend_logs",
    "cron_logs",
    "shortterm",
    "curator_reports",
    "task_results",
    "runtime_tmp",
    "backup_dirs",
    "codex_execution_logs",
    "codex_sessions",
    "codex_tmp",
    "anima_scratch",
    "shared_worktrees",
    "anima_runtime_artifacts",
    "taskboard_stale",
    "suppressed_messages",
    "sdk_bash_injection",
    "archive_superseded",
    "archive_versions",
    "shared_inbox",
];

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("system")
        .join("housekeeping")
}

fn fixed_now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-02T03:04:05+09:00").expect("fixed timestamp")
}

fn render_tokens(text: &str, today: NaiveDate) -> String {
    let token_re = Regex::new(r"\{([DC])([+-]\d+)\}").expect("token regex");
    token_re
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let kind = captures.get(1).expect("kind").as_str();
            let offset: i64 = captures
                .get(2)
                .expect("offset")
                .as_str()
                .parse()
                .expect("valid offset");
            let day = today
                .checked_add_signed(chrono::Duration::days(offset))
                .expect("date offset");
            if kind == "D" {
                day.format("%Y-%m-%d").to_string()
            } else {
                day.format("%Y%m%d").to_string()
            }
        })
        .into_owned()
}

fn offset_token(kind: &str, offset: i64) -> String {
    if offset >= 0 {
        format!("{{{kind}+{offset}}}")
    } else {
        format!("{{{kind}{offset}}}")
    }
}

fn normalize_path(path: &str, today: NaiveDate) -> String {
    let iso_re = Regex::new(r"\d{4}-\d{2}-\d{2}").expect("iso regex");
    let compact_re = Regex::new(r"\d{8}").expect("compact regex");
    let with_iso = iso_re
        .replace_all(path, |captures: &regex::Captures<'_>| {
            let raw = captures.get(0).expect("match").as_str();
            match NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
                Ok(parsed) => {
                    let offset = (parsed - today).num_days();
                    if offset.abs() <= 3650 {
                        offset_token("D", offset)
                    } else {
                        raw.to_string()
                    }
                }
                Err(_) => raw.to_string(),
            }
        })
        .into_owned();
    compact_re
        .replace_all(&with_iso, |captures: &regex::Captures<'_>| {
            let raw = captures.get(0).expect("match").as_str();
            match NaiveDate::parse_from_str(raw, "%Y%m%d") {
                Ok(parsed) => {
                    let offset = (parsed - today).num_days();
                    if offset.abs() <= 3650 {
                        offset_token("C", offset)
                    } else {
                        raw.to_string()
                    }
                }
                Err(_) => raw.to_string(),
            }
        })
        .into_owned()
}

fn set_mtime(path: &std::path::Path, timestamp: f64) {
    let clamped = timestamp.max(0.0);
    let modified = UNIX_EPOCH + StdDuration::from_secs_f64(clamped);
    let file = fs::File::open(path).expect("open for mtime");
    file.set_times(fs::FileTimes::new().set_modified(modified))
        .expect("set mtime");
}

fn build_tree(root: &std::path::Path, spec_entries: &[Value], now: DateTime<FixedOffset>) {
    let today = now.date_naive();
    for entry in spec_entries {
        let rendered = render_tokens(entry["path"].as_str().expect("entry path"), today);
        let path = root.join(rendered);
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("file");
        match kind {
            "dir" => {
                fs::create_dir_all(&path).expect("create dir entry");
            }
            "symlink" => {
                fs::create_dir_all(path.parent().expect("symlink parent"))
                    .expect("create symlink parent");
                let target =
                    render_tokens(entry["target"].as_str().expect("symlink target"), today);
                std::os::unix::fs::symlink(target, &path).expect("create symlink");
            }
            _ => {
                fs::create_dir_all(path.parent().expect("file parent"))
                    .expect("create file parent");
                if let Some(content) = entry.get("content").and_then(Value::as_str) {
                    fs::write(&path, render_tokens(content, today)).expect("write content");
                    if let Some(size) = entry.get("size").and_then(Value::as_u64) {
                        let file = fs::OpenOptions::new()
                            .write(true)
                            .open(&path)
                            .expect("open content file");
                        file.set_len(size).expect("truncate content file");
                    }
                } else {
                    let size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
                    let file = fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&path)
                        .expect("create sparse file");
                    file.set_len(size).expect("set sparse size");
                }
            }
        }
    }

    let mut aged: Vec<&Value> = spec_entries
        .iter()
        .filter(|entry| entry.get("age_hours").is_some())
        .collect();
    aged.sort_by_key(|entry| {
        let rendered = render_tokens(entry["path"].as_str().expect("entry path"), today);
        std::cmp::Reverse(std::path::Path::new(&rendered).components().count())
    });
    for entry in aged {
        let rendered = render_tokens(entry["path"].as_str().expect("entry path"), today);
        let path = root.join(rendered);
        let age_hours = entry["age_hours"].as_f64().expect("age_hours");
        let timestamp = now.timestamp() as f64 - age_hours * 3600.0;
        set_mtime(&path, timestamp);
    }
}

fn walk_surviving(
    root: &std::path::Path,
    dir: &std::path::Path,
    today: NaiveDate,
    out: &mut Vec<String>,
) {
    let entries = fs::read_dir(dir).expect("read surviving dir");
    for entry in entries {
        let entry = entry.expect("surviving entry");
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).expect("surviving meta");
        if meta.file_type().is_symlink() || meta.is_file() {
            let relative = path
                .strip_prefix(root)
                .expect("relative surviving path")
                .to_string_lossy()
                .into_owned();
            out.push(normalize_path(&relative, today));
        } else if meta.is_dir() {
            walk_surviving(root, &path, today, out);
        }
    }
}

fn surviving(root: &std::path::Path, now: DateTime<FixedOffset>) -> Vec<String> {
    let mut out = Vec::new();
    walk_surviving(root, root, now.date_naive(), &mut out);
    out.sort();
    out
}

fn assert_json_matches(got: &Value, expected: &Value, context: &str) {
    match (got, expected) {
        (Value::Object(got_map), Value::Object(expected_map)) => {
            let got_keys: Vec<&String> = got_map.keys().collect();
            let expected_keys: Vec<&String> = expected_map.keys().collect();
            assert_eq!(
                got_keys, expected_keys,
                "object key order mismatch at {context}"
            );
            for (key, got_value) in got_map {
                let expected_value = expected_map.get(key).expect("expected map key");
                assert_json_matches(got_value, expected_value, &format!("{context}.{key}"));
            }
        }
        (Value::Array(got_items), Value::Array(expected_items)) => {
            assert_eq!(
                got_items.len(),
                expected_items.len(),
                "array length mismatch at {context}"
            );
            for (index, (got_item, expected_item)) in
                got_items.iter().zip(expected_items.iter()).enumerate()
            {
                assert_json_matches(got_item, expected_item, &format!("{context}[{index}]"));
            }
        }
        _ => assert_eq!(got, expected, "value mismatch at {context}"),
    }
}

fn setup_rule_tasks(root: &std::path::Path, rule: &str, spec: &Value) {
    let tasks = spec
        .get("rule_setup")
        .and_then(|value| value.get(rule))
        .and_then(|value| value.get("tasks"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for task in tasks {
        let anima = task["anima"].as_str().expect("task anima");
        let task_id = task["task_id"].as_str().expect("task id");
        let summary = task["summary"].as_str().expect("task summary");
        let status = task["status"].as_str().expect("task status");
        let anima_dir = root.join("animas").join(anima);
        let manager = crate::rt::board::queue::TaskQueueManager::new(&anima_dir, false)
            .expect("task manager");
        manager
            .add_task(
                "human",
                summary,
                anima,
                summary,
                None,
                Some(task_id),
                None,
                "pending",
            )
            .expect("add task");
        if status != "pending" {
            manager
                .update(task_id, Some(status), None, None)
                .expect("update task")
                .expect("task exists");
        }
    }
}

#[test]
fn golden_all_rules_match_v1() {
    let root = fixture_root();
    let spec_text = fs::read_to_string(root.join("spec.json")).expect("read spec");
    let spec: Value = serde_json::from_str(&spec_text).expect("parse spec");
    let base_entries = spec["entries"].as_array().expect("spec entries").clone();
    let rule_entries = spec["rule_entries"].as_object().expect("rule entries");
    let rules = spec["rules"]
        .as_array()
        .expect("spec rules")
        .iter()
        .map(|value| value.as_str().expect("rule key").to_string())
        .collect::<Vec<_>>();
    assert_eq!(rules.len(), 22);
    let in_use_relative: Vec<String> = spec
        .get("workspace_in_use")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|value| value.as_str().expect("workspace path").to_string())
        .collect();
    let now = fixed_now();
    let housekeeping = HousekeepingConfig::default();
    let inbox = InboxConfig::default();

    for rule in &rules {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut entries = base_entries.clone();
        if let Some(extra) = rule_entries.get(rule).and_then(Value::as_array) {
            entries.extend(extra.iter().cloned());
        }
        build_tree(dir.path(), &entries, now);
        setup_rule_tasks(dir.path(), rule, &spec);
        let in_use: std::collections::HashSet<PathBuf> = in_use_relative
            .iter()
            .map(|relative| dir.path().join(relative))
            .collect();
        let results = run_housekeeping_at_with_workspace_in_use(
            dir.path(),
            &housekeeping,
            &inbox,
            Some(&[rule.as_str()]),
            now,
            Some(in_use),
        )
        .expect("run housekeeping");
        assert_eq!(results.len(), 1, "result count for {rule}");
        let got_result = results.get(rule.as_str()).expect("result key");
        let expected_result_text =
            fs::read_to_string(root.join("rules").join(rule).join("result.json"))
                .expect("read expected result");
        let expected_result: Value =
            serde_json::from_str(&expected_result_text).expect("parse expected result");
        assert_json_matches(got_result, &expected_result, rule);

        let expected_surviving_text =
            fs::read_to_string(root.join("rules").join(rule).join("surviving.json"))
                .expect("read expected surviving files");
        let expected_surviving: Vec<String> =
            serde_json::from_str(&expected_surviving_text).expect("parse expected surviving files");
        let got_surviving = surviving(dir.path(), now);
        assert_eq!(
            got_surviving, expected_surviving,
            "surviving files for {rule}"
        );
    }
}

#[test]
fn all_rule_keys_follow_v1_order_without_stubs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let results = run_housekeeping_at(
        dir.path(),
        &HousekeepingConfig::default(),
        &InboxConfig::default(),
        None,
        fixed_now(),
    )
    .expect("run all rules");
    let actual_keys: Vec<&str> = results.keys().map(String::as_str).collect();
    assert_eq!(actual_keys, EXPECTED_RULE_KEYS);
    for key in EXPECTED_RULE_KEYS {
        let value = results.get(key).expect("rule result");
        assert!(value.is_object(), "rule {key} should return an object");
        assert_ne!(
            value,
            &json!({"skipped": "not ported yet"}),
            "rule {key} should not be a stub"
        );
    }
}

#[test]
fn unknown_only_rule_lists_sorted_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let error = run_housekeeping_at(
        dir.path(),
        &HousekeepingConfig::default(),
        &InboxConfig::default(),
        Some(&["zeta", "alpha"]),
        fixed_now(),
    )
    .expect_err("unknown rules should error");
    assert_eq!(
        error.to_string(),
        "Unknown housekeeping rule(s): alpha, zeta"
    );
}

#[test]
fn delete_old_files_honors_prefix_cap_files_only_and_missing_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let logs = dir.path().join("logs");
    fs::create_dir_all(&logs).expect("create logs");
    fs::write(logs.join("report-2025-12-18.json"), b"old by date").expect("write old");
    fs::write(logs.join("report-2025-12-19.json"), b"equal").expect("write equal");
    fs::create_dir_all(logs.join("report-2025-12-01")).expect("write matching dir");

    let now = fixed_now();
    let result = delete_old_files(
        &logs,
        DeleteOptions {
            pattern: "report-*",
            retention_days: 30,
            age_mode: AgeMode::Filename,
            filename_prefix: "report-",
            retention_cap_days: Some(14),
            files_only: true,
            error_label: "curator report",
            success_log: "",
        },
        now,
    )
    .expect("delete old files");
    assert_eq!(result.get("deleted_files"), Some(&json!(1)));
    assert!(!logs.join("report-2025-12-18.json").exists());
    assert!(logs.join("report-2025-12-19.json").exists());
    assert!(logs.join("report-2025-12-01").is_dir());

    let missing = delete_old_files(
        &dir.path().join("missing"),
        DeleteOptions {
            pattern: "*.json",
            retention_days: 1,
            age_mode: AgeMode::Mtime,
            filename_prefix: "",
            retention_cap_days: None,
            files_only: false,
            error_label: "file",
            success_log: "",
        },
        now,
    )
    .expect("missing dir");
    assert_eq!(
        missing,
        Map::from_iter([("skipped".to_string(), json!(true))])
    );
}

#[test]
fn delete_old_files_archive_mode_uses_newer_ctime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("archive.csv");
    fs::write(&file, b"x").expect("write archive");
    let now = fixed_now();
    set_mtime(&file, now.timestamp() as f64 - 40.0 * 86_400.0);

    let archive_result = delete_old_files(
        dir.path(),
        DeleteOptions {
            pattern: "archive.csv",
            retention_days: 30,
            age_mode: AgeMode::Archive,
            filename_prefix: "",
            retention_cap_days: None,
            files_only: false,
            error_label: "archive",
            success_log: "",
        },
        now,
    )
    .expect("archive cleanup");
    assert_eq!(archive_result.get("deleted_files"), Some(&json!(0)));
    assert!(file.exists());

    let mtime_result = delete_old_files(
        dir.path(),
        DeleteOptions {
            pattern: "archive.csv",
            retention_days: 30,
            age_mode: AgeMode::Mtime,
            filename_prefix: "",
            retention_cap_days: None,
            files_only: false,
            error_label: "archive",
            success_log: "",
        },
        now,
    )
    .expect("mtime cleanup");
    assert_eq!(mtime_result.get("deleted_files"), Some(&json!(1)));
    assert!(!file.exists());
}

#[test]
fn shortterm_skipped_substeps_and_episode_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    let anima_dir = dir.path().join("animas").join("alpha");
    let thread_dir = anima_dir.join("shortterm").join("chat").join("thread1");
    fs::create_dir_all(&thread_dir).expect("create thread dir");
    let state_path = thread_dir.join("session_state.json");
    fs::write(
        &state_path,
        r#"{"original_prompt":"  do thing  ","accumulated_response":"did it","notes":"note"}"#,
    )
    .expect("write session state");
    let now = fixed_now();
    set_mtime(&state_path, now.timestamp() as f64 - 10.0 * 86_400.0);

    let housekeeping = HousekeepingConfig {
        shortterm_retention_days: 7,
        shortterm_archive_retention_days: 0,
        shortterm_thread_gc_days: 0,
        ..HousekeepingConfig::default()
    };
    let results = run_housekeeping_at(
        dir.path(),
        &housekeeping,
        &InboxConfig::default(),
        Some(&["shortterm"]),
        now,
    )
    .expect("run shortterm");
    let result = results.get("shortterm").expect("shortterm result");
    assert_eq!(result.get("deleted_files"), Some(&json!(1)));
    assert_eq!(result.get("archive_deleted"), Some(&json!(0)));
    assert_eq!(result.get("thread_dirs_deleted"), Some(&json!(0)));
    assert_eq!(result.get("episodified_sessions"), Some(&json!(1)));
    let skipped = result
        .get("skipped_substeps")
        .and_then(Value::as_object)
        .expect("skipped substeps object");
    let skipped_keys: Vec<&str> = skipped.keys().map(String::as_str).collect();
    assert_eq!(skipped_keys, vec!["archive_cleanup", "thread_gc"]);
    assert_eq!(
        skipped.get("archive_cleanup"),
        Some(&json!("archive_retention_days_must_be_positive"))
    );
    assert_eq!(
        skipped.get("thread_gc"),
        Some(&json!("thread_gc_days_must_be_positive"))
    );
    assert!(!state_path.exists());

    let episode_path = anima_dir.join("episodes").join("2026-01-02.md");
    let lock_path = anima_dir.join("episodes").join("2026-01-02.md.lock");
    assert!(lock_path.exists());
    let header = crate::rt::assets::t("manager.action_log_header", &[("date", "2026-01-02")]);
    let title = crate::rt::assets::t("shortterm.title", &[]);
    let original = crate::rt::assets::t("shortterm.original_request", &[]);
    let work = crate::rt::assets::t("shortterm.work_so_far", &[]);
    let notes = crate::rt::assets::t("shortterm.notes_header", &[]);
    let entry = format!("## {title}\n\n{original}\ndo thing\n\n{work}\ndid it\n\n{notes}\nnote\n");
    let expected = format!("{header}\n{entry}\n");
    assert_eq!(
        fs::read_to_string(&episode_path).expect("read episode"),
        expected
    );
}

#[test]
fn shortterm_episode_dir_failure_keeps_state_file_and_thread() {
    let dir = tempfile::tempdir().expect("tempdir");
    let anima_dir = dir.path().join("animas").join("alpha");
    let thread_dir = anima_dir.join("shortterm").join("chat").join("thread1");
    fs::create_dir_all(&thread_dir).expect("create thread dir");
    let state_path = thread_dir.join("session_state.json");
    fs::write(
        &state_path,
        r#"{"original_prompt":"do thing","accumulated_response":"done"}"#,
    )
    .expect("write session state");
    fs::write(anima_dir.join("episodes"), b"not a directory").expect("block episodes dir");
    let now = fixed_now();
    set_mtime(&state_path, now.timestamp() as f64 - 10.0 * 86_400.0);
    let housekeeping = HousekeepingConfig {
        shortterm_retention_days: 7,
        shortterm_archive_retention_days: 0,
        shortterm_thread_gc_days: 0,
        ..HousekeepingConfig::default()
    };
    let results = run_housekeeping_at(
        dir.path(),
        &housekeeping,
        &InboxConfig::default(),
        Some(&["shortterm"]),
        now,
    )
    .expect("run shortterm");
    let result = results.get("shortterm").expect("shortterm result");
    assert_eq!(result.get("deleted_files"), Some(&json!(0)));
    assert_eq!(result.get("thread_dirs_deleted"), Some(&json!(0)));
    assert_eq!(result.get("episodified_sessions"), Some(&json!(0)));
    assert!(state_path.exists());
}

#[test]
fn daemon_log_missing_and_small_with_generation_cleanup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("server-daemon.log");
    let missing = rules::rotate_daemon_log(&log, 50, 5).expect("missing daemon log");
    let missing_keys: Vec<&str> = missing.keys().map(String::as_str).collect();
    assert_eq!(missing_keys, vec!["skipped", "reason"]);
    assert_eq!(missing.get("skipped"), Some(&json!(true)));
    assert_eq!(missing.get("reason"), Some(&json!("file_not_found")));

    fs::write(&log, vec![0u8; 1024]).expect("write small log");
    fs::write(dir.path().join("server-daemon.log.6"), b"six").expect("write gen6");
    fs::write(dir.path().join("server-daemon.log.7"), b"seven").expect("write gen7");
    let small = rules::rotate_daemon_log(&log, 50, 5).expect("small daemon log");
    let small_keys: Vec<&str> = small.keys().map(String::as_str).collect();
    assert_eq!(
        small_keys,
        vec!["skipped", "current_size_mb", "deleted_generations"]
    );
    assert_eq!(small.get("skipped"), Some(&json!(true)));
    assert_eq!(small.get("current_size_mb"), Some(&json!(0.0)));
    assert_eq!(small.get("deleted_generations"), Some(&json!(2)));
    assert!(!dir.path().join("server-daemon.log.6").exists());
    assert!(!dir.path().join("server-daemon.log.7").exists());
    assert!(!dir.path().join("server-daemon.log.1").exists());
    assert_eq!(fs::metadata(&log).expect("log meta").len(), 1024);
}

#[test]
fn rule_failure_result_is_error_true() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::write(dir.path().join("animas"), b"not a directory").expect("write animas file");
    let results = run_housekeeping_at(
        dir.path(),
        &HousekeepingConfig::default(),
        &InboxConfig::default(),
        Some(&["shortterm"]),
        fixed_now(),
    )
    .expect("run failing rule");
    assert_eq!(
        results.get("shortterm"),
        Some(&json!({"error": true})),
        "per-rule failure result"
    );
}

#[tokio::test]
async fn jobs_for_data_dir_wires_configured_housekeeping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log_dir = dir.path().join("animas").join("alpha").join("prompt_logs");
    fs::create_dir_all(&log_dir).expect("create prompt logs dir");
    let old_log = log_dir.join("2020-01-01.jsonl");
    fs::write(&old_log, b"old").expect("write old prompt log");
    let jobs = crate::rt::system::Jobs::for_data_dir(dir.path());
    (jobs.housekeeping)().await.expect("housekeeping job");
    assert!(!old_log.exists());
}

fn age_tree(path: &std::path::Path, timestamp: f64) {
    let meta = fs::symlink_metadata(path).expect("tree meta");
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let entries = fs::read_dir(path).expect("tree read dir");
        for entry in entries {
            age_tree(&entry.expect("tree entry").path(), timestamp);
        }
    }
    set_mtime(path, timestamp);
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "housekeeping-test")
        .env("GIT_AUTHOR_EMAIL", "housekeeping-test@example.com")
        .env("GIT_COMMITTER_NAME", "housekeeping-test")
        .env("GIT_COMMITTER_EMAIL", "housekeeping-test@example.com")
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00+00:00")
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00+00:00")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn shared_worktrees_removes_stale_git_linked_worktree_and_full_clone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("create repo dir");
    run_git(&repo, &["init", "-q"]);
    fs::write(repo.join("tracked.txt"), "hello\n").expect("write tracked");
    run_git(&repo, &["add", "tracked.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "initial"]);

    let worktrees = root.join("shared").join("worktrees");
    fs::create_dir_all(&worktrees).expect("create worktrees root");
    let linked = worktrees.join("linked");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().expect("linked path"),
        ],
    );
    let clone = worktrees.join("clone");
    let clone_out = std::process::Command::new("git")
        .arg("clone")
        .arg("-q")
        .arg(&repo)
        .arg(&clone)
        .output()
        .expect("run git clone");
    assert!(
        clone_out.status.success(),
        "git clone failed: {}",
        String::from_utf8_lossy(&clone_out.stderr)
    );

    let old_ts = fixed_now().timestamp() as f64 - 48.0 * 3600.0;
    age_tree(&linked, old_ts);
    age_tree(&clone, old_ts);
    age_tree(&repo.join(".git").join("logs"), old_ts);
    let linked_admin = repo.join(".git").join("worktrees").join("linked");
    if linked_admin.exists() {
        age_tree(&linked_admin, old_ts);
    }

    let result = super::rules::cleanup_shared_worktrees(root, 24, None, fixed_now())
        .expect("cleanup shared worktrees");
    assert_eq!(result.get("deleted_entries"), Some(&json!(2)));
    assert_eq!(result.get("failed"), Some(&json!(0)));
    assert!(!linked.exists(), "stale linked worktree should be removed");
    assert!(!clone.exists(), "stale full clone should be removed");
    assert!(repo.exists(), "common repository must remain");
    let listed = run_git(&repo, &["worktree", "list", "--porcelain"]);
    let listed_text = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !listed_text.contains("linked"),
        "stale linked worktree registration should be pruned: {listed_text}"
    );
}

#[tokio::test]
async fn workspace_sweep_job_runs_only_the_three_workspace_rules() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    // An old task result belongs to a non-sweep rule (task_results) and must survive the sweep.
    let stale = data.join("animas/alice/state/task_results/old.md");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, "{}").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let jobs = crate::rt::system::Jobs::for_data_dir(data);
    (jobs.workspace_sweep)().await.unwrap();
    assert!(stale.exists());
    assert_eq!(
        super::WORKSPACE_SWEEP_RULES,
        ["codex_sessions", "anima_scratch", "shared_worktrees"]
    );
    // The sweep does not write the housekeeping completion marker.
    assert!(!data.join("run/last_housekeeping").exists());
    // Full housekeeping does remove it, so the sweep kept it only because it is restricted.
    (jobs.housekeeping)().await.unwrap();
    assert!(!stale.exists());
}
