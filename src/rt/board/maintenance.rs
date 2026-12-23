//! Maintenance helpers on `Board` (`tasks.py:1271-1323, 1458-1468, 610-619`).
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_json;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

impl Board {
    /// v1 `compact` (`tasks.py:1271-1278`).
    pub fn compact(&self, anima: &str) -> Result<usize> {
        self.with_write(|db, _logs| {
            let changed = db.execute(
                "UPDATE tasks SET archived=1 WHERE anima=? AND archived=0 AND current_attempt IS NULL AND json_extract(entry_json,'$.status') IN ('done','cancelled')",
                params![anima],
            )?;
            Ok(changed)
        })
    }

    /// v1 `reference_records` (`tasks.py:1280-1296`).
    pub fn reference_records(&self, anima: &str) -> Result<HashMap<String, Value>> {
        if !self.has_database() {
            return Ok(HashMap::new());
        }
        self.with_read(|db| {
            let mut stmt = db.prepare(
                "SELECT task_id, entry_json, input_json FROM tasks WHERE anima=? AND archived=0 \
                 AND json_extract(entry_json,'$.status') NOT IN ('done','cancelled') ORDER BY task_id",
            )?;
            let rows = stmt.query_map(params![anima], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            let mut records = HashMap::new();
            for row in rows {
                let (task_id, raw, input) = row?;
                let input_value = match input {
                    Some(text) if !text.is_empty() => parse_json(&text)?,
                    _ => Value::Null,
                };
                let mut record = Map::new();
                record.insert("entry".into(), parse_json(&raw)?);
                record.insert("input".into(), input_value);
                records.insert(task_id, Value::Object(record));
            }
            Ok(records)
        })
    }

    /// v1 `recent_result_refs` (`tasks.py:405-418`): accepted result tokens.
    pub fn recent_result_refs(
        &self,
        anima: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<(String, String)>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut stmt = db.prepare(
                "SELECT task_id,json_extract(entry_json,'$.meta.last_attempt_token') AS token \
                 FROM tasks WHERE anima=? AND json_extract(entry_json,'$.status')='done' \
                 AND julianday(json_extract(entry_json,'$.updated_at')) >= julianday(?)",
            )?;
            let rows = stmt.query_map(params![anima, since.to_rfc3339()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (task_id, token) = row?;
                if let Some(token) = token {
                    out.push((task_id, token));
                }
            }
            Ok(out)
        })
    }

    /// v1 `maintenance_status` (`tasks.py:1298-1323`).
    pub fn maintenance_status(&self, anima: &str) -> Result<Value> {
        let mut out = Map::new();
        out.insert("anima".into(), Value::String(anima.to_string()));
        if !self.has_database() {
            out.insert("quiesced".into(), Value::Bool(false));
            out.insert("invalid_import_rows".into(), Value::Number(0.into()));
            out.insert("active_attempts".into(), Value::Number(0.into()));
            out.insert("owned_tasks".into(), Value::Number(0.into()));
            out.insert("ready_tasks".into(), Value::Number(0.into()));
            return Ok(Value::Object(out));
        }
        self.with_read(|db| {
            let quiesced: Option<i64> = db
                .query_row(
                    "SELECT paused FROM task_claim_control WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()?;
            let import_report: Option<String> = db
                .query_row(
                    "SELECT report_json FROM task_imports WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()?;
            let invalid_rows = match import_report {
                Some(raw) => parse_json(&raw)?
                    .get("invalid_rows")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                None => 0,
            };
            let active: i64 = db.query_row(
                "SELECT COUNT(*) FROM task_attempts WHERE anima=? AND ended_at IS NULL",
                params![anima],
                |row| row.get(0),
            )?;
            let owned: i64 = db.query_row(
                "SELECT COUNT(*) FROM tasks WHERE anima=?",
                params![anima],
                |row| row.get(0),
            )?;
            let ready: i64 = db.query_row(
                "SELECT COUNT(*) FROM tasks WHERE anima=? AND ready=1",
                params![anima],
                |row| row.get(0),
            )?;
            out.insert("quiesced".into(), Value::Bool(quiesced.unwrap_or(0) != 0));
            out.insert(
                "invalid_import_rows".into(),
                Value::Number(invalid_rows.into()),
            );
            out.insert("active_attempts".into(), Value::Number(active.into()));
            out.insert("owned_tasks".into(), Value::Number(owned.into()));
            out.insert("ready_tasks".into(), Value::Number(ready.into()));
            Ok(Value::Object(out))
        })
    }

    /// v1 `backup` (`tasks.py:1458-1468`): copy the DB via SQLite backup API.
    pub fn backup(&self, destination: &Path) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = destination.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create backup dir {}", parent.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(destination)
            .with_context(|| format!("create backup {}", destination.display()))?;
        drop(file);
        let source = self.connect(self.read_only)?;
        let mut target = Connection::open(destination)
            .with_context(|| format!("open backup {}", destination.display()))?;
        let backup = rusqlite::backup::Backup::new(&source, &mut target)?;
        backup.run_to_completion(100, Duration::from_millis(1), None)?;
        Ok(())
    }

    /// v1 `_unmet_dependencies` (`tasks.py:610-619`).
    pub(crate) fn unmet_dependencies(
        &self,
        db: &Connection,
        anima: &str,
        dependencies: &[String],
    ) -> Result<Vec<String>> {
        let mut unmet = Vec::new();
        for dependency in dependencies {
            let (owner, resolved) = self.resolve(db, anima, dependency)?;
            let row: Option<(Option<String>, Option<String>)> = db
                .query_row(
                    "SELECT json_extract(entry_json,'$.status'),current_attempt FROM tasks WHERE anima=? AND task_id=?",
                    params![owner, resolved],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let done = matches!(row, Some((Some(ref status), ref current)) if status == "done" && current.is_none());
            if !done {
                unmet.push(dependency.clone());
            }
        }
        Ok(unmet)
    }
}
