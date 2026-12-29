use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::rt::locks::locked_path;
use crate::rt::prompt_inputs::fsutil::{py_str, py_truthy};
use crate::rt::state::serialize_json_compact;

const MAX_OPEN: usize = 10;
const MAX_TEXT: usize = 500;
const MAX_ARTIFACTS: usize = 20;
const STATES: &[&str] = &["open", "waiting", "done", "dropped"];
const VERDICTS: &[&str] = &["accepted", "ignored", "rejected"];

#[derive(Debug, Clone)]
pub(crate) struct Initiative {
    pub id: String,
    pub state: String,
    pub evaluation: Option<Evaluation>,
}

#[derive(Debug, Clone)]
pub(crate) struct Evaluation {
    pub verdict: String,
    pub note: String,
    pub source: String,
    pub by: String,
    pub ts: String,
}

#[derive(Debug, Clone)]
pub(crate) enum InitiativeError {
    Invalid(String),
    Persistence(String),
}

impl InitiativeError {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Invalid(message) | Self::Persistence(message) => message,
        }
    }
}

impl fmt::Display for InitiativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

fn ledger_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("initiatives.jsonl")
}

pub(crate) fn clip(value: &str, limit: usize) -> String {
    value.trim().chars().take(limit).collect()
}

pub(crate) fn clean_artifacts(values: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(Value::Array(items)) = values else {
        return out;
    };
    for item in items {
        let text = clip(&value_as_text(item), 300);
        if !text.is_empty() && !out.contains(&text) {
            out.push(text);
        }
    }
    out.truncate(MAX_ARTIFACTS);
    out
}

pub(crate) fn value_as_text(value: &Value) -> String {
    if py_truthy(value) {
        py_str(value)
    } else {
        String::new()
    }
}

