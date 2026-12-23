//! Golden fixtures generated from the v1 Python implementation by
//! `scripts/golden/lanes_schedule.py`.  Tests only read the fixture files and
//! create private temporary directories; no process environment or real data
//! paths are touched.

use super::cron_state::{self, CronJob, RecoveryDecision, ScheduleState};
use super::heartbeat::{self, HeartbeatRuntimeConfig};
use super::parser;
use crate::rt::state;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("rt")
        .join("lanes_schedule")
}

fn read_json(rel: &str) -> Value {
    let path = fixture_root().join(rel);
    let text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

fn read_fixture_file(rel: &str) -> String {
    let path = fixture_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn get_by_id<'a>(items: &'a Value, id: &str) -> &'a Value {
    items
        .as_array()
        .expect("array")
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .unwrap_or_else(|| panic!("missing id {id}"))
}

fn write_json_file(path: &Path, value: &Value) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
}

fn parse_iso(value: &str) -> chrono::DateTime<chrono::FixedOffset> {
    state::parse_iso_aware(value).unwrap_or_else(|| panic!("bad timestamp {value}"))
}

fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

#[test]
fn parser_golden() {
    let inputs = read_json("inputs/parser.json");
    let expected = read_json("expected/parser.json");

    for (index, case) in inputs["cron"].as_array().unwrap().iter().enumerate() {
        let id = case["id"].as_str().unwrap();
        let text = read_fixture_file(&format!("inputs/parser/cron_{id}.md"));
        let (tasks, warnings) = parser::parse_cron_md_with_warnings(&text, true);
        let expected_case = &expected["cron"][index];
        assert_eq!(expected_case["id"], json!(id));
        assert_eq!(
            serde_json::to_value(&tasks).unwrap(),
            expected_case["tasks"],
            "cron case {id} tasks"
        );
        assert_eq!(
            serde_json::to_value(&warnings).unwrap(),
            expected_case["warnings"],
            "cron case {id} warnings"
        );
    }

    for (index, case) in inputs["strip"].as_array().unwrap().iter().enumerate() {
        let id = case["id"].as_str().unwrap();
        let text = read_fixture_file(&format!("inputs/parser/strip_{id}.md"));
        let output = parser::strip_cron_documentation(&text);
        let expected_case = &expected["strip"][index];
        assert_eq!(expected_case["id"], json!(id));
        assert_eq!(
            output,
            expected_case["output"].as_str().unwrap(),
            "strip case {id}"
        );
    }

    for (index, case) in inputs["heartbeat"].as_array().unwrap().iter().enumerate() {
        let id = case["id"].as_str().unwrap();
        let text = read_fixture_file(&format!("inputs/parser/heartbeat_{id}.md"));
        let (start, end) = parser::parse_heartbeat_config(&text);
        let expected_case = &expected["heartbeat"][index];
        assert_eq!(expected_case["id"], json!(id));
        assert_eq!(
            json!({ "start": start, "end": end }),
            json!({ "start": expected_case["start"], "end": expected_case["end"] }),
            "heartbeat config case {id}"
        );
    }

    let schedules = inputs["schedules"].as_array().unwrap();
    for expected_case in expected["schedules"].as_array().unwrap() {
        let index = expected_case["index"].as_u64().unwrap() as usize;
        let schedule = schedules[index].as_str().unwrap();
        let (trigger, warnings) = parser::parse_schedule_with_warnings(schedule, true);
        assert_eq!(expected_case["schedule"], json!(schedule));
        assert_eq!(
            trigger.is_some(),
            expected_case["valid"].as_bool().unwrap(),
            "schedule {schedule} validity"
        );
        assert_eq!(
            serde_json::to_value(&warnings).unwrap(),
            expected_case["warnings"],
            "schedule {schedule:?} warnings"
        );
        if let Some(trigger) = trigger {
            let expected_trigger = &expected_case["trigger"];
            assert_eq!(
                trigger.cron_repr(),
                expected_trigger["repr"].as_str().unwrap(),
                "schedule {schedule:?} repr"
            );
            let actual_fields: Vec<Value> = trigger
                .field_strings()
                .into_iter()
                .map(|(name, expr, is_default)| {
                    json!({ "name": name, "expr": expr, "is_default": is_default })
                })
                .collect();
            assert_eq!(
                Value::Array(actual_fields),
                expected_trigger["fields"],
                "schedule {schedule:?} fields"
            );
        } else {
            assert!(expected_case["trigger"].is_null());
        }
    }
}

