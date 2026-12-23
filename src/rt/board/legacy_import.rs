//! One-time legacy task import (`tasks.py:1470-1666`).
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::{json_compact, parse_json, py_str, py_truthy};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

fn py_truthy_opt(value: Option<&Value>) -> bool {
    value.is_some_and(py_truthy)
}

impl Board {
    /// v1 `import_legacy` (`tasks.py:1470-1666`).
    pub fn import_legacy(&self, anima_dir: &Path) -> Result<Value> {
        let anima = anima_dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("invalid anima directory"))?;
        let prior: Option<String> = if self.has_database() {
            self.with_read(|db| {
                db.query_row(
                    "SELECT report_json FROM task_imports WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()
                .map_err(Into::into)
            })?
        } else {
            None
        };
        if let Some(raw) = prior {
            return parse_json(&raw);
        }
        let mut entries: HashMap<String, Value> = HashMap::new();
        let mut archived_ids: HashSet<String> = HashSet::new();
        let mut errors = 0i64;
        let mut non_task_rows = 0i64;
        for filename in ["task_queue_archive.jsonl", "task_queue.jsonl"] {
            let path = anima_dir.join("state").join(filename);
            if !path.exists() {
                continue;
            }
            let text = fs::read_to_string(&path)?;
            for line in text.lines() {
                if line.trim().is_empty() {
                    continue;
                }
                let parsed: Result<Value> = parse_json(line);
                let Ok(value) = parsed else {
                    errors += 1;
                    continue;
                };
                let Some(mut raw) = value.as_object().cloned() else {
                    errors += 1;
                    continue;
                };
                if !raw.contains_key("task_id")
                    && raw.get("type").and_then(Value::as_str) == Some("heartbeat")
                    && raw.get("status").and_then(Value::as_str) == Some("done")
                    && py_truthy_opt(raw.get("id"))
                    && py_truthy_opt(raw.get("created_at"))
                {
                    non_task_rows += 1;
                    continue;
                }
                let Some(task_value) = raw.get("task_id") else {
                    errors += 1;
                    continue;
                };
                let task_id = py_str(task_value);
                let event = raw.remove("_event");
                if event.as_ref().and_then(Value::as_str) == Some("update") {
                    if let Some(existing) = entries.get_mut(&task_id)
                        && let (Some(existing_obj), Some(raw_obj)) =
                            (existing.as_object_mut(), Some(&raw))
                    {
                        for (key, value) in raw_obj {
                            existing_obj.insert(key.clone(), value.clone());
                        }
                    }
                } else {
                    entries.insert(task_id.clone(), Value::Object(raw));
                }
                if filename == "task_queue_archive.jsonl" {
                    archived_ids.insert(task_id);
                } else {
                    archived_ids.remove(&task_id);
                }
            }
        }
        let mut descriptors: HashMap<String, Map<String, Value>> = HashMap::new();
        let mut ignored_artifacts = 0i64;
        let mut terminal_descriptors = 0i64;
        let terminal_ids: HashSet<String> = entries
            .iter()
            .filter_map(|(task_id, raw)| {
                let status = raw.get("status").and_then(Value::as_str);
                if matches!(status, Some("done" | "completed" | "cancelled"))
                    || (archived_ids.contains(task_id) && status == Some("failed"))
                {
                    Some(task_id.clone())
                } else {
                    None
                }
            })
            .collect();
        let pending = anima_dir.join("state").join("pending");
        if pending.exists() {
            let mut files: Vec<PathBuf> = Vec::new();
            collect_json_files(&pending, &mut files)?;
            files.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
            let allowed_parents = [
                pending.clone(),
                pending.join("processing"),
                pending.join("failed"),
                pending.join("suppressed"),
            ];
            for path in files {
                let parent = path.parent().unwrap_or_else(|| Path::new(""));
                if !allowed_parents.iter().any(|candidate| candidate == parent) {
                    ignored_artifacts += 1;
                    continue;
                }
                let is_processing =
                    parent.file_name().and_then(|s| s.to_str()) == Some("processing");
                if is_processing {
                    let file_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("descriptor")
                        .to_string();
                    let lease = read_processing_lease(&path)?;
                    let Some(lease_value) = lease else {
                        bail!(
                            "Resolve missing or malformed legacy lease before migration: {file_name}"
                        );
                    };
                    let Some(lease_obj) = lease_value.as_object() else {
                        bail!(
                            "Resolve missing or malformed legacy lease before migration: {file_name}"
                        );
                    };
                    if is_processing_lease_live(lease_obj, anima) {
                        bail!("Drain active legacy task before migration: {file_name}");
                    }
                }
                let parsed = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| parse_json(&text).ok());
                let Some(value) = parsed else {
                    errors += 1;
                    continue;
                };
                let Some(payload_obj) = value.as_object() else {
                    continue;
                };
                let task_type = payload_obj.get("task_type").and_then(Value::as_str);
                let task_value = payload_obj.get("task_id");
                if !matches!(task_type, Some("llm" | "command")) || !py_truthy_opt(task_value) {
                    continue;
                }
                let mut payload = payload_obj.clone();
                payload.insert("_legacy_ready".into(), Value::Bool(parent == pending));
                let task_id = py_str(task_value.unwrap_or(&Value::Null));
                if terminal_ids.contains(&task_id) {
                    terminal_descriptors += 1;
                    continue;
                }
                if let Some(previous) = descriptors.get(&task_id) {
                    let previous_without: Map<String, Value> = previous
                        .iter()
                        .filter(|(key, _)| key.as_str() != "_legacy_ready")
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let current_without: Map<String, Value> = payload
                        .iter()
                        .filter(|(key, _)| key.as_str() != "_legacy_ready")
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    if previous_without != current_without {
                        bail!(
                            "Resolve conflicting legacy task descriptors before migration: {task_id}"
                        );
                    }
                    let previous_ready = py_truthy_opt(previous.get("_legacy_ready"));
                    let current_ready = py_truthy_opt(payload.get("_legacy_ready"));
                    payload.insert(
                        "_legacy_ready".into(),
                        Value::Bool(current_ready && previous_ready),
                    );
                }
                descriptors.insert(task_id, payload);
            }
        }
        let mut keys: Vec<String> = entries
            .keys()
            .chain(descriptors.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        keys.sort();
        self.with_write(|db, logs| {
            let prior: Option<String> = db
                .query_row(
                    "SELECT report_json FROM task_imports WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(raw) = prior {
                return parse_json(&raw);
            }
            let mut imported = 0i64;
            let mut review_count = 0i64;
            let mut instruction_reconciliations = 0i64;
            for task_id in keys {
                let payload = descriptors.get(&task_id).cloned();
                let raw_opt = entries.get(&task_id).cloned();
                let mut raw: Map<String, Value> = match (raw_opt, &payload) {
                    (Some(Value::Object(obj)), _) => obj,
                    (None, None) => continue,
                    (None, Some(p)) => {
                        let mut obj = Map::new();
                        obj.insert("task_id".into(), Value::String(task_id.clone()));
                        obj.insert("ts".into(), Value::String(self.now_iso()));
                        obj.insert("updated_at".into(), Value::String(self.now_iso()));
                        obj.insert("source".into(), Value::String("anima".into()));
                        obj.insert("assignee".into(), Value::String(anima.into()));
                        obj.insert(
                            "original_instruction".into(),
                            p.get("description")
                                .cloned()
                                .unwrap_or_else(|| Value::String(String::new())),
                        );
                        obj.insert(
                            "summary".into(),
                            p.get("title")
                                .cloned()
                                .unwrap_or_else(|| Value::String(String::new())),
                        );
                        obj.insert("status".into(), Value::String("pending".into()));
                        let mut meta = Map::new();
                        meta.insert(
                            "executor".into(),
                            Value::String(
                                if p.get("task_type").and_then(Value::as_str) == Some("command") {
                                    "command".into()
                                } else {
                                    "taskexec".into()
                                },
                            ),
                        );
                        obj.insert("meta".into(), Value::Object(meta));
                        obj
                    }
                    (Some(other), _) => match other {
                        Value::Object(obj) => obj,
                        _ => {
                            errors += 1;
                            continue;
                        }
                    },
                };
                let mut failed_entry = false;
                if raw.get("status").and_then(Value::as_str) == Some("completed") {
                    raw.insert("status".into(), Value::String("done".into()));
                    if let Err(err) = merge_meta(
                        &mut raw,
                        &[("legacy_status", Value::String("completed".into()))],
                    ) {
                        let _ = err;
                        errors += 1;
                        failed_entry = true;
                    }
                }
                if !failed_entry
                    && payload.is_some()
                    && py_truthy_opt(payload.as_ref().and_then(|p| p.get("description")))
                {
                    let description = payload
                        .as_ref()
                        .and_then(|p| p.get("description"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let current_instruction = raw.get("original_instruction").cloned();
                    if current_instruction.as_ref() != Some(&description) {
                        let previous = raw
                            .get("original_instruction")
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new()));
                        raw.insert("original_instruction".into(), description);
                        if let Err(err) =
                            merge_meta(&mut raw, &[("legacy_original_instruction", previous)])
                        {
                            let _ = err;
                            errors += 1;
                            failed_entry = true;
                        }
                        if !failed_entry {
                            instruction_reconciliations += 1;
                        }
                    }
                }
                let archived_terminal =
                    archived_ids.contains(&task_id) && terminal_ids.contains(&task_id);
                if !failed_entry {
                    let raw_status = raw
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if ["blocked", "failed", "in_progress"].contains(&raw_status.as_str())
                        && !archived_terminal
                    {
                        raw.insert("status".into(), Value::String("pending".into()));
                        if let Err(err) = merge_meta(
                            &mut raw,
                            &[
                                ("migration_review", Value::Bool(true)),
                                (
                                    "migration_review_reason",
                                    Value::String(format!("legacy_status:{raw_status}")),
                                ),
                            ],
                        ) {
                            let _ = err;
                            errors += 1;
                            failed_entry = true;
                        }
                    } else if payload.is_some()
                        && !py_truthy_opt(payload.as_ref().and_then(|p| p.get("_legacy_ready")))
                        && raw.get("status").and_then(Value::as_str) == Some("pending")
                        && let Err(err) = merge_meta(
                            &mut raw,
                            &[
                                ("migration_review", Value::Bool(true)),
                                (
                                    "migration_review_reason",
                                    Value::String("legacy_nonready_descriptor".into()),
                                ),
                            ],
                        )
                    {
                        let _ = err;
                        errors += 1;
                        failed_entry = true;
                    }
                }
                if failed_entry {
                    continue;
                }
                let entry = match serde_json::from_value::<TaskEntry>(Value::Object(raw)) {
                    Ok(entry) => entry,
                    Err(_) => {
                        errors += 1;
                        continue;
                    }
                };
                let entry_map = match serde_json::to_value(&entry)? {
                    Value::Object(map) => map,
                    other => {
                        return Err(anyhow!(
                            "task entry did not serialize to an object: {other}"
                        ));
                    }
                };
                self.apply_conn(db, logs, anima, &entry_map)?;
                if archived_terminal {
                    db.execute(
                        "UPDATE tasks SET archived=1,ready=0 WHERE anima=? AND task_id=?",
                        params![anima, task_id],
                    )?;
                }
                if let Some(mut p) = payload
                    && entry.status != "done"
                    && entry.status != "cancelled"
                    && entry.status != "delegated"
                {
                    let legacy_ready = p
                        .remove("_legacy_ready")
                        .is_some_and(|value| py_truthy(&value));
                    let review = entry.meta.get("migration_review").is_some_and(py_truthy);
                    let ready = legacy_ready && !review;
                    let input_json = json_compact(&Value::Object(p))?;
                    db.execute(
                        "UPDATE tasks SET input_json=?,ready=? WHERE anima=? AND task_id=?",
                        params![input_json, i64::from(ready), anima, task_id],
                    )?;
                }
                if entry.meta.get("migration_review").is_some_and(py_truthy) {
                    review_count += 1;
                    db.execute(
                        "INSERT OR IGNORE INTO task_wakeups VALUES(?,?,?,?,?,NULL)",
                        params![
                            anima,
                            task_id,
                            format!("migration-{task_id}"),
                            "migration_review",
                            self.now_iso()
                        ],
                    )?;
                }
                imported += 1;
            }
            let mut report = Map::new();
            report.insert("tasks".into(), Value::Number(imported.into()));
            report.insert("invalid_rows".into(), Value::Number(errors.into()));
            report.insert(
                "descriptors".into(),
                Value::Number((descriptors.len() as i64).into()),
            );
            report.insert("review_required".into(), Value::Number(review_count.into()));
            report.insert(
                "instruction_reconciliations".into(),
                Value::Number(instruction_reconciliations.into()),
            );
            report.insert("non_task_rows".into(), Value::Number(non_task_rows.into()));
            report.insert(
                "ignored_artifacts".into(),
                Value::Number(ignored_artifacts.into()),
            );
            report.insert(
                "terminal_descriptors".into(),
                Value::Number(terminal_descriptors.into()),
            );
            let report_value = Value::Object(report);
            let report_json = json_compact(&report_value)?;
            db.execute(
                "INSERT INTO task_imports VALUES(?,?,?,?)",
                params![
                    anima,
                    self.now_iso(),
                    anima_dir.to_string_lossy(),
                    report_json
                ],
            )?;
            Ok(report_value)
        })
    }
}

