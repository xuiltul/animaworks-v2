//! Wait declaration helpers and wake side effects (`core/tasks/waiting.py` +
//! `TaskStore` wait methods in `core/tasks/board/tasks.py`).
use crate::rt::board::store::Board;
use crate::rt::board::util::{
    json_compact, parse_iso_offset, parse_iso_utc, parse_json, py_str, py_truthy, row_to_value,
};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use fancy_regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::LazyLock;

pub const WAITING_KINDS: [&str; 4] = ["task", "time", "message", "external"];
const WAKE_KINDS: [&str; 2] = ["task", "time"];

static PR_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?<![a-z0-9_./-])(?:https://github\.com/([a-z0-9_.-]+/[a-z0-9_.-]+)/pull/|([a-z0-9_.-]+/[a-z0-9_.-]+)#)([0-9]+)(?![a-z0-9_])",
    )
    .expect("pr ref regex")
});

static JOB_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^job:[a-f0-9]{32}$").expect("job ref regex"));
static THREAD_REF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^thread:\S+$").expect("thread ref regex"));

fn pr_keys(ref_text: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Ok(captures) = PR_REF
        .captures_iter(ref_text)
        .collect::<Result<Vec<_>, _>>()
    {
        for caps in captures {
            let url_repo = caps.get(1).map(|m| m.as_str());
            let repo = caps.get(2).map(|m| m.as_str());
            let number = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            if let Some(repo) = url_repo.or(repo) {
                keys.insert(format!("{repo}#{number}").to_lowercase());
            }
        }
    }
    keys
}

/// v1 `github_wait_key`.
pub fn github_wait_key(ref_text: &str) -> Option<String> {
    let keys = pr_keys(ref_text);
    if keys.len() == 1 {
        keys.into_iter().next()
    } else {
        None
    }
}

fn full_match(regex: &Regex, text: &str) -> bool {
    match regex.find(text) {
        Ok(Some(m)) => m.start() == 0 && m.end() == text.len(),
        _ => false,
    }
}

fn iso_field(value: Option<&Value>) -> Result<String> {
    // Missing/None becomes Python's ``str(None)`` ("None"), which fails the
    // ISO parse rather than the explicit-empty-string required error.
    let raw = match value {
        Some(value) => py_str(value),
        None => "None".to_string(),
    };
    let text = raw.trim().to_string();
    if text.is_empty() {
        bail!("waiting_for.until is required for kind='time'");
    }
    if parse_iso_offset(&text).is_none() {
        bail!("waiting_for.until must be an ISO8601 timestamp");
    }
    Ok(text)
}

/// v1 `normalize_waiting_for`.
pub fn normalize_waiting_for(value: &Value, status: Option<&str>) -> Result<Value> {
    if status != Some("pending") {
        bail!("waiting_for is only valid together with status='pending'");
    }
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("waiting_for must be an object"))?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .filter(|k| WAITING_KINDS.contains(k))
        .ok_or_else(|| {
            anyhow::anyhow!("waiting_for.kind must be one of task, time, message, external")
        })?;
    let until = obj.get("until");
    let pr = match obj.get("pr") {
        None | Some(Value::Null) => None,
        Some(other) => Some(other),
    };
    if let Some(pr_value) = pr {
        let valid_kind = kind == "external" && pr_value.is_string();
        let pr_text = py_str(pr_value).trim().to_string();
        if !valid_kind || !full_match(&PR_REF, &pr_text) {
            bail!(crate::rt::assets::t("task_wait.invalid_pr", &[]));
        }
    }
    if kind == "time" {
        let mut out = Map::new();
        out.insert("kind".into(), Value::String("time".into()));
        out.insert("until".into(), Value::String(iso_field(until)?));
        return Ok(Value::Object(out));
    }
    let ref_value = match obj.get("ref") {
        Some(v) => Some(v.clone()),
        None => pr.cloned(),
    };
    let ref_string = match &ref_value {
        Some(Value::String(s)) => s.trim().to_string(),
        _ => bail!("waiting_for.ref is required"),
    };
    if ref_string.is_empty() {
        bail!("waiting_for.ref is required");
    }
    if kind == "message"
        && ref_string.starts_with("thread:")
        && !full_match(&THREAD_REF, &ref_string)
    {
        bail!(crate::rt::assets::t("task_wait.invalid_thread", &[]));
    }
    if kind == "external" && ref_string.starts_with("job:") {
        if pr.is_some() || !full_match(&JOB_REF, &ref_string) {
            bail!("Invalid job ref");
        }
        let mut out = Map::new();
        out.insert("kind".into(), Value::String(kind.to_string()));
        out.insert("ref".into(), Value::String(ref_string));
        out.insert("until".into(), Value::String(iso_field(until)?));
        return Ok(Value::Object(out));
    }
    if kind == "external" {
        let key = match pr {
            Some(pr_value) => github_wait_key(py_str(pr_value).trim()),
            None => github_wait_key(&ref_string),
        };
        if let Some(key) = key {
            if pr.is_some() {
                // v1 validates every PR found in ``ref`` against the explicit
                // ``pr`` key (``_pr_keys(ref) - {key}``).
                let mut extra = pr_keys(&ref_string);
                extra.remove(&key);
                if !extra.is_empty() {
                    bail!(crate::rt::assets::t("task_wait.invalid_pr", &[]));
                }
            }
            let mut out = Map::new();
            out.insert("kind".into(), Value::String(kind.to_string()));
            out.insert("ref".into(), Value::String(ref_string));
            out.insert("pr".into(), Value::String(key));
            return Ok(Value::Object(out));
        }
    }
    let mut out = Map::new();
    out.insert("kind".into(), Value::String(kind.to_string()));
    out.insert("ref".into(), Value::String(ref_string));
    Ok(Value::Object(out))
}

