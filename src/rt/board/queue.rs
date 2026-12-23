//! v1 `TaskQueueManager` facade (`core/tasks/queue.py`). Tool/executor-facing
//! API over `Board` for task creation, updates, listing and prompt formatting.
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::{parse_iso_offset, py_str, py_truthy};
use crate::rt::board::view::py_repr;
use crate::rt::board::waits::WaitLog;
use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, TimeZone};
use indexmap::IndexMap;
use rusqlite::Connection;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const VALID_STATUSES: &[&str] = &["pending", "in_progress", "delegated", "done", "cancelled"];
const RETIRED_STATUSES: &[&str] = &["blocked", "failed"];
const ACTIVE_STATUSES: &[&str] = &["pending", "in_progress", "delegated"];
const VALID_SOURCES: &[&str] = &["human", "anima"];
const STALE_TASK_THRESHOLD_SEC: f64 = 1800.0;

/// v1 `normalize_task_queue_fields` (`queue.py:38-49`).
pub fn normalize_task_queue_fields(
    original_instruction: &Value,
    assignee: &Value,
    summary: Option<&Value>,
) -> Result<(String, String, String)> {
    let instruction = match original_instruction {
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => bail!("original_instruction is required"),
    };
    let assignee = match assignee {
        Value::String(s) if !s.is_empty() => s.clone(),
        _ => bail!("assignee is required"),
    };
    let summary = match summary {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => bail!("summary must be a string"),
    };
    let summary = match summary {
        Some(s) if !s.is_empty() => s,
        _ => instruction.chars().take(100).collect(),
    };
    Ok((instruction, assignee, summary))
}