fn merge_meta(raw: &mut Map<String, Value>, entries: &[(&str, Value)]) -> Result<()> {
    let meta = raw
        .entry("meta".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let meta_obj = meta
        .as_object_mut()
        .ok_or_else(|| anyhow!("meta must be an object"))?;
    for (key, value) in entries {
        meta_obj.insert((*key).to_string(), value.clone());
    }
    Ok(())
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_json_files(&path, out)?;
        } else if path.extension().and_then(|s| s.to_str()) == Some("json") {
            out.push(path);
        }
    }
    Ok(())
}

fn read_processing_lease(descriptor_path: &Path) -> Result<Option<Value>> {
    let file_name = descriptor_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid descriptor path"))?;
    let lease_path = descriptor_path.with_file_name(format!("{file_name}.lease"));
    let text = match fs::read_to_string(&lease_path) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    match parse_json(&text) {
        Ok(value) if value.is_object() => Ok(Some(value)),
        _ => Ok(None),
    }
}

fn positive_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            let value = number.as_i64()?;
            (value > 0).then_some(value)
        }
        _ => None,
    }
}

fn finite_number(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Number(number)) => number.as_f64().is_some_and(f64::is_finite),
        _ => false,
    }
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn pid_exists(pid: i64) -> Option<bool> {
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return Some(false);
    }
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        Some(libc::EPERM) => Some(true),
        _ => None,
    }
}