/// v1 `is_wakeable`.
pub fn is_wakeable(waiting_for: &Value) -> bool {
    let Some(obj) = waiting_for.as_object() else {
        return false;
    };
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    if WAKE_KINDS.contains(&kind) {
        return true;
    }
    if kind == "external" {
        let ref_text = obj.get("ref").map(py_str).unwrap_or_else(String::new);
        return ref_text.starts_with("job:");
    }
    false
}

fn time_label(value: Option<&Value>) -> String {
    let text = match value {
        Some(v) if py_truthy(v) => py_str(v),
        _ => String::new(),
    };
    if let Some(dt) = parse_iso_offset(&text) {
        dt.format("%m/%d %H:%M").to_string()
    } else {
        text
    }
}

/// v1 `waiting_target`.
pub fn waiting_target(waiting_for: &Value) -> String {
    let obj = waiting_for.as_object();
    let kind = obj
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ref_text = obj
        .and_then(|o| o.get("ref"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if kind == "task" {
        return crate::rt::assets::t("task_wait.target_task", &[("ref", &ref_text)]);
    }
    if kind == "time" {
        let label = time_label(obj.and_then(|o| o.get("until")));
        return crate::rt::assets::t("task_wait.target_time", &[("until", &label)]);
    }
    if kind == "message" {
        return crate::rt::assets::t("task_wait.target_message", &[("ref", &ref_text)]);
    }
    let mut ref_value = ref_text;
    if let Some(pr) = obj.and_then(|o| o.get("pr")).filter(|v| py_truthy(v)) {
        let pr_text = py_str(pr);
        if Some(pr_text.as_str()) != github_wait_key(&ref_value).as_deref() {
            ref_value = format!("{pr_text} · {ref_value}");
        }
    }
    crate::rt::assets::t("task_wait.target_external", &[("ref", &ref_value)])
}

/// v1 `waiting_label`.
pub fn waiting_label(waiting_for: &Value) -> Option<String> {
    let obj = waiting_for.as_object()?;
    let kind = obj.get("kind").and_then(Value::as_str)?;
    if !WAITING_KINDS.contains(&kind) {
        return None;
    }
    let target = waiting_target(waiting_for);
    Some(crate::rt::assets::t(
        "task_wait.label",
        &[("target", &target)],
    ))
}

/// Log payload queued for after-commit activity append.
#[derive(Debug, Clone)]
pub struct WaitLog {
    pub anima: String,
    pub task_id: String,
    pub waiting_for: Value,
}

/// v1 `_log_wait_resume` (`tasks.py:1031-1049`).
pub fn log_wait_resume(
    anima_dir: &Path,
    ts: &str,
    task_id: &str,
    waiting_for: &Value,
) -> Result<()> {
    let summary = crate::rt::assets::t(
        "task_wait.resumed",
        &[("target", &waiting_target(waiting_for))],
    );
    let event = crate::rt::board::activity::ActivityEvent {
        type_: "task_wait_resumed".into(),
        summary,
        ctx: format!("task:{task_id}"),
        meta: vec![
            ("task_id".into(), Value::String(task_id.to_string())),
            ("waiting_for".into(), waiting_for.clone()),
            ("event".into(), Value::String("task_wait_resumed".into())),
        ],
        ..Default::default()
    };
    crate::rt::board::activity::log(anima_dir, ts, &event)
}

/// v1 `_wake_waiter` (`tasks.py:984-1029`), caller owns transaction.
pub fn wake_waiter_conn(
    db: &Connection,
    board: &Board,
    wait_row: &Value,
    logs: &mut Vec<WaitLog>,
) -> Result<bool> {
    let anima = py_str(wait_row.get("anima").unwrap_or(&Value::Null));
    let task_id = py_str(wait_row.get("task_id").unwrap_or(&Value::Null));
    let kind = py_str(wait_row.get("kind").unwrap_or(&Value::Null));
    let row: Option<(String, Option<String>, Option<String>)> = db
        .query_row(
            "SELECT entry_json,input_json,current_attempt FROM tasks WHERE anima=? AND task_id=?",
            params![anima, task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((_, _, current)) = &row
        && current.is_some()
    {
        return Ok(false);
    }
    db.execute(
        "DELETE FROM task_waits WHERE anima=? AND task_id=?",
        params![anima, task_id],
    )?;
    let Some((raw, input_json, _)) = row else {
        return Ok(false);
    };
    let mut entry = parse_json(&raw)?;
    let status = entry.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "pending" {
        return Ok(false);
    }
    let waiting_for = entry
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("waiting_for"))
        .cloned();
    let meta = entry
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("entry_json must be an object"))?
        .entry("meta".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta.as_object_mut() {
        meta.remove("waiting_for");
    }
    if kind == "external" {
        let ref_id = wait_row
            .get("ref_task_id")
            .filter(|v| !v.is_null())
            .map(py_str)
            .unwrap_or_default();
        let job = ref_id.strip_prefix("job:").unwrap_or(&ref_id).to_string();
        if let Some(meta) = entry.get_mut("meta").and_then(Value::as_object_mut) {
            meta.insert("job_result".into(), Value::String(job));
        }
    }
    let resumable = input_json.as_deref().is_some_and(|s| !s.is_empty());
    let raw = json_compact(&entry)?;
    if resumable {
        db.execute(
            "UPDATE tasks SET entry_json=?, ready=1, archived=0 WHERE anima=? AND task_id=?",
            params![raw, anima, task_id],
        )?;
    } else {
        let ref_or_until = wait_row
            .get("ref_task_id")
            .filter(|v| py_truthy(v))
            .or_else(|| wait_row.get("until").filter(|v| py_truthy(v)))
            .map(py_str)
            .unwrap_or_default();
        let token = format!("wait-{task_id}-{kind}-{ref_or_until}");
        db.execute(
            "INSERT OR IGNORE INTO task_wakeups VALUES(?,?,?,?,?,NULL)",
            params![anima, task_id, token, "wait_satisfied", board.now_iso()],
        )?;
        db.execute(
            "UPDATE tasks SET entry_json=?, ready=0 WHERE anima=? AND task_id=?",
            params![raw, anima, task_id],
        )?;
    }
    if let Some(waiting_for) = waiting_for.filter(|v| v.is_object()) {
        logs.push(WaitLog {
            anima,
            task_id,
            waiting_for,
        });
    }
    Ok(resumable)
}

/// v1 `_satisfy_task_waits` (`tasks.py:959-968`).
pub fn satisfy_task_waits(
    db: &Connection,
    board: &Board,
    ref_anima: &str,
    ref_task_id: &str,
    logs: &mut Vec<WaitLog>,
) -> Result<usize> {
    let mut woken = 0;
    let mut stmt =
        db.prepare("SELECT * FROM task_waits WHERE kind='task' AND ref_anima=? AND ref_task_id=?")?;
    let rows = stmt
        .query_map(params![ref_anima, ref_task_id], row_to_value)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for row in rows {
        if wake_waiter_conn(db, board, &row, logs)? {
            woken += 1;
        }
    }
    Ok(woken)
}

/// v1 `_wake_if_ref_ended` (`tasks.py:973-982`), caller owns transaction.
pub fn wake_if_ref_ended_conn(
    db: &Connection,
    board: &Board,
    anima: &str,
    task_id: &str,
    logs: &mut Vec<WaitLog>,
) -> Result<bool> {
    let wait: Option<Value> = db
        .query_row(
            "SELECT * FROM task_waits WHERE anima=? AND task_id=? AND kind='task'",
            params![anima, task_id],
            row_to_value,
        )
        .optional()?;
    let Some(wait) = wait else {
        return Ok(false);
    };
    let ref_anima = wait.get("ref_anima").filter(|v| !v.is_null()).map(py_str);
    let ref_task_id = wait.get("ref_task_id").filter(|v| !v.is_null()).map(py_str);
    let ref_raw: Option<String> = match (ref_anima.as_deref(), ref_task_id.as_deref()) {
        (Some(ra), Some(rt)) => db
            .query_row(
                "SELECT entry_json FROM tasks WHERE anima=? AND task_id=?",
                params![ra, rt],
                |row| row.get(0),
            )
            .optional()?,
        _ => None,
    };
    let Some(ref_raw) = ref_raw else {
        return Ok(false);
    };
    let status = parse_json(&ref_raw)?
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if status != "done" && status != "cancelled" {
        return Ok(false);
    }
    wake_waiter_conn(db, board, &wait, logs)
}

impl Board {
    /// v1 `set_waiting_for` using an existing transaction.
    pub(crate) fn set_waiting_for_conn(
        &self,
        db: &Connection,
        anima: &str,
        task_id: &str,
        waiting_for: &Value,
        logs: &mut Vec<WaitLog>,
    ) -> Result<()> {
        db.execute(
            "DELETE FROM task_waits WHERE anima=? AND task_id=?",
            params![anima, task_id],
        )?;
        db.execute(
            "UPDATE tasks SET ready=0 WHERE anima=? AND task_id=?",
            params![anima, task_id],
        )?;
        if !is_wakeable(waiting_for) {
            return Ok(());
        }
        let obj = waiting_for
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("waiting_for must be an object"))?;
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("waiting_for.kind is required"))?;
        let mut ref_anima: Option<String> = None;
        let mut ref_id: Option<String> = match obj.get("ref") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(py_str(other)),
        };
        if kind == "task" {
            let ref_text = ref_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("waiting_for.ref is required"))?;
            let (owner, resolved) = self.resolve(db, anima, &ref_text)?;
            ref_anima = Some(owner);
            ref_id = Some(resolved);
        }
        let until: Option<String> = match obj.get("until") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(py_str(other)),
        };
        db.execute(
            "INSERT INTO task_waits(anima,task_id,kind,ref_anima,ref_task_id,until,created_at) VALUES(?,?,?,?,?,?,?)",
            params![
                anima,
                task_id,
                kind,
                ref_anima,
                ref_id,
                until,
                self.now_iso()
            ],
        )?;
        if kind == "task" {
            wake_if_ref_ended_conn(db, self, anima, task_id, logs)?;
        }
        Ok(())
    }

    /// Public v1 `set_waiting_for` (`tasks.py:892-909`).
    pub fn set_waiting_for(&self, anima: &str, task_id: &str, waiting_for: &Value) -> Result<()> {
        self.with_write(|db, logs| self.set_waiting_for_conn(db, anima, task_id, waiting_for, logs))
    }

    /// v1 `clear_waiting_for` (`tasks.py:911-927`).
    pub fn clear_waiting_for(&self, anima: &str, task_id: &str) -> Result<bool> {
        self.with_write(|db, _logs| {
            let row: Option<String> = db
                .query_row(
                    "SELECT entry_json FROM tasks WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                    |row| row.get(0),
                )
                .optional()?;
            let mut removed = db.execute(
                "DELETE FROM task_waits WHERE anima=? AND task_id=?",
                params![anima, task_id],
            )? > 0;
            if let Some(raw) = row {
                let mut entry = parse_json(&raw)?;
                let had = entry
                    .get_mut("meta")
                    .and_then(Value::as_object_mut)
                    .map(|meta| meta.remove("waiting_for").is_some())
                    .unwrap_or(false);
                if had {
                    let raw = json_compact(&entry)?;
                    db.execute(
                        "UPDATE tasks SET entry_json=? WHERE anima=? AND task_id=?",
                        params![raw, anima, task_id],
                    )?;
                    removed = true;
                }
            }
            Ok(removed)
        })
    }

    /// v1 `waiting_rows` (`tasks.py:929-935`).
    pub fn waiting_rows(&self, anima: &str) -> Result<Vec<Value>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut stmt =
                db.prepare("SELECT * FROM task_waits WHERE anima=? ORDER BY created_at")?;
            let rows = stmt
                .query_map(params![anima], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// v1 `satisfy_due_time_waits` (`tasks.py:937-957`).
    pub fn satisfy_due_time_waits(
        &self,
        anima: &str,
        now: Option<DateTime<Utc>>,
        jobs: Option<&Path>,
    ) -> Result<usize> {
        if !self.has_database() {
            return Ok(0);
        }
        let current = now.unwrap_or_else(|| self.now_utc());
        let mut woken = 0;
        self.with_write(|db, logs| {
            let mut stmt = db.prepare(
                "SELECT * FROM task_waits WHERE anima=? AND kind IN ('time','external') ORDER BY created_at",
            )?;
            let rows = stmt
                .query_map(params![anima], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for row in rows {
                let until_value = row.get("until");
                let until = match until_value {
                    Some(Value::String(s)) if !s.is_empty() => parse_iso_utc(s),
                    Some(Value::String(_)) | Some(Value::Null) | None => None,
                    Some(other) => parse_iso_utc(&py_str(other)),
                };
                if until.is_none() || until.is_some_and(|dt| dt > current) {
                    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
                    if kind != "external" || jobs.is_none() {
                        continue;
                    }
                    let ref_id = row
                        .get("ref_task_id")
                        .filter(|v| !v.is_null())
                        .map(py_str)
                        .unwrap_or_else(|| "None".to_string());
                    let key = ref_id.strip_prefix("job:").unwrap_or(&ref_id);
                    if key.is_empty()
                        || !key.chars().all(char::is_alphanumeric)
                        || jobs.is_none_or(|root| !root.join(key).join("exit").is_file())
                    {
                        continue;
                    }
                }
                if wake_waiter_conn(db, self, &row, logs)? {
                    woken += 1;
                }
            }
            Ok(woken)
        })
    }

    /// v1 `wait_candidates` (`tasks.py:380-399`).
    pub fn wait_candidates(
        &self,
        kind: &str,
        refs: &std::collections::HashSet<String>,
        anima: Option<&str>,
    ) -> Result<Vec<Value>> {
        if refs.is_empty() || !self.has_database() {
            return Ok(Vec::new());
        }
        let query = if anima.is_some() {
            "SELECT anima,task_id,json_extract(entry_json,'$.meta.waiting_for.ref') AS ref,              json_extract(entry_json,'$.meta.waiting_for.pr') AS pr,              substr(json_extract(entry_json,'$.summary'),1,80) AS summary              FROM tasks WHERE archived=0 AND json_extract(entry_json,'$.status')='pending'              AND json_extract(entry_json,'$.meta.waiting_for.kind')=? AND anima=?"
        } else {
            "SELECT anima,task_id,json_extract(entry_json,'$.meta.waiting_for.ref') AS ref,              json_extract(entry_json,'$.meta.waiting_for.pr') AS pr,              substr(json_extract(entry_json,'$.summary'),1,80) AS summary              FROM tasks WHERE archived=0 AND json_extract(entry_json,'$.status')='pending'              AND json_extract(entry_json,'$.meta.waiting_for.kind')=?"
        };
        let mut query = query.to_string();
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(kind.to_string())];
        if let Some(anima) = anima {
            args.push(rusqlite::types::Value::Text(anima.to_string()));
        }
        if kind == "message" {
            query.push_str(" AND ref IN (SELECT value FROM json_each(?))");
            let sorted: BTreeSet<String> = refs.iter().cloned().collect();
            let values = Value::Array(sorted.into_iter().map(Value::String).collect::<Vec<_>>());
            args.push(rusqlite::types::Value::Text(json_compact(&values)?));
        }
        self.with_read(|db| {
            let mut stmt = db.prepare(&query)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if kind == "external" {
                let mut filtered = Vec::new();
                for row in rows {
                    let pr = row
                        .get("pr")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let key = pr.or_else(|| {
                        let ref_text = match row.get("ref") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Null) | None => String::new(),
                            Some(other) => py_str(other),
                        };
                        github_wait_key(&ref_text)
                    });
                    if key.is_some_and(|k| refs.contains(&k)) {
                        filtered.push(row);
                    }
                }
                Ok(filtered)
            } else if kind == "message" {
                Ok(rows)
            } else {
                Ok(rows
                    .into_iter()
                    .filter(|row| match row.get("ref") {
                        Some(Value::String(s)) => refs.contains(s),
                        _ => false,
                    })
                    .collect())
            }
        })
    }

    /// v1 `matching_waits` (`tasks.py:373-378`).
    pub fn matching_waits(
        &self,
        kind: &str,
        refs: &std::collections::HashSet<String>,
        anima: Option<&str>,
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut matches: HashMap<String, Vec<String>> = HashMap::new();
        for row in self.wait_candidates(kind, refs, anima)? {
            let owner = py_str(row.get("anima").unwrap_or(&Value::Null));
            let task_id = py_str(row.get("task_id").unwrap_or(&Value::Null));
            matches.entry(owner).or_default().push(task_id);
        }
        Ok(matches)
    }
}
