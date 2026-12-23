//! Mixed v1 Python / Rust DB compatibility test.
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_json;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn entry_value(entry: &TaskEntry) -> Result<Value> {
    Ok(serde_json::to_value(entry)?)
}

fn v1_python_script(data_dir: &Path, script: &str) -> Result<Value> {
    let v1_root = std::env::var("ANIMAWORKS_V1_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/Users/user/dev/animaworks"));
    let python = std::env::var("ANIMAWORKS_V1_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|_| v1_root.join(".venv/bin/python"));
    if !python.exists() {
        bail!("v1 python not found at {}", python.display());
    }
    let output = Command::new(&python)
        .arg("-c")
        .arg(script)
        .arg(data_dir)
        .current_dir(&v1_root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("ANIMAWORKS_DATA_DIR", data_dir)
        .env("HOME", data_dir)
        .env("PYTHONPATH", &v1_root)
        .output()
        .with_context(|| format!("run v1 python {}", python.display()))?;
    if !output.status.success() {
        bail!(
            "v1 python failed (status {}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let stdout = String::from_utf8(output.stdout)?;
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| anyhow!("v1 python produced no output"))?;
    parse_json(line).with_context(|| format!("parse v1 output: {line}"))
}

#[test]
fn mixed_v1_writes_rust_claims_finishes_v1_reads_back() -> Result<()> {
    const WRITE_SCRIPT: &str = r#"
import json, sys
from pathlib import Path
from core.schemas import TaskEntry
from core.tasks.board.tasks import TaskStore

data = Path(sys.argv[1])
store = TaskStore(data / "shared" / "taskboard.sqlite3")
submit_results = []
for task_id in ("mixed-1", "mixed-2"):
    entry = TaskEntry(
        task_id=task_id,
        ts="2026-12-19T09:00:00+00:00",
        source="human",
        original_instruction=f"seed {task_id}",
        assignee="alpha",
        status="pending",
        summary=f"summary {task_id}",
        relay_chain=[],
        updated_at="2026-12-19T09:00:00+00:00",
        meta={"mixed": "seed", task_id: {"nested": 1}},
    )
    payload = {
        "task_id": task_id,
        "instruction": f"input {task_id}",
        "reply_to": task_id,
        "unknown_payload_field": "kept-payload",
    }
    submit_results.append(store.submit("alpha", entry, payload))
print(json.dumps({"submitted": submit_results, "count": len(submit_results)}, ensure_ascii=False))
"#;
    const READ_SCRIPT: &str = r#"
import json, sys
from pathlib import Path
from core.tasks.board.tasks import TaskStore

data = Path(sys.argv[1])
store = TaskStore(data / "shared" / "taskboard.sqlite3")
entries = store.read("alpha", archived=True)
print(json.dumps({
    "entries": {
        task_id: entry.model_dump()
        for task_id, entry in sorted(entries.items())
    },
    "active_attempts": store.active_attempts("alpha"),
    "pending": store.pending("alpha"),
}, ensure_ascii=False))
"#;

    let tmp = tempfile::tempdir()?;
    let data_dir = tmp.path();
    fs::create_dir_all(data_dir.join("shared"))?;
    fs::create_dir_all(data_dir.join("animas").join("alpha"))?;
    fs::create_dir_all(data_dir.join("jobs"))?;

    let write_result = v1_python_script(data_dir, WRITE_SCRIPT)?;
    assert_eq!(write_result["count"], json!(2), "v1 seeded two tasks");

    let board = Board::open(data_dir)?;
    let read = board.read("alpha", true)?;
    assert_eq!(read.len(), 2);
    assert_eq!(read["mixed-1"].status, "pending");
    assert_eq!(read["mixed-2"].status, "pending");
    let mixed_one = entry_value(&read["mixed-1"])?;
    assert_eq!(
        mixed_one["meta"]["mixed-1"],
        json!({ "nested": 1 }),
        "nested meta survives Rust read"
    );
    let input = board
        .get_input("alpha", "mixed-1")?
        .context("mixed-1 input should exist")?;
    assert_eq!(input["unknown_payload_field"], "kept-payload");

    let pending: Vec<String> = board
        .pending("alpha")?
        .iter()
        .filter_map(|item| item.get("task_id").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    assert!(pending.contains(&"mixed-1".to_string()));
    assert!(pending.contains(&"mixed-2".to_string()));

    let identity = json!({ "anima": "alpha", "task_id": "mixed-1" });
    let claimed = board
        .claim("alpha", "mixed-1", &identity, 1)?
        .context("Rust should claim v1 task")?;
    let token = claimed["_attempt_token"]
        .as_str()
        .context("claim payload missing token")?
        .to_string();
    assert_eq!(claimed["task_id"], json!("mixed-1"));
    assert_eq!(claimed["unknown_payload_field"], json!("kept-payload"));
    assert_eq!(board.active_attempts("alpha")?.len(), 1);

    assert!(board.finish(
        &token,
        "done",
        "normal",
        Some("finished by rust"),
        "state/task_results/mixed-1/out.md",
        true,
    )?);
    assert_eq!(board.active_attempts("alpha")?.len(), 0);
    let finished = board
        .get("alpha", "mixed-1", true)?
        .context("finished mixed-1 should remain")?;
    assert_eq!(finished.status, "done");
    assert_eq!(finished.summary, "finished by rust");
    let finished_value = entry_value(&finished)?;
    assert_eq!(finished_value["meta"]["mixed"], json!("seed"));

    let read_back = v1_python_script(data_dir, READ_SCRIPT)?;
    let entries = read_back["entries"]
        .as_object()
        .context("v1 read-back entries")?;
    assert_eq!(entries["mixed-1"]["status"], json!("done"));
    assert_eq!(entries["mixed-1"]["summary"], json!("finished by rust"));
    assert_eq!(
        entries["mixed-1"]["meta"]["mixed-1"],
        json!({ "nested": 1 })
    );
    assert_eq!(entries["mixed-2"]["status"], json!("pending"));
    assert_eq!(
        read_back["active_attempts"].as_array().map(Vec::len),
        Some(0)
    );
    let pending_back = read_back["pending"]
        .as_array()
        .context("v1 pending read-back")?;
    assert_eq!(pending_back.len(), 1);
    assert_eq!(pending_back[0]["task_id"], json!("mixed-2"));
    Ok(())
}
