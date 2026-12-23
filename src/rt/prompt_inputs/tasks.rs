//! Read-only taskboard (SQLite) access matching v1 `TaskStore` and
//! `TaskQueueManager` for prompt-building paths.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::fsutil::parse_timestamp;
use chrono::FixedOffset;

const ACTIVE_STATUSES: [&str; 3] = ["pending", "in_progress", "delegated"];

/// Derive `<data>/shared/taskboard.sqlite3` from an anima directory exactly as
/// v1 `task_database_path` does.
pub fn task_database_path(anima_dir: &Path) -> PathBuf {
    let resolved = fs::canonicalize(anima_dir).unwrap_or_else(|_| anima_dir.to_path_buf());
    let parent = resolved.parent().unwrap_or(&resolved);
    let root = if parent.file_name().and_then(|s| s.to_str()) == Some("animas") {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    root.join("shared").join("taskboard.sqlite3")
}

#[derive(Clone, Debug)]
pub struct Task {
    pub anima: String,
    pub task_id: String,
    pub raw_entry: Value,
    pub status: String,
    pub summary: String,
    pub assignee: String,
    pub source: String,
    pub ts: String,
    pub updated_at: String,
    pub meta: Map<String, Value>,
}

impl Task {
    pub fn meta_get(&self, key: &str) -> Option<&Value> {
        self.meta.get(key)
    }

    pub fn waiting_for(&self) -> Option<&Map<String, Value>> {
        self.meta.get("waiting_for").and_then(|v| v.as_object())
    }

    pub fn delegated_status(&self) -> Option<&str> {
        self.meta.get("delegated_status").and_then(|v| v.as_str())
    }

    pub fn delegated_to(&self) -> Option<&str> {
        self.meta.get("delegated_to").and_then(|v| v.as_str())
    }
}

fn entry_to_task(raw: &Value, owner: &str, visible_id: &str) -> Option<Task> {
    let raw = raw.clone();
    let obj = raw.as_object()?;
    let meta = obj
        .get("meta")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let status = obj
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("pending")
        .to_string();
    let summary = obj
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let assignee = obj
        .get("assignee")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("anima")
        .to_string();
    let ts = obj
        .get("ts")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let updated_at = obj
        .get("updated_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some(Task {
        anima: owner.to_string(),
        task_id: visible_id.to_string(),
        raw_entry: raw,
        status,
        summary,
        assignee,
        source,
        ts,
        updated_at,
        meta,
    })
}

fn visible_entry(raw: &Value, viewer: &str, owner: &str, visible_id: &str) -> Option<Task> {
    let mut value = raw.clone();
    let obj = value.as_object_mut()?;
    if owner != viewer {
        let status = obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("pending")
            .to_string();
        let original_id = obj
            .get("task_id")
            .and_then(|v| v.as_str())
            .unwrap_or(visible_id)
            .to_string();
        let meta = obj
            .entry("meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert("delegated_to".into(), Value::String(owner.to_string()));
            m.insert("delegated_task_id".into(), Value::String(original_id));
            m.insert("delegated_status".into(), Value::String(status.clone()));
        }
        obj.insert("task_id".into(), Value::String(visible_id.to_string()));
        if status == "pending" || status == "in_progress" {
            obj.insert("status".into(), Value::String("delegated".into()));
        }
    }
    entry_to_task(&value, owner, visible_id)
}

fn open_db(anima_dir: &Path) -> Option<Connection> {
    let path = task_database_path(anima_dir);
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(100));
    Some(conn)
}

fn anima_name(anima_dir: &Path) -> String {
    anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string()
}

#[derive(Clone)]
pub struct TaskStore {
    anima_dir: PathBuf,
}

impl TaskStore {
    pub fn new(anima_dir: &Path) -> Self {
        Self {
            anima_dir: anima_dir.to_path_buf(),
        }
    }

    pub fn has_database(&self) -> bool {
        task_database_path(&self.anima_dir).is_file()
    }

