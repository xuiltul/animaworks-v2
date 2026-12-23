//! Shared fixtures/helpers for `rt::board` unit test modules.
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::store::Board;
use crate::rt::board::util::parse_iso_offset;
use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

pub(crate) const NOW: &str = "2026-01-02T03:04:05+09:00";

pub(crate) struct Fixture {
    pub(crate) root: PathBuf,
    pub(crate) _tmp: TempDir,
    pub(crate) board: Board,
    pub(crate) clock: Arc<Mutex<DateTime<FixedOffset>>>,
}

pub(crate) fn fixture() -> Result<Fixture> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().to_path_buf();
    fs::create_dir_all(root.join("shared"))?;
    for anima in ["alpha", "beta", "gamma"] {
        fs::create_dir_all(root.join("animas").join(anima).join("activity_log"))?;
    }
    fs::create_dir_all(root.join("jobs"))?;
    let now = parse_iso_offset(NOW).ok_or_else(|| anyhow::anyhow!("bad NOW"))?;
    let clock_state = Arc::new(Mutex::new(now));
    let clock_for_board = clock_state.clone();
    let clock: crate::rt::board::store::ClockFn =
        Arc::new(move || *clock_for_board.lock().expect("clock"));
    let counter = Arc::new(Mutex::new(0u64));
    let token_counter = counter.clone();
    let token: crate::rt::board::store::TokenFn = Arc::new(move || {
        let mut guard = token_counter.lock().expect("token");
        *guard += 1;
        format!("{:032x}", *guard)
    });
    let board = Board::open_with(
        root.join("shared").join("taskboard.sqlite3"),
        false,
        clock,
        token,
    )?;
    Ok(Fixture {
        root,
        _tmp: tmp,
        board,
        clock: clock_state,
    })
}

pub(crate) fn entry(id: &str, status: &str, meta: Map<String, Value>) -> TaskEntry {
    TaskEntry {
        task_id: id.to_string(),
        ts: NOW.to_string(),
        source: "human".to_string(),
        original_instruction: format!("do {id}"),
        assignee: "alpha".to_string(),
        status: status.to_string(),
        summary: format!("summary {id}"),
        relay_chain: Vec::new(),
        updated_at: NOW.to_string(),
        meta,
        extra: Map::new(),
    }
}

pub(crate) fn input_payload(id: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("task_id".into(), Value::String(id.to_string()));
    payload.insert("instruction".into(), Value::String(format!("run {id}")));
    payload
}

pub(crate) fn submit(board: &Board, anima: &str, id: &str) -> Result<()> {
    let mut e = entry(id, "pending", Map::new());
    e.assignee = anima.to_string();
    board.submit(anima, e, &input_payload(id), false)?;
    Ok(())
}

pub(crate) fn claim_token(board: &Board, anima: &str, id: &str) -> Result<String> {
    let identity = json!({"anima": anima, "task_id": id});
    let claimed = board
        .claim(anima, id, &identity, 1)?
        .ok_or_else(|| anyhow::anyhow!("expected claim"))?;
    Ok(claimed
        .get("_attempt_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

pub(crate) fn assert_err_contains(result: Result<impl std::fmt::Debug>, needle: &str) {
    match result {
        Ok(value) => panic!("expected error containing {needle}, got Ok({value:?})"),
        Err(error) => {
            let text = error.to_string();
            assert!(
                text.contains(needle),
                "expected error containing {needle:?}, got {text:?}"
            );
        }
    }
}
