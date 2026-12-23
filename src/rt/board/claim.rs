//! Claim/finish/attempt/lease and wakeup operations (`tasks.py:1050-1269`, 552-608).
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::{
    format_iso_utc, json_compact, parse_iso_offset, parse_json, py_str, py_truthy, row_to_value,
};
use anyhow::{Result, bail};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{OptionalExtension, params};
use serde_json::{Map, Value};

impl Board {
    /// v1 `pending` (`tasks.py:1052-1061`).
    pub fn pending(&self, anima: &str) -> Result<Vec<Value>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut stmt = db.prepare(
                "SELECT input_json FROM tasks WHERE anima=? AND ready=1 AND current_attempt IS NULL \
                 AND archived=0 \
                 ORDER BY CASE WHEN json_extract(entry_json,'$.source')='human' THEN 0 ELSE 1 END, rowid",
            )?;
            let rows = stmt
                .query_map(params![anima], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(|raw| parse_json(&raw)).collect()
        })
    }

    /// v1 `claim` (`tasks.py:1064-1135`).
    pub fn claim(
        &self,
        anima: &str,
        task_id: &str,
        identity: &Value,
        max_active: usize,
    ) -> Result<Option<Value>> {
        let identity_json = json_compact(identity)?;
        self.with_write(|db, _logs| {
            let paused: Option<i64> = db
                .query_row(
                    "SELECT paused FROM task_claim_control WHERE anima=?",
                    params![anima],
                    |row| row.get(0),
                )
                .optional()?;
            if paused.unwrap_or(0) != 0 {
                return Ok(None);
            }
            let row: Option<(String, i64, Option<String>, Option<String>)> = db
                .query_row(
                    "SELECT entry_json, ready, current_attempt, input_json FROM tasks WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((raw_entry, ready, current, input_json)) = row else {
                return Ok(None);
            };
            if ready == 0
                || current.is_some()
                || !input_json.as_deref().is_some_and(|s| !s.is_empty())
            {
                return Ok(None);
            }
            let mut entry = TaskEntry::from_json(&raw_entry)?;
            if entry.status != "pending" {
                return Ok(None);
            }
            let input_text = input_json.unwrap_or_default();
            let mut payload = parse_json(&input_text)?
                .as_object()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("input_json must be an object"))?;
            let active_rows: Vec<String> = {
                let mut stmt = db.prepare(
                    "SELECT input_json FROM tasks WHERE anima=? AND current_attempt IS NOT NULL",
                )?;

                stmt
                    .query_map(params![anima], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if active_rows.len() >= max_active {
                return Ok(None);
            }
            let payload_batch = payload.get("batch_id").cloned();
            let is_serial = payload_batch.as_ref().is_some_and(py_truthy)
                && !payload.get("parallel").is_some_and(py_truthy);
            let mut same_batch = Vec::new();
            for item_raw in active_rows {
                let item = parse_json(&item_raw)?;
                if let Some(item_obj) = item.as_object() {
                    let batch = item_obj.get("batch_id");
                    if batch.is_some_and(py_truthy) && batch == payload_batch.as_ref() {
                        same_batch.push(item_obj.clone());
                    }
                }
            }
            if !same_batch.is_empty()
                && (is_serial
                    || same_batch
                        .iter()
                        .any(|item| !item.get("parallel").is_some_and(py_truthy)))
                {
                    return Ok(None);
                }
            let dependencies: Vec<Value> = match payload.get("depends_on") {
                None => Vec::new(),
                Some(Value::Array(items)) => items.clone(),
                Some(other) => vec![other.clone()],
            };
            for dependency in dependencies {
                let dep_text = py_str(&dependency);
                let (dep_owner, dep_id) = self.resolve(db, anima, &dep_text)?;
                let dep: Option<(String, Option<String>)> = db
                    .query_row(
                        "SELECT entry_json,current_attempt FROM tasks WHERE anima=? AND task_id=?",
                        params![dep_owner, dep_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((dep_raw, _)) = &dep {
                    let dep_status = parse_json(dep_raw)?
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if dep_status == "cancelled" {
                        db.execute(
                            "UPDATE tasks SET ready=0 WHERE anima=? AND task_id=?",
                            params![anima, task_id],
                        )?;
                        let token = format!("dependency-{task_id}-{dep_text}");
                        db.execute(
                            "INSERT OR IGNORE INTO task_wakeups VALUES(?,?,?,?,?,NULL)",
                            params![anima, task_id, token, "dependency_cancelled", self.now_iso()],
                        )?;
                        return Ok(None);
                    }
                }
                let satisfied = match &dep {
                    Some((dep_raw, dep_current)) => {
                        dep_current.is_none()
                            && parse_json(dep_raw)?
                                .get("status")
                                .and_then(Value::as_str)
                                == Some("done")
                    }
                    None => false,
                };
                if !satisfied {
                    return Ok(None);
                }
            }
            let number: i64 = db.query_row(
                "SELECT COALESCE(MAX(number),0)+1 FROM task_attempts WHERE anima=? AND task_id=?",
                params![anima, task_id],
                |row| row.get(0),
            )?;
            let token = self.new_token();
            let started = self.now_iso();
            entry.status = "in_progress".into();
            entry.updated_at = started.clone();
            for key in [
                "last_run_stop_kind",
                "last_run_ended_at",
                "last_run_note",
                "last_run_declared_pending",
            ] {
                entry.meta.remove(key);
            }
            entry.meta.remove("waiting_for");
            if let Some(job) = entry.meta.remove("job_result")
                && py_truthy(&job) {
                    let context_old = payload
                        .get("context")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    let job_text = py_str(&job);
                    payload.insert(
                        "context".into(),
                        Value::String(format!(
                            "{context_old}\nJob state/jobs/{job_text}/: check exit and output before proceeding. Missing exit means deadline reached, not completion. Do not relaunch blindly."
                        )),
                    );
                }
            db.execute(
                "DELETE FROM task_waits WHERE anima=? AND task_id=?",
                params![anima, task_id],
            )?;
            db.execute(
                "INSERT INTO task_attempts(token,anima,task_id,number,identity_json,started_at) VALUES(?,?,?,?,?,?)",
                params![token, anima, task_id, number, identity_json, started],
            )?;
            let entry_json = entry.to_json()?;
            db.execute(
                "UPDATE tasks SET current_attempt=?,ready=0,entry_json=? WHERE anima=? AND task_id=?",
                params![token, entry_json, anima, task_id],
            )?;
            payload.insert("_attempt_token".into(), Value::String(token));
            payload.insert("_attempt_number".into(), Value::Number(number.into()));
            Ok(Some(Value::Object(payload)))
        })
    }

    /// v1 `pause_claims` (`tasks.py:1137-1143`).
    pub fn pause_claims(&self, anima: &str, paused: bool) -> Result<()> {
        self.with_write(|db, _logs| {
            db.execute(
                "INSERT INTO task_claim_control VALUES(?,?) \
                 ON CONFLICT(anima) DO UPDATE SET paused=excluded.paused",
                params![anima, i64::from(paused)],
            )?;
            Ok(())
        })
    }

    /// v1 `get_input` (`tasks.py:1145-1151`).
    pub fn get_input(&self, anima: &str, task_id: &str) -> Result<Option<Value>> {
        if !self.has_database() {
            return Ok(None);
        }
        self.with_read(|db| {
            let (owner, resolved) = self.resolve(db, anima, task_id)?;
            let raw: Option<String> = db
                .query_row(
                    "SELECT input_json FROM tasks WHERE anima=? AND task_id=?",
                    params![owner, resolved],
                    |row| row.get(0),
                )
                .optional()?;
            match raw {
                Some(text) if !text.is_empty() => Ok(Some(parse_json(&text)?)),
                _ => Ok(None),
            }
        })
    }

    /// v1 `set_identity` (`tasks.py:1153-1162`).
    pub fn set_identity(&self, token: &str, identity: &Map<String, Value>) -> Result<bool> {
        self.with_write(|db, _logs| {
            let raw: Option<String> = db
                .query_row(
                    "SELECT identity_json FROM task_attempts WHERE token=? AND ended_at IS NULL",
                    params![token],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw) = raw else {
                return Ok(false);
            };
            let mut merged = parse_json(&raw)?.as_object().cloned().unwrap_or_default();
            for (key, value) in identity {
                merged.insert(key.clone(), value.clone());
            }
            let text = json_compact(&Value::Object(merged))?;
            db.execute(
                "UPDATE task_attempts SET identity_json=? WHERE token=?",
                params![text, token],
            )?;
            Ok(true)
        })
    }

    /// v1 `update_attempt_meta` (`tasks.py:1164-1181`).
    pub fn update_attempt_meta(
        &self,
        token: &str,
        meta_patch: &Map<String, Value>,
    ) -> Result<bool> {
        self.with_write(|db, _logs| {
            let row: Option<(String, String, String)> = db
                .query_row(
                    "SELECT t.anima,t.task_id,t.entry_json FROM tasks t \
                     JOIN task_attempts a ON a.anima=t.anima AND a.task_id=t.task_id \
                     WHERE a.token=? AND a.ended_at IS NULL AND t.current_attempt=a.token",
                    params![token],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((anima, task_id, raw)) = row else {
                return Ok(false);
            };
            let mut entry = TaskEntry::from_json(&raw)?;
            for (key, value) in meta_patch {
                entry.meta.insert(key.clone(), value.clone());
            }
            let entry_json = entry.to_json()?;
            db.execute(
                "UPDATE tasks SET entry_json=? WHERE anima=? AND task_id=? AND current_attempt=?",
                params![entry_json, anima, task_id, token],
            )?;
            Ok(true)
        })
    }

    /// v1 `finish` (`tasks.py:1183-1242`).
    pub fn finish(
        &self,
        token: &str,
        status: &str,
        stop_kind: &str,
        summary: Option<&str>,
        result_ref: &str,
        wakeup: bool,
    ) -> Result<bool> {
        if !["pending", "done", "cancelled", "delegated"].contains(&status) {
            bail!("Invalid attempt outcome: {status}");
        }
        self.with_write(|db, logs| {
            let row: Option<(String, String, String, Option<String>)> = db
                .query_row(
                    "SELECT t.entry_json,t.anima,t.task_id,t.input_json FROM tasks t \
                     JOIN task_attempts a ON a.token=t.current_attempt \
                     WHERE a.token=? AND a.ended_at IS NULL",
                    params![token],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((raw, anima, task_id, input_json)) = row else {
                return Ok(false);
            };
            let mut entry = TaskEntry::from_json(&raw)?;
            let status = if entry.status == "cancelled" {
                "cancelled".to_string()
            } else {
                status.to_string()
            };
            entry.status = status.clone();
            entry.updated_at = self.now_iso();
            if let Some(summary) = summary {
                entry.summary = summary.to_string();
            }
            entry
                .meta
                .insert("last_run_stop_kind".into(), Value::String(stop_kind.into()));
            entry.meta.insert(
                "last_attempt_token".into(),
                Value::String(token.to_string()),
            );
            if status != "pending" {
                entry.meta.remove("waiting_for");
                db.execute(
                    "DELETE FROM task_waits WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                )?;
            }
            db.execute(
                "UPDATE task_attempts SET ended_at=?,stop_kind=?,result_ref=? WHERE token=?",
                params![entry.updated_at, stop_kind, result_ref, token],
            )?;
            let entry_json = entry.to_json()?;
            db.execute(
                "UPDATE tasks SET entry_json=?,current_attempt=NULL,ready=0 WHERE anima=? AND task_id=?",
                params![entry_json, anima, task_id],
            )?;
            if status == "pending" && wakeup {
                db.execute(
                    "INSERT OR IGNORE INTO task_wakeups VALUES(?,?,?,?,?,NULL)",
                    params![anima, task_id, token, stop_kind, entry.updated_at],
                )?;
            } else if status == "done"
                && let Some(input_text) = input_json.as_deref().filter(|s| !s.is_empty()) {
                    let reply = parse_json(input_text)?
                        .get("reply_to")
                        .is_some_and(py_truthy);
                    if reply {
                        db.execute(
                            "INSERT OR IGNORE INTO task_wakeups VALUES(?,?,?,?,?,NULL)",
                            params![anima, task_id, token, "completion", entry.updated_at],
                        )?;
                    }
                }
            if status == "done" || status == "cancelled" {
                db.execute(
                    "DELETE FROM task_leases WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                )?;
                crate::rt::board::waits::satisfy_task_waits(
                    db,
                    self,
                    &anima,
                    &task_id,
                    logs,
                )?;
            } else if status == "pending" {
                crate::rt::board::waits::wake_if_ref_ended_conn(
                    db, self, &anima, &task_id, logs,
                )?;
            }
            Ok(true)
        })
    }

    /// v1 `active_attempts` (`tasks.py:1244-1251`).
    pub fn active_attempts(&self, anima: &str) -> Result<Vec<Value>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut stmt =
                db.prepare("SELECT * FROM task_attempts WHERE anima=? AND ended_at IS NULL")?;
            let rows = stmt
                .query_map(params![anima], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// v1 `wakeups` (`tasks.py:1253-1262`).
    pub fn wakeups(&self, anima: &str) -> Result<Vec<Value>> {
        if !self.has_database() {
            return Ok(Vec::new());
        }
        self.with_read(|db| {
            let mut stmt = db.prepare(
                "SELECT * FROM task_wakeups WHERE anima=? AND acknowledged_at IS NULL ORDER BY created_at",
            )?;
            let rows = stmt
                .query_map(params![anima], row_to_value)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// v1 `acknowledge_wakeup` (`tasks.py:1264-1269`).
    pub fn acknowledge_wakeup(&self, anima: &str, token: &str) -> Result<()> {
        self.with_write(|db, _logs| {
            db.execute(
                "UPDATE task_wakeups SET acknowledged_at=? WHERE anima=? AND attempt_token=?",
                params![self.now_iso(), anima, token],
            )?;
            Ok(())
        })
    }

    /// v1 `acquire_lease` (`tasks.py:552-583`).
    pub fn acquire_lease(
        &self,
        anima: &str,
        task_id: &str,
        holder: &str,
        ttl_seconds: i64,
    ) -> Result<Option<Value>> {
        if ttl_seconds <= 0 {
            bail!("Lease TTL must be positive");
        }
        let now = self.now_utc();
        let acquired_at = format_iso_utc(&now);
        let expires_at = format_iso_utc(&(now + ChronoDuration::seconds(ttl_seconds)));
        self.with_write(|db, _logs| {
            let current: Option<Value> = db
                .query_row(
                    "SELECT * FROM task_leases WHERE anima=? AND task_id=?",
                    params![anima, task_id],
                    row_to_value,
                )
                .optional()?;
            if let Some(current_row) = current {
                let current_holder = current_row
                    .get("holder")
                    .map(py_str)
                    .unwrap_or_default();
                if current_holder != holder {
                    let expiry_text = current_row
                        .get("expires_at")
                        .map(py_str)
                        .unwrap_or_default();
                    if let Some(expiry) = parse_iso_offset(&expiry_text)
                        && expiry.with_timezone(&Utc) > now {
                            return Ok(None);
                        }
                }
            }
            db.execute(
                "INSERT INTO task_leases(anima,task_id,holder,acquired_at,expires_at) VALUES(?,?,?,?,?) \
                 ON CONFLICT(anima,task_id) DO UPDATE SET holder=excluded.holder, \
                 acquired_at=excluded.acquired_at,expires_at=excluded.expires_at",
                params![anima, task_id, holder, acquired_at, expires_at],
            )?;
            let mut lease = Map::new();
            lease.insert("anima".into(), Value::String(anima.into()));
            lease.insert("task_id".into(), Value::String(task_id.into()));
            lease.insert("holder".into(), Value::String(holder.into()));
            lease.insert("acquired_at".into(), Value::String(acquired_at));
            lease.insert("expires_at".into(), Value::String(expires_at));
            Ok(Some(Value::Object(lease)))
        })
    }

    /// v1 `release_lease` (`tasks.py:585-590`).
    pub fn release_lease(&self, anima: &str, task_id: &str, holder: &str) -> Result<bool> {
        self.with_write(|db, _logs| {
            let changed = db.execute(
                "DELETE FROM task_leases WHERE anima=? AND task_id=? AND holder=?",
                params![anima, task_id, holder],
            )?;
            Ok(changed > 0)
        })
    }

    /// v1 `get_lease` (`tasks.py:592-608`).
    pub fn get_lease(&self, anima: &str, task_id: &str) -> Result<Option<Value>> {
        if !self.has_database() {
            return Ok(None);
        }
        let now = self.now_utc();
        let row: Option<Value> = self.with_read(|db| {
            db.query_row(
                "SELECT * FROM task_leases WHERE anima=? AND task_id=?",
                params![anima, task_id],
                row_to_value,
            )
            .optional()
            .map_err(Into::into)
        })?;
        let Some(row) = row else {
            return Ok(None);
        };
        let expiry_text = row.get("expires_at").map(py_str).unwrap_or_default();
        let Some(expiry) = parse_iso_offset(&expiry_text) else {
            return Ok(None);
        };
        if expiry.with_timezone(&Utc) <= now {
            return Ok(None);
        }
        Ok(Some(row))
    }
}

/// v1 `process_identity` (`tasks.py:222-228`): current PID and creation time.
pub fn process_identity() -> Value {
    let pid = std::process::id();
    let start = process_info(pid as i32)
        .ok()
        .flatten()
        .map(|(start, _)| start)
        .unwrap_or(0.0);
    let mut out = Map::new();
    out.insert("pid".into(), Value::from(pid));
    out.insert("process_start_time".into(), Value::from(start));
    Value::Object(out)
}

/// v1 `identity_liveness` (`tasks.py:230-243`): `"live"`, `"dead"`, or
/// `"unknown"` for a stored attempt identity.
pub fn identity_liveness(identity: &Value) -> &'static str {
    let Some(map) = identity.as_object() else {
        return "unknown";
    };
    let pid_value = map
        .get("task_pid")
        .filter(|value| py_truthy(value))
        .or_else(|| map.get("pid"));
    let Some(pid_value) = pid_value else {
        return "unknown";
    };
    let Some(pid) = coerce_pid(pid_value) else {
        return match pid_value {
            Value::String(_) | Value::Number(_) | Value::Bool(_) => "dead",
            _ => "unknown",
        };
    };
    let Some(start_value) = map.get("process_start_time") else {
        return "unknown";
    };
    let Some(start) = coerce_float(start_value) else {
        return match start_value {
            Value::String(_) | Value::Number(_) | Value::Bool(_) => "dead",
            _ => "unknown",
        };
    };
    let info = match process_info(pid) {
        Ok(Some(info)) => info,
        Ok(None) => return "dead",
        Err(_) => return "unknown",
    };
    let (actual_start, zombie) = info;
    if (actual_start - start).abs() > 0.01 {
        return "dead";
    }
    if zombie {
        return "dead";
    }
    "live"
}

fn coerce_pid(value: &Value) -> Option<i32> {
    let parsed = match value {
        Value::Bool(value) => i64::from(*value),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                value
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).ok()?
            } else {
                let value = number.as_f64()?;
                if !value.is_finite() {
                    return None;
                }
                value.trunc() as i64
            }
        }
        Value::String(text) => text.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    i32::try_from(parsed).ok()
}

fn coerce_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(value) => Some(f64::from(i8::from(*value))),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn process_info(pid: i32) -> std::io::Result<Option<(f64, bool)>> {
    if pid <= 0 {
        return Ok(None);
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let result = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if result <= 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::EPERM) | Some(libc::EACCES) => Err(err),
            Some(libc::ESRCH) => Ok(None),
            Some(libc::ENOENT) => Ok(None),
            _ => Ok(None),
        };
    }
    if result < size {
        return Ok(None);
    }
    let start = info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1_000_000.0;
    let zombie = info.pbi_status == libc::SZOMB;
    Ok(Some((start, zombie)))
}
#[cfg(target_os = "linux")]
fn process_info(pid: i32) -> std::io::Result<Option<(f64, bool)>> {
    if pid <= 0 {
        return Ok(None);
    }
    let path = format!("/proc/{pid}/stat");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(end) = text.rfind(')') else {
        return Ok(None);
    };
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    if fields.len() < 20 {
        return Ok(None);
    }
    let zombie = fields[0] == "Z";
    let ticks: u64 = fields[19].parse().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid /proc stat starttime",
        )
    })?;
    let btime = std::fs::read_to_string("/proc/stat")?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|text| text.trim().parse::<f64>().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "missing /proc btime")
        })?;
    let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks_per_second <= 0 {
        return Ok(None);
    }
    let start = btime + ticks as f64 / ticks_per_second as f64;
    Ok(Some((start, zombie)))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_info(_pid: i32) -> std::io::Result<Option<(f64, bool)>> {
    Ok(None)
}
