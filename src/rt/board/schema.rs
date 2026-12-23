//! v1 task store SQLite schema (`core/tasks/board/tasks.py:61-141`).
use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::Path;
use std::time::Duration;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tasks (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    entry_json TEXT NOT NULL,
    input_json TEXT,
    ready INTEGER NOT NULL DEFAULT 0 CHECK(ready IN (0,1)),
    current_attempt TEXT,
    archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
    PRIMARY KEY(anima, task_id)
);
CREATE TABLE IF NOT EXISTS task_attempts (
    token TEXT PRIMARY KEY,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    number INTEGER NOT NULL,
    identity_json TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    stop_kind TEXT,
    result_ref TEXT,
    UNIQUE(anima, task_id, number)
);
CREATE INDEX IF NOT EXISTS task_attempts_active ON task_attempts(anima, ended_at);
CREATE TABLE IF NOT EXISTS task_aliases (
    viewer TEXT NOT NULL,
    alias TEXT NOT NULL,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    PRIMARY KEY(viewer, alias)
);
CREATE TABLE IF NOT EXISTS task_imports (
    anima TEXT PRIMARY KEY,
    imported_at TEXT NOT NULL,
    source_path TEXT NOT NULL,
    report_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS task_wakeups (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt_token TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at TEXT NOT NULL,
    acknowledged_at TEXT,
    PRIMARY KEY(anima, task_id, attempt_token)
);
CREATE TABLE IF NOT EXISTS task_waits (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    ref_anima TEXT,
    ref_task_id TEXT,
    until TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY(anima, task_id)
);
CREATE INDEX IF NOT EXISTS task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX IF NOT EXISTS task_waits_due ON task_waits(anima, kind, until);
CREATE TABLE IF NOT EXISTS task_claim_control (
    anima TEXT PRIMARY KEY,
    paused INTEGER NOT NULL CHECK(paused IN (0,1))
);
CREATE TABLE IF NOT EXISTS task_leases (
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    holder TEXT NOT NULL,
    acquired_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY(anima, task_id)
);
CREATE TABLE IF NOT EXISTS task_delegation_keys (
    delegator TEXT NOT NULL,
    recipient TEXT NOT NULL,
    subject TEXT NOT NULL,
    version TEXT NOT NULL,
    anima TEXT NOT NULL,
    task_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(delegator, recipient, subject, version)
);
"#;

pub const MIGRATION_TABLES: &str = r#"
CREATE TABLE IF NOT EXISTS task_leases (
    anima TEXT NOT NULL, task_id TEXT NOT NULL, holder TEXT NOT NULL,
    acquired_at TEXT NOT NULL, expires_at TEXT NOT NULL, PRIMARY KEY(anima, task_id)
);
CREATE TABLE IF NOT EXISTS task_delegation_keys (
    delegator TEXT NOT NULL, recipient TEXT NOT NULL, subject TEXT NOT NULL,
    version TEXT NOT NULL, anima TEXT NOT NULL, task_id TEXT NOT NULL, created_at TEXT NOT NULL,
    PRIMARY KEY(delegator, recipient, subject, version)
);
CREATE TABLE IF NOT EXISTS task_waits (
    anima TEXT NOT NULL, task_id TEXT NOT NULL, kind TEXT NOT NULL,
    ref_anima TEXT, ref_task_id TEXT, until TEXT, created_at TEXT NOT NULL,
    PRIMARY KEY(anima, task_id)
);
CREATE INDEX IF NOT EXISTS task_waits_ref ON task_waits(kind, ref_anima, ref_task_id);
CREATE INDEX IF NOT EXISTS task_waits_due ON task_waits(anima, kind, until);
"#;

pub fn connect(db_path: &Path, read_only: bool) -> Result<Connection> {
    if read_only && !db_path.is_file() {
        anyhow::bail!("taskboard database not found: {}", db_path.display());
    }
    let conn = if read_only {
        Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .with_context(|| format!("open taskboard db {}", db_path.display()))?
    } else {
        Connection::open(db_path)
            .with_context(|| format!("open taskboard db {}", db_path.display()))?
    };
    conn.busy_timeout(Duration::from_millis(30_000))?;
    if !read_only {
        conn.pragma_update(None, "synchronous", "FULL")?;
    }
    Ok(conn)
}

pub fn leave_wal_mode(conn: &Connection) -> Result<()> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap_or_default();
    if mode.eq_ignore_ascii_case("wal") {
        let _ = conn.execute_batch("PRAGMA journal_mode=DELETE");
    }
    Ok(())
}

pub fn ensure_task_store_schema(db_path: &Path) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create taskboard directory {}", parent.display()))?;
    }
    let conn = connect(db_path, false)?;
    let has_control: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='task_claim_control'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_control {
        conn.execute_batch(SCHEMA)?;
    }
    conn.execute_batch(MIGRATION_TABLES)?;
    leave_wal_mode(&conn)?;
    Ok(())
}

use rusqlite::OptionalExtension;
