//! Unified TaskBoard view derived from canonical rows (`core/tasks/board/view.py`
//! and `TaskStore.board_rows` / `history_rows` in `tasks.py:622-754`).
use crate::rt::board::store::Board;
use crate::rt::board::util::{parse_iso_offset, parse_json, py_str, py_truthy, row_to_value};
use anyhow::{Result, anyhow};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoardColumn {
    Todo,
    Running,
    Waiting,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BoardRow {
    pub anima_name: String,
    pub task_id: String,
    pub canonical_task_id: String,
    pub assignee: Option<String>,
    pub source: Option<String>,
    pub summary: Option<String>,
    pub original_instruction: Option<String>,
    pub queue_status: String,
    pub relay_chain: Vec<String>,
    pub meta: Value,
    pub updated_at: String,
    pub column: BoardColumn,
    pub visibility: String,
    pub readiness: Option<String>,
    pub blocked_by: Vec<String>,
    pub waiting: bool,
    pub delegated_by: Option<String>,
    pub lease: Option<Value>,
}

/// v1 `require_task_store_ready` (`readiness.py:9-31`): reject populated legacy
/// task state until the owner has an explicit `task_imports` marker.
pub fn require_task_store_ready(anima_dir: &std::path::Path) -> Result<()> {
    use crate::rt::board::store::task_database_path;
    use rusqlite::params;

    let anima = anima_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid anima directory"))?;
    let database = task_database_path(anima_dir);
    let mut imported = false;
    if database.is_file() {
        let db = crate::rt::board::schema::connect(&database, true)?;
        let has_table: Option<i64> = db
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='task_imports'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if has_table.is_some() {
            let marker: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM task_imports WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()?;
            imported = marker.is_some();
        }
    }
    if imported {
        return Ok(());
    }
    let state = anima_dir.join("state");
    let mut has_legacy = false;
    for name in ["task_queue.jsonl", "task_queue_archive.jsonl"] {
        let path = state.join(name);
        if path.is_file() && !std::fs::read_to_string(&path)?.trim().is_empty() {
            has_legacy = true;
            break;
        }
    }
    if !has_legacy {
        let pending = state.join("pending");
        if pending.is_dir() {
            let mut stack = vec![pending];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir)? {
                    let entry = entry?;
                    let path = entry.path();
                    let file_type = entry.file_type()?;
                    if file_type.is_dir() {
                        stack.push(path);
                    } else if path.extension().and_then(|s| s.to_str()) == Some("json")
                        && entry.metadata()?.len() > 0
                    {
                        has_legacy = true;
                        break;
                    }
                }
                if has_legacy {
                    break;
                }
            }
        }
    }
    if has_legacy {
        anyhow::bail!(crate::rt::assets::t(
            "task_store.migration_required",
            &[("name", anima)]
        ));
    }
    Ok(())
}

fn field_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).filter(|v| !v.is_null()).map(py_str)
}

fn field_bool(obj: &Map<String, Value>, key: &str) -> bool {
    obj.get(key).is_some_and(py_truthy)
}

pub(crate) fn readiness(row: &Value) -> Option<String> {
    let obj = row.as_object()?;
    if field_bool(obj, "waiting") || obj.get("status").and_then(Value::as_str) == Some("delegated")
    {
        return Some("delegated".to_string());
    }
    if obj.get("status").and_then(Value::as_str) != Some("pending") {
        return None;
    }
    let wait = obj
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("waiting_for"));
    if let Some(Value::Object(wait_obj)) = wait {
        if wait_obj.get("kind").and_then(Value::as_str) == Some("message") {
            return Some("message".to_string());
        }
        if field_bool(obj, "wake_kind") {
            return Some(if field_bool(obj, "executable") {
                "automatic".into()
            } else {
                "blocked".into()
            });
        }
        return Some(
            if wait_obj.get("kind").and_then(Value::as_str) == Some("external") {
                "external".into()
            } else {
                "blocked".into()
            },
        );
    }
    let blocked_by = obj.get("blocked_by").and_then(Value::as_array);
    if blocked_by.is_some_and(|a| !a.is_empty()) {
        return Some(if field_bool(obj, "ready") {
            "automatic".into()
        } else {
            "blocked".into()
        });
    }
    if !field_bool(obj, "executable") {
        return Some("backlog".into());
    }
    Some(if field_bool(obj, "ready") {
        "ready".into()
    } else {
        "blocked".into()
    })
}

