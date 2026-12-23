//! Legacy interchange, ownership transfer, and one-time imports (`tasks.py:1325-1666`).
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::{json_compact, parse_json};
use anyhow::{Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

fn atomic_write_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid output path"))?;
    let pid = std::process::id();
    let mut temp_path = PathBuf::new();
    let mut file = None;
    for counter in 0..1000u32 {
        let candidate = parent.join(format!(".{name}.{pid}.{counter}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(opened) => {
                temp_path = candidate;
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let mut file = file.ok_or_else(|| anyhow!("could not create temporary export file"))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp_path, path)?;
    Ok(())
}

impl Board {
    /// v1 `export` (`tasks.py:1325-1366`).
    pub fn export(
        &self,
        anima_dir: &Path,
        destination: Option<&Path>,
        descriptors: bool,
    ) -> Result<usize> {
        let anima = anima_dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("invalid anima directory"))?;
        let target_dir = destination.unwrap_or(anima_dir);
        self.with_write(|db, _logs| {
            if descriptors {
                let active: Option<i64> = db
                    .query_row(
                        "SELECT 1 FROM task_attempts WHERE anima=? AND ended_at IS NULL LIMIT 1",
                        params![anima],
                        |row| row.get(0),
                    )
                    .optional()?;
                if active.is_some() {
                    bail!("Cannot export runnable descriptors while attempts are active");
                }
            }
            // Emulate read(anima, archived=True): base rows then alias rows, preserving insertion order.
            let mut keys: Vec<String> = Vec::new();
            let mut entries: HashMap<String, TaskEntry> = HashMap::new();
            {
                let mut stmt = db.prepare(
                    "SELECT task_id, entry_json FROM tasks t WHERE anima=?",
                )?;
                let base = stmt
                    .query_map(params![anima], |row| {
                        let id: String = row.get(0)?;
                        let raw: String = row.get(1)?;
                        Ok((id, raw))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (id, raw) in base {
                    let entry = TaskEntry::from_json(&raw)?;
                    if !entries.contains_key(&id) {
                        keys.push(id.clone());
                    }
                    entries.insert(id, entry);
                }
            }
            {
                let mut stmt = db.prepare(
                    "SELECT a.alias, a.anima, t.entry_json FROM task_aliases a \
                     JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id \
                     WHERE a.viewer=?",
                )?;
                let aliases = stmt
                    .query_map(params![anima], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (alias, owner, raw) in aliases {
                    let entry = TaskEntry::from_json(&raw)?.visible(anima, &owner, &alias);
                    if !entries.contains_key(&alias) {
                        keys.push(alias.clone());
                    }
                    entries.insert(alias, entry);
                }
            }
            let payloads: Vec<(String, String)> = if descriptors {
                let mut stmt = db.prepare(
                    "SELECT task_id,input_json FROM tasks WHERE anima=? AND ready=1 AND archived=0 \
                     AND current_attempt IS NULL AND json_extract(entry_json,'$.status')='pending'",
                )?;

                stmt
                    .query_map(params![anima], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            let pending = target_dir.join("state").join("pending");
            if descriptors && pending.exists() {
                if !pending.is_dir() {
                    bail!("Export requires an empty pending directory");
                }
                if fs::read_dir(&pending)?.next().is_some() {
                    bail!("Export requires an empty pending directory");
                }
            }
            for (task_id, _) in &payloads {
                let path = Path::new(task_id);
                // Python's Path("").name is "", so an empty ID passes v1's check.
                let invalid = !task_id.is_empty()
                    && (path.file_name().and_then(|s| s.to_str()) != Some(task_id.as_str())
                        || task_id == "."
                        || task_id == ".."
                        || task_id.contains('\\'));
                if invalid {
                    bail!("Task ID cannot be used as a legacy descriptor filename");
                }
            }
            let target = target_dir.join("state").join("task_queue.jsonl");
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut text = String::new();
            for key in &keys {
                let entry = entries
                    .get(key)
                    .ok_or_else(|| anyhow!("missing export entry"))?;
                text.push_str(&entry.to_json()?);
                text.push('\n');
            }
            atomic_write_text(&target, &text)?;
            if descriptors {
                fs::create_dir_all(&pending)?;
                for (task_id, input_json) in &payloads {
                    let mut line = input_json.clone();
                    line.push('\n');
                    atomic_write_text(&pending.join(format!("{task_id}.json")), &line)?;
                }
                let mut stmt = db.prepare(
                    "SELECT task_id,input_json,ready FROM tasks WHERE anima=? AND input_json IS NOT NULL",
                )?;
                let mut inputs: Vec<Value> = Vec::new();
                let rows = stmt
                    .query_map(params![anima], |row| {
                        let task_id: String = row.get(0)?;
                        let input_json: String = row.get(1)?;
                        let ready: i64 = row.get(2)?;
                        let mut map = Map::new();
                        map.insert("task_id".into(), Value::String(task_id));
                        map.insert("input_json".into(), Value::String(input_json));
                        map.insert("ready".into(), Value::Number(ready.into()));
                        Ok(Value::Object(map))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                inputs.extend(rows);
                let mut export_text = json_compact(&Value::Array(inputs))?;
                export_text.push('\n');
                atomic_write_text(
                    &target_dir.join("state").join("task_inputs_export.json"),
                    &export_text,
                )?;
            }
            Ok(keys.len())
        })
    }

    /// v1 `transfer_anima_tasks` (`tasks.py:1368-1456`).
    pub fn transfer_anima_tasks<F>(
        &self,
        source: &str,
        target: &str,
        mapping: &HashMap<String, String>,
        mut transform: F,
    ) -> Result<Value>
    where
        F: FnMut(&str, &Value) -> Result<Value>,
    {
        let mapping_values_unique = {
            let mut unique = HashSet::new();
            mapping.values().all(|value| unique.insert(value.clone()))
        };
        if source == target || !mapping_values_unique {
            bail!("Invalid task ownership transfer");
        }
        self.with_write(|db, _logs| {
            let active: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM task_attempts WHERE anima IN (?,?) AND ended_at IS NULL LIMIT 1",
                    params![source, target],
                    |row| row.get(0),
                )
                .optional()?;
            if active.is_some() {
                bail!("Cannot merge an owner with an active attempt");
            }
            struct RowData {
                owner: String,
                old_id: String,
                current_attempt: Option<String>,
                entry: Value,
                payload: Option<Value>,
            }
            struct Change {
                row: RowData,
                new_id: String,
                entry: Value,
                payload: Option<Value>,
            }
            let rows = {
                let mut stmt = db.prepare(
                    "SELECT anima,task_id,current_attempt,entry_json,input_json FROM tasks",
                )?;

                stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut changes: Vec<Change> = Vec::new();
            for (owner, old_id, current_attempt, raw_entry, raw_input) in rows {
                let entry = parse_json(&raw_entry)?;
                let payload = match raw_input.as_deref() {
                    Some(text) => Some(parse_json(text)?),
                    None => None,
                };
                let rewritten = transform(&owner, &entry)?;
                let rewritten_input = match &payload {
                    Some(value) => Some(transform(&owner, value)?),
                    None => None,
                };
                let new_id = if owner == source {
                    let mapped = mapping
                        .get(&old_id)
                        .ok_or_else(|| anyhow!("Missing task ID mapping: {old_id}"))?;
                    let exists: Option<i64> = db
                        .query_row(
                            "SELECT 1 FROM tasks WHERE anima=? AND task_id=?",
                            params![target, mapped],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if exists.is_some() {
                        bail!("Conflicting canonical target task: {mapped}");
                    }
                    mapped.clone()
                } else {
                    old_id.clone()
                };
                if owner != source && rewritten == entry && rewritten_input == payload {
                    continue;
                }
                let active_attempt: Option<i64> = if current_attempt.is_some() {
                    Some(1)
                } else {
                    db.query_row(
                        "SELECT 1 FROM task_attempts WHERE anima=? AND task_id=? AND ended_at IS NULL LIMIT 1",
                        params![owner, old_id],
                        |row| row.get(0),
                    )
                    .optional()?
                };
                if active_attempt.is_some() {
                    bail!("Cannot merge a task with an active attempt: {owner}/{old_id}");
                }
                let mut rewritten = rewritten;
                let obj = rewritten
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("task entry must be an object"))?;
                obj.insert("task_id".into(), Value::String(new_id.clone()));
                TaskEntry::from_event(obj)?;
                let row = RowData {
                    owner,
                    old_id,
                    current_attempt,
                    entry,
                    payload,
                };
                changes.push(Change {
                    row,
                    new_id,
                    entry: rewritten,
                    payload: rewritten_input,
                });
            }
            let mut moved: Vec<String> = Vec::new();
            let mut updated: HashSet<String> = HashSet::new();
            for change in changes {
                let owner = change.row.owner.clone();
                let old_id = change.row.old_id.clone();
                let new_owner = if owner == source {
                    target.to_string()
                } else {
                    owner.clone()
                };
                let entry_json = json_compact(&change.entry)?;
                let input_json = match &change.payload {
                    Some(value) => Some(json_compact(value)?),
                    None => None,
                };
                db.execute(
                    "UPDATE tasks SET anima=?,task_id=?,entry_json=?,input_json=? WHERE anima=? AND task_id=?",
                    params![
                        new_owner,
                        change.new_id,
                        entry_json,
                        input_json,
                        owner,
                        old_id
                    ],
                )?;
                updated.insert(new_owner.clone());
                if owner == source {
                    moved.push(change.new_id.clone());
                    for table in ["task_attempts", "task_wakeups", "task_aliases", "task_leases"] {
                        db.execute(
                            &format!(
                                "UPDATE {table} SET anima=?,task_id=? WHERE anima=? AND task_id=?"
                            ),
                            params![target, change.new_id, source, old_id],
                        )?;
                    }
                    let attempts: Vec<(String, Option<String>)> = {
                        let mut stmt = db.prepare(
                            "SELECT token,result_ref FROM task_attempts WHERE anima=? AND task_id=?",
                        )?;

                        stmt
                            .query_map(params![target, change.new_id], |row| {
                                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?
                    };
                    let old_prefix = format!("state/task_results/{old_id}/");
                    for (token, result_ref) in attempts {
                        let ref_text = result_ref.unwrap_or_default();
                        if let Some(rest) = ref_text.strip_prefix(&old_prefix) {
                            let new_ref = format!("state/task_results/{}/{}", change.new_id, rest);
                            db.execute(
                                "UPDATE task_attempts SET result_ref=? WHERE token=?",
                                params![new_ref, token],
                            )?;
                        }
                    }
                }
            }
            let alias_rows: Vec<(String, String, String)> = {
                let mut stmt = db.prepare(
                    "SELECT alias,anima,task_id FROM task_aliases WHERE viewer=?",
                )?;

                stmt
                    .query_map(params![source], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (alias, anima, task_id) in alias_rows {
                let mapped_alias = mapping.get(&alias).cloned().unwrap_or_else(|| alias.clone());
                let existing: Option<(String, String)> = db
                    .query_row(
                        "SELECT anima,task_id FROM task_aliases WHERE viewer=? AND alias=?",
                        params![target, mapped_alias],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((existing_anima, existing_task)) = existing
                    && (existing_anima != anima || existing_task != task_id) {
                        bail!("Conflicting target task alias: {mapped_alias}");
                    }
                let task_exists: Option<i64> = db
                    .query_row(
                        "SELECT 1 FROM tasks WHERE anima=? AND task_id=?",
                        params![target, mapped_alias],
                        |row| row.get(0),
                    )
                    .optional()?;
                if task_exists.is_some() {
                    bail!("Task alias conflicts with target execution: {mapped_alias}");
                }
                db.execute(
                    "INSERT OR IGNORE INTO task_aliases(viewer,alias,anima,task_id) VALUES(?,?,?,?)",
                    params![target, mapped_alias, anima, task_id],
                )?;
                db.execute(
                    "DELETE FROM task_aliases WHERE viewer=? AND alias=?",
                    params![source, alias],
                )?;
            }
            moved.sort();
            let mut updated_sorted: Vec<String> = updated.into_iter().collect();
            updated_sorted.sort();
            let mut result = Map::new();
            result.insert(
                "source_tasks_recreated".into(),
                Value::Array(moved.into_iter().map(Value::String).collect()),
            );
            result.insert(
                "task_store_owners_updated".into(),
                Value::Array(updated_sorted.into_iter().map(Value::String).collect()),
            );
            result.insert("task_queue_files_updated".into(), Value::Array(Vec::new()));
            Ok(Value::Object(result))
        })
    }
}
