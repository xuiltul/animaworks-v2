//! Golden tests for the full system-prompt facade
//! (`scripts/golden/system_prompt.py`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::DateTime;
use serde_json::Value;

use super::build::{
    SystemPromptContext, compose_system_prompt, extract_sender, load_context_window_overrides,
    preflight_size_check,
};
use super::priming::EventContext;

const FIXTURES: [(&str, &[&str]); 2] = [
    ("prompt_a", &["mika", "taro"]),
    ("prompt_c", &["riku", "sora", "kaito"]),
];
const TRIGGERS: [&str; 5] = [
    "chat",
    "heartbeat",
    "cron:daily-report",
    "inbox:boss",
    "task:t1",
];
const MODES: [&str; 3] = ["a", "s", "c"];
const CONTEXT_WINDOWS: [i64; 2] = [200_000, 12_000];
const SHORTTERM_TEXT: &str =
    "Recent turns discussed the release checklist, pending approval, and design review.";
const MESSAGE: &str = "hello";

fn fixtures_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
}

/// Data dirs appear in the prompt, so their length decides what a tight budget drops.
/// Copy the fixture to a path of one fixed length, wherever the checkout lives.
const DATA_PATH_LEN: usize = 100;

fn fixed_length_data_dir(tmp: &Path, fixture_name: &str) -> PathBuf {
    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).expect("create fixture copy");
        for entry in fs::read_dir(src).expect("read fixture") {
            let entry = entry.expect("fixture entry");
            let to = dst.join(entry.file_name());
            if entry.file_type().expect("file type").is_dir() {
                copy_dir(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), &to).expect("copy fixture file");
            }
        }
    }
    let base = fs::canonicalize(tmp)
        .expect("canonical temp")
        .join(fixture_name);
    let pad = DATA_PATH_LEN
        .checked_sub(base.to_string_lossy().len() + 1)
        .filter(|pad| *pad > 0)
        .expect("temp path too long for DATA_PATH_LEN");
    let dir = base.join("d".repeat(pad));
    copy_dir(&fixtures_root().join(fixture_name).join("data"), &dir);
    dir
}

fn golden_root() -> PathBuf {
    fixtures_root().join("system_prompt")
}

fn runtime_clock() -> crate::rt::runtime::prompt_log::Clock {
    let now = DateTime::parse_from_rfc3339("2026-03-15T10:30:00+09:00").expect("fixed clock");
    Arc::new(move || now)
}

fn event_context() -> EventContext {
    EventContext {
        sender_profile: "Sender is Alice, an external partner manager.".to_string(),
        pending_tasks: "- Follow up with the design review\n- Confirm the deployment window"
            .to_string(),
        recent_outbound: "Replied to Alice about the roadmap and release checklist.".to_string(),
        pending_human_notifications:
            "Pending human notification: the budget approval is still waiting for a human response."
                .to_string(),
    }
}

fn normalize_data_path(text: &str, data_dir: &Path) -> String {
    let mut paths = vec![data_dir.to_string_lossy().to_string()];
    if let Ok(canonical) = fs::canonicalize(data_dir) {
        paths.push(canonical.to_string_lossy().to_string());
    }
    paths.sort_by_key(|path| std::cmp::Reverse(path.len()));
    paths.dedup();
    let mut out = text.to_string();
    for path in paths {
        out = out.replace(&path, "<DATA>");
    }
    out
}

