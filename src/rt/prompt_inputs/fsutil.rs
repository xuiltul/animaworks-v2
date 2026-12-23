//! Small filesystem, time and Python-compatible JSON helpers shared by the
//! prompt trigger builders.

use anyhow::{Context, Result};
use chrono::{
    DateTime, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc, Weekday,
};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Build a unique sibling path for an atomic replace.
pub fn sibling_temp(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("tmp");
    path.with_file_name(format!(".{name}.tmp.{pid}.{n}"))
}

/// Atomically write UTF-8 text, creating parent directories as needed.
pub fn atomic_write_text(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = sibling_temp(path);
    {
        let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }
    fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Write a file with an exclusive `flock` held for the returned guard's life.
pub struct FileLockGuard {
    file: File,
    path: PathBuf,
}

impl FileLockGuard {
    pub fn lock_exclusive(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("open lock {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("flock {}", path.display()));
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Python's truthiness for JSON values.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Python `str(value)` for a JSON value, simplifying the common scalar cases.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

/// JSON string literal with Python `json.dumps(..., ensure_ascii=False)` style.
pub fn json_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// Python `json.dumps(value, ensure_ascii=False)` (default separators include
/// spaces and preserve insertion order in objects).
pub fn json_dumps_py(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(json_dumps_py).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", json_quote(k), json_dumps_py(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        other => scalar_json(other),
    }
}

fn scalar_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => json_quote(s),
        _ => json_dumps_py(value),
    }
}

/// Ordered Python-compatible JSON tree used where key order is observable.
#[derive(Clone, Debug, PartialEq)]
pub enum PyJson {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Array(Vec<PyJson>),
    Object(Vec<(String, PyJson)>),
}

impl PyJson {
    /// Render using Python's default `json.dumps(ensure_ascii=False)` spacing.
    pub fn dump(&self) -> String {
        match self {
            PyJson::Null => "null".to_string(),
            PyJson::Bool(b) => b.to_string(),
            PyJson::Int(n) => n.to_string(),
            PyJson::Str(s) => json_quote(s),
            PyJson::Array(items) => {
                let parts: Vec<String> = items.iter().map(PyJson::dump).collect();
                format!("[{}]", parts.join(", "))
            }
            PyJson::Object(entries) => {
                let parts: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| format!("{}: {}", json_quote(k), v.dump()))
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
        }
    }

    pub fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => PyJson::Null,
            Value::Bool(b) => PyJson::Bool(*b),
            Value::Number(n) => PyJson::Int(n.as_i64().unwrap_or_default()),
            Value::String(s) => PyJson::Str(s.clone()),
            Value::Array(a) => PyJson::Array(a.iter().map(PyJson::from_value).collect()),
            Value::Object(m) => PyJson::Object(
                m.iter()
                    .map(|(k, v)| (k.clone(), PyJson::from_value(v)))
                    .collect(),
            ),
        }
    }
}

/// Parse a Python 3.12 `datetime.fromisoformat` input after replacing all `Z`
/// with `+00:00`, attaching `offset` when the input is naive.
///
/// Returns Python's `str(exc)` message on failure so HTTP handlers can forward it.
pub fn parse_python_datetime(
    text: &str,
    offset: FixedOffset,
) -> std::result::Result<DateTime<FixedOffset>, String> {
    parse_python_datetime_with_awareness(text, offset).map(|(dt, _)| dt)
}

