//! Aliases and delegation-key deduplication (`tasks.py:365-371, 756-814`).
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_json;
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

/// v1 `alias` write path for use inside an existing transaction (also `apply`).
pub fn alias_in_conn(
    db: &Connection,
    viewer: &str,
    alias: &str,
    anima: &str,
    task_id: &str,
) -> Result<()> {
    let existing: Option<(String, String)> = db
        .query_row(
            "SELECT anima,task_id FROM task_aliases WHERE viewer=? AND alias=?",
            params![viewer, alias],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((owner, id)) = existing
        && (owner != anima || id != task_id)
    {
        bail!("Task alias already names another task");
    }
    db.execute(
        "INSERT OR IGNORE INTO task_aliases VALUES(?,?,?,?)",
        params![viewer, alias, anima, task_id],
    )?;
    Ok(())
}

impl Board {
    /// v1 `alias` (`tasks.py:756-763`).
    pub fn alias(&self, viewer: &str, alias: &str, anima: &str, task_id: &str) -> Result<()> {
        self.with_write(|db, _logs| alias_in_conn(db, viewer, alias, anima, task_id))
    }

    /// v1 `alias_target` (`tasks.py:365-371`).
    pub fn alias_target(&self, viewer: &str, alias: &str) -> Result<Option<(String, String)>> {
        if !self.has_database() {
            return Ok(None);
        }
        self.with_read(|db| self.alias_target_conn(db, viewer, alias))
    }

    pub(crate) fn alias_target_conn(
        &self,
        db: &Connection,
        viewer: &str,
        alias: &str,
    ) -> Result<Option<(String, String)>> {
        let (owner, task_id) = self.resolve(db, viewer, alias)?;
        Ok(if owner != viewer {
            Some((owner, task_id))
        } else {
            None
        })
    }

    /// v1 `active_delegation_key` (`tasks.py:765-795`).
    pub fn active_delegation_key(
        &self,
        delegator: &str,
        recipient: &str,
        subject: &str,
        version: &str,
    ) -> Result<Option<(String, String)>> {
        if !self.has_database() {
            return Ok(None);
        }
        self.with_read(|db| {
            let key: Option<(String, String)> = db
                .query_row(
                    "SELECT anima, task_id FROM task_delegation_keys \
                     WHERE delegator=? AND recipient=? AND subject=? AND version=?",
                    params![delegator, recipient, subject, version],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((anima, task_id)) = key else {
                return Ok(None);
            };
            let raw: Option<String> = db
                .query_row(
                    "SELECT entry_json FROM tasks WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw) = raw else {
                return Ok(None);
            };
            let status = parse_json(&raw)?
                .get("status")
                .map(crate::rt::board::util::py_str)
                .unwrap_or_default();
            if status == "done" || status == "cancelled" {
                return Ok(None);
            }
            Ok(Some((task_id, status)))
        })
    }

    /// v1 `remember_delegation_key` (`tasks.py:797-814`).
    pub fn remember_delegation_key(
        &self,
        delegator: &str,
        recipient: &str,
        subject: &str,
        version: &str,
        anima: &str,
        task_id: &str,
    ) -> Result<()> {
        self.with_write(|db, _logs| {
            db.execute(
                "INSERT INTO task_delegation_keys\
                 (delegator, recipient, subject, version, anima, task_id, created_at) \
                 VALUES(?,?,?,?,?,?,?) ON CONFLICT(delegator, recipient, subject, version) \
                 DO UPDATE SET anima=excluded.anima, task_id=excluded.task_id, created_at=excluded.created_at",
                params![
                    delegator,
                    recipient,
                    subject,
                    version,
                    anima,
                    task_id,
                    self.now_iso()
                ],
            )?;
            Ok(())
        })
    }
}
