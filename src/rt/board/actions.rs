//! v1 `core/tasks/board/board_actions.py`: lease-guarded task board actions and
//! task-id resolution helpers. Scope-note Messenger delivery is omitted here.
use crate::rt::board::notices::queue_task_notice;
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::store::Board;
use crate::rt::board::util::{format_iso_utc, parse_json, py_str};
use anyhow::Result;
use chrono::Utc;
use rusqlite::params;
use serde_json::{Map, Value};
use std::fmt;
use std::path::Path;

const LEASE_ACTIONS: &[&str] = &["claim", "release", "done", "cancel", "note"];
const ACTIVE_STATUSES: &[&str] = &["pending", "in_progress", "delegated"];

/// v1 `BoardActionError` (`board_actions.py:24-31`).
#[derive(Debug, Clone)]
pub struct BoardActionError {
    pub message: String,
    pub exit_code: i32,
    pub payload: Option<Value>,
}

impl BoardActionError {
    pub fn new(message: impl Into<String>, exit_code: i32, payload: Option<Value>) -> Self {
        Self {
            message: message.into(),
            exit_code,
            payload,
        }
    }
}

impl From<anyhow::Error> for BoardActionError {
    fn from(error: anyhow::Error) -> Self {
        BoardActionError::new(error.to_string(), 3, None)
    }
}

impl fmt::Display for BoardActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BoardActionError {}

