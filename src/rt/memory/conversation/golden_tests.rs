//! Rust differential golden test for conversation memory against
//! `scripts/golden/conversation_memory.py`.

use super::compression::CompressionResult;
use super::memory::ConversationMemory;
use super::models::ToolRecord;
use super::{BoxFuture, HelperCall, HelperLlm};
use crate::rt::activity::Clock;
use crate::rt::config::ModelConfig;
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use tempfile::tempdir;

const COMPRESS_SUMMARY: &str = "Compressed summary from fake helper.";

const FINALIZE_A: &str = "## Episode Summary
Deploy session summary

Investigated release pipeline and discussed deployment checks.

## State Changes
### Resolved
- Fixed login timeout
- Removed stale cache
### New Tasks
- Follow up on metrics
### Current State
Working on deploy";

const FINALIZE_B: &str = "## Episode Summary
Release verification

Checked rollback steps and confirmed the service was healthy.

## State Changes
### Resolved
- Verified rollback
### New Tasks
none
### Current State
idle";

fn re_timeline() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\btl_[0-9a-f]{16}\b").expect("valid regex"));
    &RE
}

fn normalize_text(text: &str, root: &str) -> String {
    let text = text.replace(root, "<ROOT>");
    re_timeline().replace_all(&text, "tl_<ID>").into_owned()
}

fn normalize_value(value: &mut Value, root: &str) {
    match value {
        Value::String(text) => *text = normalize_text(text, root),
        Value::Array(items) => {
            for item in items {
                normalize_value(item, root);
            }
        }
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (key, mut item) in old {
                normalize_value(&mut item, root);
                map.insert(normalize_text(&key, root), item);
            }
        }
        _ => {}
    }
}

fn walk_files(base: &Path, prefix: &Path, out: &mut BTreeMap<String, String>) {
    for entry in fs::read_dir(base).expect("read dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let rel = prefix.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            walk_files(&path, &rel, out);
        } else {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let content = fs::read_to_string(&path).expect("read file");
            out.insert(rel_str, content);
        }
    }
}

fn set_now(current: &Arc<Mutex<DateTime<FixedOffset>>>, iso: &str) {
    *current.lock().expect("clock lock") =
        DateTime::parse_from_rfc3339(iso).expect("valid fixed timestamp");
}

fn write_seed(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create seed parent");
    }
    fs::write(path, content).expect("write seed");
}

fn state_value(memory: &ConversationMemory) -> Value {
    memory.load().to_value()
}

fn result_value(result: &CompressionResult) -> Value {
    serde_json::to_value(result).expect("serialize compression result")
}

fn calls_value(calls: &[HelperCall]) -> Value {
    Value::Array(
        calls
            .iter()
            .map(|call| {
                let mut item = Map::new();
                item.insert("role".into(), Value::String(call.role.clone()));
                item.insert("system".into(), Value::String(call.system.clone()));
                item.insert("user".into(), Value::String(call.user.clone()));
                item.insert("max_tokens".into(), json!(call.max_tokens));
                Value::Object(item)
            })
            .collect(),
    )
}