/// Like `parse_python_datetime`, also reporting whether the input carried an
/// explicit UTC offset (Python returns a naive datetime when it does not).
pub fn parse_python_datetime_with_awareness(
    text: &str,
    offset: FixedOffset,
) -> std::result::Result<(DateTime<FixedOffset>, bool), String> {
    let normalized = text.replace('Z', "+00:00");
    let invalid = || {
        format!(
            "Invalid isoformat string: {}",
            crate::web_channels::py_repr(&normalized)
        )
    };
    let bytes = normalized.as_bytes();
    if bytes.len() < 4 || !bytes[..4].iter().all(u8::is_ascii_digit) {
        return Err(invalid());
    }
    let year: i32 = normalized[..4].parse().map_err(|_| invalid())?;
    let digits = |start: usize, len: usize| -> Option<u32> {
        let end = start.checked_add(len)?;
        let slice = normalized.get(start..end)?;
        if slice.bytes().all(|b| b.is_ascii_digit()) {
            slice.parse().ok()
        } else {
            None
        }
    };
    let mut index = 4usize;
    let make_date = |year: i32, month: u32, day: u32| -> std::result::Result<NaiveDate, String> {
        if (1..=9999).contains(&year) && !(1..=12).contains(&month) {
            return Err("month must be in 1..12".to_string());
        }
        if !(1..=9999).contains(&year) {
            return Err("year must be in 1..9999".to_string());
        }
        NaiveDate::from_ymd_opt(year, month, day)
            .ok_or_else(|| "day is out of range for month".to_string())
    };
    let make_week =
        |year: i32, week: u32, weekday: u32| -> std::result::Result<NaiveDate, String> {
            let weekday = match weekday {
                1 => Weekday::Mon,
                2 => Weekday::Tue,
                3 => Weekday::Wed,
                4 => Weekday::Thu,
                5 => Weekday::Fri,
                6 => Weekday::Sat,
                7 => Weekday::Sun,
                _ => return Err(invalid()),
            };
            NaiveDate::from_isoywd_opt(year, week, weekday).ok_or_else(invalid)
        };
    let date: NaiveDate;
    if bytes.get(index) == Some(&b'-') {
        if bytes.get(index + 1) == Some(&b'W') {
            index += 2;
            let week = digits(index, 2).ok_or_else(invalid)?;
            index += 2;
            let mut weekday = 1u32;
            if bytes.get(index) == Some(&b'-') {
                index += 1;
                let day = bytes.get(index).copied().ok_or_else(invalid)?;
                if !(b'1'..=b'7').contains(&day) {
                    return Err(invalid());
                }
                weekday = (day - b'0') as u32;
                index += 1;
            }
            date = make_week(year, week, weekday)?;
        } else {
            index += 1;
            let month = digits(index, 2).ok_or_else(invalid)?;
            index += 2;
            if bytes.get(index) != Some(&b'-') {
                return Err(invalid());
            }
            index += 1;
            let day = digits(index, 2).ok_or_else(invalid)?;
            index += 2;
            date = make_date(year, month, day)?;
        }
    } else if bytes.get(index) == Some(&b'W') {
        index += 1;
        let week = digits(index, 2).ok_or_else(invalid)?;
        index += 2;
        let mut weekday = 1u32;
        if bytes.get(index).is_some_and(u8::is_ascii_digit) {
            let day = bytes[index];
            if !(b'1'..=b'7').contains(&day) {
                return Err(invalid());
            }
            weekday = (day - b'0') as u32;
            index += 1;
        }
        date = make_week(year, week, weekday)?;
    } else {
        let month = digits(index, 2).ok_or_else(invalid)?;
        let day = digits(index + 2, 2).ok_or_else(invalid)?;
        index += 4;
        date = make_date(year, month, day)?;
    }

    let mut hour = 0u32;
    let mut minute = 0u32;
    let mut second = 0u32;
    let mut micros = 0u32;
    let mut parsed_offset: Option<FixedOffset> = None;
    if index < normalized.len() {
        let sep = normalized[index..].chars().next().ok_or_else(invalid)?;
        index += sep.len_utf8();
        let rest = &normalized[index..];
        if rest.is_empty() {
            return Err(invalid());
        }
        let offset_pos = rest.find(['+', '-']);
        let (time_part, offset_part) = match offset_pos {
            Some(pos) => (&rest[..pos], Some(&rest[pos..])),
            None => (rest, None),
        };
        let (base_time, fraction) = match time_part.find(['.', ',']) {
            Some(pos) => (&time_part[..pos], Some(&time_part[pos + 1..])),
            None => (time_part, None),
        };
        let micros_from_fraction = || -> std::result::Result<u32, String> {
            let Some(frac) = fraction else {
                return Ok(0);
            };
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            let taken: String = frac.chars().take(6).collect();
            let padded = format!("{taken:0<6}");
            padded.parse::<u32>().map_err(|_| invalid())
        };
        if base_time.contains(':') {
            let fields: Vec<&str> = base_time.split(':').collect();
            if fields.is_empty() || fields.len() > 3 || fields.iter().any(|f| f.len() != 2) {
                return Err(invalid());
            }
            hour = fields[0].parse().map_err(|_| invalid())?;
            if fields.len() >= 2 {
                minute = fields[1].parse().map_err(|_| invalid())?;
            }
            if fields.len() == 3 {
                second = fields[2].parse().map_err(|_| invalid())?;
            }
        } else {
            if !matches!(base_time.len(), 2 | 4 | 6)
                || !base_time.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid());
            }
            hour = base_time[..2].parse().map_err(|_| invalid())?;
            if base_time.len() >= 4 {
                minute = base_time[2..4].parse().map_err(|_| invalid())?;
            }
            if base_time.len() == 6 {
                second = base_time[4..6].parse().map_err(|_| invalid())?;
            }
        }
        micros = micros_from_fraction()?;
        if hour > 23 {
            return Err("hour must be in 0..23".to_string());
        }
        if minute > 59 {
            return Err("minute must be in 0..59".to_string());
        }
        if second > 59 {
            return Err("second must be in 0..59".to_string());
        }
        if let Some(offset_text) = offset_part {
            let sign = match offset_text.as_bytes().first().copied() {
                Some(b'+') => 1i64,
                Some(b'-') => -1i64,
                _ => return Err(invalid()),
            };
            let body = &offset_text[1..];
            let (base, frac) = match body.find(['.', ',']) {
                Some(pos) => (&body[..pos], Some(&body[pos + 1..])),
                None => (body, None),
            };
            if let Some(frac) = frac
                && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(invalid());
            }
            let mut parts: Vec<String> = Vec::new();
            if base.contains(':') {
                let fields: Vec<&str> = base.split(':').collect();
                if fields.is_empty()
                    || fields.len() > 3
                    || fields
                        .iter()
                        .any(|f| f.len() != 2 || !f.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err(invalid());
                }
                parts.extend(fields.iter().map(|s| s.to_string()));
            } else {
                if !matches!(base.len(), 2 | 4 | 6) || !base.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid());
                }
                let mut pos = 0;
                while pos < base.len() {
                    parts.push(base[pos..pos + 2].to_string());
                    pos += 2;
                }
            }
            let oh: i64 = parts[0].parse().map_err(|_| invalid())?;
            let om: i64 = parts
                .get(1)
                .map(|s| s.parse().map_err(|_| invalid()))
                .transpose()?
                .unwrap_or(0);
            let os: i64 = parts
                .get(2)
                .map(|s| s.parse().map_err(|_| invalid()))
                .transpose()?
                .unwrap_or(0);
            let total = sign * (oh * 3600 + om * 60 + os);
            if total <= -86400 || total >= 86400 {
                let days = total.div_euclid(86400);
                let rem = total.rem_euclid(86400);
                let mut pieces = Vec::new();
                if days != 0 {
                    pieces.push(format!("days={days}"));
                }
                if rem != 0 {
                    pieces.push(format!("seconds={rem}"));
                }
                let repr = if pieces.is_empty() {
                    "datetime.timedelta(0)".to_string()
                } else {
                    format!("datetime.timedelta({})", pieces.join(", "))
                };
                return Err(format!(
                    "offset must be a timedelta strictly between -timedelta(hours=24) and timedelta(hours=24), not {repr}."
                ));
            }
            parsed_offset = Some(FixedOffset::east_opt(total as i32).ok_or_else(invalid)?);
        }
    }
    let naive = date
        .and_hms_micro_opt(hour, minute, second, micros)
        .ok_or_else(invalid)?;
    let aware = parsed_offset.is_some();
    let zone = parsed_offset.unwrap_or(offset);
    let dt = zone
        .from_local_datetime(&naive)
        .single()
        .ok_or_else(invalid)?;
    Ok((dt, aware))
}

