//! Golden tests generated from v1 (`scripts/golden/prompt_a.py`).

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use chrono::DateTime;
use serde_json::{Value, json};

use super::assembler::{allocate_sections, assemble_with_tags, compute_system_budget};
use super::config::Config;
use super::entry::{BudgetGroup, Kind, SectionEntry, TrimFrom};
use super::groups123::{EventContext, group1, group2, group3};
use super::readers::Clock;
use super::session::{
    SESSION_TYPE_HEARTBEAT, SESSION_TYPE_INBOX, resolve_runtime_session_type,
    trigger_uses_chat_session,
};

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("prompt_a")
}

fn golden_dir() -> PathBuf {
    fixture_root().join("golden")
}

fn fixed_clock() -> Clock {
    let now = DateTime::parse_from_rfc3339("2026-03-15T10:30:00+09:00").expect("fixed clock");
    Clock::new(now, "JST")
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

fn check_group(anima: &str, trigger: &str, group_num: u8, actual: &[SectionEntry]) {
    let path = golden_dir().join(format!("{anima}__{trigger}__group{group_num}.json"));
    let expected_text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    let expected: Value = serde_json::from_str(&expected_text)
        .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()));
    let actual_json: Value = Value::Array(actual.iter().map(section_to_json).collect());
    assert_eq!(
        actual_json,
        expected,
        "group golden mismatch: {}",
        path.display()
    );
}

