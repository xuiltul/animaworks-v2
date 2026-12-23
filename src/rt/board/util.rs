//! Small JSON / ISO-8601 helpers matching v1 `core/tasks/board/tasks.py`.
use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use rusqlite::types::ValueRef;
use rusqlite::{Row, types::Value as SqlValue};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// v1 `_json`: compact UTF-8 JSON (Python `ensure_ascii=False, separators=(",", ":")`).
pub fn json_compact(value: &Value) -> Result<String> {
    serde_json::to_string(value).context("serialize JSON")
}

/// Python truthiness for JSON values.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the scalar shapes used by waiting helpers.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse_naive(text: &str) -> Option<NaiveDateTime> {
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(text, fmt) {
            return Some(dt);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0);
    }
    None
}

/// Parse an ISO-8601 timestamp like v1 `datetime.fromisoformat`. Naive values are UTC.
pub fn parse_iso_offset(text: &str) -> Option<DateTime<FixedOffset>> {
    let replaced = text.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&replaced) {
        return Some(dt);
    }
    // Python accepts offsets without a colon (e.g. +0900) and naive forms.
    if replaced.len() >= 20 {
        let (body, offset) = replaced.split_at(replaced.len().saturating_sub(5));
        if (offset.starts_with('+') || offset.starts_with('-')) && !offset.contains(':') {
            let iso = format!("{}:{}", &offset[..3], &offset[3..]);
            if let Ok(dt) = DateTime::parse_from_rfc3339(&format!("{body}{iso}")) {
                return Some(dt);
            }
        }
    }
    if let Ok(dt) = DateTime::parse_from_str(&replaced, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt);
    }
    parse_naive(&replaced)
        .and_then(|naive| FixedOffset::east_opt(0).map(|off| off.from_utc_datetime(&naive)))
}

/// v1 `task_database_path`-style parse to UTC (`_parse_iso`).
pub fn parse_iso_utc(text: &str) -> Option<DateTime<Utc>> {
    parse_iso_offset(text).map(|dt| dt.with_timezone(&Utc))
}

/// Format a `FixedOffset` datetime like Python `datetime.isoformat()` (local time).
pub fn format_iso_local(dt: &DateTime<FixedOffset>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    let frac = if micros > 0 {
        format!(".{micros:06}")
    } else {
        String::new()
    };
    format!("{base}{frac}{}", dt.format("%:z"))
}

/// Format a UTC datetime like Python aware `datetime.isoformat()` (always +00:00).
pub fn format_iso_utc(dt: &DateTime<Utc>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    let frac = if micros > 0 {
        format!(".{micros:06}")
    } else {
        String::new()
    };
    format!("{base}{frac}+00:00")
}

/// Convert one SQLite row (all columns) to a JSON object.
pub fn row_to_value(row: &Row<'_>) -> rusqlite::Result<Value> {
    let column_count = row.as_ref().column_count();
    let mut map = Map::new();
    for i in 0..column_count {
        let name = row.as_ref().column_name(i)?.to_string();
        let value = sql_value_ref_to_json(row.get_ref(i)?);
        map.insert(name, value);
    }
    Ok(Value::Object(map))
}

fn sql_value_ref_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Number(i.into()),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => Value::String(format!("blob:{}", bytes.len())),
    }
}

pub fn sql_value_to_json(value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => Value::Number(i.into()),
        SqlValue::Real(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        SqlValue::Text(s) => Value::String(s),
        SqlValue::Blob(b) => Value::String(format!("blob:{}", b.len())),
    }
}

/// Parse a JSON column into a `Value`.
pub fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str(text).with_context(|| format!("parse JSON: {text}"))
}

fn clean_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Approximate Python `Path.resolve(strict=False)`: resolve existing symlinks
/// and normalize lexical components without creating anything.
fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let cleaned = clean_lexical(&absolute);
    if let Ok(canonical) = cleaned.canonicalize() {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (cleaned.parent(), cleaned.file_name())
        && let Ok(canonical_parent) = parent.canonicalize()
    {
        return canonical_parent.join(name);
    }
    cleaned
}

/// v1 `task_database_path` (`core/tasks/board/tasks.py:144-148`).
pub fn task_database_path(anima_dir: &Path) -> PathBuf {
    let resolved = resolve_path(anima_dir);
    let parent = resolved.parent().unwrap_or_else(|| Path::new("."));
    let root = if parent.file_name().and_then(|n| n.to_str()) == Some("animas") {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    root.join("shared").join("taskboard.sqlite3")
}