/// v1 `find_task_matches` (`board_actions.py:42-78`).
pub fn find_task_matches(
    store: &Board,
    task_id: &str,
    owner: Option<&str>,
) -> Result<Vec<Map<String, Value>>> {
    if !store.has_database() {
        return Ok(Vec::new());
    }
    store.with_read(|db| {
        let mut matches: Vec<(String, String, Map<String, Value>)> = Vec::new();
        let mut stmt = db.prepare("SELECT anima,task_id,entry_json FROM tasks WHERE task_id=?")?;
        let rows = stmt.query_map(params![task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (anima, tid, raw) = row?;
            if owner.is_some_and(|owner| owner != anima) {
                continue;
            }
            if matches.iter().any(|(a, t, _)| *a == anima && *t == tid) {
                continue;
            }
            let mut item = Map::new();
            item.insert("anima".into(), Value::String(anima.clone()));
            item.insert("task_id".into(), Value::String(tid.clone()));
            item.insert("requested_id".into(), Value::String(task_id.to_string()));
            item.insert("entry".into(), parse_json(&raw)?);
            matches.push((anima, tid, item));
        }
        let mut stmt = db.prepare(
            "SELECT a.anima,a.task_id,t.entry_json FROM task_aliases a \
             JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id WHERE a.alias=?",
        )?;
        let rows = stmt.query_map(params![task_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (anima, tid, raw) = row?;
            if owner.is_some_and(|owner| owner != anima) {
                continue;
            }
            if matches.iter().any(|(a, t, _)| *a == anima && *t == tid) {
                continue;
            }
            let mut item = Map::new();
            item.insert("anima".into(), Value::String(anima.clone()));
            item.insert("task_id".into(), Value::String(tid.clone()));
            item.insert("requested_id".into(), Value::String(task_id.to_string()));
            item.insert("entry".into(), parse_json(&raw)?);
            matches.push((anima, tid, item));
        }
        Ok(matches.into_iter().map(|(_, _, item)| item).collect())
    })
}

/// v1 `resolve_task` (`board_actions.py:81-89`).
pub fn resolve_task(store: &Board, task_id: &str) -> Result<Map<String, Value>, BoardActionError> {
    let matches = find_task_matches(store, task_id, None).map_err(BoardActionError::from)?;
    if matches.is_empty() {
        return Err(BoardActionError::new(
            format!("task not found: {task_id}"),
            1,
            None,
        ));
    }
    if matches.len() > 1 {
        let owners = matches
            .iter()
            .map(|item| {
                format!(
                    "{}/{}",
                    item.get("anima").map(py_str).unwrap_or_default(),
                    item.get("task_id").map(py_str).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        return Err(BoardActionError::new(
            format!("task ID is ambiguous ({owners}); use task show ID --anima OWNER"),
            2,
            None,
        ));
    }
    matches
        .into_iter()
        .next()
        .ok_or_else(|| BoardActionError::new(format!("task not found: {task_id}"), 1, None))
}

/// v1 `task_delegator` (`board_actions.py:99-110`).
pub fn task_delegator(entry: &Value, owner: &str, animas_dir: &Path) -> Option<String> {
    if entry.get("source").and_then(Value::as_str) != Some("anima") {
        return None;
    }
    let relay = entry.get("relay_chain")?;
    let items = match relay {
        Value::Array(items) => items.as_slice(),
        _ => return None,
    };
    for name in items {
        let Some(name) = name.as_str() else {
            continue;
        };
        if !name.is_empty() && name != owner {
            return if animas_dir.join(name).is_dir() {
                Some(name.to_string())
            } else {
                None
            };
        }
    }
    None
}

/// v1 `notify_task_owner` (`board_actions.py:91-95`).
#[allow(clippy::too_many_arguments)]
pub fn notify_task_owner(
    shared_dir: &Path,
    actor: &str,
    owner: &str,
    task_id: &str,
    action: &str,
    detail: &str,
    ts: &str,
) -> Option<String> {
    if actor == owner {
        return None;
    }
    queue_task_notice(shared_dir, actor, owner, task_id, action, detail, None, ts)
}

/// v1 `notify_task_delegator` (`board_actions.py:112-120`).
#[allow(clippy::too_many_arguments)]
pub fn notify_task_delegator(
    shared_dir: &Path,
    animas_dir: &Path,
    actor: &str,
    owner: &str,
    entry: &Value,
    task_id: &str,
    action: &str,
    detail: &str,
    ts: &str,
) -> Option<String> {
    let delegator = task_delegator(entry, owner, animas_dir)?;
    if delegator == actor {
        return None;
    }
    queue_task_notice(
        shared_dir,
        actor,
        &delegator,
        task_id,
        action,
        detail,
        Some(owner),
        ts,
    )
}

/// v1 `run_board_action` (`board_actions.py:136-240`).
#[allow(clippy::too_many_arguments)]
pub fn run_board_action(
    store: &Board,
    animas_dir: &Path,
    actor: &str,
    action: &str,
    task_id: &str,
    ttl_seconds: Option<i64>,
    text: Option<&str>,
    owner: Option<&str>,
    override_lease: bool,
) -> std::result::Result<Value, BoardActionError> {
    if !LEASE_ACTIONS.contains(&action) {
        return Err(BoardActionError::new(
            format!("unknown board action: {action}"),
            2,
            None,
        ));
    }
    let matches = if let Some(owner) = owner {
        let matches =
            find_task_matches(store, task_id, Some(owner)).map_err(BoardActionError::from)?;
        if matches.is_empty() {
            return Err(BoardActionError::new(
                format!("task not found: {task_id}"),
                1,
                None,
            ));
        }
        if matches.len() > 1 {
            let owners = matches
                .iter()
                .map(|item| {
                    format!(
                        "{}/{}",
                        item.get("anima").map(py_str).unwrap_or_default(),
                        item.get("task_id").map(py_str).unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(BoardActionError::new(
                format!("task ID is ambiguous ({owners}); use task show ID --anima OWNER"),
                2,
                None,
            ));
        }
        matches
    } else {
        vec![resolve_task(store, task_id)?]
    };
    let match_item = &matches[0];
    let owner = match_item.get("anima").map(py_str).unwrap_or_default();
    let canonical_id = match_item.get("task_id").map(py_str).unwrap_or_default();
    let entry = match_item.get("entry").cloned().unwrap_or(Value::Null);
    let entry_status = entry.get("status").map(py_str).unwrap_or_default();

    if action == "claim" {
        let Some(ttl) = ttl_seconds.filter(|ttl| *ttl > 0) else {
            return Err(BoardActionError::new("TTL must be greater than 0", 2, None));
        };
        if !ACTIVE_STATUSES.contains(&entry_status.as_str()) {
            return Err(BoardActionError::new(
                format!("task is not active: {task_id}"),
                1,
                None,
            ));
        }
        let lease = store
            .acquire_lease(&owner, &canonical_id, actor, ttl)
            .map_err(BoardActionError::from)?;
        let Some(lease) = lease else {
            let current = store
                .get_lease(&owner, &canonical_id)
                .map_err(BoardActionError::from)?;
            let holder = current
                .as_ref()
                .and_then(|v| v.get("holder"))
                .map(py_str)
                .unwrap_or_else(|| "another actor".into());
            let expiry = current
                .as_ref()
                .and_then(|v| v.get("expires_at"))
                .map(py_str)
                .map(|expires| format!(" until {expires}"))
                .unwrap_or_default();
            let payload_map = {
                let mut p = Map::new();
                p.insert("ok".into(), Value::Bool(false));
                p.insert("lease".into(), current.unwrap_or(Value::Null));
                p
            };
            return Err(BoardActionError::new(
                format!("Lease held by {holder}{expiry}"),
                2,
                Some(Value::Object(payload_map)),
            ));
        };
        let expires_at = lease.get("expires_at").map(py_str).unwrap_or_default();
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("lease".into(), lease);
        out.insert(
            "message".into(),
            Value::String(format!(
                "Lease acquired for {owner}/{canonical_id} until {expires_at}"
            )),
        );
        return Ok(Value::Object(out));
    }

    if action == "release" {
        let released = store
            .release_lease(&owner, &canonical_id, actor)
            .map_err(BoardActionError::from)?;
        if !released {
            let mut payload = Map::new();
            payload.insert("ok".into(), Value::Bool(false));
            payload.insert("owner".into(), Value::String(owner.clone()));
            payload.insert("task_id".into(), Value::String(canonical_id.clone()));
            return Err(BoardActionError::new(
                format!("No lease held by {actor} for {owner}/{canonical_id}"),
                1,
                Some(Value::Object(payload)),
            ));
        }
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("owner".into(), Value::String(owner.clone()));
        out.insert("task_id".into(), Value::String(canonical_id.clone()));
        out.insert(
            "message".into(),
            Value::String(format!("Lease released for {owner}/{canonical_id}")),
        );
        return Ok(Value::Object(out));
    }

    if entry_status == "done" || entry_status == "cancelled" {
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        out.insert("unchanged".into(), Value::Bool(true));
        out.insert("owner".into(), Value::String(owner.clone()));
        out.insert("task_id".into(), Value::String(canonical_id.clone()));
        out.insert("status".into(), Value::String(entry_status.clone()));
        out.insert(
            "message".into(),
            Value::String(format!("Task is already {entry_status}; unchanged")),
        );
        return Ok(Value::Object(out));
    }

    if !override_lease {
        let lease = store
            .get_lease(&owner, &canonical_id)
            .map_err(BoardActionError::from)?;
        if let Some(lease) = &lease {
            let holder = lease.get("holder").map(py_str).unwrap_or_default();
            if holder != actor {
                let expires_at = lease.get("expires_at").map(py_str).unwrap_or_default();
                return Err(BoardActionError::new(
                    format!("task is leased by {holder} until {expires_at}"),
                    2,
                    None,
                ));
            }
        }
        if actor != owner && lease.is_none() {
            return Err(BoardActionError::new(
                "claim a lease before changing another anima's task",
                2,
                None,
            ));
        }
    }
    let text_raw = text.unwrap_or("");
    if text_raw.trim().is_empty() {
        return Err(BoardActionError::new(
            "note/reason must not be empty",
            2,
            None,
        ));
    }

    let manager =
        TaskQueueManager::new(animas_dir.join(&owner), false).map_err(BoardActionError::from)?;
    let existing_notes = entry
        .get("meta")
        .and_then(|meta| meta.get("notes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut notes = existing_notes;
    let mut note = Map::new();
    note.insert("ts".into(), Value::String(format_iso_utc(&Utc::now())));
    note.insert("by".into(), Value::String(actor.to_string()));
    note.insert("text".into(), Value::String(text_raw.to_string()));
    notes.push(Value::Object(note));
    let mut meta_patch = Map::new();
    meta_patch.insert("notes".into(), Value::Array(notes));
    let mut updated = manager
        .update_meta(&canonical_id, &meta_patch, None)
        .map_err(BoardActionError::from)?;
    if updated.is_none() {
        return Err(BoardActionError::new(
            format!("task not found: {canonical_id}"),
            1,
            None,
        ));
    }
    if action == "done" || action == "cancel" {
        let status = if action == "done" {
            "done"
        } else {
            "cancelled"
        };
        updated = manager
            .update_status(&canonical_id, status, None)
            .map_err(BoardActionError::from)?;
        if updated.is_none() {
            return Err(BoardActionError::new(
                format!("failed to update task status: {canonical_id}"),
                3,
                None,
            ));
        }
    }
    let Some(updated) = updated else {
        return Err(BoardActionError::new(
            format!("task not found: {canonical_id}"),
            1,
            None,
        ));
    };
    let lease = store
        .get_lease(&owner, &canonical_id)
        .map_err(BoardActionError::from)?;
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    out.insert("owner".into(), Value::String(owner.clone()));
    out.insert("task_id".into(), Value::String(canonical_id.clone()));
    out.insert("status".into(), Value::String(updated.status.clone()));
    out.insert("note".into(), Value::String(text_raw.to_string()));
    out.insert("lease".into(), lease.unwrap_or(Value::Null));
    out.insert(
        "message".into(),
        Value::String(format!(
            "Task {owner}/{canonical_id} {action} recorded (status: {})",
            updated.status
        )),
    );
    let shared_dir = store
        .database_path()
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let ts = format_iso_utc(&Utc::now());
    let mut warnings: Vec<String> = Vec::new();
    if let Some(warning) = notify_task_owner(
        shared_dir,
        actor,
        &owner,
        &canonical_id,
        action,
        text_raw,
        &ts,
    ) {
        warnings.push(warning);
    }
    if (action == "done" || action == "cancel")
        && let Some(warning) = notify_task_delegator(
            shared_dir,
            animas_dir,
            actor,
            &owner,
            &entry,
            &canonical_id,
            action,
            text_raw,
            &ts,
        )
    {
        warnings.push(warning);
    }
    if !warnings.is_empty() {
        out.insert("warning".into(), Value::String(warnings.join("; ")));
    }
    Ok(Value::Object(out))
}
