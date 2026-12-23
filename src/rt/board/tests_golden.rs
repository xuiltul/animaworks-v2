//! Board parity and unit tests.
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::{AttemptIdentity, Board};
use crate::rt::board::util::{parse_json, row_to_value};
use crate::rt::board::view::BoardRow;
use anyhow::{Context, Result, anyhow, bail};
use chrono::DateTime;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const TABLES: [&str; 9] = [
    "tasks",
    "task_attempts",
    "task_aliases",
    "task_imports",
    "task_wakeups",
    "task_waits",
    "task_claim_control",
    "task_leases",
    "task_delegation_keys",
];

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn canonical_string(value: &Value) -> String {
    serde_json::to_string(&canonical(value)).expect("serialize canonical JSON")
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing string field {key}"))
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn string_vec(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn string_set(value: Option<&Value>) -> HashSet<String> {
    string_vec(value).into_iter().collect()
}

fn map_field<'a>(value: &'a Value, key: &str) -> Result<&'a Map<String, Value>> {
    value
        .get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("missing object field {key}"))
}

fn entry_value(entry: &TaskEntry) -> Result<Value> {
    Ok(serde_json::to_value(entry)?)
}

fn with_identity<T>(board: &Board, action: &Value, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let identity = match action.get("attempt_identity") {
        Some(Value::Null) | None => None,
        Some(value) => Some(AttemptIdentity::from_json_value(value)?),
    };
    board.set_attempt_identity(identity);
    let result = f();
    board.set_attempt_identity(None);
    result
}

fn normalize_data_path(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(root, "<DATA>")),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| normalize_data_path(item, root))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), normalize_data_path(item, root));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn dump_tables(board: &Board) -> Result<Value> {
    let conn = rusqlite::Connection::open(&board.db_path)?;
    let mut tables = Map::new();
    for table in TABLES {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table}"))?;
        let mut rows: Vec<Value> = stmt
            .query_map([], row_to_value)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in &mut rows {
            let columns: &[(&str, &str)] = match table {
                "tasks" => &[("entry_json", "entry_json"), ("input_json", "input_json")],
                "task_attempts" => &[("identity_json", "identity_json")],
                "task_imports" => &[("report_json", "report_json")],
                _ => &[],
            };
            let Some(obj) = row.as_object_mut() else {
                continue;
            };
            for (_, column) in columns {
                if let Some(Value::String(text)) = obj.get_mut(*column)
                    && !text.is_empty()
                {
                    *obj.get_mut(*column).expect("column exists") = parse_json(text)?;
                }
            }
        }
        rows.sort_by_key(canonical_string);
        tables.insert(table.to_string(), Value::Array(rows));
    }
    let root = board
        .db_path
        .parent()
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(normalize_data_path(&Value::Object(tables), &root))
}