#[test]
fn golden_groups_match_v1() {
    let fixture = fixture_root();
    let data_dir = fixture.join("data");
    let golden = golden_dir();
    let config = Config::load(&data_dir);
    let clock = fixed_clock();

    let triggers = [
        "",
        "chat",
        "inbox:boss",
        "heartbeat",
        "cron:daily-report",
        "task:t1",
    ];
    let animas = ["mika", "taro"];
    let mut expected_files: BTreeSet<String> = BTreeSet::new();
    for anima in animas {
        for trigger in triggers {
            for group_num in 1..=3 {
                expected_files.insert(format!("{anima}__{trigger}__group{group_num}.json"));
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
        "group golden file set mismatch"
    );

    let event_context = EventContext {
        sender_profile: "Sender is Alice, an external partner manager.".to_string(),
        pending_tasks: "- Follow up with the design review\n- Confirm the deployment window"
            .to_string(),
        recent_outbound: "Replied to Alice about the roadmap and release checklist.".to_string(),
        pending_human_notifications:
            "Pending human notification: the budget approval is still waiting for a human response."
                .to_string(),
    };
    let shortterm_text =
        "Recent turns discussed the release checklist, pending approval, and design review.";
    let context_window = 200_000f64;
    let scale = (context_window / 128_000.0).min(1.0);

    for anima in animas {
        let anima_dir = data_dir.join("animas").join(anima);
        for trigger in triggers {
            let session_type = resolve_runtime_session_type(trigger);
            let is_heartbeat = session_type == SESSION_TYPE_HEARTBEAT;
            let is_inbox = session_type == SESSION_TYPE_INBOX;
            let is_chat = trigger_uses_chat_session(trigger);
            let is_background_auto = !is_chat;

            let g1 = group1(&anima_dir, &data_dir, &config, is_chat, is_inbox);
            check_group(anima, trigger, 1, &g1);

            let g2 = group2(&anima_dir, &data_dir, "", is_background_auto);
            check_group(anima, trigger, 2, &g2);

            let g3 = group3(
                &anima_dir,
                &data_dir,
                &config,
                &clock,
                scale,
                Some(&event_context),
                is_heartbeat,
                is_chat,
                shortterm_text,
            );
            check_group(anima, trigger, 3, &g3);
        }
    }
}

fn s(id: &str, priority: u8, kind: Kind, content: String) -> SectionEntry {
    SectionEntry::new(id, priority, kind, content)
}

fn assembler_cases() -> Vec<(&'static str, Vec<SectionEntry>)> {
    let framework_elastic = format!(
        "first framework paragraph {}\n\nsecond framework paragraph {}\n\nthird framework paragraph {}",
        "a".repeat(2400),
        "b".repeat(2400),
        "c".repeat(2400)
    );
    let sender_profile = format!(
        "<priming source=\"sender\" trust=\"medium\">\nline one\n\nline two\n</priming>\n\nprofile detail {}",
        "d".repeat(1200)
    );
    let framework_case = vec![
        s("group1_header", 1, Kind::Rigid, "1. Rules".to_string()),
        s(
            "identity",
            1,
            Kind::Rigid,
            "# Identity\nbody line".to_string(),
        ),
        s(
            "framework_notes",
            4,
            Kind::Elastic,
            framework_elastic.clone(),
        ),
        s("group2_header", 1, Kind::Rigid, "2. Self".to_string()),
        s("self_notes", 2, Kind::Rigid, "self line".to_string()),
        {
            let mut entry = s(
                "shortterm",
                3,
                Kind::Elastic,
                "old turn\n\nnew turn".to_string(),
            );
            entry.trim_from = TrimFrom::Head;
            entry
        },
    ];

    let p2 = format!("p2-block {}", "x".repeat(6450));
    let p3 = format!("p3-block {}", "y".repeat(2500));
    let rigid_case = vec![
        s("group1_header", 1, Kind::Rigid, "1. Rules".to_string()),
        s(
            "identity",
            1,
            Kind::Rigid,
            format!("# Identity\n{}", "z".repeat(900)),
        ),
        s("p2_a", 2, Kind::Rigid, p2.clone()),
        s("p2_b", 2, Kind::Rigid, p2.clone()),
        s("p2_c", 2, Kind::Rigid, p2.clone()),
        s("p3_note", 3, Kind::Rigid, p3.clone()),
    ];

    let recall_case = vec![
        s("group1_header", 1, Kind::Rigid, "1. Rules".to_string()),
        s(
            "identity",
            1,
            Kind::Rigid,
            "# Identity\nbody line".to_string(),
        ),
        {
            let mut entry = s("sender_profile", 2, Kind::Elastic, sender_profile.clone());
            entry.budget_group = BudgetGroup::Recall;
            entry
        },
        s(
            "pending_tasks",
            1,
            Kind::Rigid,
            "<priming source=\"pending_tasks\" trust=\"medium\">\ntask</priming>".to_string(),
        ),
        s(
            "framework_notes",
            4,
            Kind::Elastic,
            framework_elastic.clone(),
        ),
        {
            let mut entry = s(
                "shortterm",
                3,
                Kind::Elastic,
                "old turn\n\nnew turn".to_string(),
            );
            entry.trim_from = TrimFrom::Head;
            entry
        },
    ];

    let long_paragraph = format!("duplicate paragraph {}", "q".repeat(120));
    let dedupe_case = vec![
        s("group1_header", 1, Kind::Rigid, "1. Rules".to_string()),
        s(
            "rigid_first",
            1,
            Kind::Rigid,
            format!("{long_paragraph}\n\nrigid only"),
        ),
        s(
            "dup_elastic",
            2,
            Kind::Elastic,
            format!("{long_paragraph}\n\nelastic only"),
        ),
        s("group2_header", 1, Kind::Rigid, "2. Self".to_string()),
        {
            let mut entry = s(
                "preset",
                3,
                Kind::Elastic,
                "preset one\n\npreset two".to_string(),
            );
            entry.items = Some(vec!["preset one".to_string(), "preset two".to_string()]);
            entry
        },
    ];

    vec![
        ("framework", framework_case),
        ("rigid", rigid_case),
        ("recall", recall_case),
        ("dedupe", dedupe_case),
    ]
}

#[test]
fn golden_assembler_matches_v1() {
    let fixture = fixture_root();
    let data_dir = fixture.join("data");
    let golden = golden_dir();
    let config = Config::load(&data_dir);
    let windows = [8000u32, 32000u32, 200000u32];
    let cases = assembler_cases();

    let mut expected_files: BTreeSet<String> = BTreeSet::new();
    for (name, _) in &cases {
        for window in windows {
            expected_files.insert(format!("assembler__{name}_{window}.txt"));
        }
    }
    let actual_files: BTreeSet<String> = fs::read_dir(&golden)
        .expect("read golden dir")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".txt"))
        .collect();
    assert_eq!(
        actual_files, expected_files,
        "assembler golden file set mismatch"
    );

    for (name, sections) in &cases {
        for window in windows {
            let budget = compute_system_budget(i64::from(window), None, &config);
            let allocated = allocate_sections(sections, budget, &config);
            let actual = assemble_with_tags(&allocated);
            let path = golden.join(format!("assembler__{name}_{window}.txt"));
            let expected = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
            assert_eq!(
                actual,
                expected,
                "assembler golden mismatch: {}",
                path.display()
            );
        }
    }
}
