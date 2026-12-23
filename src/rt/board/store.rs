//! `Board`: writable/read-only access to `DATA/shared/taskboard.sqlite3`.
//! Ports `TaskStore` (`core/tasks/board/tasks.py`) entry, list, submit and
//! archive operations. Other concerns live in sibling modules via `impl Board`.
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::schema::{self, connect};
pub use crate::rt::board::util::task_database_path;
use crate::rt::board::util::{format_iso_local, format_iso_utc, json_compact, parse_json};
use crate::rt::board::waits::WaitLog;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub type ClockFn = Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync>;
pub type TokenFn = Arc<dyn Fn() -> String + Send + Sync>;

/// v1 `current_attempt_identity()` execution identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptIdentity {
    pub anima: String,
    pub task_id: String,
    pub token: String,
}

impl AttemptIdentity {
    pub fn from_json_value(value: &Value) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("Invalid task execution identity"))?;
        let field = |key: &str| -> Result<String> {
            match obj.get(key) {
                Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
                _ => bail!("Invalid task execution identity"),
            }
        };
        Ok(Self {
            anima: field("anima")?,
            task_id: field("task_id")?,
            token: field("token")?,
        })
    }
}

pub struct Board {
    pub db_path: PathBuf,
    pub read_only: bool,
    clock: ClockFn,
    token: TokenFn,
    attempt_identity: Mutex<Option<AttemptIdentity>>,
}

fn default_clock() -> ClockFn {
    Arc::new(|| chrono::Local::now().fixed_offset())
}

fn default_token() -> TokenFn {
    Arc::new(|| uuid::Uuid::new_v4().simple().to_string())
}