fn fold(anima_dir: &Path) -> Vec<Initiative> {
    let path = ledger_path(anima_dir);
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out: Vec<Initiative> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(event)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(id) = event.get("id").and_then(Value::as_str) else {
            continue;
        };
        let op = event.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "open" => {
                if !out.iter().any(|r| r.id == id) {
                    out.push(Initiative {
                        id: id.to_string(),
                        state: "open".to_string(),
                        evaluation: None,
                    });
                }
            }
            "state" => {
                if let Some(record) = out.iter_mut().find(|r| r.id == id)
                    && let Some(state) = event.get("state").and_then(Value::as_str)
                {
                    record.state = state.to_string();
                }
            }
            "evaluate" => {
                if event.get("source").and_then(Value::as_str) == Some("no_signal") {
                    continue;
                }
                if let Some(record) = out.iter_mut().find(|r| r.id == id) {
                    let verdict = event.get("verdict").and_then(Value::as_str).unwrap_or("");
                    if VERDICTS.contains(&verdict) {
                        let ts = event.get("ts").and_then(Value::as_str).unwrap_or("");
                        record.evaluation = Some(Evaluation {
                            verdict: verdict.to_string(),
                            note: clip(
                                event.get("note").and_then(Value::as_str).unwrap_or(""),
                                300,
                            ),
                            source: clip(
                                event.get("source").and_then(Value::as_str).unwrap_or(""),
                                40,
                            ),
                            by: clip(event.get("by").and_then(Value::as_str).unwrap_or(""), 80),
                            ts: ts.to_string(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn append(anima_dir: &Path, ts: &str, event: Map<String, Value>) -> Result<()> {
    let path = ledger_path(anima_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let lock_path = path.with_extension("lock");
    let _guard = locked_path(&lock_path, true, true, true, false)?;
    let mut full = Map::new();
    full.insert("ts".to_string(), Value::String(ts.to_string()));
    full.extend(event);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    writeln!(file, "{}", serialize_json_compact(&Value::Object(full)))
        .with_context(|| format!("write {}", path.display()))?;
    file.flush()
        .with_context(|| format!("flush {}", path.display()))?;
    Ok(())
}

pub(crate) fn open(
    anima_dir: &Path,
    ts: &str,
    objective: &str,
    evidence: &str,
    trigger: &str,
    next_step: &str,
) -> std::result::Result<Initiative, InitiativeError> {
    let objective = clip(objective, MAX_TEXT);
    if objective.is_empty() {
        return Err(InitiativeError::Invalid(
            "objective is required to open an initiative".to_string(),
        ));
    }
    let existing = fold(anima_dir);
    // Waiting ones need no attention until something arrives, so they do not take a place.
    let active: Vec<&Initiative> = existing.iter().filter(|r| r.state == "open").collect();
    if active.len() >= MAX_OPEN {
        let ids = active
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(InitiativeError::Invalid(format!(
            "{MAX_OPEN} initiatives are already open ({ids}); close one or mark it waiting first"
        )));
    }
    let id = new_id(anima_dir, &existing, ts)?;
    let mut event = Map::new();
    event.insert("op".into(), Value::String("open".into()));
    event.insert("id".into(), Value::String(id.clone()));
    event.insert("objective".into(), Value::String(objective));
    event.insert("evidence".into(), Value::String(clip(evidence, MAX_TEXT)));
    event.insert("trigger".into(), Value::String(clip(trigger, MAX_TEXT)));
    event.insert("next_step".into(), Value::String(clip(next_step, MAX_TEXT)));
    append(anima_dir, ts, event).map_err(|e| InitiativeError::Persistence(e.to_string()))?;
    Ok(Initiative {
        id,
        state: "open".to_string(),
        evaluation: None,
    })
}

pub(crate) fn evaluate(
    anima_dir: &Path,
    ts: &str,
    initiative_id: &str,
    verdict: &str,
    note: &str,
    source: &str,
    by: &str,
) -> std::result::Result<Initiative, InitiativeError> {
    if !VERDICTS.contains(&verdict) {
        return Err(InitiativeError::Invalid(format!(
            "verdict must be one of {}",
            VERDICTS.join(", ")
        )));
    }
    let existing = fold(anima_dir);
    if !existing.iter().any(|r| r.id == initiative_id) {
        return Err(InitiativeError::Invalid(format!(
            "unknown initiative: {initiative_id}"
        )));
    }
    let mut event = Map::new();
    event.insert("op".into(), Value::String("evaluate".into()));
    event.insert("id".into(), Value::String(initiative_id.to_string()));
    event.insert("verdict".into(), Value::String(verdict.to_string()));
    event.insert("note".into(), Value::String(clip(note, 300)));
    event.insert("source".into(), Value::String(clip(source, 40)));
    event.insert("by".into(), Value::String(clip(by, 80)));
    append(anima_dir, ts, event).map_err(|e| InitiativeError::Persistence(e.to_string()))?;
    fold(anima_dir)
        .into_iter()
        .find(|r| r.id == initiative_id)
        .ok_or_else(|| InitiativeError::Invalid(format!("unknown initiative: {initiative_id}")))
}

fn new_id(_anima_dir: &Path, existing: &[Initiative], ts: &str) -> Result<String, InitiativeError> {
    let date = chrono::DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.format("%m%d").to_string())
        .unwrap_or_else(|_| "0000".to_string());
    for _ in 0..100 {
        let id = format!(
            "ini-{date}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..4]
        );
        if !existing.iter().any(|r| r.id == id) {
            return Ok(id);
        }
    }
    Err(InitiativeError::Invalid(
        "could not allocate initiative id".to_string(),
    ))
}

pub(crate) struct StepRecord<'a> {
    pub anima_dir: &'a Path,
    pub ts: &'a str,
    pub initiative_id: &'a str,
    pub step: &'a str,
    pub artifacts: Option<&'a Value>,
    pub next_step: Option<&'a str>,
    pub trigger: Option<&'a str>,
    pub state: Option<&'a str>,
}

pub(crate) fn record_step(
    record: StepRecord<'_>,
) -> std::result::Result<Initiative, InitiativeError> {
    let StepRecord {
        anima_dir,
        ts,
        initiative_id,
        step,
        artifacts,
        next_step,
        trigger,
        state,
    } = record;
    let existing = fold(anima_dir);
    let record = existing.iter().find(|r| r.id == initiative_id).cloned();
    let Some(record) = record else {
        return Err(InitiativeError::Invalid(format!(
            "unknown initiative: {initiative_id}"
        )));
    };
    if let Some(state) = state
        && !STATES.contains(&state)
    {
        return Err(InitiativeError::Invalid(format!(
            "state must be one of {}",
            STATES.join(", ")
        )));
    }
    let mut event = Map::new();
    event.insert("op".into(), Value::String("step".into()));
    event.insert("id".into(), Value::String(initiative_id.to_string()));
    event.insert("step".into(), Value::String(clip(step, MAX_TEXT)));
    event.insert(
        "artifacts".into(),
        Value::Array(
            clean_artifacts(artifacts)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    if let Some(next_step) = next_step {
        event.insert("next_step".into(), Value::String(clip(next_step, MAX_TEXT)));
    }
    if let Some(trigger) = trigger
        && !trigger.is_empty()
    {
        event.insert("trigger".into(), Value::String(clip(trigger, MAX_TEXT)));
    }
    append(anima_dir, ts, event).map_err(|e| InitiativeError::Persistence(e.to_string()))?;
    if let Some(state) = state
        && state != record.state
    {
        let mut state_event = Map::new();
        state_event.insert("op".into(), Value::String("state".into()));
        state_event.insert("id".into(), Value::String(initiative_id.to_string()));
        state_event.insert("state".into(), Value::String(state.to_string()));
        append(anima_dir, ts, state_event)
            .map_err(|e| InitiativeError::Persistence(e.to_string()))?;
        let mut updated = record.clone();
        updated.state = state.to_string();
        return Ok(updated);
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn text_coercion_clip_and_artifacts() {
        assert_eq!(clip("  abcdef  ", 3), "abc");
        assert_eq!(clip("あいう", 2), "あい");
        assert_eq!(value_as_text(&json!(null)), "");
        assert_eq!(value_as_text(&json!(false)), "");
        assert_eq!(value_as_text(&json!(0)), "");
        assert_eq!(value_as_text(&json!("")), "");
        assert_eq!(value_as_text(&json!([])), "");
        assert_eq!(value_as_text(&json!({})), "");
        assert_eq!(value_as_text(&json!(true)), "True");
        assert_eq!(value_as_text(&json!(12)), "12");
        assert_eq!(value_as_text(&json!(" hi ")), " hi ");

        let artifacts = clean_artifacts(Some(&json!([" a ", "a", 1, false, null])));
        assert_eq!(artifacts, vec!["a".to_string(), "1".to_string()]);
        assert!(clean_artifacts(None).is_empty());
        assert!(clean_artifacts(Some(&json!("x"))).is_empty());
        let many = Value::Array((0..25).map(|i| Value::String(format!("a{i}"))).collect());
        assert_eq!(clean_artifacts(Some(&many)).len(), 20);
    }

    #[test]
    fn open_record_step_and_fold_round_trip() {
        let dir = tempdir().unwrap();
        let anima = dir.path();
        let invalid = open(anima, "2026-01-02T03:04:05+00:00", "  ", "", "", "").unwrap_err();
        assert!(matches!(invalid, InitiativeError::Invalid(_)));
        assert_eq!(
            invalid.message(),
            "objective is required to open an initiative"
        );
        assert_eq!(invalid.to_string(), invalid.message());

        let ts = "2026-01-02T03:04:05+00:00";
        let opened = open(anima, ts, " objective ", "evidence", "heartbeat", "next").unwrap();
        assert!(opened.id.starts_with("ini-0102-"));
        assert_eq!(opened.state, "open");

        let unknown = record_step(StepRecord {
            anima_dir: anima,
            ts,
            initiative_id: "missing",
            step: "step",
            artifacts: None,
            next_step: None,
            trigger: None,
            state: None,
        })
        .unwrap_err();
        assert!(unknown.message().contains("unknown initiative: missing"));

        let bad_state = record_step(StepRecord {
            anima_dir: anima,
            ts,
            initiative_id: &opened.id,
            step: "step",
            artifacts: None,
            next_step: None,
            trigger: None,
            state: Some("bogus"),
        })
        .unwrap_err();
        assert!(bad_state.message().contains("state must be one of"));

        let stepped = record_step(StepRecord {
            anima_dir: anima,
            ts,
            initiative_id: &opened.id,
            step: " step ",
            artifacts: Some(&json!(["artifact"])),
            next_step: Some("next step"),
            trigger: Some("heartbeat:1"),
            state: Some("waiting"),
        })
        .unwrap();
        assert_eq!(stepped.state, "waiting");

        let stepped_again = record_step(StepRecord {
            anima_dir: anima,
            ts,
            initiative_id: &opened.id,
            step: "second",
            artifacts: Some(&json!([])),
            next_step: None,
            trigger: Some(""),
            state: Some("waiting"),
        })
        .unwrap();
        assert_eq!(stepped_again.state, "waiting");

        let text = fs::read_to_string(ledger_path(anima)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("\"op\": \"open\""));
        assert!(lines[1].contains("\"step\": \"step\""));
        assert!(lines[1].contains("\"artifacts\": [\"artifact\"]"));
        assert!(lines[2].contains("\"op\": \"state\""));
        assert!(!lines[3].contains("\"next_step\""));
        assert!(!lines[3].contains("\"trigger\""));
    }

    #[test]
    fn ledger_persistence_failures_are_distinct() {
        let dir = tempdir().unwrap();
        let anima = dir.path();
        fs::write(anima.join("state"), "not a directory").unwrap();
        let error = open(anima, "2026-01-02T03:04:05+00:00", "objective", "", "", "").unwrap_err();
        assert!(matches!(error, InitiativeError::Persistence(_)));
        assert!(!error.message().is_empty());
    }

    #[test]
    fn waiting_initiatives_do_not_take_a_place() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let ts = "2026-01-02T03:04:05+00:00";
        let open_one = |n: usize| open(temp.path(), ts, &format!("goal {n}"), "", "t", "");
        let first = open_one(0).expect("open");
        for n in 1..MAX_OPEN {
            open_one(n).expect("open");
        }
        assert!(open_one(MAX_OPEN).is_err());
        let mut event = Map::new();
        event.insert("op".into(), serde_json::json!("state"));
        event.insert("id".into(), serde_json::json!(first.id));
        event.insert("state".into(), serde_json::json!("waiting"));
        append(temp.path(), ts, event)?;
        assert!(open_one(MAX_OPEN).is_ok());
        Ok(())
    }
}