#[test]
fn conversation_memory_matches_v1_golden() {
    let tmp = tempdir().expect("temp dir");
    let root = tmp.path().canonicalize().expect("canonical temp root");
    let root_str = root.to_string_lossy().to_string();
    let anima = root.join("animas").join("hana");

    write_seed(
        &root.join("config.json"),
        &format!(
            "{}\n",
            serde_json::to_string_pretty(&json!({
                "model_context_windows": {"test-model": 4000}
            }))
            .expect("serialize config")
        ),
    );
    write_seed(
        &anima.join("transcripts").join("2026-01-02.jsonl"),
        "{\"ts\":\"2026-01-02T02:00:00+09:00\",\"role\":\"human\",\"content\":\"seeded transcript line\"}\n\
\n\
not json\n",
    );
    write_seed(
        &anima
            .join("state")
            .join("conversations")
            .join("existing.json"),
        &serde_json::to_string_pretty(&json!({
            "anima_name": "hana",
            "turns": [
                {
                    "role": "human",
                    "content": "seeded question",
                    "attachments": ["seed.txt"],
                    "tool_records": []
                },
                {
                    "role": "assistant",
                    "content": "seeded answer",
                    "token_estimate": 0,
                    "tool_records": [
                        {
                            "tool_name": "grep",
                            "tool_id": "seed-1",
                            "input_summary": "x".repeat(510),
                            "result_summary": "y".repeat(2010),
                            "is_error": false
                        }
                    ]
                }
            ],
            "compressed_summary": "earlier compacted context",
            "compressed_turn_count": 2,
            "last_finalized_turn_index": 1,
            "unknown_top_level": "ignored"
        }))
        .expect("serialize existing seed"),
    );
    write_seed(
        &anima.join("activity_log").join("2026-01-02.jsonl"),
        "{\"ts\": \"2026-01-02T03:20:00+09:00\", \"type\": \"message_sent\", \"content\": \"status ping from ops\", \"from_person\": \"hana\"}\n",
    );

    let current = Arc::new(Mutex::new(
        DateTime::parse_from_rfc3339("2026-01-02T03:00:00+09:00").expect("fixed timestamp"),
    ));
    let clock_state = current.clone();
    let clock: Clock = Arc::new(move || *clock_state.lock().expect("clock lock"));

    let calls = Arc::new(Mutex::new(Vec::<HelperCall>::new()));
    let mode = Arc::new(Mutex::new("compress".to_string()));
    let helper: HelperLlm = {
        let calls = calls.clone();
        let mode = mode.clone();
        Arc::new(move |call: HelperCall| {
            let calls = calls.clone();
            let mode = mode.clone();
            let future: BoxFuture<'static, Result<String>> = Box::pin(async move {
                calls.lock().expect("calls lock").push(call);
                let current_mode = mode.lock().expect("mode lock").clone();
                match current_mode.as_str() {
                    "fail" => Err(anyhow::anyhow!("boom")),
                    "compress" => Ok(COMPRESS_SUMMARY.to_string()),
                    "finalize_a" => Ok(FINALIZE_A.to_string()),
                    "finalize_b" => Ok(FINALIZE_B.to_string()),
                    other => Err(anyhow::anyhow!("unknown mode {other}")),
                }
            });
            future
        })
    };

    let model_config = ModelConfig {
        model: "test-model".to_string(),
        conversation_history_threshold: 0.10,
        ..Default::default()
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let mut observations = Map::new();

        // 1. Missing-state load.
        let default_mem =
            ConversationMemory::new(&anima, model_config.clone(), "default", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        observations.insert("missing_load".into(), state_value(&default_mem));

        // 2. Existing-state load and canonical save.
        let existing_mem =
            ConversationMemory::new(&anima, model_config.clone(), "existing", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        let existing_state = existing_mem.load();
        observations.insert("existing_load".into(), existing_state.to_value());
        existing_mem.asave().await.expect("save existing state");

        // 3. Append turns with tool-record truncation/cap and content truncation.
        default_mem.append_turn(
            "human",
            &format!("human long {}", "a".repeat(5010)),
            Some(vec!["note.txt".to_string()]),
            None,
        );
        let tool_records: Vec<ToolRecord> = (0..12)
            .map(|i| {
                ToolRecord::new(
                    "search",
                    format!("tool-{i}"),
                    if i == 0 {
                        "i".repeat(510)
                    } else {
                        format!("input {i}")
                    },
                    if i == 0 {
                        "r".repeat(2010)
                    } else {
                        format!("result {i}")
                    },
                    i == 1,
                )
            })
            .collect();
        default_mem.append_turn(
            "assistant",
            "assistant reply with tools",
            None,
            Some(tool_records),
        );
        default_mem.asave().await.expect("save default state");
        observations.insert("append_turn_state".into(), state_value(&default_mem));

        // 4. Transcript write (option-rich and default) and read.
        let attachments = vec!["doc.md".to_string()];
        let tool_names = vec!["Bash".to_string(), "Read".to_string()];
        default_mem
            .awrite_transcript(
                "assistant",
                "hello transcript",
                "alice",
                "thread-1",
                Some(&attachments),
                Some(&tool_names),
            )
            .await
            .expect("write transcript with options");
        default_mem
            .awrite_transcript("human", "next message", "", "default", None, None)
            .await
            .expect("write default transcript");
        observations.insert(
            "transcript_read".into(),
            Value::Array(default_mem.load_transcript("2026-01-02")),
        );
        observations.insert(
            "transcript_invalid_date".into(),
            Value::Array(default_mem.load_transcript("2026/01/02")),
        );

        // 5. Compression below threshold.
        let below_mem =
            ConversationMemory::new(&anima, model_config.clone(), "below", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        below_mem.load();
        for i in 0..4 {
            let role = if i % 2 == 0 { "human" } else { "assistant" };
            below_mem.append_turn(
                role,
                &format!("short turn {i} {}", "s".repeat(90)),
                None,
                None,
            );
        }
        below_mem.asave().await.expect("save below state");
        let below_needs = below_mem.needs_compression();
        let below_result = below_mem
            .compress_if_needed_detailed()
            .await
            .expect("below compression");
        let mut below = Map::new();
        below.insert("needs".into(), Value::Bool(below_needs));
        below.insert("result".into(), result_value(&below_result));
        below.insert("state".into(), state_value(&below_mem));
        observations.insert("below_threshold".into(), Value::Object(below));

        // 6. Compression above threshold, helper succeeds.
        let above_mem =
            ConversationMemory::new(&anima, model_config.clone(), "above", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        above_mem.load();
        for i in 0..4 {
            let role = if i % 2 == 0 { "human" } else { "assistant" };
            above_mem.append_turn(
                role,
                &format!("large turn {i} {}", "L".repeat(600)),
                None,
                None,
            );
        }
        above_mem.asave().await.expect("save above state");
        *mode.lock().expect("mode lock") = "compress".to_string();
        let above_needs = above_mem.needs_compression();
        let above_result = above_mem
            .compress_if_needed_detailed()
            .await
            .expect("above compression");
        let mut above = Map::new();
        above.insert("needs".into(), Value::Bool(above_needs));
        above.insert("result".into(), result_value(&above_result));
        above.insert("state".into(), state_value(&above_mem));
        observations.insert("above_threshold".into(), Value::Object(above));

        // 7. Compression helper fails -> deterministic fallback.
        let fallback_mem =
            ConversationMemory::new(&anima, model_config.clone(), "fallback", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        fallback_mem.load();
        fallback_mem.append_turn(
            "human",
            &format!("fallback first\nwith   spacing {}", "Q".repeat(600)),
            None,
            Some(vec![
                ToolRecord::new("alpha", "a1", "", "", false),
                ToolRecord::new("beta", "b1", "", "", false),
            ]),
        );
        fallback_mem.append_turn(
            "assistant",
            &format!("fallback second {}", "F".repeat(600)),
            None,
            None,
        );
        for i in 0..2 {
            fallback_mem.append_turn(
                "human",
                &format!("fallback extra {i} {}", "Z".repeat(600)),
                None,
                None,
            );
        }
        fallback_mem.asave().await.expect("save fallback state");
        *mode.lock().expect("mode lock") = "fail".to_string();
        let fallback_needs = fallback_mem.needs_compression();
        let fallback_result = fallback_mem
            .compress_if_needed_detailed()
            .await
            .expect("fallback compression");
        let mut fallback = Map::new();
        fallback.insert("needs".into(), Value::Bool(fallback_needs));
        fallback.insert("result".into(), result_value(&fallback_result));
        fallback.insert("state".into(), state_value(&fallback_mem));
        observations.insert("fallback".into(), Value::Object(fallback));

        // 8. Finalize case A: non-idle false, then idle true; idle state updated.
        let current_state = anima.join("state").join("current_state.md");

        set_now(&current, "2026-01-02T03:20:00+09:00");
        write_seed(&current_state, "status: idle\n");
        let finalize_a =
            ConversationMemory::new(&anima, model_config.clone(), "finalize-a", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        finalize_a.load();
        for i in 0..3 {
            let role = if i % 2 == 0 { "human" } else { "assistant" };
            finalize_a.append_turn(role, &format!("finalize A turn {i}"), None, None);
        }
        *mode.lock().expect("mode lock") = "finalize_a".to_string();
        let non_idle_performed = finalize_a
            .finalize_if_session_ended()
            .await
            .expect("non-idle finalize");
        let mut non_idle = Map::new();
        non_idle.insert("performed".into(), Value::Bool(non_idle_performed));
        non_idle.insert("state".into(), state_value(&finalize_a));
        observations.insert("finalize_non_idle".into(), Value::Object(non_idle));

        set_now(&current, "2026-01-02T03:31:00+09:00");
        let idle_a_performed = finalize_a
            .finalize_if_session_ended()
            .await
            .expect("idle finalize A");
        let mut idle_a = Map::new();
        idle_a.insert("performed".into(), Value::Bool(idle_a_performed));
        idle_a.insert("state".into(), state_value(&finalize_a));
        idle_a.insert(
            "current_state".into(),
            Value::String(fs::read_to_string(&current_state).expect("read current state A")),
        );
        observations.insert("finalize_idle_case_a".into(), Value::Object(idle_a));
        let repeat_a = finalize_a
            .finalize_if_session_ended()
            .await
            .expect("repeat finalize A");
        observations.insert("finalize_idle_case_a_repeat".into(), Value::Bool(repeat_a));

        // 9. Finalize case B: non-idle current_state.md stays intact.
        set_now(&current, "2026-01-02T03:45:00+09:00");
        write_seed(&current_state, "status: working on release\n");
        let finalize_b =
            ConversationMemory::new(&anima, model_config.clone(), "finalize-b", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        finalize_b.load();
        for i in 0..3 {
            let role = if i % 2 == 0 { "human" } else { "assistant" };
            finalize_b.append_turn(role, &format!("finalize B turn {i}"), None, None);
        }
        set_now(&current, "2026-01-02T03:56:00+09:00");
        *mode.lock().expect("mode lock") = "finalize_b".to_string();
        let idle_b_performed = finalize_b
            .finalize_if_session_ended()
            .await
            .expect("idle finalize B");
        let mut idle_b = Map::new();
        idle_b.insert("performed".into(), Value::Bool(idle_b_performed));
        idle_b.insert("state".into(), state_value(&finalize_b));
        idle_b.insert(
            "current_state".into(),
            Value::String(fs::read_to_string(&current_state).expect("read current state B")),
        );
        observations.insert("finalize_idle_case_b".into(), Value::Object(idle_b));

        // 10. Finalize with too few turns is skipped even when idle.
        set_now(&current, "2026-01-02T04:00:00+09:00");
        let few_mem =
            ConversationMemory::new(&anima, model_config.clone(), "finalize-few", helper.clone())
                .with_clock(clock.clone())
                .with_data_dir(&root);
        few_mem.load();
        few_mem.append_turn("human", "first turn", None, None);
        few_mem.append_turn("assistant", "second turn", None, None);
        few_mem.asave().await.expect("save few state");
        set_now(&current, "2026-01-02T04:11:00+09:00");
        *mode.lock().expect("mode lock") = "finalize_a".to_string();
        let few_performed = few_mem
            .finalize_if_session_ended()
            .await
            .expect("few finalize");
        let mut few = Map::new();
        few.insert("performed".into(), Value::Bool(few_performed));
        few.insert("state".into(), state_value(&few_mem));
        observations.insert("finalize_not_enough".into(), Value::Object(few));

        // Compare normalized observations and helper calls with golden output.
        let fixture_dir = Path::new("tests/fixtures/rt/conversation_memory/expected").to_path_buf();
        let expected_observations: Value = serde_json::from_str(
            &fs::read_to_string(fixture_dir.join("observations.json")).unwrap(),
        )
        .expect("parse expected observations");
        let mut actual_observations = Value::Object(observations);
        normalize_value(&mut actual_observations, &root_str);
        assert_eq!(actual_observations, expected_observations);

        let expected_calls: Value =
            serde_json::from_str(&fs::read_to_string(fixture_dir.join("calls.json")).unwrap())
                .expect("parse expected calls");
        let mut actual_calls = calls_value(&calls.lock().expect("calls lock"));
        normalize_value(&mut actual_calls, &root_str);
        assert_eq!(actual_calls, expected_calls);

        // Compare every written file after normalization with golden files.
        let mut actual_files = BTreeMap::new();
        walk_files(&root, Path::new(""), &mut actual_files);
        let actual_files: BTreeMap<String, String> = actual_files
            .into_iter()
            .map(|(path, content)| {
                (
                    normalize_text(&path, &root_str),
                    normalize_text(&content, &root_str),
                )
            })
            .collect();

        let mut expected_files = BTreeMap::new();
        walk_files(
            &fixture_dir.join("files"),
            Path::new(""),
            &mut expected_files,
        );
        for (path, expected) in &expected_files {
            let actual = actual_files
                .get(path)
                .unwrap_or_else(|| panic!("missing golden output file: {path}"));
            assert_eq!(actual, expected, "file mismatch for {path}");
        }
        for path in actual_files.keys() {
            assert!(
                expected_files.contains_key(path),
                "unexpected output file not in golden fixture: {path}"
            );
        }
    });
}