impl Board {
    /// Open `data_dir/shared/taskboard.sqlite3`, ensuring the writable schema.
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_path(data_dir.as_ref().join("shared").join("taskboard.sqlite3"))
    }

    /// Open the task DB associated with an anima directory.
    pub fn open_anima(anima_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_path(task_database_path(anima_dir.as_ref()))
    }

    /// Open the animation's task DB with an explicit read-only flag.
    pub fn open_anima_with(anima_dir: impl AsRef<Path>, read_only: bool) -> Result<Self> {
        Self::open_with(
            task_database_path(anima_dir.as_ref()),
            read_only,
            default_clock(),
            default_token(),
        )
    }

    pub fn open_path(db_path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(db_path, false, default_clock(), default_token())
    }

    pub fn open_read_only(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(
            data_dir.as_ref().join("shared").join("taskboard.sqlite3"),
            true,
            default_clock(),
            default_token(),
        )
    }

    pub fn open_with(
        db_path: impl AsRef<Path>,
        read_only: bool,
        clock: ClockFn,
        token: TokenFn,
    ) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if !read_only {
            schema::ensure_task_store_schema(&db_path)?;
        }
        Ok(Self {
            db_path,
            read_only,
            clock,
            token,
            attempt_identity: Mutex::new(None),
        })
    }

    pub fn has_database(&self) -> bool {
        match std::fs::metadata(&self.db_path) {
            Ok(metadata) => metadata.is_file(),
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => true,
            Err(_) => false,
        }
    }

    pub fn database_path(&self) -> &Path {
        &self.db_path
    }

    /// Set or clear the process-local attempt identity (v1 `attempt_scope`).
    pub fn set_attempt_identity(&self, identity: Option<AttemptIdentity>) {
        if let Ok(mut guard) = self.attempt_identity.lock() {
            *guard = identity;
        }
    }

    /// v1 `current_attempt_identity()` (context override, then env var).
    pub fn current_attempt_identity(&self) -> Result<Option<AttemptIdentity>> {
        if let Ok(guard) = self.attempt_identity.lock()
            && guard.is_some()
        {
            return Ok(guard.clone());
        }
        let raw = std::env::var("ANIMAWORKS_TASK_IDENTITY").unwrap_or_default();
        if raw.is_empty() {
            return Ok(None);
        }
        let value: Value = serde_json::from_str(&raw).context("Invalid task execution identity")?;
        Ok(Some(AttemptIdentity::from_json_value(&value)?))
    }

    pub(crate) fn clock_fn(&self) -> ClockFn {
        self.clock.clone()
    }

    pub(crate) fn now_iso(&self) -> String {
        format_iso_local(&(self.clock)())
    }

    pub(crate) fn now_utc(&self) -> DateTime<Utc> {
        (self.clock)().with_timezone(&Utc)
    }

    pub(crate) fn now_local(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    pub(crate) fn new_token(&self) -> String {
        (self.token)()
    }

    pub(crate) fn connect(&self, read_only: bool) -> Result<Connection> {
        connect(&self.db_path, read_only)
    }

    pub(crate) fn with_read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.connect(self.read_only)?;
        conn.execute_batch("BEGIN")?;
        let result = f(&conn);
        let _ = conn.execute_batch("ROLLBACK");
        result
    }

    pub(crate) fn with_write<T>(
        &self,
        f: impl FnOnce(&Connection, &mut Vec<WaitLog>) -> Result<T>,
    ) -> Result<T> {
        if self.read_only {
            bail!("Cannot mutate a read-only TaskStore");
        }
        let conn = self.connect(false)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let mut logs = Vec::new();
        let result = f(&conn, &mut logs);
        match result {
            Ok(value) => {
                conn.execute_batch("COMMIT")?;
                for log in logs {
                    self.flush_wait_log(log);
                }
                Ok(value)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn flush_wait_log(&self, log: WaitLog) {
        if let Some(root) = self.db_path.parent().and_then(|p| p.parent()) {
            let anima_dir = root.join("animas").join(&log.anima);
            if anima_dir.is_dir() {
                let _ = crate::rt::board::waits::log_wait_resume(
                    &anima_dir,
                    &self.now_iso(),
                    &log.task_id,
                    &log.waiting_for,
                );
            }
        }
    }

    /// v1 `_resolve` (`tasks.py:342-363`).
    pub(crate) fn resolve(
        &self,
        db: &Connection,
        anima: &str,
        task_id: &str,
    ) -> Result<(String, String)> {
        let alias: Option<(String, String)> = db
            .query_row(
                "SELECT anima, task_id FROM task_aliases WHERE viewer=? AND alias=?",
                params![anima, task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some(found) = alias {
            return Ok(found);
        }
        let own: Option<i64> = db
            .query_row(
                "SELECT 1 FROM tasks WHERE anima=? AND task_id=?",
                params![anima, task_id],
                |row| row.get(0),
            )
            .optional()?;
        if own.is_some() {
            return Ok((anima.to_string(), task_id.to_string()));
        }
        let receiver: Option<String> = db
            .query_row(
                "SELECT task_id FROM task_aliases WHERE anima=? AND alias=?",
                params![anima, task_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(found) = receiver {
            return Ok((anima.to_string(), found));
        }
        let delegator: Option<(String, String)> = db
            .query_row(
                "SELECT anima, task_id FROM task_aliases WHERE viewer=? AND task_id=?",
                params![anima, task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some(found) = delegator {
            return Ok(found);
        }
        Ok((anima.to_string(), task_id.to_string()))
    }

    /// v1 `_lookup` (`tasks.py:492-506`).
    pub(crate) fn lookup(
        &self,
        db: &Connection,
        anima: &str,
        task_id: &str,
        include_archived: bool,
    ) -> Result<(Option<TaskEntry>, bool)> {
        let (owner, resolved) = self.resolve(db, anima, task_id)?;
        let row: Option<(String, i64, i64)> = db
            .query_row(
                "SELECT entry_json, archived, input_json IS NOT NULL FROM tasks WHERE anima=? AND task_id=?",
                params![owner, resolved],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((raw, archived, has_input)) = row else {
            return Ok((None, false));
        };
        if archived != 0 && !include_archived {
            return Ok((None, false));
        }
        let entry = TaskEntry::from_json(&raw)?.visible(anima, &owner, task_id);
        let runnable = owner == anima && has_input != 0 && archived == 0;
        Ok((Some(entry), runnable))
    }

    /// v1 `get` (`tasks.py:485-490`).
    pub fn get(
        &self,
        anima: &str,
        task_id: &str,
        include_archived: bool,
    ) -> Result<Option<TaskEntry>> {
        if !self.has_database() {
            return Ok(None);
        }
        self.with_read(|db| Ok(self.lookup(db, anima, task_id, include_archived)?.0))
    }

    /// v1 `read_selection` (`tasks.py:508-550`).
    pub fn read_selection(
        &self,
        anima: &str,
        ids: Option<&[String]>,
        archived: bool,
    ) -> Result<(IndexMap<String, TaskEntry>, HashSet<String>)> {
        if !self.has_database() {
            return Ok((IndexMap::new(), HashSet::new()));
        }
        self.with_read(|db| {
            let mut query = String::from(
                "SELECT task_id, entry_json, input_json IS NOT NULL AND archived=0 AS executable FROM tasks t WHERE anima=?",
            );
            let mut entries = IndexMap::new();
            let mut executable = HashSet::new();
            if let Some(ids) = ids {
                query.push_str(
                    " AND task_id IN (SELECT value FROM json_each(?)) AND NOT EXISTS (SELECT 1 FROM task_aliases WHERE viewer=? AND alias=t.task_id)",
                );
                let ids_json = json_compact(&Value::Array(
                    ids.iter().map(|s| Value::String(s.clone())).collect(),
                ))?;
                let mut stmt = db.prepare(&query)?;
                let rows = stmt.query_map(params![anima, ids_json, anima], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (key, raw, runnable) = row?;
                    entries.insert(key.clone(), TaskEntry::from_json(&raw)?);
                    if runnable != 0 {
                        executable.insert(key);
                    }
                }
            } else if !archived {
                query.push_str(" AND archived=0");
                let mut stmt = db.prepare(&query)?;
                let rows = stmt.query_map(params![anima], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (key, raw, runnable) = row?;
                    entries.insert(key.clone(), TaskEntry::from_json(&raw)?);
                    if runnable != 0 {
                        executable.insert(key);
                    }
                }
            } else {
                let mut stmt = db.prepare(&query)?;
                let rows = stmt.query_map(params![anima], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
                for row in rows {
                    let (key, raw, runnable) = row?;
                    entries.insert(key.clone(), TaskEntry::from_json(&raw)?);
                    if runnable != 0 {
                        executable.insert(key);
                    }
                }
            }
            if ids.is_none() {
                let alias_query = format!(
                    "SELECT a.alias, a.anima, t.entry_json FROM task_aliases a JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id WHERE a.viewer=?{}",
                    if archived { "" } else { " AND t.archived=0" }
                );
                let mut stmt = db.prepare(&alias_query)?;
                let rows = stmt.query_map(params![anima], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (key, owner, raw) = row?;
                    entries.insert(
                        key.clone(),
                        TaskEntry::from_json(&raw)?.visible(anima, &owner, &key),
                    );
                    executable.remove(&key);
                }
            } else if let Some(ids) = ids {
                for key in ids {
                    if !entries.contains_key(key) {
                        let (entry, runnable) = self.lookup(db, anima, key, true)?;
                        if let Some(entry) = entry {
                            let task_id = entry.task_id.clone();
                            entries.insert(key.clone(), entry);
                            if runnable {
                                executable.insert(task_id);
                            }
                        }
                    }
                }
            }
            Ok((entries, executable))
        })
    }

    /// v1 `read` (`tasks.py:429-430`).
    pub fn read(&self, anima: &str, archived: bool) -> Result<HashMap<String, TaskEntry>> {
        Ok(self
            .read_selection(anima, None, archived)?
            .0
            .into_iter()
            .collect())
    }

    /// Read owned entries in SQLite row order (matching Python dict order).
    pub(crate) fn read_ordered(
        &self,
        anima: &str,
        archived: bool,
    ) -> Result<Vec<(String, TaskEntry)>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let query = format!(
                "SELECT task_id, entry_json FROM tasks WHERE anima=?{}",
                if archived { "" } else { " AND archived=0" }
            );
            let mut stmt = db.prepare(&query)?;
            let rows = stmt.query_map(params![anima], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut entries: Vec<(String, TaskEntry)> = Vec::new();
            for row in rows {
                let (key, raw) = row?;
                let entry = TaskEntry::from_json(&raw)?;
                if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == key) {
                    slot.1 = entry;
                } else {
                    entries.push((key, entry));
                }
            }
            let alias_query = format!(
                "SELECT a.alias, a.anima, t.entry_json FROM task_aliases a JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id WHERE a.viewer=?{}",
                if archived { "" } else { " AND t.archived=0" }
            );
            let mut stmt = db.prepare(&alias_query)?;
            let rows = stmt.query_map(params![anima], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (key, owner, raw) = row?;
                let entry = TaskEntry::from_json(&raw)?.visible(anima, &owner, &key);
                if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == key) {
                    slot.1 = entry;
                } else {
                    entries.push((key, entry));
                }
            }
            Ok(entries)
        })
    }

    /// v1 `apply` (`tasks.py:432-483`). Compatibility entry/update API.
    pub fn apply(&self, anima: &str, event: &Map<String, Value>) -> Result<Option<TaskEntry>> {
        self.with_write(|db, logs| self.apply_conn(db, logs, anima, event))
    }

    pub(crate) fn apply_conn(
        &self,
        db: &Connection,
        logs: &mut Vec<WaitLog>,
        anima: &str,
        event: &Map<String, Value>,
    ) -> Result<Option<TaskEntry>> {
        let request_task_id = match event.get("task_id") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => crate::rt::board::util::py_str(other),
            None => bail!("task_id is required"),
        };
        let owner_task = self.resolve(db, anima, &request_task_id)?;
        let (owner, task_id) = owner_task;
        let existing: Option<(String, Option<String>, Option<String>, i64)> = db
            .query_row(
                "SELECT entry_json, current_attempt, input_json, archived FROM tasks WHERE anima=? AND task_id=?",
                params![owner, task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some(identity) = self.current_attempt_identity()?
            && identity.anima == owner
            && identity.task_id == task_id
        {
            match &existing {
                Some((_, current, _, _)) if current.as_deref() == Some(&identity.token) => {}
                _ => bail!("Stale task attempt cannot change the current task"),
            }
        }
        if event.get("_event").and_then(Value::as_str) == Some("update") {
            let Some((raw, current_attempt, _, archived)) = existing else {
                return Ok(None);
            };
            if archived != 0 {
                return Ok(None);
            }
            let mut entry = parse_json(&raw)?;
            let entry_status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let new_status = event
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| entry_status.clone());
            if entry_status == "cancelled" && new_status == "pending" && current_attempt.is_some() {
                bail!("Cannot reopen a cancelled task until its active attempt stops");
            }
            if entry_status == "cancelled" && new_status != "cancelled" && new_status != "pending" {
                return Ok(None);
            }
            let obj = entry
                .as_object_mut()
                .ok_or_else(|| anyhow!("entry_json must be an object"))?;
            for key in ["status", "summary", "updated_at"] {
                if let Some(value) = event.get(key) {
                    obj.insert(key.to_string(), value.clone());
                }
            }
            if let Some(Value::Object(meta_patch)) = event.get("meta") {
                let meta = obj
                    .entry("meta".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(meta_obj) = meta.as_object_mut() {
                    for (key, value) in meta_patch {
                        meta_obj.insert(key.clone(), value.clone());
                    }
                }
            }
            if new_status != "pending" {
                if !obj.contains_key("meta") {
                    obj.insert("meta".to_string(), Value::Object(Map::new()));
                }
                let meta = obj
                    .get_mut("meta")
                    .ok_or_else(|| anyhow!("meta is missing"))?;
                if let Some(meta_obj) = meta.as_object_mut() {
                    meta_obj.remove("waiting_for");
                }
                db.execute(
                    "DELETE FROM task_waits WHERE anima=? AND task_id=?",
                    params![owner, task_id],
                )?;
            }
            let raw = json_compact(&entry)?;
            db.execute(
                "UPDATE tasks SET entry_json=?, ready=CASE WHEN ? IN ('done','cancelled') THEN 0 ELSE ready END WHERE anima=? AND task_id=?",
                params![raw, new_status, owner, task_id],
            )?;
            if new_status == "done" || new_status == "cancelled" {
                db.execute(
                    "DELETE FROM task_leases WHERE anima=? AND task_id=?",
                    params![owner, task_id],
                )?;
                crate::rt::board::waits::satisfy_task_waits(db, self, &owner, &task_id, logs)?;
            }
            let visible = TaskEntry::from_json(&raw)?.visible(anima, &owner, &request_task_id);
            return Ok(Some(visible));
        }
        let mut event_without = event.clone();
        event_without.remove("_event");
        let entry = TaskEntry::from_event(&event_without)?;
        let target = entry.meta.get("delegated_to").cloned();
        let child_id = entry.meta.get("delegated_task_id").cloned();
        if entry.status == "delegated"
            && target
                .as_ref()
                .is_some_and(crate::rt::board::util::py_truthy)
            && child_id
                .as_ref()
                .is_some_and(crate::rt::board::util::py_truthy)
        {
            let target = crate::rt::board::util::py_str(&target.unwrap_or(Value::Null));
            let child = crate::rt::board::util::py_str(&child_id.unwrap_or(Value::Null));
            crate::rt::board::delegation::alias_in_conn(
                db,
                anima,
                &entry.task_id,
                &target,
                &child,
            )?;
            return Ok(None);
        }
        if let Some((_, current_attempt, _, _)) = &existing
            && current_attempt.is_some()
        {
            bail!("Task {task_id} is running; cannot replace its input");
        }
        if let Some((_, _, input_json, _)) = &existing
            && input_json.is_some()
        {
            bail!("Task {task_id} already has execution input; use update or explicit resume");
        }
        let entry_json = entry.to_json()?;
        db.execute(
            "INSERT INTO tasks(anima,task_id,entry_json) VALUES(?,?,?) ON CONFLICT(anima,task_id) DO UPDATE SET entry_json=excluded.entry_json,archived=0",
            params![anima, entry.task_id, entry_json],
        )?;
        Ok(None)
    }

    /// v1 `submit` (`tasks.py:816-853`).
    pub fn submit(
        &self,
        anima: &str,
        mut entry: TaskEntry,
        payload: &Map<String, Value>,
        resume: bool,
    ) -> Result<bool> {
        match payload.get("task_id") {
            Some(Value::String(id)) if id == &entry.task_id => {}
            _ => bail!("Task input ID differs from task entry ID"),
        }
        self.with_write(|db, logs| {
            let previous: Option<(String, Option<String>, Option<String>, i64)> = db
                .query_row(
                    "SELECT entry_json, current_attempt, input_json, archived FROM tasks WHERE anima=? AND task_id=?",
                    params![anima, entry.task_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some(identity) = self.current_attempt_identity()?
                && identity.anima == anima && identity.task_id == entry.task_id {
                    match &previous {
                        Some((_, current, _, _)) if current.as_deref() == Some(&identity.token) => {}
                        _ => bail!("Stale task attempt cannot publish or resume itself"),
                    }
                }
            if let Some((raw, current, input, _)) = &previous {
                if current.is_some() {
                    if resume {
                        bail!("Cannot resume an active attempt");
                    }
                    return Ok(false);
                }
                if input.is_some() && !resume {
                    return Ok(false);
                }
                if resume {
                    let status = parse_json(raw)?
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if status == "done" || status == "cancelled" {
                        bail!("A terminal task cannot be resumed; create a new task");
                    }
                }
            }
            entry.status = "pending".into();
            entry.updated_at = self.now_iso();
            let waiting_for = entry.meta.get("waiting_for").cloned();
            let entry_json = entry.to_json()?;
            let input_json = json_compact(&Value::Object(payload.clone()))?;
            db.execute(
                "INSERT INTO tasks(anima,task_id,entry_json,input_json,ready,archived) VALUES(?,?,?,?,1,0) \
                 ON CONFLICT(anima,task_id) DO UPDATE SET entry_json=excluded.entry_json,input_json=excluded.input_json,ready=1,archived=0",
                params![anima, entry.task_id, entry_json, input_json],
            )?;
            let acknowledged_at = self.now_iso();
            db.execute(
                "UPDATE task_wakeups SET acknowledged_at=? WHERE anima=? AND task_id=? AND acknowledged_at IS NULL",
                params![acknowledged_at, anima, entry.task_id],
            )?;
            db.execute(
                "DELETE FROM task_waits WHERE anima=? AND task_id=?",
                params![anima, entry.task_id],
            )?;
            if !resume
                && let Some(wait) = waiting_for
                    && crate::rt::board::util::py_truthy(&wait) {
                        self.set_waiting_for_conn(
                            db,
                            anima,
                            &entry.task_id,
                            &wait,
                            logs,
                        )?;
                    }
            Ok(true)
        })
    }

    /// v1 `resume` (`tasks.py:855-890`).
    pub fn resume(&self, anima: &str, task_id: &str) -> Result<TaskEntry> {
        self.with_write(|db, logs| self.resume_conn(db, logs, anima, task_id))
    }

    pub(crate) fn resume_conn(
        &self,
        db: &Connection,
        logs: &mut Vec<WaitLog>,
        anima: &str,
        task_id: &str,
    ) -> Result<TaskEntry> {
        let (owner, resolved) = self.resolve(db, anima, task_id)?;
        let row: Option<(String, Option<String>, Option<String>)> = db
            .query_row(
                "SELECT entry_json, current_attempt, input_json FROM tasks WHERE anima=? AND task_id=?",
                params![owner, resolved],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((raw, current, input)) = row else {
            bail!("Task not found: {task_id}");
        };
        if let Some(identity) = self.current_attempt_identity()?
            && identity.anima == owner
            && identity.task_id == resolved
            && current.as_deref() != Some(identity.token.as_str())
        {
            bail!("Stale task attempt cannot resume itself");
        }
        if current.is_some() {
            bail!("Cannot resume an active attempt; stop it first");
        }
        if input.is_none() {
            bail!(
                "Task has no saved execution input; it is a backlog entry. Publish it with submit_tasks."
            );
        }
        let mut entry = TaskEntry::from_json(&raw)?;
        entry.status = "pending".into();
        entry.updated_at = self.now_iso();
        entry.meta.remove("waiting_for");
        let entry_json = entry.to_json()?;
        db.execute(
            "UPDATE tasks SET entry_json=?,ready=1,archived=0 WHERE anima=? AND task_id=?",
            params![entry_json, owner, resolved],
        )?;
        db.execute(
            "DELETE FROM task_waits WHERE anima=? AND task_id=?",
            params![owner, resolved],
        )?;
        db.execute(
            "UPDATE task_wakeups SET acknowledged_at=? WHERE anima=? AND task_id=? AND acknowledged_at IS NULL",
            params![self.now_iso(), owner, resolved],
        )?;
        let _ = logs;
        Ok(entry)
    }
}

/// v1 `open_task_store` (`tasks.py:1669-1671`).
pub fn open_task_store(db_path: &Path, read_only: bool) -> Result<Board> {
    Board::open_with(db_path, read_only, default_clock(), default_token())
}

/// Re-export format helpers for sibling modules.
pub(crate) fn iso_utc(dt: &DateTime<Utc>) -> String {
    format_iso_utc(dt)
}