#[test]
fn system_prompt_goldens_match_v1() {
    let root = golden_root();
    let clock = runtime_clock();
    let event = event_context();

    let tmp = tempfile::tempdir().expect("tempdir");

    for (fixture_name, animas) in FIXTURES {
        let data_dir = fixed_length_data_dir(tmp.path(), fixture_name);
        let config_path = data_dir.join("config.json");
        let config = crate::rt::config::load_config(&config_path)
            .unwrap_or_else(|err| panic!("load config {}: {err}", config_path.display()));
        let fixture_golden = root.join(fixture_name);

        for anima in animas {
            let anima_dir = data_dir.join("animas").join(anima);
            for trigger in TRIGGERS {
                for mode in MODES {
                    for context_window in CONTEXT_WINDOWS {
                        for (shortterm_index, shortterm) in [(0, ""), (1, SHORTTERM_TEXT)] {
                            let ctx = SystemPromptContext {
                                event_context: Some(event.clone()),
                                execution_mode: mode.to_string(),
                                message: MESSAGE.to_string(),
                                trigger: trigger.to_string(),
                                context_window,
                                thread_id: "default".to_string(),
                                shortterm_text: shortterm.to_string(),
                            };
                            let actual = compose_system_prompt(
                                &anima_dir,
                                &data_dir,
                                &config,
                                &clock,
                                &ctx,
                            )
                            .unwrap_or_else(|err| {
                                panic!(
                                    "compose {} {anima} {trigger} {mode} cw{context_window} st{shortterm_index}: {err}",
                                    fixture_name
                                )
                            });
                            let normalized = normalize_data_path(&actual, &data_dir);
                            let filename = format!(
                                "{anima}__{trigger}__{mode}__cw{context_window}__st{shortterm_index}.txt"
                            );
                            let path = fixture_golden.join(&filename);
                            let expected = fs::read_to_string(&path)
                                .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
                            assert_eq!(
                                normalized,
                                expected,
                                "system prompt mismatch: {}",
                                path.display()
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn preflight_goldens_match_v1() {
    let preflight = golden_root().join("preflight");

    let nul_text = fs::read_to_string(preflight.join("nul.json")).expect("read preflight nul.json");
    let nul: Value = serde_json::from_str(&nul_text).expect("parse preflight nul.json");
    let (system, prompt) = preflight_size_check(
        nul["system_input"]
            .as_str()
            .expect("system input")
            .to_string(),
        nul["prompt_input"]
            .as_str()
            .expect("prompt input")
            .to_string(),
    );
    assert_eq!(
        system,
        nul["system_output"].as_str().expect("system output")
    );
    assert_eq!(
        prompt,
        nul["prompt_output"].as_str().expect("prompt output")
    );

    let large_system = "S".repeat(10);
    let large_prompt = "P".repeat(1_200_010);
    let (system, prompt) = preflight_size_check(large_system, large_prompt);
    assert_eq!(
        system,
        fs::read_to_string(preflight.join("oversized_system.txt"))
            .expect("read oversized_system.txt")
    );
    assert_eq!(
        prompt,
        fs::read_to_string(preflight.join("oversized_prompt.txt"))
            .expect("read oversized_prompt.txt")
    );
}

#[test]
fn extract_sender_goldens_match_v1() {
    let path = golden_root().join("preflight").join("extract_sender.json");
    let text = fs::read_to_string(&path).expect("read extract_sender.json");
    let rows: Vec<Value> = serde_json::from_str(&text).expect("parse extract_sender.json");
    for row in rows {
        let prompt = row["prompt"].as_str().expect("prompt");
        let trigger = row["trigger"].as_str().expect("trigger");
        let expected = row["sender"].as_str().expect("sender");
        assert_eq!(
            extract_sender(prompt, trigger),
            expected,
            "extract_sender trigger {trigger:?}"
        );
    }
}

#[test]
fn context_window_overrides_load_from_config_and_fail_open() {
    let prompt_c_data = fixtures_root().join("prompt_c").join("data");
    let overrides = load_context_window_overrides(&prompt_c_data);
    assert_eq!(overrides.get("custom-model"), Some(&90_000));
    assert_eq!(overrides.get("models-json-model"), Some(&123_000));
    assert_eq!(overrides.get("override/*"), Some(&64_000));

    let missing = fixtures_root().join("does-not-exist");
    assert!(load_context_window_overrides(&missing).is_empty());
}