fn chars_prefix(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn parse_aware_updated_at(text: &str, local_offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_tz = trimmed
        .chars()
        .skip(10)
        .any(|c| c == '+' || c == '-' || c == 'Z' || c == 'z');
    if has_tz {
        parse_iso_offset(trimmed)
    } else {
        let dummy = local_offset
            .from_utc_datetime(&chrono::DateTime::<chrono::Utc>::UNIX_EPOCH.naive_utc());
        parse_iso_offset(&format!("{trimmed}{}", dummy.format("%:z")))
    }
}

fn elapsed_seconds(
    updated_at: &str,
    now: DateTime<FixedOffset>,
    local_offset: FixedOffset,
) -> Option<f64> {
    let updated = parse_aware_updated_at(updated_at, local_offset)?;
    let delta = now.with_timezone(&chrono::Utc) - updated.with_timezone(&chrono::Utc);
    Some(
        delta
            .num_microseconds()
            .map(|us| us as f64 / 1_000_000.0)
            .unwrap_or_else(|| delta.num_seconds() as f64),
    )
}

fn format_elapsed_from_sec(elapsed_sec: Option<f64>) -> String {
    let Some(sec) = elapsed_sec else {
        return String::new();
    };
    if sec < 0.0 {
        return String::new();
    }
    let minutes = (sec / 60.0) as i64;
    if minutes < 60 {
        let minutes = minutes.to_string();
        return crate::rt::assets::t(
            "task_queue.elapsed_minutes",
            &[("minutes", minutes.as_str())],
        );
    }
    let hours = minutes / 60;
    let remaining_min = minutes % 60;
    if remaining_min != 0 {
        let hours = hours.to_string();
        let remaining_min = remaining_min.to_string();
        return crate::rt::assets::t(
            "task_queue.elapsed_hours_min",
            &[
                ("hours", hours.as_str()),
                ("remaining_min", remaining_min.as_str()),
            ],
        );
    }
    let hours = hours.to_string();
    crate::rt::assets::t("task_queue.elapsed_hours", &[("hours", hours.as_str())])
}

/// Revision tuple used to validate a `TaskListSnapshot` (`queue.py:324-334`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskListRevision {
    pub anima_dir: PathBuf,
    pub session: String,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

/// v1 `TaskListSnapshot` (`queue.py:87-100`).
#[derive(Debug, Clone)]
pub struct TaskListSnapshot {
    pub entries: IndexMap<String, TaskEntry>,
    pub executable: HashSet<String>,
    pub complete: bool,
    pub revision: Option<TaskListRevision>,
}

impl TaskListSnapshot {
    pub fn mark_executability(&self, items: &mut [Value]) {
        for item in items {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if status != "pending" && status != "in_progress" {
                continue;
            }
            let task_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
            let executable = self.executable.contains(task_id);
            obj.insert("executable".into(), Value::Bool(executable));
            if !executable {
                obj.insert(
                    "executable_note".into(),
                    Value::String(
                        "This is a backlog task without execution input. Submit it once when ready to execute."
                            .into(),
                    ),
                );
            }
        }
    }
}

/// Stable task API over one durable task/attempt store (`queue.py:105`).
pub struct TaskQueueManager {
    pub anima_dir: PathBuf,
    pub store: Board,
}

impl TaskQueueManager {
    pub fn new(anima_dir: impl AsRef<Path>, read_only: bool) -> Result<Self> {
        let anima_dir = anima_dir.as_ref().to_path_buf();
        let store = Board::open_anima_with(&anima_dir, read_only)?;
        Ok(Self { anima_dir, store })
    }

    /// Construct with an injected `Board` (used by deterministic tests).
    pub fn with_board(anima_dir: impl AsRef<Path>, store: Board) -> Self {
        Self {
            anima_dir: anima_dir.as_ref().to_path_buf(),
            store,
        }
    }

    pub fn queue_path(&self) -> PathBuf {
        self.anima_dir.join("state").join("task_queue.jsonl")
    }

    pub fn archive_path(&self) -> PathBuf {
        self.queue_path().with_file_name("task_queue_archive.jsonl")
    }

    fn anima_name(&self) -> String {
        self.anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string()
    }

    /// v1 `assert_task_update_owner` (`queue.py:123-128`).
    pub fn assert_task_update_owner(
        &self,
        task_id: &str,
        status: &str,
    ) -> Result<Option<(String, String)>> {
        let target = self.store.alias_target(&self.anima_name(), task_id)?;
        if let Some((owner, _)) = &target
            && status != "cancelled"
        {
            bail!("Task is owned by {owner}");
        }
        Ok(target)
    }

    pub(crate) fn assert_task_update_owner_conn(
        &self,
        db: &Connection,
        task_id: &str,
        status: &str,
    ) -> Result<Option<(String, String)>> {
        let target = self
            .store
            .alias_target_conn(db, &self.anima_name(), task_id)?;
        if let Some((owner, _)) = &target
            && status != "cancelled"
        {
            bail!("Task is owned by {owner}");
        }
        Ok(target)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_entry(
        &self,
        source: &str,
        original_instruction: &str,
        assignee: &str,
        summary: &str,
        relay_chain: Option<&[String]>,
        task_id: Option<&str>,
        meta: Option<&Map<String, Value>>,
        status: &str,
    ) -> Result<TaskEntry> {
        if !VALID_SOURCES.contains(&source) {
            bail!(
                "Invalid source: {} (must be 'human' or 'anima')",
                py_repr(&Value::String(source.into()))
            );
        }
        if status != "pending" && status != "in_progress" {
            bail!(
                "Invalid status: {} (must be 'pending' or 'in_progress')",
                py_repr(&Value::String(status.into()))
            );
        }
        let now = self.store.now_iso();
        let task_id = task_id
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
        Ok(TaskEntry {
            task_id,
            ts: now.clone(),
            source: source.to_string(),
            original_instruction: original_instruction.to_string(),
            assignee: assignee.to_string(),
            status: status.to_string(),
            summary: summary.to_string(),
            relay_chain: relay_chain.map(|s| s.to_vec()).unwrap_or_default(),
            updated_at: now,
            meta: meta.cloned().unwrap_or_default(),
            extra: Map::new(),
        })
    }

    /// v1 `_build_task_entry` / `add_task` (`queue.py:162-249`).
    #[allow(clippy::too_many_arguments)]
    pub fn add_task(
        &self,
        source: &str,
        original_instruction: &str,
        assignee: &str,
        summary: &str,
        relay_chain: Option<&[String]>,
        task_id: Option<&str>,
        meta: Option<&Map<String, Value>>,
        status: &str,
    ) -> Result<TaskEntry> {
        let entry = self.build_entry(
            source,
            original_instruction,
            assignee,
            summary,
            relay_chain,
            task_id,
            meta,
            status,
        )?;
        let value = serde_json::to_value(&entry)?;
        let event = value
            .as_object()
            .ok_or_else(|| anyhow!("entry must serialize to an object"))?;
        self.store.apply(&self.anima_name(), event)?;
        Ok(entry)
    }

    /// v1 `submit` (`queue.py:130-146`).
    pub fn submit(
        &self,
        payload: &Map<String, Value>,
        source: &str,
        meta: Option<&Map<String, Value>>,
        resume: bool,
    ) -> Result<TaskEntry> {
        let task_id_value = payload
            .get("task_id")
            .ok_or_else(|| anyhow!("task_id is required"))?;
        let task_id = py_str(task_id_value);
        let description = payload.get("description").map(py_str).unwrap_or_default();
        let title = payload
            .get("title")
            .map(py_str)
            .unwrap_or_else(|| task_id.clone());
        let relay_chain = relay_chain_from_value(payload.get("relay_chain"));
        let mut entry_meta = Map::new();
        entry_meta.insert("executor".into(), Value::String("taskexec".into()));
        if let Some(meta) = meta {
            for (k, v) in meta {
                entry_meta.insert(k.clone(), v.clone());
            }
        }
        let anima = self.anima_name();
        let entry = self.build_entry(
            source,
            &description,
            &anima,
            &title,
            Some(&relay_chain),
            Some(&task_id),
            Some(&entry_meta),
            "pending",
        )?;
        self.store.submit(&anima, entry, payload, resume)?;
        self.store
            .get(&anima, &task_id, true)?
            .ok_or_else(|| anyhow!("{task_id}"))
    }

    fn event_for_update(
        &self,
        task_id: &str,
        status: Option<&str>,
        summary: Option<&str>,
        meta_patch: Option<&Map<String, Value>>,
    ) -> Map<String, Value> {
        let mut event = Map::new();
        event.insert("task_id".into(), Value::String(task_id.to_string()));
        event.insert("_event".into(), Value::String("update".into()));
        event.insert("updated_at".into(), Value::String(self.store.now_iso()));
        if let Some(status) = status {
            event.insert("status".into(), Value::String(status.to_string()));
        }
        if let Some(summary) = summary {
            event.insert("summary".into(), Value::String(summary.to_string()));
        }
        if let Some(meta) = meta_patch {
            event.insert("meta".into(), Value::Object(meta.clone()));
        }
        event
    }

    /// v1 `update` (`queue.py:265-283`): all fields once inside one transaction.
    pub fn update(
        &self,
        task_id: &str,
        status: Option<&str>,
        summary: Option<&str>,
        meta_patch: Option<&Map<String, Value>>,
    ) -> Result<Option<TaskEntry>> {
        self.store
            .with_write(|db, logs| self.update_conn(db, logs, task_id, status, summary, meta_patch))
    }

    pub(crate) fn update_conn(
        &self,
        db: &Connection,
        logs: &mut Vec<WaitLog>,
        task_id: &str,
        status: Option<&str>,
        summary: Option<&str>,
        meta_patch: Option<&Map<String, Value>>,
    ) -> Result<Option<TaskEntry>> {
        if let Some(status) = status {
            if RETIRED_STATUSES.contains(&status) {
                bail!(
                    "Status {} was retired: use 'cancelled' and message the requester with the reason.",
                    py_repr(&Value::String(status.into()))
                );
            }
            if !VALID_STATUSES.contains(&status) {
                return Ok(None);
            }
        }
        self.assert_task_update_owner_conn(db, task_id, status.unwrap_or(""))?;
        let event = self.event_for_update(task_id, status, summary, meta_patch);
        self.store.apply_conn(db, logs, &self.anima_name(), &event)
    }

    pub fn update_status(
        &self,
        task_id: &str,
        status: &str,
        summary: Option<&str>,
    ) -> Result<Option<TaskEntry>> {
        self.update(task_id, Some(status), summary, None)
    }

    pub fn update_meta(
        &self,
        task_id: &str,
        meta_patch: &Map<String, Value>,
        summary: Option<&str>,
    ) -> Result<Option<TaskEntry>> {
        self.update(task_id, None, summary, Some(meta_patch))
    }

    pub(crate) fn update_meta_conn(
        &self,
        db: &Connection,
        logs: &mut Vec<WaitLog>,
        task_id: &str,
        meta_patch: &Map<String, Value>,
        summary: Option<&str>,
    ) -> Result<Option<TaskEntry>> {
        self.update_conn(db, logs, task_id, None, summary, Some(meta_patch))
    }

    fn ordered_all(&self, archived: bool) -> Result<Vec<TaskEntry>> {
        Ok(self
            .store
            .read_ordered(&self.anima_name(), archived)?
            .into_iter()
            .map(|(_, entry)| entry)
            .collect())
    }

    /// v1 `_load_all` (`queue.py:298-307`), with host read fallback.
    pub fn load_all(&self, include_archived: bool) -> Result<Vec<TaskEntry>> {
        match self.ordered_all(include_archived) {
            Ok(entries) => Ok(entries),
            Err(err) if crate::rt::board::dispatch::is_task_storage_unavailable(&err) => {
                let entries = crate::rt::mcp::tasks_host::read_tasks_via_server(
                    &self.anima_dir,
                    include_archived,
                    None,
                )?;
                Ok(entries.values().cloned().collect())
            }
            Err(err) => Err(err),
        }
    }

    /// v1 `load_active_tasks` (`queue.py:285-291`).
    pub fn load_active_tasks(&self) -> Result<HashMap<String, TaskEntry>> {
        let mut active = HashMap::new();
        for entry in self.load_all(false)? {
            if ACTIVE_STATUSES.contains(&entry.status.as_str()) {
                active.insert(entry.task_id.clone(), entry);
            }
        }
        Ok(active)
    }

    /// v1 `get_pending` (`queue.py:309-311`).
    pub fn get_pending(&self) -> Result<Vec<TaskEntry>> {
        Ok(self
            .list_tasks(None)?
            .into_iter()
            .filter(|t| t.status != "delegated")
            .collect())
    }

    /// v1 `list_tasks` (`queue.py:313-322`).
    pub fn list_tasks(&self, status: Option<&str>) -> Result<Vec<TaskEntry>> {
        let tasks = self.load_all(false)?;
        if let Some(status) = status
            && !status.is_empty()
        {
            return Ok(tasks.into_iter().filter(|t| t.status == status).collect());
        }
        Ok(tasks
            .into_iter()
            .filter(|t| ACTIVE_STATUSES.contains(&t.status.as_str()))
            .collect())
    }

    /// v1 `_list_revision` (`queue.py:324-334`).
    fn list_revision(&self, session: &str) -> Option<TaskListRevision> {
        let path = self.store.database_path();
        if session.is_empty() {
            return None;
        }
        for suffix in ["-journal", "-wal"] {
            let mut side = path.as_os_str().to_os_string();
            side.push(suffix);
            if PathBuf::from(side).exists() {
                return None;
            }
        }
        let meta = std::fs::metadata(path).ok()?;
        let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
        let ctime_ns = meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128;
        Some(TaskListRevision {
            anima_dir: self.anima_dir.clone(),
            session: session.to_string(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns,
            ctime_ns,
        })
    }

    /// v1 `list_for_tool` (`queue.py:336-364`), without server permission fallback.
    pub fn list_for_tool(
        &self,
        ids: Option<&[String]>,
        session: &str,
        previous: Option<&TaskListSnapshot>,
    ) -> Result<TaskListSnapshot> {
        let mut revision = self.list_revision(session);
        let mut previous = previous;
        if revision.is_none()
            || previous.is_none()
            || previous.map(|p| p.revision.as_ref()) != Some(revision.as_ref())
        {
            previous = None;
        }
        let ids_vec = ids.map(|s| s.to_vec());
        let mut missing = ids_vec.clone();
        if let Some(prev) = previous {
            if ids.is_none() && prev.complete {
                return Ok(prev.clone());
            }
            if let Some(ids) = ids {
                missing = Some(
                    ids.iter()
                        .filter(|key| !prev.entries.contains_key(*key))
                        .cloned()
                        .collect(),
                );
                if missing.as_ref().is_some_and(|m| m.is_empty()) {
                    return Ok(prev.clone());
                }
            }
        }
        let (mut entries, mut executable) =
            match self
                .store
                .read_selection(&self.anima_name(), missing.as_deref(), false)
            {
                Ok(result) => result,
                Err(err) if crate::rt::board::dispatch::is_task_storage_unavailable(&err) => {
                    let (entries, executable) =
                        crate::rt::mcp::tasks_host::read_selection_via_server(
                            &self.anima_dir,
                            ids,
                        )?;
                    return Ok(TaskListSnapshot {
                        entries,
                        executable,
                        complete: ids.is_none(),
                        revision: None,
                    });
                }
                Err(err) => return Err(err),
            };
        if revision != self.list_revision(session) {
            if missing != ids_vec {
                let (all_entries, all_executable) =
                    self.store
                        .read_selection(&self.anima_name(), ids_vec.as_deref(), false)?;
                entries = all_entries;
                executable = all_executable;
            }
            revision = None;
        } else if let Some(prev) = previous
            && ids.is_some()
        {
            let mut merged = indexmap::IndexMap::new();
            for (key, value) in &prev.entries {
                merged.insert(key.clone(), value.clone());
            }
            for (key, value) in entries {
                merged.insert(key, value);
            }
            entries = merged;
            executable.extend(prev.executable.iter().cloned());
        }
        Ok(TaskListSnapshot {
            entries,
            executable,
            complete: ids.is_none(),
            revision,
        })
    }

    /// v1 `get_delegated_tasks` (`queue.py:366-367`).
    pub fn get_delegated_tasks(&self) -> Result<Vec<TaskEntry>> {
        self.list_tasks(Some("delegated"))
    }

    /// v1 `get_task_by_id` (`queue.py:369-380`), with host read fallback.
    pub fn get_task_by_id(&self, task_id: &str) -> Result<Option<TaskEntry>> {
        match self.store.get(&self.anima_name(), task_id, true) {
            Ok(entry) => Ok(entry),
            Err(err) if crate::rt::board::dispatch::is_task_storage_unavailable(&err) => {
                Ok(crate::rt::mcp::tasks_host::read_tasks_via_server(
                    &self.anima_dir,
                    true,
                    Some(task_id),
                )?
                .get(task_id)
                .cloned())
            }
            Err(err) => Err(err),
        }
    }

    /// v1 `format_for_priming` (`queue.py:384-432`).
    pub fn format_for_priming(
        &self,
        budget_tokens: usize,
        entries: Option<&[TaskEntry]>,
    ) -> Result<String> {
        let owned_entries;
        let entries = match entries {
            Some(entries) => entries,
            None => {
                owned_entries = self.list_tasks(None)?;
                owned_entries.as_slice()
            }
        };
        let tasks: Vec<&TaskEntry> = entries
            .iter()
            .filter(|task| {
                (task.status == "pending" || task.status == "in_progress")
                    && !task.meta.get("waiting_for").is_some_and(py_truthy)
            })
            .collect();
        let now = self.store.now_local();
        let local_offset = now.offset().to_owned();
        let max_chars = budget_tokens * 4;
        let mut lines: Vec<String> = Vec::new();
        let mut total = 0usize;
        if !tasks.is_empty() {
            let mut active = tasks.clone();
            active.sort_by(|a, b| {
                let a_priority = if a.source == "human" { 0 } else { 1 };
                let b_priority = if b.source == "human" { 0 } else { 1 };
                let a_time = if !a.updated_at.is_empty() {
                    &a.updated_at
                } else {
                    &a.ts
                };
                let b_time = if !b.updated_at.is_empty() {
                    &b.updated_at
                } else {
                    &b.ts
                };
                (a_priority, a_time).cmp(&(b_priority, b_time))
            });
            for task in active {
                let priority = if task.source == "human" {
                    "🔴 HIGH"
                } else {
                    "⚪"
                };
                let status_icon = if task.status == "in_progress" {
                    "🔄"
                } else {
                    "📋"
                };
                let mut line = format!(
                    "- {status_icon} {priority} [{}] {} (assignee: {})",
                    chars_prefix(&task.task_id, 8),
                    task.summary,
                    task.assignee
                );
                if task.status == "in_progress"
                    && task.meta.get("executor") == Some(&Value::String("taskexec".into()))
                {
                    line.push(' ');
                    line.push_str(&crate::rt::assets::t("task_queue.auto_taskexec", &[]));
                }
                if !task.relay_chain.is_empty() {
                    line.push_str(&format!(" chain: {}", task.relay_chain.join(" → ")));
                }
                let elapsed_sec = elapsed_seconds(&task.updated_at, now, local_offset);
                let elapsed_str = format_elapsed_from_sec(elapsed_sec);
                if !elapsed_str.is_empty() {
                    line.push(' ');
                    line.push_str(&elapsed_str);
                }
                if elapsed_sec.is_some_and(|sec| sec >= STALE_TASK_THRESHOLD_SEC) {
                    line.push_str(" ⚠️ STALE");
                }
                let line_chars = line.chars().count();
                if total + line_chars > max_chars {
                    break;
                }
                lines.push(line);
                total += line_chars + 1;
            }
        }
        let delegated: Vec<&TaskEntry> = entries
            .iter()
            .filter(|task| {
                task.status == "delegated" && !task.meta.get("waiting_for").is_some_and(py_truthy)
            })
            .collect();
        if !delegated.is_empty() && total < max_chars {
            let animas_dir = self.anima_dir.parent().unwrap_or_else(|| Path::new("."));
            let delegated_owned: Vec<TaskEntry> = delegated.into_iter().cloned().collect();
            let section = self.format_delegated_for_priming(
                animas_dir,
                max_chars - total,
                Some(&delegated_owned),
            )?;
            if !section.is_empty() {
                lines.push(section);
            }
        }
        Ok(lines.join("\n"))
    }

    /// v1 `format_delegated_for_priming` (`queue.py:434-462`).
    pub fn format_delegated_for_priming(
        &self,
        _animas_dir: &Path,
        budget_chars: usize,
        delegated: Option<&[TaskEntry]>,
    ) -> Result<String> {
        let owned;
        let delegated = match delegated {
            Some(delegated) => delegated,
            None => {
                owned = self.get_delegated_tasks()?;
                owned.as_slice()
            }
        };
        if delegated.is_empty() {
            return Ok(String::new());
        }
        let now = self.store.now_local();
        let local_offset = now.offset().to_owned();
        let mut lines = Vec::new();
        let mut total = 0usize;
        let unknown_label = crate::rt::assets::t("task_queue.delegated_unknown", &[]);
        for task in delegated.iter().take(5) {
            let meta = &task.meta;
            let target = meta
                .get("delegated_to")
                .map(py_str)
                .unwrap_or_else(|| unknown_label.clone());
            let sub_status = meta
                .get("delegated_status")
                .map(py_str)
                .unwrap_or_else(|| "?".into());
            let icon = match sub_status.as_str() {
                "done" => "✅",
                "cancelled" => "🚫",
                _ => "⏳",
            };
            let elapsed_sec = elapsed_seconds(&task.updated_at, now, local_offset);
            let elapsed_str = format_elapsed_from_sec(elapsed_sec);
            let line = format!(
                "- 📌 [{}] {} → {target} ({target}: {sub_status} {icon}) {elapsed_str}",
                chars_prefix(&task.task_id, 8),
                task.summary
            );
            if total + line.chars().count() > budget_chars {
                break;
            }
            total += line.chars().count() + 1;
            lines.push(line);
        }
        Ok(lines.join("\n"))
    }

    /// v1 `compact` (`queue.py:466-...`).
    pub fn compact(&self) -> Result<usize> {
        self.store.compact(&self.anima_name())
    }
}

fn relay_chain_from_value(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(value) if !py_truthy(value) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(py_str).collect(),
        Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
        Some(other) => vec![py_str(other)],
    }
}
