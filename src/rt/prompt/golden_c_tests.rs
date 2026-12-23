//! Golden tests generated from v1 (`scripts/golden/prompt_c.py`).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::config::Config;
use super::context::resolve_context_window_in;
use super::entry::{BudgetGroup, Kind, SectionEntry, TrimFrom};
use super::groups456::{group4, group5, group6};
use super::readers::{filter_company_visible_animas, load_denied_roots, scan_all_animas};
use super::session::{
    SESSION_TYPE_HEARTBEAT, resolve_runtime_session_type, trigger_uses_chat_session,
};

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("prompt_c")
}

fn golden_dir() -> PathBuf {
    fixture_root().join("golden")
}

fn kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Rigid => "rigid",
        Kind::Elastic => "elastic",
    }
}

fn trim_str(trim: TrimFrom) -> &'static str {
    match trim {
        TrimFrom::Head => "head",
        TrimFrom::Tail => "tail",
    }
}

fn group_str(group: BudgetGroup) -> &'static str {
    match group {
        BudgetGroup::Framework => "framework",
        BudgetGroup::Recall => "recall",
    }
}

fn section_to_json(section: &SectionEntry) -> Value {
    json!({
        "id": section.id.as_str(),
        "priority": section.priority,
        "kind": kind_str(section.kind),
        "content": section.content.as_str(),
        "items": section.items.as_ref(),
        "trim_from": trim_str(section.trim_from),
        "budget_group": group_str(section.budget_group),
    })
}

fn check_group(anima: &str, trigger: &str, mode: &str, group_num: u8, actual: &[SectionEntry]) {
    let path = golden_dir().join(format!("{anima}__{trigger}__{mode}__group{group_num}.json"));
    let expected_text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let expected: Value = serde_json::from_str(&expected_text)
        .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()));
    let mut actual_text =
        serde_json::to_string(&Value::Array(actual.iter().map(section_to_json).collect()))
            .expect("serialize sections");
    // Goldens store the fixture data dir as <DATA> (the checkout path differs).
    let data_dir = fixture_root().join("data");
    let mut data_paths = vec![data_dir.to_string_lossy().into_owned()];
    if let Ok(canonical) = fs::canonicalize(&data_dir) {
        data_paths.insert(0, canonical.to_string_lossy().into_owned());
    }
    for data_path in data_paths {
        actual_text = actual_text.replace(&data_path, "<DATA>");
    }
    let actual_json: Value = serde_json::from_str(&actual_text).expect("reparse sections");
    assert_eq!(
        actual_json,
        expected,
        "group golden mismatch: {}",
        path.display()
    );
}

fn other_animas_for(anima_dir: &std::path::Path, data_dir: &std::path::Path) -> Vec<String> {
    let denied = load_denied_roots(anima_dir, data_dir);
    let all_animas = scan_all_animas(&data_dir.join("animas"), data_dir, &denied);
    let visible = filter_company_visible_animas(anima_dir, all_animas);
    let self_name = anima_dir.file_name().and_then(|name| name.to_str());
    visible
        .keys()
        .filter(|name| Some(name.as_str()) != self_name)
        .cloned()
        .collect()
}

#[test]
fn golden_groups456_match_v1() {
    let fixture = fixture_root();
    let data_dir = fixture.join("data");
    let golden = golden_dir();
    let config = Config::load(&data_dir);

    let triggers = ["", "chat", "inbox:boss", "heartbeat", "task:t1"];
    let modes = ["c", "s", "a", "x", "y"];
    let animas = ["riku", "sora", "kaito"];

    let mut expected_files: BTreeSet<String> = BTreeSet::new();
    expected_files.insert("context_window.json".to_string());
    for anima in animas {
        for trigger in triggers {
            for mode in modes {
                for group_num in 4..=6 {
                    expected_files
                        .insert(format!("{anima}__{trigger}__{mode}__group{group_num}.json"));
                }
            }
        }
    }
    let actual_files: BTreeSet<String> = fs::read_dir(&golden)
        .expect("read golden dir")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".json"))
        .collect();
    assert_eq!(
        actual_files, expected_files,
        "prompt_c golden file set mismatch"
    );

    for anima in animas {
        let anima_dir = data_dir.join("animas").join(anima);
        let other_animas = other_animas_for(&anima_dir, &data_dir);
        for trigger in triggers {
            let session_type = resolve_runtime_session_type(trigger);
            let is_heartbeat = session_type == SESSION_TYPE_HEARTBEAT;
            let is_chat = trigger_uses_chat_session(trigger);
            let is_background_auto = !is_chat;
            for mode in modes {
                let g4 = group4(&anima_dir, mode, is_heartbeat, is_chat, "default");
                check_group(anima, trigger, mode, 4, &g4);
                let g5 = group5(&anima_dir, &other_animas, mode, is_background_auto, &config);
                check_group(anima, trigger, mode, 5, &g5);
                let g6 = group6(mode, is_chat, is_background_auto);
                check_group(anima, trigger, mode, 6, &g6);
            }
        }
    }
}

#[test]
fn golden_context_window_matches_v1() {
    let fixture = fixture_root();
    let data_dir = fixture.join("data");
    let config = Config::load(&data_dir);
    let path = golden_dir().join("context_window.json");
    let expected_text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let expected: Value = serde_json::from_str(&expected_text)
        .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()));
    let rows = expected
        .as_array()
        .unwrap_or_else(|| panic!("context_window golden is not a JSON array"));
    assert!(!rows.is_empty(), "context_window golden must not be empty");
    let actual: Vec<Value> = rows
        .iter()
        .map(|row| {
            let model = row
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("context_window row missing model: {row}"));
            let window =
                resolve_context_window_in(&data_dir, model, Some(&config.model_context_windows));
            json!({"model": model, "context_window": window})
        })
        .collect();
    assert_eq!(Value::Array(actual), expected);
}