/// Parse an ISO8601 string the way v1's `datetime.fromisoformat` + `ensure_aware`
/// does: naive timestamps are anchored to `offset`; invalid values return None.
pub fn parse_timestamp(text: &str, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, fmt) {
            return match offset.from_local_datetime(&naive) {
                LocalResult::Single(d) => Some(d),
                LocalResult::Ambiguous(d, _) => Some(d),
                LocalResult::None => None,
            };
        }
    }
    // Some Python inputs include a numeric offset without a colon.
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt.with_timezone(&dt.offset().fix()));
    }
    None
}

/// Format a timestamp in the app timezone using `strftime`.
pub fn format_local(dt: DateTime<FixedOffset>, fmt: &str, offset: FixedOffset) -> String {
    dt.with_timezone(&offset).format(fmt).to_string()
}

/// Current UTC timestamp like v1 `now_iso()` (`+00:00` suffix, microseconds
/// preserved when nonzero by chrono's default `to_rfc3339`).
pub fn now_iso_utc(now: DateTime<FixedOffset>) -> String {
    now.with_timezone(&Utc).to_rfc3339()
}

/// Python-style current timestamp for an Env's instant.
pub fn now_iso(now: DateTime<FixedOffset>) -> String {
    now.to_rfc3339()
}

/// Read UTF-8 text; missing or unreadable returns None.
pub fn read_text_lossy_opt(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()
}

/// Read UTF-8 text or empty string (v1 MemoryManager `_read` behavior).
pub fn read_text_or_empty(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[cfg(test)]
mod python_fromisoformat_tests {
    use super::*;

    /// Expected values recorded from Python 3.12 `datetime.fromisoformat` in the v1 venv, after
    /// replacing `Z` with `+00:00` and attaching JST to naive results (the `before` query rule).
    #[test]
    fn parse_python_datetime_matches_python_fromisoformat() {
        let cases: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/rt/fromisoformat/cases.json"
        )))
        .unwrap();
        let jst = FixedOffset::east_opt(9 * 3600).unwrap();
        let mut failures = Vec::new();
        for case in cases.as_array().unwrap() {
            let input = case["input"].as_str().unwrap();
            let got = parse_python_datetime(&input.replace('Z', "+00:00"), jst);
            match (case.get("ok").and_then(|v| v.as_str()), got) {
                (Some(want), Ok(dt)) => {
                    let epoch_us = case["epoch_us"].as_i64().unwrap();
                    let offset_s = case["offset_s"].as_i64().unwrap();
                    if dt.timestamp_micros() != epoch_us
                        || i64::from(dt.offset().local_minus_utc()) != offset_s
                    {
                        failures.push(format!("{input:?}: got {dt}, want {want}"));
                    }
                }
                (None, Err(msg)) => {
                    let want = case["err"].as_str().unwrap();
                    if msg != want {
                        failures.push(format!("{input:?}: error {msg:?}, want {want:?}"));
                    }
                }
                (Some(want), Err(msg)) => {
                    failures.push(format!("{input:?}: error {msg:?}, want {want}"))
                }
                (None, Ok(dt)) => {
                    failures.push(format!("{input:?}: accepted as {dt}, want an error"))
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
