//! Slack -> AnimaWorks Board routing (v1 `_route_to_board` + `board.post_to_board_in_shared_dir`).

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::rt::board::activity::py_dumps_spaced;
use crate::rt::config::Config;
use crate::rt::locks::locked_path;
use crate::rt::state::format_iso;

use super::inbound::SlackInboundState;
use super::text::json_truthy;

/// Validate v1 `_SAFE_NAME_RE = ^[a-z][a-z0-9_-]{0,30}$`.
fn valid_board_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let mut count = 1;
    for ch in chars {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
            return false;
        }
        count += 1;
        if count > 31 {
            return false;
        }
    }
    true
}

fn tail_records(path: &Path, limit: usize) -> Vec<Value> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut position = len;
    let mut newlines = 0usize;
    while position > 0 && newlines <= limit {
        let read_size = position.min(8192) as usize;
        position -= read_size as u64;
        if file.seek(SeekFrom::Start(position)).is_err() {
            break;
        }
        let mut buf = vec![0u8; read_size];
        let n = file.read(&mut buf).unwrap_or(0);
        buf.truncate(n);
        newlines += buf.iter().filter(|&&b| b == b'\n').count();
        chunks.push(buf);
    }
    let mut raw = Vec::new();
    for chunk in chunks.iter().rev() {
        raw.extend_from_slice(chunk);
    }
    let mut lines: Vec<&[u8]> = raw.split(|&b| b == b'\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(limit);
    let mut records = Vec::new();
    for line in &lines[start..] {
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_slice::<Value>(line)
            && value.is_object()
        {
            records.push(value);
        }
    }
    records
}

fn meta_access(meta_path: &Path) -> Result<bool, &'static str> {
    if !meta_path.exists() {
        return Ok(true);
    }
    let text = fs::read_to_string(meta_path).map_err(|_| "meta_unreadable")?;
    let value: Value = serde_json::from_str(&text).map_err(|_| "meta_unreadable")?;
    let Value::Object(map) = value else {
        return Err("meta_unreadable");
    };
    if json_truthy(map.get("closed")) {
        return Err("closed");
    }
    Ok(true)
}

/// Route one Slack message to its configured board. Returns true when a record was appended.
pub fn route_to_board(
    state: &SlackInboundState,
    config: &Config,
    channel_id: &str,
    text: &str,
    user_name: &str,
    ts: &str,
    external_kind: &str,
) -> bool {
    if !ts.is_empty() && state.mark_board_ts(ts) {
        return false;
    }
    let Some(board_name) = config
        .external_messaging
        .slack
        .board_mapping
        .get(channel_id)
        .filter(|name| !name.is_empty())
    else {
        return false;
    };
    if !valid_board_name(board_name) {
        return false;
    }
    let channels_dir = state.data_dir().join("shared").join("channels");
    let filepath = channels_dir.join(format!("{board_name}.jsonl"));
    let meta_path = channels_dir.join(format!("{board_name}.meta.json"));
    if !filepath.exists() && !meta_path.exists() {
        return false;
    }
    let ts_value = format_iso(&(state.clock())());
    let post_id = state.next_id();
    let principal_name = if user_name.is_empty() {
        "slack"
    } else {
        user_name
    };
    let kind = if external_kind == "bot" {
        "external_bot"
    } else {
        "external_user"
    };
    let mut record = Map::new();
    record.insert("ts".into(), Value::String(ts_value));
    record.insert("from".into(), Value::String(principal_name.to_string()));
    record.insert("text".into(), Value::String(text.to_string()));
    record.insert("source".into(), Value::String("slack".to_string()));
    record.insert("id".into(), Value::String(post_id));
    record.insert("kind".into(), Value::String(kind.to_string()));
    if !ts.is_empty() {
        record.insert("request_id".into(), Value::String(format!("slack:{ts}")));
    }
    let Ok(payload) = py_dumps_spaced(&Value::Object(record)) else {
        return false;
    };
    let lock_path = channels_dir.join(format!("{board_name}.jsonl.lock"));
    let Ok(_guard) = locked_path(&lock_path, true, true, true, false) else {
        return false;
    };
    if !filepath.exists() && !meta_path.exists() {
        return false;
    }
    if meta_access(&meta_path).is_err() {
        return false;
    }
    if !ts.is_empty() {
        let request_id = format!("slack:{ts}");
        for previous in tail_records(&filepath, 200).iter().rev() {
            if previous.get("request_id").and_then(Value::as_str) == Some(request_id.as_str()) {
                return false;
            }
        }
    }
    let write_result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o644)
            .open(&filepath)
            .with_context(|| format!("open board channel {}", filepath.display()))?;
        file.write_all(format!("{payload}\n").as_bytes())
            .context("append board record")?;
        Ok(())
    })();
    write_result.is_ok()
}

/// Exposed helper for parity tests of invalid channel names.
pub fn board_name_is_valid(name: &str) -> bool {
    valid_board_name(name)
}