fn dump_activity(data_dir: &Path) -> Result<Value> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let animas_dir = data_dir.join("animas");
    if animas_dir.is_dir() {
        for anima_entry in fs::read_dir(&animas_dir)? {
            let anima_entry = anima_entry?;
            if !anima_entry.file_type()?.is_dir() {
                continue;
            }
            let log_dir = anima_entry.path().join("activity_log");
            if !log_dir.is_dir() {
                continue;
            }
            for log_entry in fs::read_dir(&log_dir)? {
                let log_entry = log_entry?;
                let path = log_entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                let rel = path
                    .strip_prefix(data_dir)?
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push((rel, fs::read_to_string(&path)?));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Map::new();
    for (rel, text) in entries {
        out.insert(rel, Value::String(text));
    }
    Ok(Value::Object(out))
}

fn dump_files(data_dir: &Path) -> Result<Value> {
    let mut out = Map::new();
    let alpha_state = data_dir.join("animas").join("alpha").join("state");
    let queue = alpha_state.join("task_queue.jsonl");
    if queue.is_file() {
        out.insert(
            "animas/alpha/state/task_queue.jsonl".to_string(),
            Value::String(fs::read_to_string(&queue)?),
        );
    }
    let pending = alpha_state.join("pending");
    if pending.is_dir() {
        let mut paths: Vec<PathBuf> = fs::read_dir(&pending)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.retain(|p| p.extension().and_then(|s| s.to_str()) == Some("json"));
        paths.sort();
        for path in paths {
            let rel = path
                .strip_prefix(data_dir)?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, Value::String(fs::read_to_string(&path)?));
        }
    }
    let inputs = alpha_state.join("task_inputs_export.json");
    if inputs.is_file() {
        out.insert(
            "animas/alpha/state/task_inputs_export.json".to_string(),
            Value::String(fs::read_to_string(&inputs)?),
        );
    }
    Ok(Value::Object(out))
}

fn replace_string_values(value: &Value, old: &str, new: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(old, new)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| replace_string_values(item, old, new))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), replace_string_values(item, old, new));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn run_action(board: &Board, data_dir: &Path, action: &Value) -> Result<Value> {
    let method = string_field(action, "method")?;
    match method {
        "submit" => {
            let anima = string_field(action, "anima")?;
            let entry = match action.get("entry") {
                Some(Value::Object(map)) => TaskEntry::from_event(map)?,
                _ => bail!("submit missing entry"),
            };
            let payload = action
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let resume = action
                .get("resume")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = with_identity(board, action, || {
                board.submit(anima, entry, &payload, resume)
            })?;
            Ok(Value::Bool(result))
        }
        "apply" => {
            let anima = string_field(action, "anima")?;
            let event = map_field(action, "event")?;
            let result = with_identity(board, action, || board.apply(anima, event))?;
            match result {
                Some(entry) => entry_value(&entry),
                None => Ok(Value::Null),
            }
        }
        "resume" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let entry = with_identity(board, action, || board.resume(anima, task_id))?;
            entry_value(&entry)
        }
        "get" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let include_archived = action
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match board.get(anima, task_id, include_archived)? {
                Some(entry) => entry_value(&entry),
                None => Ok(Value::Null),
            }
        }
        "read" => {
            let anima = string_field(action, "anima")?;
            let archived = action
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let entries = board.read(anima, archived)?;
            let mut out = Map::new();
            for (task_id, entry) in entries {
                out.insert(task_id, entry_value(&entry)?);
            }
            Ok(Value::Object(out))
        }
        "claim" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let identity = action.get("identity").cloned().unwrap_or_else(|| json!({}));
            let max_active = action
                .get("max_active")
                .and_then(Value::as_u64)
                .unwrap_or(1) as usize;
            let result = with_identity(board, action, || {
                board.claim(anima, task_id, &identity, max_active)
            })?;
            Ok(result.unwrap_or(Value::Null))
        }
        "finish" => {
            let token = string_field(action, "token")?;
            let status = string_field(action, "status")?;
            let stop_kind = action
                .get("stop_kind")
                .and_then(Value::as_str)
                .unwrap_or("normal");
            let summary = optional_string(action, "summary");
            let result_ref = optional_string(action, "result_ref").unwrap_or("");
            let wakeup = action
                .get("wakeup")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(Value::Bool(board.finish(
                token, status, stop_kind, summary, result_ref, wakeup,
            )?))
        }
        "pending" => {
            let anima = string_field(action, "anima")?;
            Ok(Value::Array(board.pending(anima)?))
        }
        "get_input" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            Ok(board.get_input(anima, task_id)?.unwrap_or(Value::Null))
        }
        "set_identity" => {
            let token = string_field(action, "token")?;
            let identity = map_field(action, "identity")?;
            Ok(Value::Bool(board.set_identity(token, identity)?))
        }
        "update_attempt_meta" => {
            let token = string_field(action, "token")?;
            let patch = map_field(action, "patch")?;
            Ok(Value::Bool(board.update_attempt_meta(token, patch)?))
        }
        "active_attempts" => {
            let anima = string_field(action, "anima")?;
            Ok(Value::Array(board.active_attempts(anima)?))
        }
        "wakeups" => {
            let anima = string_field(action, "anima")?;
            Ok(Value::Array(board.wakeups(anima)?))
        }
        "acknowledge_wakeup" => {
            let anima = string_field(action, "anima")?;
            let token = string_field(action, "token")?;
            board.acknowledge_wakeup(anima, token)?;
            Ok(Value::Null)
        }
        "pause_claims" => {
            let anima = string_field(action, "anima")?;
            let paused = action
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            board.pause_claims(anima, paused)?;
            Ok(Value::Null)
        }
        "set_waiting_for" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let waiting = action.get("waiting_for").cloned().unwrap_or(Value::Null);
            board.set_waiting_for(anima, task_id, &waiting)?;
            Ok(Value::Null)
        }
        "clear_waiting_for" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            Ok(Value::Bool(board.clear_waiting_for(anima, task_id)?))
        }
        "waiting_rows" => {
            let anima = string_field(action, "anima")?;
            Ok(Value::Array(board.waiting_rows(anima)?))
        }
        "satisfy_due_time_waits" => {
            let anima = string_field(action, "anima")?;
            let jobs_path = data_dir.join("jobs");
            let jobs = if action.get("jobs").and_then(Value::as_bool).unwrap_or(false) {
                Some(jobs_path.as_path())
            } else {
                None
            };
            Ok(json!(board.satisfy_due_time_waits(anima, None, jobs)?))
        }
        "wait_candidates" => {
            let kind = string_field(action, "kind")?;
            let refs = string_set(action.get("refs"));
            let anima = optional_string(action, "anima");
            Ok(Value::Array(board.wait_candidates(kind, &refs, anima)?))
        }
        "matching_waits" => {
            let kind = string_field(action, "kind")?;
            let refs = string_set(action.get("refs"));
            let anima = optional_string(action, "anima");
            Ok(serde_json::to_value(
                board.matching_waits(kind, &refs, anima)?,
            )?)
        }
        "alias" => {
            let viewer = string_field(action, "viewer")?;
            let alias = string_field(action, "alias")?;
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            board.alias(viewer, alias, anima, task_id)?;
            Ok(Value::Null)
        }
        "alias_target" => {
            let viewer = string_field(action, "viewer")?;
            let alias = string_field(action, "alias")?;
            Ok(match board.alias_target(viewer, alias)? {
                Some((owner, task_id)) => json!([owner, task_id]),
                None => Value::Null,
            })
        }
        "active_delegation_key" => {
            let delegator = string_field(action, "delegator")?;
            let recipient = string_field(action, "recipient")?;
            let subject = string_field(action, "subject")?;
            let version = string_field(action, "version")?;
            Ok(
                match board.active_delegation_key(delegator, recipient, subject, version)? {
                    Some((task_id, status)) => json!([task_id, status]),
                    None => Value::Null,
                },
            )
        }
        "remember_delegation_key" => {
            let delegator = string_field(action, "delegator")?;
            let recipient = string_field(action, "recipient")?;
            let subject = string_field(action, "subject")?;
            let version = string_field(action, "version")?;
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            board
                .remember_delegation_key(delegator, recipient, subject, version, anima, task_id)?;
            Ok(Value::Null)
        }
        "acquire_lease" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let holder = string_field(action, "holder")?;
            let ttl = action
                .get("ttl_seconds")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Ok(board
                .acquire_lease(anima, task_id, holder, ttl)?
                .unwrap_or(Value::Null))
        }
        "release_lease" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            let holder = string_field(action, "holder")?;
            Ok(Value::Bool(board.release_lease(anima, task_id, holder)?))
        }
        "get_lease" => {
            let anima = string_field(action, "anima")?;
            let task_id = string_field(action, "task_id")?;
            Ok(board.get_lease(anima, task_id)?.unwrap_or(Value::Null))
        }
        "compact" => {
            let anima = string_field(action, "anima")?;
            Ok(json!(board.compact(anima)?))
        }
        "reference_records" => {
            let anima = string_field(action, "anima")?;
            let records = board.reference_records(anima)?;
            let mut out = Map::new();
            for (key, value) in records {
                out.insert(key, value);
            }
            Ok(Value::Object(out))
        }
        "maintenance_status" => {
            let anima = string_field(action, "anima")?;
            Ok(board.maintenance_status(anima)?)
        }
        "list_board" => {
            let owner = optional_string(action, "owner");
            let viewer = optional_string(action, "viewer");
            let all_viewers = action
                .get("all_viewers")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let history_limit = action
                .get("history_limit")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let q = optional_string(action, "q");
            let rows: Vec<BoardRow> =
                board.list_board(owner, viewer, all_viewers, history_limit, q)?;
            Ok(serde_json::to_value(rows)?)
        }
        "summarize_board" => {
            let owners = string_vec(action.get("anima_names"));
            let summary = board.summarize_board(&owners)?;
            Ok(Value::Object(summary))
        }
        "transfer" => {
            let source = string_field(action, "source")?;
            let target = string_field(action, "target")?;
            let mapping_obj = action
                .get("mapping")
                .and_then(Value::as_object)
                .ok_or_else(|| anyhow!("transfer missing mapping"))?;
            let mut mapping = std::collections::HashMap::new();
            for (key, value) in mapping_obj {
                let mapped = value
                    .as_str()
                    .ok_or_else(|| anyhow!("transfer mapping value must be string"))?;
                mapping.insert(key.clone(), mapped.to_string());
            }
            let spec = action
                .get("transform")
                .and_then(Value::as_object)
                .ok_or_else(|| anyhow!("transfer missing transform"))?;
            let old_text = spec
                .get("from")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("transform from"))?;
            let new_text = spec
                .get("to")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("transform to"))?;
            let result =
                board.transfer_anima_tasks(source, target, &mapping, |_owner, value| {
                    Ok(replace_string_values(value, old_text, new_text))
                })?;
            Ok(result)
        }
        "legacy_seed" => {
            let files = map_field(action, "files")?;
            for (rel, content) in files {
                let text = content
                    .as_str()
                    .ok_or_else(|| anyhow!("legacy seed content must be string"))?;
                let path = data_dir.join(rel);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, text)?;
            }
            Ok(Value::Null)
        }
        "import_legacy" => {
            let anima = string_field(action, "anima")?;
            let anima_dir = data_dir.join("animas").join(anima);
            Ok(board.import_legacy(&anima_dir)?)
        }
        "export" => {
            let anima = string_field(action, "anima")?;
            let anima_dir = data_dir.join("animas").join(anima);
            let descriptors = action
                .get("descriptors")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!(board.export(&anima_dir, None, descriptors)?))
        }
        "job_exit" => {
            let key = string_field(action, "key")?;
            let exit_dir = data_dir.join("jobs").join(key);
            fs::create_dir_all(&exit_dir)?;
            fs::write(exit_dir.join("exit"), "0\n")?;
            Ok(Value::Null)
        }
        other => bail!("unknown golden action method: {other}"),
    }
}