fn read_proc_cmdline(pid: i64) -> Option<String> {
    let proc_path = PathBuf::from("/proc").join(pid.to_string()).join("cmdline");
    if proc_path.exists() {
        let raw = fs::read(&proc_path).ok()?;
        let replaced: Vec<u8> = raw
            .into_iter()
            .map(|byte| if byte == 0 { b' ' } else { byte })
            .collect();
        return Some(String::from_utf8_lossy(&replaced).into_owned());
    }
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn cmdline_matches_v1(cmdline: &str, anima: &str) -> bool {
    (cmdline.contains("core.runtime.runner") || cmdline.contains("core.supervisor.runner"))
        && cmdline.contains(anima)
}

fn cmdline_matches_v2(cmdline: &str, anima: &str, job_id: &str) -> bool {
    let markers = [
        "core.runtime.runner",
        "core.supervisor.runner",
        "core.runtime.task_runner",
        "core.supervisor.task_runner",
    ];
    markers.iter().any(|marker| cmdline.contains(marker))
        && cmdline.contains(anima)
        && cmdline.contains(job_id)
}

/// v1 `is_processing_lease_live(..., expected_anima=anima)` with lease
/// classification/validation `core/platform/processing_lease.py`.
fn is_processing_lease_live(lease: &Map<String, Value>, expected_anima: &str) -> bool {
    let Some(pid) = positive_int(lease.get("pid")) else {
        return false;
    };
    let Some(anima) = nonempty_string(lease.get("anima")) else {
        return false;
    };
    if anima != expected_anima {
        return false;
    }
    if !finite_number(lease.get("leased_at")) {
        return false;
    }
    if nonempty_string(lease.get("task_id")).is_none() {
        return false;
    }
    let schema_version = lease.get("schema_version");
    let is_v2 = match schema_version {
        None | Some(Value::Null) => false,
        Some(Value::Number(number)) if number.as_f64() == Some(2.0) => true,
        Some(Value::Number(number)) if number.as_f64() == Some(1.0) => false,
        _ => return false,
    };
    let (checked_pid, job_id) = if is_v2 {
        let Some(task_pid) = positive_int(lease.get("task_pid")) else {
            return false;
        };
        if positive_int(lease.get("pgid")).is_none()
            || nonempty_string(lease.get("root_epoch")).is_none()
            || nonempty_string(lease.get("job_id")).is_none()
            || match lease.get("attempt") {
                Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                    positive_int(lease.get("attempt")).is_none()
                }
                _ => true,
            }
            || !finite_number(lease.get("process_start_time"))
        {
            return false;
        }
        (
            task_pid,
            nonempty_string(lease.get("job_id"))
                .unwrap_or_default()
                .to_string(),
        )
    } else {
        (pid, String::new())
    };
    match pid_exists(checked_pid) {
        Some(false) => return false,
        None => return true,
        Some(true) => {}
    }
    let Some(cmdline) = read_proc_cmdline(checked_pid) else {
        return true;
    };
    if is_v2 {
        cmdline_matches_v2(&cmdline, anima, &job_id)
    } else {
        cmdline_matches_v1(&cmdline, anima)
    }
}
