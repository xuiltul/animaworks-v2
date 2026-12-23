//! Minimal v1 activity log JSONL append helper (`core/activity/logger.py:281-312`).
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// One activity log entry. Empty fields are omitted like v1 `ActivityEntry.to_dict`.
#[derive(Debug, Clone, Default)]
pub struct ActivityEvent {
    pub type_: String,
    pub content: String,
    pub summary: String,
    pub from_person: String,
    pub to_person: String,
    pub channel: String,
    pub tool: String,
    pub via: String,
    pub meta: Vec<(String, Value)>,
    pub origin: String,
    pub origin_chain: Vec<String>,
    pub ctx: String,
}

fn json_string(value: &str) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

/// Python `json.dumps(value, ensure_ascii=False)` default spacing (`", "`, `": "`).
pub fn py_dumps_spaced(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => json_string(s)?,
        Value::Array(items) => {
            let parts = items
                .iter()
                .map(py_dumps_spaced)
                .collect::<Result<Vec<_>>>()?;
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let mut parts = Vec::with_capacity(map.len());
            for (key, val) in map {
                parts.push(format!("{}: {}", json_string(key)?, py_dumps_spaced(val)?));
            }
            format!("{{{}}}", parts.join(", "))
        }
    })
}

fn meta_value(meta: &[(String, Value)]) -> Value {
    let mut map = Map::new();
    for (key, value) in meta {
        map.insert(key.clone(), value.clone());
    }
    Value::Object(map)
}

/// Serialize an activity entry in v1 `ActivityEntry.to_dict()` order.
pub fn event_line(ts: &str, event: &ActivityEvent) -> Result<String> {
    let mut fields: Vec<(String, String)> = Vec::new();
    if !ts.is_empty() {
        fields.push(("ts".into(), json_string(ts)?));
    }
    if !event.type_.is_empty() {
        fields.push(("type".into(), json_string(&event.type_)?));
    }
    for (key, val) in [("content", &event.content), ("summary", &event.summary)] {
        if !val.is_empty() {
            fields.push((key.into(), json_string(val)?));
        }
    }
    for (key, val) in [
        ("channel", &event.channel),
        ("tool", &event.tool),
        ("via", &event.via),
    ] {
        if !val.is_empty() {
            fields.push((key.into(), json_string(val)?));
        }
    }
    if !event.meta.is_empty() {
        let value = meta_value(&event.meta);
        fields.push(("meta".into(), py_dumps_spaced(&value)?));
    }
    if !event.origin.is_empty() {
        fields.push(("origin".into(), json_string(&event.origin)?));
    }
    if !event.origin_chain.is_empty() {
        let value = Value::Array(
            event
                .origin_chain
                .iter()
                .map(|s| Value::String(s.clone()))
                .collect(),
        );
        fields.push(("origin_chain".into(), py_dumps_spaced(&value)?));
    }
    if !event.ctx.is_empty() {
        fields.push(("ctx".into(), json_string(&event.ctx)?));
    }
    // v1 `to_dict` pops and re-appends `from_person`/`to_person`, so these
    // renamed keys sort at the end in `from`, `to` order.
    if !event.from_person.is_empty() {
        fields.push(("from".into(), json_string(&event.from_person)?));
    }
    if !event.to_person.is_empty() {
        fields.push(("to".into(), json_string(&event.to_person)?));
    }
    let mut out = String::from("{");
    for (i, (key, val)) in fields.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&json_string(key)?);
        out.push_str(": ");
        out.push_str(val);
    }
    out.push('}');
    Ok(out)
}

/// Append one pre-encoded JSONL payload under the v1 adjacent `.lock` flock.
pub(crate) fn append_jsonl_locked(path: &Path, payload: &str, fsync: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("create jsonl dir")?;
    }
    let lock_path = path.with_file_name(format!(
        "{}.lock",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let lock_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .context("open jsonl lock")?;
    let fd = lock_file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err).context("flock jsonl");
        }
    }
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o644)
            .open(path)
            .context("open jsonl file")?;
        file.write_all(payload.as_bytes())
            .context("write jsonl file")?;
        if fsync {
            file.sync_all().context("fsync jsonl file")?;
        }
        Ok(())
    })();
    unsafe {
        libc::flock(fd, libc::LOCK_UN);
    }
    result
}

/// Append one entry to `anima_dir/activity_log/<YYYY-MM-DD>.jsonl` with the
/// v1 `.lock` flock and fsync.
pub fn log(anima_dir: &Path, ts: &str, event: &ActivityEvent) -> Result<()> {
    let date: String = ts.chars().take(10).collect();
    let log_dir = anima_dir.join("activity_log");
    fs::create_dir_all(&log_dir).context("create activity_log dir")?;
    let path = log_dir.join(format!("{date}.jsonl"));
    let payload = format!("{}\n", event_line(ts, event)?);
    append_jsonl_locked(&path, &payload, true)
}
