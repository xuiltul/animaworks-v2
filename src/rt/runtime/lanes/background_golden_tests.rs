//! Replays `scripts/golden/background_lane.py`: the v1 heartbeat and cron runs on the
//! prompt-trigger DATA with a fake cycle, compared file by file with what v1 wrote.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::rt::runtime::cycle::CycleSpec;
use crate::rt::runtime::lanes::LaneCtx;
use crate::rt::runtime::lanes::testing::recording_run_cycle;
use crate::rt::triggers::golden_tests::{fixed_now, prepare_fixture};

const ANIMA: &str = "hana";

fn expected_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/background_lane/expected")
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

#[tokio::test]
async fn heartbeat_and_cron_runs_match_v1_golden() {
    let (tmp, data) = prepare_fixture();
    let anima_dir = data.join("animas").join(ANIMA);
    std::fs::write(
        data.join("models.json"),
        json!({"claude-sonnet-4-6": {"harness_profile": "lean"}}).to_string() + "\n",
    )
    .unwrap();
    let config_path = data.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["heartbeat"]["min_next_wake_minutes"] = json!(20);
    config["heartbeat"]["interval_minutes"] = json!(30);
    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&config).unwrap() + "\n",
    )
    .unwrap();

    let anima_for_fake = anima_dir.clone();
    let (run, seen) = recording_run_cycle(move |spec| {
        if spec.trigger == "heartbeat" {
            std::fs::create_dir_all(anima_for_fake.join("state")).unwrap();
            std::fs::write(
                anima_for_fake.join("state/heartbeat_done.json"),
                json!({
                    "ts": "2026-01-02T03:04:05.123456+09:00",
                    "outcome": "act",
                    "next_wake_minutes": 25,
                    "wake_reason": "golden synthetic wake",
                })
                .to_string()
                    + "\n",
            )
            .unwrap();
            return Ok(CycleResult {
                trigger: "heartbeat".into(),
                action: "responded".into(),
                summary: "Heartbeat synthetic cycle".into(),
                duration_ms: 100,
                ..Default::default()
            });
        }
        Ok(CycleResult {
            trigger: spec.trigger.clone(),
            action: "responded".into(),
            summary: "Cron synthetic cycle".into(),
            duration_ms: 50,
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
    let lane = BackgroundLane::new(
        ctx,
        Arc::new(tokio::sync::Mutex::new(())),
        LaneHooks::default(),
    );
    let hb = lane
        .run_heartbeat(HeartbeatContext::default())
        .await
        .unwrap();
    let cron = lane
        .run_cron_task("daily-brief", "Summarize the current status.", None, vec![])
        .await
        .unwrap();

    let specs = seen.lock().unwrap().clone();
    let own_model = crate::rt::config::load_model_config_in(&data, &anima_dir)
        .unwrap()
        .model;
    let model_of = |spec: &CycleSpec| {
        spec.model_config_override
            .as_ref()
            .map_or(own_model.clone(), |c| c.model.clone())
    };
    let hb_spec = specs.iter().find(|s| s.trigger == "heartbeat").unwrap();
    let cron_spec = specs
        .iter()
        .find(|s| s.trigger == "cron:daily-brief")
        .unwrap();
    let triggers = serde_json::to_string_pretty(&json!([
        {"scenario": "heartbeat", "trigger": hb_spec.trigger, "thread_id": hb_spec.thread_id,
         "model": model_of(hb_spec), "action": hb.action, "summary": hb.summary},
        {"scenario": "cron", "trigger": cron_spec.trigger, "thread_id": cron_spec.thread_id,
         "model": model_of(cron_spec), "action": cron.action, "summary": cron.summary},
    ]))
    .unwrap()
        + "\n";

    let mut activity_files: Vec<PathBuf> = std::fs::read_dir(anima_dir.join("activity_log"))
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    activity_files.retain(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"));
    activity_files.sort();
    let activity: String = activity_files
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .collect();

    let mut actual: Vec<(&str, String)> = vec![
        ("heartbeat_prompt.txt", hb_spec.prompt.clone()),
        ("cron_prompt.txt", cron_spec.prompt.clone()),
        ("triggers.json", triggers),
        ("activity.jsonl", activity),
    ];
    for rel in [
        "state/heartbeat_next.json",
        "state/cron_logs/2026-01-02.jsonl",
        "state/current_state.md",
    ] {
        if let Ok(text) = std::fs::read_to_string(anima_dir.join(rel)) {
            actual.push((rel, text));
        }
    }

    let mut failures = Vec::new();
    let mut expected_count = 0;
    for entry in walk(&expected_dir()) {
        expected_count += 1;
        let rel = entry
            .strip_prefix(expected_dir())
            .unwrap()
            .to_string_lossy()
            .to_string();
        let want = std::fs::read_to_string(&entry).unwrap();
        match actual.iter().find(|(name, _)| *name == rel) {
            None => failures.push(format!("{rel}: not produced")),
            Some((_, text)) => {
                let got = normalize(text, tmp.path(), &data, &anima_dir);
                if let Ok(dump) = std::env::var("RT_GOLDEN_DUMP") {
                    let out = Path::new(&dump).join(&rel);
                    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
                    std::fs::write(out, &got).unwrap();
                }
                if got != want {
                    failures.push(format!("{rel}:\n--- v1\n{want}\n--- rust\n{got}"));
                }
            }
        }
    }
    assert_eq!(expected_count, actual.len(), "file sets differ");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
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