#[test]
fn golden_steps_match_v1() -> Result<()> {
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/board/golden");
    let mut paths: Vec<PathBuf> = fs::read_dir(&fixtures_dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("step_"))
    });
    paths.sort_by_key(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("step_"))
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    if paths.is_empty() {
        bail!("no golden fixtures in {}", fixtures_dir.display());
    }

    let tmp = tempfile::tempdir()?;
    let data_dir = tmp.path().to_path_buf();
    fs::create_dir_all(data_dir.join("shared"))?;
    fs::create_dir_all(data_dir.join("animas").join("alpha"))?;
    fs::create_dir_all(data_dir.join("animas").join("beta"))?;
    fs::create_dir_all(data_dir.join("animas").join("gamma"))?;
    fs::create_dir_all(data_dir.join("jobs"))?;

    let clock = Arc::new(Mutex::new(DateTime::parse_from_rfc3339(
        "2026-12-19T09:00:00+00:00",
    )?));
    let clock_fn = {
        let clock = clock.clone();
        Arc::new(move || *clock.lock().expect("clock lock"))
    };
    let token_counter = Arc::new(AtomicU64::new(0));
    let token_fn = {
        let token_counter = token_counter.clone();
        Arc::new(move || format!("{:032x}", token_counter.fetch_add(1, Ordering::SeqCst)))
    };
    let board = Board::open_with(
        data_dir.join("shared").join("taskboard.sqlite3"),
        false,
        clock_fn,
        token_fn,
    )?;

    for path in paths {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("?");
        let raw = fs::read_to_string(&path)?;
        let fixture: Value = serde_json::from_str(&raw)?;
        let clock_text = string_field(&fixture, "clock")?;
        *clock.lock().expect("clock lock") = DateTime::parse_from_rfc3339(clock_text)?;
        let action = fixture.get("action").context("missing action")?;
        let expect_error = action
            .get("expect_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result = run_action(&board, &data_dir, action);
        let actual_result = match result {
            Ok(value) => value,
            Err(err) => {
                if expect_error {
                    json!({ "error": err.to_string() })
                } else {
                    return Err(err.context(format!(
                        "{name} method={}",
                        action.get("method").and_then(Value::as_str).unwrap_or("?")
                    )));
                }
            }
        };
        assert_eq!(
            canonical_string(&actual_result),
            canonical_string(&fixture["result"]),
            "{name} result mismatch (method={})",
            action.get("method").and_then(Value::as_str).unwrap_or("?")
        );
        let actual_tables = dump_tables(&board)?;
        assert_eq!(
            canonical_string(&actual_tables),
            canonical_string(&fixture["tables"]),
            "{name} tables mismatch (method={})",
            action.get("method").and_then(Value::as_str).unwrap_or("?")
        );
        let actual_activity = dump_activity(&data_dir)?;
        assert_eq!(
            canonical_string(&actual_activity),
            canonical_string(&fixture["activity"]),
            "{name} activity mismatch"
        );
        let actual_files = dump_files(&data_dir)?;
        assert_eq!(
            canonical_string(&actual_files),
            canonical_string(&fixture["files"]),
            "{name} files mismatch"
        );
    }
    assert_eq!(
        token_counter.load(Ordering::SeqCst),
        12,
        "expected token sequence to match golden summary"
    );
    Ok(())
}