pub(crate) fn status_to_column(status: &str, waiting: bool) -> BoardColumn {
    if waiting {
        BoardColumn::Waiting
    } else if status == "pending" {
        BoardColumn::Todo
    } else if status == "in_progress" {
        BoardColumn::Running
    } else {
        BoardColumn::Done
    }
}

fn column_rank(column: BoardColumn) -> u8 {
    match column {
        BoardColumn::Todo => 0,
        BoardColumn::Running => 1,
        BoardColumn::Waiting => 2,
        BoardColumn::Done => 3,
    }
}

/// Python-ish `str(value)` for q filtering's waiting_for representation.
pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{s}'"),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("'{k}': {}", py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub(crate) fn dependencies_from_value(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let list = match value {
        Value::Array(items) => items.clone(),
        Value::String(text) if text.is_empty() => Vec::new(),
        Value::String(text) => match parse_json(text)? {
            Value::Array(items) => items,
            other => vec![other],
        },
        other => vec![other.clone()],
    };
    Ok(list.iter().map(py_str).collect())
}

impl Board {
    /// v1 `board_rows` (`tasks.py:622-712`).
    pub fn board_rows(
        &self,
        anima: Option<&str>,
        viewer: Option<&str>,
        all_viewers: bool,
    ) -> Result<Vec<Value>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        let now = self.now_utc();
        self.with_read(|db| {
            let mut where_clause = String::from(
                "WHERE t.archived=0 AND json_extract(t.entry_json,'$.status') IN ('pending','in_progress','delegated')",
            );
            let mut params_vec: Vec<String> = Vec::new();
            if let Some(anima) = anima {
                where_clause.push_str(" AND t.anima=?");
                params_vec.push(anima.to_string());
            }
            let query = format!(
                "SELECT t.anima,t.task_id,t.entry_json,t.ready,t.input_json IS NOT NULL AS executable, \
                 json_extract(t.input_json,'$.depends_on') AS dependencies, w.kind AS wake_kind, \
                 a.started_at,a.ended_at,a.stop_kind \
                 FROM tasks t LEFT JOIN task_waits w ON w.anima=t.anima AND w.task_id=t.task_id \
                 LEFT JOIN task_attempts a ON a.token=(\
                 SELECT token FROM task_attempts x WHERE x.anima=t.anima AND x.task_id=t.task_id \
                 ORDER BY x.number DESC LIMIT 1) \
                 {where_clause} ORDER BY t.anima,t.task_id"
            );
            let mut rows = Vec::new();
            let mut stmt = db.prepare(&query)?;
            let db_rows = stmt
                .query_map(
                    rusqlite::params_from_iter(params_vec.iter()),
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                            row.get::<_, Option<String>>(8)?,
                            row.get::<_, Option<String>>(9)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for (owner, task_id, raw, ready, executable, dependencies, wake_kind, started, ended, stop) in db_rows {
                let entry = parse_json(&raw)?;
                let obj = entry
                    .as_object()
                    .ok_or_else(|| anyhow!("entry_json must be an object"))?;
                let deps_value = match dependencies.as_deref() {
                    Some(text) if !text.is_empty() => Some(parse_json(text)?),
                    _ => None,
                };
                let deps = dependencies_from_value(deps_value.as_ref())?;
                let blocked = self.unmet_dependencies(db, &owner, &deps)?;
                let mut row = obj.clone();
                row.insert("anima".into(), Value::String(owner.clone()));
                row.insert("canonical_task_id".into(), Value::String(task_id));
                row.insert("waiting".into(), Value::Bool(false));
                row.insert("ready".into(), Value::Bool(ready != 0));
                row.insert("executable".into(), Value::Bool(executable != 0));
                row.insert(
                    "wake_kind".into(),
                    wake_kind.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert(
                    "blocked_by".into(),
                    Value::Array(blocked.into_iter().map(Value::String).collect()),
                );
                row.insert(
                    "started_at".into(),
                    started.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert(
                    "ended_at".into(),
                    ended.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert(
                    "stop_kind".into(),
                    stop.map(Value::String).unwrap_or(Value::Null),
                );
                rows.push(Value::Object(row));
            }
            if viewer.is_some() || all_viewers {
                let where_viewer_sql = if all_viewers { "" } else { "a.viewer=? AND " };
                let alias_params: Vec<String> = if all_viewers {
                    Vec::new()
                } else {
                    vec![viewer.unwrap_or("").to_string()]
                };
                let alias_query = format!(
                    "SELECT a.viewer,a.alias,a.anima,a.task_id,t.entry_json, \
                     x.started_at,x.ended_at,x.stop_kind FROM task_aliases a \
                     JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id \
                     LEFT JOIN task_attempts x ON x.token=(SELECT token FROM task_attempts y \
                     WHERE y.anima=t.anima AND y.task_id=t.task_id ORDER BY y.number DESC LIMIT 1) \
                     WHERE {where_viewer_sql}t.archived=0 AND \
                     json_extract(t.entry_json,'$.status') IN ('pending','in_progress','delegated') \
                     ORDER BY a.alias"
                );
                let mut alias_stmt = db.prepare(&alias_query)?;
                let alias_rows = alias_stmt
                    .query_map(
                        rusqlite::params_from_iter(alias_params.iter()),
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, String>(4)?,
                                row.get::<_, Option<String>>(5)?,
                                row.get::<_, Option<String>>(6)?,
                                row.get::<_, Option<String>>(7)?,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(alias_stmt);
                for (viewer_name, alias, owner, canonical, raw, started, ended, stop) in alias_rows {
                    let entry = parse_json(&raw)?;
                    let mut row = entry
                        .as_object()
                        .cloned()
                        .ok_or_else(|| anyhow!("entry_json must be an object"))?;
                    row.insert("task_id".into(), Value::String(alias));
                    row.insert("anima".into(), Value::String(owner));
                    row.insert("canonical_task_id".into(), Value::String(canonical));
                    row.insert("alias_viewer".into(), Value::String(viewer_name));
                    row.insert("waiting".into(), Value::Bool(true));
                    row.insert(
                        "started_at".into(),
                        started.map(Value::String).unwrap_or(Value::Null),
                    );
                    row.insert(
                        "ended_at".into(),
                        ended.map(Value::String).unwrap_or(Value::Null),
                    );
                    row.insert(
                        "stop_kind".into(),
                        stop.map(Value::String).unwrap_or(Value::Null),
                    );
                    rows.push(Value::Object(row));
                }
            }
            let mut lease_stmt = db.prepare("SELECT * FROM task_leases")?;
            let lease_rows = lease_stmt
                .query_map([], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(lease_stmt);
            let mut leases: HashMap<(String, String), Value> = HashMap::new();
            for lease in lease_rows {
                let anima_name = lease.get("anima").map(py_str).unwrap_or_default();
                let task_id = lease.get("task_id").map(py_str).unwrap_or_default();
                leases.insert((anima_name, task_id), lease);
            }
            for row in &mut rows {
                let Some(obj) = row.as_object_mut() else {
                    continue;
                };
                let owner = obj.get("anima").map(py_str).unwrap_or_default();
                let canonical = obj.get("canonical_task_id").map(py_str).unwrap_or_default();
                let lease = leases.get(&(owner, canonical)).cloned();
                let expiry_ok = match &lease {
                    Some(lease_obj) => {
                        let expiry = lease_obj
                            .get("expires_at")
                            .map(py_str)
                            .and_then(|s| parse_iso_offset(&s))
                            .map(|dt| dt.with_timezone(&chrono::Utc));
                        expiry.is_some_and(|dt| dt > now)
                    }
                    None => false,
                };
                obj.insert(
                    "lease".into(),
                    if expiry_ok {
                        lease.unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    },
                );
            }
            Ok(rows)
        })
    }

    /// v1 `history_rows` (`tasks.py:714-754`).
    pub fn history_rows(&self, anima: Option<&str>, limit: i64) -> Result<Vec<Value>> {
        if limit <= 0 || !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut where_clause =
                String::from("WHERE json_extract(t.entry_json,'$.status') IN ('done','cancelled')");
            let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(anima) = anima {
                where_clause.push_str(" AND t.anima=?");
                params_vec.push(rusqlite::types::Value::Text(anima.to_string()));
            }
            let query = format!(
                "SELECT t.anima,t.task_id,t.entry_json, \
                 a.started_at,a.ended_at,a.stop_kind \
                 FROM tasks t LEFT JOIN task_attempts a ON a.token=(\
                 SELECT token FROM task_attempts x WHERE x.anima=t.anima AND x.task_id=t.task_id \
                 ORDER BY x.number DESC LIMIT 1) \
                 {where_clause} ORDER BY json_extract(t.entry_json,'$.updated_at') DESC, t.task_id LIMIT ?"
            );
            params_vec.push(rusqlite::types::Value::Integer(limit));
            let mut stmt = db.prepare(&query)?;
            let db_rows = stmt
                .query_map(
                    rusqlite::params_from_iter(params_vec.iter()),
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut rows = Vec::new();
            for (owner, task_id, raw, started, ended, stop) in db_rows {
                let entry = parse_json(&raw)?;
                let mut row = entry
                    .as_object()
                    .cloned()
                    .ok_or_else(|| anyhow!("entry_json must be an object"))?;
                row.insert("anima".into(), Value::String(owner));
                row.insert("canonical_task_id".into(), Value::String(task_id));
                row.insert("waiting".into(), Value::Bool(false));
                row.insert(
                    "started_at".into(),
                    started.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert(
                    "ended_at".into(),
                    ended.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert(
                    "stop_kind".into(),
                    stop.map(Value::String).unwrap_or(Value::Null),
                );
                row.insert("lease".into(), Value::Null);
                rows.push(Value::Object(row));
            }
            Ok(rows)
        })
    }

    /// v1 `list_board` (`view.py:57-137`).
    pub fn list_board(
        &self,
        owner: Option<&str>,
        viewer: Option<&str>,
        all_viewers: bool,
        history_limit: i64,
        q: Option<&str>,
    ) -> Result<Vec<BoardRow>> {
        let mut rows = self.board_rows(owner, viewer, all_viewers)?;
        if history_limit > 0 {
            rows.extend(self.history_rows(owner, history_limit)?);
        }
        let mut board: Vec<BoardRow> = Vec::new();
        for row in rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let status = obj
                .get("status")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_else(|| "pending".into());
            let waiting = field_bool(obj, "waiting");
            let readiness_value = readiness(&row);
            let column_waiting = !matches!(
                readiness_value.as_deref(),
                None | Some("ready") | Some("backlog")
            );
            let relay_chain = obj
                .get("relay_chain")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(py_str).collect())
                .unwrap_or_default();
            let meta = obj
                .get("meta")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            let blocked_by = obj
                .get("blocked_by")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(py_str).collect())
                .unwrap_or_default();
            let lease = obj.get("lease").cloned().filter(|v| !v.is_null());
            let delegated_by = if waiting {
                field_string(obj, "alias_viewer")
            } else {
                None
            };
            board.push(BoardRow {
                anima_name: field_string(obj, "anima").unwrap_or_default(),
                task_id: obj
                    .get("task_id")
                    .filter(|v| py_truthy(v))
                    .map(py_str)
                    .or_else(|| field_string(obj, "canonical_task_id"))
                    .unwrap_or_default(),
                canonical_task_id: field_string(obj, "canonical_task_id").unwrap_or_default(),
                assignee: field_string(obj, "assignee"),
                source: field_string(obj, "source"),
                summary: field_string(obj, "summary"),
                original_instruction: field_string(obj, "original_instruction"),
                queue_status: status.clone(),
                relay_chain,
                meta,
                updated_at: field_string(obj, "updated_at").unwrap_or_default(),
                column: status_to_column(&status, column_waiting),
                visibility: if status == "done" || status == "cancelled" {
                    "archived".into()
                } else {
                    "active".into()
                },
                readiness: readiness_value,
                blocked_by,
                waiting,
                delegated_by,
                lease,
            });
        }
        if let Some(q) = q.filter(|q| !q.is_empty()) {
            let needle = q.to_lowercase();
            board.retain(|row| {
                let meta_wait = row
                    .meta
                    .as_object()
                    .and_then(|m| m.get("waiting_for"))
                    .filter(|v| py_truthy(v))
                    .map(py_repr)
                    .unwrap_or_default();
                let texts = [
                    row.task_id.clone(),
                    row.canonical_task_id.clone(),
                    row.summary.clone().unwrap_or_default(),
                    row.original_instruction.clone().unwrap_or_default(),
                    meta_wait,
                ];
                texts
                    .iter()
                    .any(|text| text.to_lowercase().contains(&needle))
                    || row
                        .blocked_by
                        .iter()
                        .any(|text| text.to_lowercase().contains(&needle))
            });
        }
        let (mut done_rows, mut active_rows): (Vec<BoardRow>, Vec<BoardRow>) = board
            .into_iter()
            .partition(|row| matches!(row.column, BoardColumn::Done));
        active_rows.sort_by(|a, b| {
            (
                column_rank(a.column),
                if a.source.as_deref() == Some("human") {
                    0
                } else {
                    1
                },
                a.updated_at.clone(),
            )
                .cmp(&(
                    column_rank(b.column),
                    if b.source.as_deref() == Some("human") {
                        0
                    } else {
                        1
                    },
                    b.updated_at.clone(),
                ))
        });
        done_rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        active_rows.extend(done_rows);
        Ok(active_rows)
    }

    /// v1 `summarize_board` (`view.py:140-171`).
    pub fn summarize_board(&self, anima_names: &[String]) -> Result<Map<String, Value>> {
        let mut summary = Map::new();
        for key in [
            "pending",
            "in_progress",
            "delegated",
            "total_active",
            "ready",
            "backlog",
            "automatic",
            "external",
            "message",
            "blocked",
        ] {
            summary.insert(key.into(), Value::Number(0.into()));
        }
        let names: HashSet<&str> = anima_names.iter().map(String::as_str).collect();
        for row in self.board_rows(None, None, true)? {
            let Some(obj) = row.as_object() else {
                continue;
            };
            if field_bool(obj, "waiting") {
                let alias_viewer = field_string(obj, "alias_viewer");
                if alias_viewer
                    .as_deref()
                    .is_some_and(|name| names.contains(name))
                {
                    increment(&mut summary, "delegated");
                }
                continue;
            }
            let owner = field_string(obj, "anima").unwrap_or_default();
            if !names.contains(owner.as_str()) {
                continue;
            }
            match obj.get("status").and_then(Value::as_str) {
                Some("pending") => {
                    increment(&mut summary, "pending");
                    if let Some(key) = readiness(&row) {
                        increment(&mut summary, &key);
                    }
                }
                Some("in_progress") => increment(&mut summary, "in_progress"),
                _ => {}
            }
        }
        let pending = summary.get("pending").and_then(Value::as_i64).unwrap_or(0);
        let in_progress = summary
            .get("in_progress")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        summary.insert(
            "total_active".into(),
            Value::Number((pending + in_progress).into()),
        );
        Ok(summary)
    }
}

fn increment(map: &mut Map<String, Value>, key: &str) {
    let current = map.get(key).and_then(Value::as_i64).unwrap_or(0);
    map.insert(key.to_string(), Value::Number((current + 1).into()));
}