    fn resolve(&self, conn: &Connection, anima: &str, task_id: &str) -> (String, String) {
        if let Ok(Some((owner, target))) = conn
            .query_row(
                "SELECT anima, task_id FROM task_aliases WHERE viewer=? AND alias=?",
                params![anima, task_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
        {
            return (owner, target);
        }
        if conn
            .query_row(
                "SELECT 1 FROM tasks WHERE anima=? AND task_id=?",
                params![anima, task_id],
                |_| Ok(1),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
        {
            return (anima.to_string(), task_id.to_string());
        }
        if let Ok(Some(target)) = conn
            .query_row(
                "SELECT task_id FROM task_aliases WHERE anima=? AND alias=?",
                params![anima, task_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
        {
            return (anima.to_string(), target);
        }
        if let Ok(Some((owner, target))) = conn
            .query_row(
                "SELECT anima, task_id FROM task_aliases WHERE viewer=? AND task_id=?",
                params![anima, task_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
        {
            return (owner, target);
        }
        (anima.to_string(), task_id.to_string())
    }

    pub fn get(&self, anima: &str, task_id: &str, include_archived: bool) -> Option<Task> {
        let conn = open_db(&self.anima_dir)?;
        self.get_with_conn(&conn, anima, task_id, include_archived)
    }

    fn get_with_conn(
        &self,
        conn: &Connection,
        anima: &str,
        task_id: &str,
        include_archived: bool,
    ) -> Option<Task> {
        let (owner, resolved) = self.resolve(conn, anima, task_id);
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT entry_json, archived FROM tasks WHERE anima=? AND task_id=?",
                params![owner, resolved],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()?;
        let (raw, archived) = row?;
        if archived != 0 && !include_archived {
            return None;
        }
        let value: Value = serde_json::from_str(&raw).ok()?;
        visible_entry(&value, anima, &owner, task_id)
    }

    pub fn get_task_by_id(&self, anima_dir: &Path, task_id: &str) -> Option<Task> {
        let anima = anima_name(anima_dir);
        let store = Self::new(anima_dir);
        store.get(&anima, task_id, true)
    }

    /// v1 `TaskStore.get_input`.
    pub fn get_input(&self, anima_dir: &Path, task_id: &str) -> Option<Value> {
        let conn = open_db(anima_dir)?;
        let anima = anima_name(anima_dir);
        let (owner, resolved) = self.resolve(&conn, &anima, task_id);
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT input_json FROM tasks WHERE anima=? AND task_id=?",
                params![owner, resolved],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()?;
        let raw = raw??;
        serde_json::from_str(&raw).ok()
    }

    /// v1 `read_selection(anima, ids=None, archived=false)` returning entries
    /// plus executable IDs.
    pub fn read_selection(
        &self,
        anima: &str,
        ids: Option<&[String]>,
        archived: bool,
    ) -> (Vec<Task>, std::collections::HashSet<String>) {
        let Some(conn) = open_db(&self.anima_dir) else {
            return (Vec::new(), std::collections::HashSet::new());
        };
        let mut entries: Vec<Task> = Vec::new();
        let mut keys: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut executable = std::collections::HashSet::new();
        if ids.is_none() {
            let query = if archived {
                "SELECT task_id, entry_json, input_json IS NOT NULL AND archived=0 FROM tasks t WHERE anima=?"
            } else {
                "SELECT task_id, entry_json, input_json IS NOT NULL AND archived=0 FROM tasks t WHERE anima=? AND archived=0"
            };
            let mut stmt = match conn.prepare(query) {
                Ok(s) => s,
                Err(_) => return (entries, executable),
            };
            let rows = stmt.query_map(params![anima], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            });
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    let (key, raw, runnable) = row;
                    if let Ok(value) = serde_json::from_str::<Value>(&raw)
                        && let Some(task) = entry_to_task(&value, anima, &key)
                    {
                        if runnable != 0 {
                            executable.insert(key.clone());
                        }
                        keys.insert(key, entries.len());
                        entries.push(task);
                    }
                }
            }
            let alias_query = if archived {
                "SELECT a.alias, a.anima, t.entry_json FROM task_aliases a JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id WHERE a.viewer=?"
            } else {
                "SELECT a.alias, a.anima, t.entry_json FROM task_aliases a JOIN tasks t ON t.anima=a.anima AND t.task_id=a.task_id WHERE a.viewer=? AND t.archived=0"
            };
            if let Ok(mut stmt) = conn.prepare(alias_query)
                && let Ok(rows) = stmt.query_map(params![anima], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
            {
                for row in rows.flatten() {
                    let (key, owner, raw) = row;
                    if let Ok(value) = serde_json::from_str::<Value>(&raw)
                        && let Some(task) = visible_entry(&value, anima, &owner, &key)
                    {
                        executable.remove(&key);
                        entries.push(task);
                    }
                }
            }
        } else if let Some(ids) = ids {
            for key in ids {
                if let Some(task) = self.get_with_conn(&conn, anima, key, true) {
                    entries.push(task);
                }
            }
        }
        (entries, executable)
    }

    pub fn read_all(&self, anima_dir: &Path, archived: bool) -> Vec<Task> {
        let anima = anima_name(anima_dir);
        self.read_selection(&anima, None, archived).0
    }

    /// v1 `TaskQueueManager.list_tasks`.
    pub fn list_tasks(&self, anima_dir: &Path, status: Option<&str>) -> Vec<Task> {
        let tasks = self.read_all(anima_dir, false);
        match status {
            Some(s) => tasks.into_iter().filter(|t| t.status == s).collect(),
            None => tasks
                .into_iter()
                .filter(|t| ACTIVE_STATUSES.contains(&t.status.as_str()))
                .collect(),
        }
    }

    pub fn get_pending(&self, anima_dir: &Path) -> Vec<Task> {
        self.list_tasks(anima_dir, None)
            .into_iter()
            .filter(|t| t.status != "delegated")
            .collect()
    }

    /// v1 `TaskStore.wait_candidates`; with `anima = None` searches all animas.
    pub fn wait_candidates(
        &self,
        kind: &str,
        refs: &std::collections::HashSet<String>,
        anima: Option<&str>,
    ) -> Vec<WaitCandidate> {
        if refs.is_empty() {
            return Vec::new();
        }
        let Some(conn) = open_db(&self.anima_dir) else {
            return Vec::new();
        };
        let mut sql = String::from(
            "SELECT anima,task_id,json_extract(entry_json,'$.meta.waiting_for.ref') AS ref, \
             json_extract(entry_json,'$.meta.waiting_for.pr') AS pr, \
             substr(json_extract(entry_json,'$.summary'),1,80) AS summary \
             FROM tasks WHERE archived=0 AND json_extract(entry_json,'$.status')='pending' \
             AND json_extract(entry_json,'$.meta.waiting_for.kind')=?",
        );
        if anima.is_some() {
            sql.push_str(" AND anima=?");
        }
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<WaitCandidate> {
            Ok(WaitCandidate {
                anima: row.get::<_, String>(0)?,
                task_id: row.get::<_, String>(1)?,
                ref_key: row.get::<_, Option<String>>(2)?,
                pr: row.get::<_, Option<String>>(3)?,
                summary: row.get::<_, Option<String>>(4)?,
            })
        };
        let rows: Vec<WaitCandidate> = if let Some(an) = anima {
            match stmt.query_map(params![kind, an], map_row) {
                Ok(iter) => iter.flatten().collect(),
                Err(_) => return Vec::new(),
            }
        } else {
            match stmt.query_map(params![kind], map_row) {
                Ok(iter) => iter.flatten().collect(),
                Err(_) => return Vec::new(),
            }
        };
        rows.into_iter()
            .filter(|row| {
                if kind == "message" {
                    row.ref_key
                        .as_ref()
                        .map(|r| refs.contains(r))
                        .unwrap_or(false)
                } else if kind == "external" {
                    let key = row.pr.clone().or_else(|| {
                        row.ref_key
                            .as_deref()
                            .and_then(github_wait_key)
                            .map(|s| s.to_string())
                    });
                    key.map(|k| refs.contains(&k)).unwrap_or(false)
                } else {
                    row.ref_key
                        .as_ref()
                        .map(|r| refs.contains(r))
                        .unwrap_or(false)
                }
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct WaitCandidate {
    pub anima: String,
    pub task_id: String,
    pub ref_key: Option<String>,
    pub pr: Option<String>,
    pub summary: Option<String>,
}

/// Resolve one unambiguous GitHub PR identifier in a wait reference.
pub fn github_wait_key(ref_text: &str) -> Option<String> {
    // Matches v1 PR-key extraction: owner/repo#123 or a GitHub PR URL.
    let url_re = regex::Regex::new(r"https?://github\.com/([\w.-]+)/([\w.-]+)/pull/(\d+)").ok()?;
    let owner_repo_re = regex::Regex::new(r"([\w.-]+)/([\w.-]+)#(\d+)").ok()?;
    let mut found: std::collections::HashSet<String> = std::collections::HashSet::new();
    for caps in url_re.captures_iter(ref_text) {
        found.insert(format!(
            "{}/{}#{}",
            &caps[1],
            caps[2].to_ascii_lowercase(),
            &caps[3]
        ));
    }
    for caps in owner_repo_re.captures_iter(ref_text) {
        found.insert(format!(
            "{}/{}#{}",
            &caps[1],
            caps[2].to_ascii_lowercase(),
            &caps[3]
        ));
    }
    if found.len() == 1 {
        found.into_iter().next()
    } else {
        None
    }
}

/// Format waiting target/label matching v1 `core/tasks/waiting.py`.
pub fn waiting_target(waiting_for: &Map<String, Value>, now_offset: FixedOffset) -> String {
    let kind = waiting_for
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let ref_text = waiting_for
        .get("ref")
        .map(|v| v.as_str().unwrap_or("").to_string())
        .unwrap_or_default();
    match kind {
        "task" => crate::rt::assets::t("task_wait.target_task", &[("ref", ref_text.as_str())]),
        "time" => {
            let until = waiting_for
                .get("until")
                .map(|v| v.as_str().unwrap_or("").to_string())
                .unwrap_or_default();
            let label = match parse_timestamp(&until.replace('Z', "+00:00"), now_offset) {
                Some(dt) => dt.format("%m/%d %H:%M").to_string(),
                None => until,
            };
            crate::rt::assets::t("task_wait.target_time", &[("until", label.as_str())])
        }
        "message" => {
            crate::rt::assets::t("task_wait.target_message", &[("ref", ref_text.as_str())])
        }
        "external" => {
            let pr = waiting_for
                .get("pr")
                .map(|v| v.as_str().unwrap_or("").to_string())
                .unwrap_or_default();
            let mut display = ref_text.clone();
            if !pr.is_empty() && github_wait_key(&ref_text).as_deref() != Some(pr.as_str()) {
                display = format!("{pr} · {ref_text}");
            }
            crate::rt::assets::t("task_wait.target_external", &[("ref", display.as_str())])
        }
        _ => String::new(),
    }
}

pub fn waiting_label(waiting_for: &Map<String, Value>, now_offset: FixedOffset) -> Option<String> {
    let kind = waiting_for
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !matches!(kind, "task" | "time" | "message" | "external") {
        return None;
    }
    let target = waiting_target(waiting_for, now_offset);
    Some(crate::rt::assets::t(
        "task_wait.label",
        &[("target", target.as_str())],
    ))
}

/// v1 `is_wakeable`.
pub fn is_wakeable(waiting_for: &Map<String, Value>) -> bool {
    let kind = waiting_for
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if kind == "task" || kind == "time" {
        return true;
    }
    if kind == "external" {
        let ref_text = waiting_for
            .get("ref")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return ref_text.starts_with("job:");
    }
    false
}
