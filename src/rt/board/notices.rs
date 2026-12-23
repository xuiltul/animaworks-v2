//! v1 `core/tasks/board/notices.py`: batched board notice queue and digest
//! formatting. Messenger delivery (`flush_task_notices`) belongs to the shared
//! messaging layer and is intentionally omitted here.
use crate::rt::board::activity::{append_jsonl_locked, py_dumps_spaced};
use crate::rt::board::util::py_str;
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs::OpenOptions;
use std::os::unix::io::AsRawFd;
use std::path::Path;

const MAX_LINES: usize = 30;
const DETAIL_CHARS: usize = 140;

fn acquire_dir_lock(queue_dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(queue_dir).context("create task_notices dir")?;
    let path = queue_dir.join(".lock");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .context("open task_notices lock")?;
    let fd = file.as_raw_fd();
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err).context("flock task_notices");
        }
    }
    Ok(file)
}

/// v1 `queue_task_notice` (`notices.py:39-52`). Returns a warning on failure.
#[allow(clippy::too_many_arguments)]
pub fn queue_task_notice(
    shared_dir: &Path,
    actor: &str,
    to: &str,
    task_id: &str,
    action: &str,
    detail: &str,
    owner: Option<&str>,
    ts: &str,
) -> Option<String> {
    let mut record = Map::new();
    record.insert("ts".into(), Value::String(ts.to_string()));
    record.insert("actor".into(), Value::String(actor.to_string()));
    record.insert("to".into(), Value::String(to.to_string()));
    let target = match owner {
        Some(owner) => format!("{owner}/{task_id}"),
        None => task_id.to_string(),
    };
    record.insert("target".into(), Value::String(target));
    record.insert("action".into(), Value::String(action.to_string()));
    record.insert("detail".into(), Value::String(detail.to_string()));
    let write = || -> Result<()> {
        let queue_dir = shared_dir.join("task_notices");
        let _lock = acquire_dir_lock(&queue_dir)?;
        let path = queue_dir.join(format!("{actor}__{to}.jsonl"));
        let line = format!("{}\n", py_dumps_spaced(&Value::Object(record))?);
        append_jsonl_locked(&path, &line, false)
    };
    match write() {
        Ok(()) => None,
        Err(err) => Some(format!(
            "task changed, but notification to {to} could not be queued: {err}"
        )),
    }
}

/// v1 `format_digest` (`notices.py:55-64`).
pub fn format_digest(actor: &str, records: &[Value]) -> String {
    let mut lines = vec![format!(
        "{actor} changed {} task(s) on the board:",
        records.len()
    )];
    for record in records.iter().take(MAX_LINES) {
        let detail_raw = record.get("detail").map(py_str).unwrap_or_default();
        let detail: String = detail_raw.split_whitespace().collect::<Vec<_>>().join(" ");
        let detail: String = detail.chars().take(DETAIL_CHARS).collect();
        let action = record.get("action").map(py_str).unwrap_or_default();
        let target = record.get("target").map(py_str).unwrap_or_default();
        lines.push(format!("- {action} {target}: {detail}"));
    }
    if records.len() > MAX_LINES {
        lines.push(format!(
            "- ... {} more (animaworks-tool task show ID)",
            records.len() - MAX_LINES
        ));
    }
    lines.join("\n")
}