#[test]
fn trigger_golden() {
    let inputs = read_json("inputs/trigger.json");
    let expected = read_json("expected/trigger.json");
    let schedules = inputs["schedules"].as_array().unwrap();
    let nows = inputs["nows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();

    for expected_schedule in expected["schedules"].as_array().unwrap() {
        let index = expected_schedule["index"].as_u64().unwrap() as usize;
        let schedule = schedules[index]["schedule"].as_str().unwrap();
        let (trigger, _) = parser::parse_schedule_with_warnings(schedule, false);
        assert_eq!(
            trigger.is_some(),
            expected_schedule["valid"].as_bool().unwrap(),
            "trigger schedule {schedule:?} validity"
        );
    }

    for expected_trigger in expected["triggers"].as_array().unwrap() {
        let index = expected_trigger["index"].as_u64().unwrap() as usize;
        let schedule = schedules[index]["schedule"].as_str().unwrap();
        let trigger = parser::parse_schedule_with_warnings(schedule, false)
            .0
            .unwrap_or_else(|| panic!("missing trigger for {schedule:?}"));
        let expected_nows = expected_trigger["nows"].as_array().unwrap();
        assert_eq!(expected_nows.len(), nows.len());

        for (now_index, now_text) in nows.iter().enumerate() {
            let now = parse_iso(now_text);
            let mut previous: Option<chrono::DateTime<chrono::FixedOffset>> = None;
            let mut call_now = now;
            let mut fires = Vec::new();
            for _ in 0..3 {
                let next = trigger.next_fire_time(previous, call_now);
                match next {
                    Some(value) => {
                        fires.push(Value::String(state::format_iso(&value)));
                        previous = Some(value);
                        call_now = value;
                    }
                    None => {
                        fires.push(Value::Null);
                        previous = None;
                    }
                }
            }
            assert_eq!(
                Value::Array(fires),
                expected_nows[now_index]["fires"],
                "trigger {schedule:?} from {now_text}"
            );
        }
    }
}

#[test]
fn heartbeat_golden() {
    let inputs = read_json("inputs/heartbeat.json");
    let expected = read_json("expected/heartbeat.json");
    let (_tmp, root) = temp_root();

    for (index, state_input) in inputs["states"].as_array().unwrap().iter().enumerate() {
        let id = state_input["id"].as_str().unwrap();
        let anima_name = state_input["anima_name"].as_str().unwrap();
        let now_text = state_input["now"].as_str().unwrap();
        let now = parse_iso(now_text);
        let anima_dir = root.join("heartbeat").join(id).join(anima_name);
        fs::create_dir_all(&anima_dir).unwrap();

        if let Some(files) = state_input.get("files").and_then(Value::as_object) {
            for (rel, content) in files {
                let path = anima_dir.join(rel);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(path, content.as_str().unwrap()).unwrap();
            }
        }
        if let Some(status) = state_input.get("status")
            && !status.is_null()
        {
            write_json_file(&anima_dir.join("state").join("status.json"), status);
        }
        if let Some(entries) = state_input
            .get("activity_entries")
            .and_then(Value::as_array)
            && !entries.is_empty()
        {
            let date = &now_text[..10];
            let log_path = anima_dir.join("activity_log").join(format!("{date}.jsonl"));
            fs::create_dir_all(log_path.parent().unwrap()).unwrap();
            let mut text = String::new();
            for entry in entries {
                text.push_str(&serde_json::to_string(entry).unwrap());
                text.push('\n');
            }
            fs::write(log_path, text).unwrap();
        }

        let config_interval = state_input["config_interval"].as_i64().unwrap();
        let activity_level = state_input["activity_level"].as_i64().unwrap();
        let base = heartbeat::read_base_interval(&anima_dir, config_interval);
        let effective = state::effective_interval_minutes(base as f64, activity_level);
        let mut config = HeartbeatRuntimeConfig {
            heartbeat_enabled: state_input["heartbeat_enabled"].as_bool().unwrap(),
            accepting_work: state_input["accepting_work"].as_bool().unwrap(),
            effective_interval: effective,
            active_start: state_input["active_start"].as_i64(),
            active_end: state_input["active_end"].as_i64(),
            first_check_offset: state_input["first_check_offset"].as_i64().unwrap(),
            first_check_done: state_input["first_check_done"].as_bool().unwrap(),
            min_next_wake_minutes: state_input["min_next_wake_minutes"].as_i64().unwrap(),
        };
        let decision = heartbeat::heartbeat_due(&anima_dir, &mut config, now);
        let expected_case = &expected["states"][index];
        assert_eq!(expected_case["id"], json!(id));
        assert_eq!(
            serde_json::to_value(&decision).unwrap(),
            expected_case["decision"],
            "heartbeat case {id}"
        );
    }
}

#[test]
fn cron_state_golden() {
    let inputs = read_json("inputs/cron_state.json");
    let expected = read_json("expected/cron_state.json");
    let (_tmp, root) = temp_root();

    // Setup cases.
    for (index, case) in inputs["setup"].as_array().unwrap().iter().enumerate() {
        let id = case["id"].as_str().unwrap();
        let anima_name = case["anima_name"].as_str().unwrap();
        let now = parse_iso(case["now"].as_str().unwrap());
        let raw_config = read_fixture_file(&format!("inputs/cron_state/setup_{id}.md"));
        let anima_dir = root.join("setup").join(id).join(anima_name);
        fs::create_dir_all(&anima_dir).unwrap();
        fs::write(anima_dir.join("cron.md"), &raw_config).unwrap();

        let mut state_value = ScheduleState::running();
        let result = cron_state::setup_cron_tasks(
            &anima_dir,
            anima_name,
            &raw_config,
            now,
            &mut state_value,
        );
        let expected_case = &expected["setup"][index];
        assert_eq!(expected_case["id"], json!(id));

        let registration_path = anima_dir.join("state").join("cron_registration.json");
        assert_eq!(
            fs::read_to_string(&registration_path).unwrap(),
            expected_case["registration_text"].as_str().unwrap(),
            "setup {id} registration file text"
        );
        let registration = read_json_from_path(&registration_path);
        assert_eq!(
            registration, expected_case["registration"],
            "setup {id} registration"
        );

        let diagnostics: Vec<Value> = result
            .diagnostics
            .iter()
            .map(|(task_name, codes)| json!({ "task_name": task_name, "codes": codes }))
            .collect();
        assert_eq!(
            Value::Array(diagnostics),
            expected_case["diagnostics"],
            "setup {id} diagnostics"
        );

        let jobs: Vec<Value> = result
            .jobs
            .iter()
            .map(|job| {
                json!({
                    "id": job.id,
                    "name": job.name,
                    "task_name": job.task.name,
                    "schedule": job.task.schedule,
                    "next_run_time": job.next_run_time.map(|dt| state::format_iso(&dt)),
                    "misfire_grace_time": job.misfire_grace_time,
                    "max_instances": job.max_instances,
                })
            })
            .collect();
        assert_eq!(Value::Array(jobs), expected_case["jobs"], "setup {id} jobs");
        assert_eq!(
            serde_json::to_value(&result.warnings).unwrap(),
            expected_case["warnings"],
            "setup {id} warnings"
        );
        assert_eq!(
            serde_json::to_value(&result.health_messages).unwrap(),
            expected_case["health_messages"],
            "setup {id} health messages"
        );
        assert_eq!(
            serde_json::to_value(&result.notification_file).unwrap(),
            expected_case["notification_file"],
            "setup {id} notification file"
        );
        match expected_case["notification_file"].as_str() {
            Some(name) => {
                let content = fs::read_to_string(
                    anima_dir
                        .join("state")
                        .join("background_notifications")
                        .join(name),
                )
                .unwrap();
                assert_eq!(
                    content,
                    expected_case["notification_content"].as_str().unwrap()
                );
            }
            None => assert!(expected_case["notification_content"].is_null()),
        }
        let marker_path = anima_dir.join("state").join("cron_health_digest.sha256");
        let marker = if marker_path.is_file() {
            Some(fs::read_to_string(&marker_path).unwrap())
        } else {
            None
        };
        assert_eq!(
            serde_json::to_value(marker).unwrap(),
            expected_case["digest_marker"],
            "setup {id} digest marker"
        );
    }

    // Occurrence ledger steps.
    let occ_input = &inputs["occurrences"];
    let anima_name = occ_input["anima_name"].as_str().unwrap();
    let anima_dir = root.join("occurrences").join(anima_name);
    fs::create_dir_all(anima_dir.join("state")).unwrap();
    let expected_steps = expected["occurrences"]["steps"].as_array().unwrap();
    for (index, step) in occ_input["steps"].as_array().unwrap().iter().enumerate() {
        let op = step["op"].as_str().unwrap();
        let task_name = step["task"].as_str().unwrap();
        let now = parse_iso(step["now"].as_str().unwrap());
        match op {
            "record" => {
                let rerun = step["rerun"].as_bool().unwrap_or(false);
                let result = cron_state::record_cron_occurrence(
                    &anima_dir, anima_name, task_name, now, rerun,
                );
                assert_eq!(
                    json!(result),
                    expected_steps[index]["result"],
                    "occurrence step {index} result"
                );
            }
            "finish" => {
                cron_state::finish_cron_occurrence(&anima_dir, anima_name, task_name, now);
            }
            "abandon" => {
                cron_state::abandon_cron_occurrence(
                    &anima_dir,
                    anima_name,
                    task_name,
                    step["reason"].as_str().unwrap(),
                );
            }
            other => panic!("unknown occurrence op {other}"),
        }
        let path = anima_dir.join("state").join("cron_occurrences.json");
        let file_value = if path.is_file() {
            read_json_from_path(&path)
        } else {
            Value::Null
        };
        assert_eq!(
            file_value, expected_steps[index]["file"],
            "occurrence step {index} file"
        );
        assert_eq!(
            serde_json::to_value(fs::read_to_string(&path).ok()).unwrap(),
            expected_steps[index]["file_text"],
            "occurrence step {index} file text"
        );
    }

    // Recovery cases.
    for (index, case) in inputs["recovery"].as_array().unwrap().iter().enumerate() {
        let id = case["id"].as_str().unwrap();
        let anima_name = case["anima_name"].as_str().unwrap();
        let now = parse_iso(case["now"].as_str().unwrap());
        let anima_dir = root.join("recovery").join(id).join(anima_name);
        fs::create_dir_all(anima_dir.join("state")).unwrap();
        write_json_file(
            &anima_dir.join("state").join("cron_occurrences.json"),
            &json!({ "occurrences": case["occurrences"] }),
        );

        let mut state_value = ScheduleState::running();
        state_value.accepting_work = case["accepting_work"].as_bool().unwrap();
        state_value.cron_jobs = case["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(job_index, job)| {
                let task_name = job["task_name"].as_str().unwrap();
                let schedule = job["schedule"].as_str().unwrap();
                let trigger = parser::parse_schedule_with_warnings(schedule, false)
                    .0
                    .unwrap_or_else(|| panic!("bad recovery schedule {schedule:?}"));
                let next_run_time = job["next_run_time"].as_str().map(parse_iso);
                CronJob {
                    id: format!("job_{job_index}"),
                    name: task_name.to_string(),
                    task: parser::CronTask {
                        name: task_name.to_string(),
                        schedule: schedule.to_string(),
                        ..Default::default()
                    },
                    trigger,
                    next_run_time,
                    misfire_grace_time: 1800,
                    max_instances: 1,
                }
            })
            .collect();

        let decisions =
            cron_state::recover_interrupted_crons(&anima_dir, anima_name, now, &mut state_value);
        let expected_case = &expected["recovery"][index];
        assert_eq!(expected_case["id"], json!(id));
        let decisions_json: Vec<Value> = decisions
            .iter()
            .map(|decision: &RecoveryDecision| serde_json::to_value(decision).unwrap())
            .collect();
        assert_eq!(
            Value::Array(decisions_json),
            expected_case["decisions"],
            "recovery {id} decisions"
        );

        let occurrences_path = anima_dir.join("state").join("cron_occurrences.json");
        assert_eq!(
            fs::read_to_string(&occurrences_path).unwrap(),
            expected_case["occurrences_text"].as_str().unwrap(),
            "recovery {id} occurrences file text"
        );
        let occurrences_file = read_json_from_path(&occurrences_path);
        assert_eq!(
            occurrences_file, expected_case["occurrences_file"],
            "recovery {id} occurrences file"
        );
        let running: Vec<String> = state_value.cron_running.iter().cloned().collect();
        assert_eq!(
            state_value.cron_running,
            expected_case["cron_running"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect::<BTreeSet<String>>()
        );
        assert_eq!(
            serde_json::to_value(running).unwrap(),
            expected_case["cron_running"],
            "recovery {id} cron_running"
        );
    }
}

fn read_json_from_path(path: &Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}
