//! Atomic state helpers and specific state files, ported from v1
//! `core/platform/atomic_io.py`, `core/platform/state_writer.py`,
//! `core/anima/heartbeat_pacing.py` and `core/memory/manager.py`.
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::{Map, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::rt::locks::locked_path;

pub const HEARTBEAT_DONE_FILE: &str = "state/heartbeat_done.json";
pub const HEARTBEAT_NEXT_FILE: &str = "state/heartbeat_next.json";
pub const CURRENT_STATE_FILE: &str = "state/current_state.md";
pub const MIN_EFFECTIVE_INTERVAL_MINUTES: i64 = 5;

/// v1 fallback timezone (`core/time_utils.py`): Asia/Tokyo (+09:00).
pub fn app_offset() -> FixedOffset {
    FixedOffset::east_opt(9 * 3600).expect("valid +09:00 offset")
}

pub fn now_local() -> DateTime<FixedOffset> {
    UtcNow.with_offset(app_offset())
}

struct UtcNow;
impl UtcNow {
    fn with_offset(&self, offset: FixedOffset) -> DateTime<FixedOffset> {
        let utc = chrono::Utc::now();
        offset.from_utc_datetime(&utc.naive_utc())
    }
}

/// Python `datetime.isoformat()` equivalent: fractional seconds are omitted
/// when zero and emitted with six digits otherwise.
pub fn format_iso(dt: &DateTime<FixedOffset>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    let offset = dt.format("%:z").to_string();
    if micros == 0 {
        format!("{base}{offset}")
    } else {
        format!("{base}.{micros:06}{offset}")
    }
}

/// CPython `datetime.fromtimestamp(t)` split of a float timestamp into whole seconds and
/// microseconds: `modf`, then round-half-even on the microseconds
/// (`pytime_double_to_denominator` with `_PyTime_ROUND_HALF_EVEN`).
pub fn py_fromtimestamp_parts(t: f64) -> (i64, u32) {
    let mut intpart = t.trunc();
    let floatpart = (t - intpart) * 1e6;
    let mut rounded = floatpart.round();
    if (floatpart - rounded).abs() == 0.5 {
        rounded = 2.0 * (floatpart / 2.0).round();
    }
    if rounded >= 1e6 {
        rounded -= 1e6;
        intpart += 1.0;
    } else if rounded < 0.0 {
        rounded += 1e6;
        intpart -= 1.0;
    }
    (intpart as i64, rounded as u32)
}

/// v1 `datetime.fromtimestamp(path.stat().st_mtime, tz=get_app_timezone()).isoformat()`:
/// `st_mtime` is the float `sec + nsec * 1e-9`, so sub-second mtimes keep (rounded)
/// microseconds rather than being truncated.
pub fn py_mtime_iso(path: &Path) -> Option<String> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    let t = since.as_secs() as f64 + f64::from(since.subsec_nanos()) * 1e-9;
    let (secs, micros) = py_fromtimestamp_parts(t);
    DateTime::from_timestamp(secs, micros * 1000)
        .map(|dt| format_iso(&dt.with_timezone(&app_offset())))
}

pub fn now_iso() -> String {
    format_iso(&now_local())
}

pub fn today_local() -> NaiveDate {
    now_local().date_naive()
}

/// Parse an ISO timestamp (aware or naive; naive uses +09:00 like `ensure_aware`).
pub fn parse_iso_aware(value: &str) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt);
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return app_offset().from_local_datetime(&naive).single();
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return app_offset().from_local_datetime(&naive).single();
    }
    None
}

/// Formatting options for `atomic_write_json_opts`, matching v1
/// `atomic_write_json`.
#[derive(Debug, Clone)]
pub struct JsonWriteOptions {
    /// `None` = compact-with-spaces (Python `json.dumps` default), `Some(n)` =
    /// pretty-print with `n` spaces per level.
    pub indent: Option<usize>,
    pub trailing_newline: bool,
    pub sort_keys: bool,
    pub mode: Option<u32>,
    pub fsync_dir: bool,
}

impl Default for JsonWriteOptions {
    fn default() -> Self {
        Self {
            indent: Some(2),
            trailing_newline: true,
            sort_keys: false,
            mode: None,
            fsync_dir: false,
        }
    }
}

impl JsonWriteOptions {
    pub fn compact() -> Self {
        Self {
            indent: None,
            trailing_newline: false,
            ..Self::default()
        }
    }
}

fn encode_json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn format_python_float(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    // Python repr: the shortest digits that read back to the same double, the
    // nearest such with ties to even. Rust's shortest `{:e}` breaks exact
    // ties the other way, so take the first correctly rounded precision that
    // round-trips instead.
    let scientific = (0..17)
        .map(|precision| format!("{value:.precision$e}"))
        .find(|text| text.parse::<f64>().ok() == Some(value))
        .unwrap_or_else(|| format!("{value:.16e}"));
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if !(-4..16).contains(&exponent) {
        out.push(digits.chars().next().unwrap_or('0'));
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        let abs = exponent.unsigned_abs();
        if abs < 10 {
            out.push('0');
        }
        out.push_str(&abs.to_string());
    } else if exponent >= 0 {
        let int_len = exponent as usize + 1;
        if digits.len() <= int_len {
            out.push_str(&digits);
            for _ in digits.len()..int_len {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(&digits[..int_len]);
            out.push('.');
            out.push_str(&digits[int_len..]);
        }
    } else {
        out.push_str("0.");
        for _ in 0..(-exponent - 1) {
            out.push('0');
        }
        out.push_str(&digits);
    }
    out
}

fn write_compact(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if n.is_f64()
                && let Some(value) = n.as_f64()
            {
                out.push_str(&format_python_float(value));
                return;
            }
            out.push_str(&n.to_string());
        }
        Value::String(s) => out.push_str(&encode_json_string(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (key, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&encode_json_string(key));
                out.push_str(": ");
                write_compact(item, out);
            }
            out.push('}');
        }
    }
}

fn sorted_entries(map: &Map<String, Value>, sort: bool) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    if sort {
        entries.sort_by(|a, b| a.0.cmp(b.0));
    }
    entries
}

fn write_pretty(value: &Value, level: usize, width: usize, sort: bool, out: &mut String) {
    match value {
        Value::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat((level + 1) * width));
                write_pretty(item, level + 1, width, sort, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(level * width));
            out.push(']');
        }
        Value::Object(map) if !map.is_empty() => {
            out.push_str("{\n");
            let entries = sorted_entries(map, sort);
            for (i, (key, item)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                out.push_str(&" ".repeat((level + 1) * width));
                out.push_str(&encode_json_string(key));
                out.push_str(": ");
                write_pretty(item, level + 1, width, sort, out);
            }
            out.push('\n');
            out.push_str(&" ".repeat(level * width));
            out.push('}');
        }
        _ => write_compact(value, out),
    }
}

/// Python-compatible JSON serialization with configurable indentation.
pub fn serialize_json(value: &Value, indent: Option<usize>, sort_keys: bool) -> String {
    let mut out = String::new();
    match indent {
        None => write_compact(value, &mut out),
        Some(width) => write_pretty(value, 0, width, sort_keys, &mut out),
    }
    out
}

pub fn serialize_json_compact(value: &Value) -> String {
    serialize_json(value, None, false)
}

fn fsync_directory(directory: &Path) {
    if let Ok(dir) = File::open(directory) {
        let _ = dir.sync_all();
    }
}

/// Port of v1 `atomic_write_bytes(path, data, mode, fsync_dir)`.
pub fn atomic_write_bytes(
    path: &Path,
    data: &[u8],
    mode: Option<u32>,
    fsync_dir: bool,
) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create directory {}", parent.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let mut last_err = None;
    for _ in 0..16 {
        let temp_name = format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple());
        let temp_path = parent.join(temp_name);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("create temp file {}", temp_path.display()));
            }
        };
        let write_result = (|| -> Result<()> {
            file.write_all(data)
                .with_context(|| format!("write temp file {}", temp_path.display()))?;
            file.flush()
                .with_context(|| format!("flush temp file {}", temp_path.display()))?;
            file.sync_all()
                .with_context(|| format!("fsync temp file {}", temp_path.display()))?;
            drop(file);
            if let Some(mode) = mode {
                std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))
                    .with_context(|| format!("chmod temp file {}", temp_path.display()))?;
            }
            std::fs::rename(&temp_path, path)
                .with_context(|| format!("replace {}", path.display()))?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&temp_path);
            return Err(err);
        }
        if fsync_dir {
            fsync_directory(parent);
        }
        return Ok(());
    }
    Err(last_err
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow!("unable to create temp file for {}", path.display())))
}

/// Port of v1 `atomic_write_text(path, text, encoding, mode, fsync_dir)`.
pub fn atomic_write_text(
    path: &Path,
    text: &str,
    mode: Option<u32>,
    fsync_dir: bool,
) -> Result<()> {
    atomic_write_bytes(path, text.as_bytes(), mode, fsync_dir)
}

/// Default `atomic_write_json(path, obj)`: indent=2, trailing newline.
pub fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    atomic_write_json_opts(path, value, &JsonWriteOptions::default())
}

pub fn atomic_write_json_opts(path: &Path, value: &Value, opts: &JsonWriteOptions) -> Result<()> {
    let mut text = serialize_json(value, opts.indent, opts.sort_keys);
    if opts.trailing_newline {
        text.push('\n');
    }
    atomic_write_text(path, &text, opts.mode, opts.fsync_dir)
}

/// Port of v1 `append_jsonl_locked`.
pub fn append_jsonl_locked(
    path: &Path,
    record: Option<&Value>,
    raw_line: Option<&str>,
    fsync: bool,
    lock_held: bool,
) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    let line = if let Some(raw) = raw_line {
        if record.is_some() {
            bail!("raw_line and record cannot both be provided");
        }
        let stripped = raw.trim_end_matches(['\r', '\n']);
        if stripped.contains('\n') || stripped.contains('\r') {
            bail!("raw JSONL records must contain exactly one line");
        }
        format!("{stripped}\n")
    } else {
        let record = record.ok_or_else(|| anyhow!("append_jsonl_locked requires a record"))?;
        format!("{}\n", serialize_json_compact(record))
    };
    let mut lock_guard = None;
    if !lock_held {
        lock_guard = Some(locked_path(
            &crate::rt::locks::sibling_lock_path(path),
            true,
            true,
            true,
            false,
        )?);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open append target {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("append {}", path.display()))?;
    if fsync {
        file.flush()
            .with_context(|| format!("flush {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("fsync {}", path.display()))?;
    }
    drop(lock_guard);
    Ok(())
}

/// Options for `update_json`, mirroring v1 `update_json` keyword arguments.
#[derive(Debug, Clone, Default)]
pub struct UpdateJsonOptions {
    pub mode: Option<u32>,
    pub always_write: bool,
    pub write_if_missing: bool,
}

impl UpdateJsonOptions {
    pub fn with_mode(mode: u32) -> Self {
        Self {
            mode: Some(mode),
            always_write: false,
            write_if_missing: true,
        }
    }
    pub fn new(mode: Option<u32>, always_write: bool, write_if_missing: bool) -> Self {
        Self {
            mode,
            always_write,
            write_if_missing,
        }
    }
}

/// Port of v1 `update_json(path, fn, mode, always_write, write_if_missing)`.
///
/// The callback mutates the object in place; a returned value is represented
/// by mutating `current`. Missing files start as `{}` and malformed or
/// non-object JSON is rejected without writing.
pub fn update_json<F>(path: &Path, options: &UpdateJsonOptions, callback: F) -> Result<Value>
where
    F: FnOnce(&mut Value) -> Result<()>,
{
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    let lock_path = crate::rt::locks::sibling_lock_path(path);
    let _guard = locked_path(&lock_path, true, true, true, false)?;
    let existed = path.exists();
    let mut current = if existed {
        let mut text = String::new();
        File::open(path)
            .with_context(|| format!("open {}", path.display()))?
            .read_to_string(&mut text)
            .with_context(|| format!("read {}", path.display()))?;
        let parsed: Value = serde_json::from_str(&text)
            .with_context(|| format!("parse JSON in {}", path.display()))?;
        if !parsed.is_object() {
            bail!("Expected a JSON object in {}", path.display());
        }
        parsed
    } else {
        Value::Object(Map::new())
    };
    let original = current.clone();
    callback(&mut current)?;
    if !current.is_object() {
        bail!("JSON update callback must return a dict or None");
    }
    if options.always_write || current != original || (options.write_if_missing && !existed) {
        let opts = JsonWriteOptions {
            mode: options.mode,
            ..JsonWriteOptions::default()
        };
        atomic_write_json_opts(path, &current, &opts)?;
    }
    Ok(current)
}

/// Port of v1 `cleanup_tmp_files(directory, prefix=".")`.
pub fn cleanup_tmp_files(directory: &Path, prefix: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(prefix)
            && name.ends_with(".tmp")
            && std::fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

// ── Specific state files and heartbeat pacing ────────────────────────────

pub fn heartbeat_done_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join(HEARTBEAT_DONE_FILE)
}
pub fn heartbeat_next_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join(HEARTBEAT_NEXT_FILE)
}
pub fn current_state_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join(CURRENT_STATE_FILE)
}
pub fn heartbeat_checkpoint_path(anima_dir: &Path) -> PathBuf {
    anima_dir.join("state").join("heartbeat_checkpoint.json")
}

/// v1 `write_heartbeat_checkpoint`: compact JSON without a trailing newline.
pub fn write_heartbeat_checkpoint(anima_dir: &Path, checkpoint: &Value) -> Result<()> {
    let opts = JsonWriteOptions {
        indent: None,
        trailing_newline: false,
        ..Default::default()
    };
    atomic_write_json_opts(&heartbeat_checkpoint_path(anima_dir), checkpoint, &opts)
}

/// v1 `clear_heartbeat_checkpoint`: unlink the checkpoint if present.
pub fn clear_heartbeat_checkpoint(anima_dir: &Path) -> Result<()> {
    match std::fs::remove_file(heartbeat_checkpoint_path(anima_dir)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| {
            format!(
                "delete checkpoint {}",
                heartbeat_checkpoint_path(anima_dir).display()
            )
        }),
    }
}

pub fn read_json_object_opt(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Port of `read_status` (`core/platform/status_store.py`).
pub fn read_status(anima_dir: &Path) -> Map<String, Value> {
    read_json_object_opt(&anima_dir.join("status.json")).unwrap_or_default()
}

/// Write `state/heartbeat_done.json` with v1 `atomic_write_json` defaults.
pub fn write_heartbeat_done(anima_dir: &Path, report: &Value) -> Result<()> {
    atomic_write_json(&heartbeat_done_path(anima_dir), report)
}

/// Port of `read_heartbeat_done(anima_dir, since=...)`: missing/corrupt files
/// and reports with an invalid `ts` return `None`.
pub fn read_heartbeat_done(
    anima_dir: &Path,
    since: Option<&DateTime<FixedOffset>>,
) -> Option<Map<String, Value>> {
    let data = read_json_object_opt(&heartbeat_done_path(anima_dir))?;
    let ts = parse_iso_aware(data.get("ts").and_then(Value::as_str)?)?;
    if let Some(since) = since
        && ts < *since
    {
        return None;
    }
    Some(data)
}

/// Port of `effective_interval_minutes` (Python banker's rounding).
pub fn effective_interval_minutes(base_interval: f64, activity_level: i64) -> i64 {
    let activity_pct = activity_level.clamp(10, 400) as f64;
    let scaled =
        (base_interval / (activity_pct / 100.0)).max(MIN_EFFECTIVE_INTERVAL_MINUTES as f64);
    scaled.round_ties_even() as i64
}

/// Port of `read_base_interval` given already-read status and config fallback.
pub fn read_base_interval_from_status(status: &Map<String, Value>, config_interval: i64) -> i64 {
    match status.get("heartbeat_interval_minutes") {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if (1..=1440).contains(&i) {
                    return i;
                }
            } else if let Some(f) = n.as_f64()
                && (1.0..=1440.0).contains(&f)
            {
                return f as i64;
            }
            config_interval
        }
        _ => config_interval,
    }
}

/// Port of `clamp_next_wake_minutes`.
pub fn clamp_next_wake_minutes(requested: i64, interval: i64, min_minutes: i64) -> i64 {
    let upper = interval.max(1);
    let lower = min_minutes.max(1).min(upper);
    requested.min(upper).max(lower)
}

/// Port of `build_next_wake`; preserves the v1 key insertion order.
pub fn build_next_wake(
    done: &Map<String, Value>,
    cycle_started_at: &DateTime<FixedOffset>,
    interval: i64,
    min_minutes: i64,
) -> Option<Map<String, Value>> {
    let requested = match done.get("next_wake_minutes") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
            let v = n.as_i64()?;
            // Python rejects bools, and serde bools are not numbers.
            v
        }
        _ => return None,
    };
    let done_at = parse_iso_aware(done.get("ts").and_then(Value::as_str)?)?;
    let minutes = clamp_next_wake_minutes(requested, interval, min_minutes);
    let mut due_at = done_at + Duration::minutes(minutes);
    let latest = *cycle_started_at + Duration::minutes(interval);
    if due_at > latest {
        due_at = latest;
    }
    let reason = done
        .get("wake_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reason: String = reason.chars().take(300).collect();
    let mut record = Map::new();
    record.insert("set_at".into(), Value::String(format_iso(&done_at)));
    record.insert("due_at".into(), Value::String(format_iso(&due_at)));
    record.insert("minutes".into(), Value::from(minutes));
    record.insert("requested_minutes".into(), Value::from(requested));
    record.insert("interval_minutes".into(), Value::from(interval));
    record.insert("reason".into(), Value::String(reason));
    Some(record)
}

/// Write `state/heartbeat_next.json` with v1 `atomic_write_json` defaults.
pub fn write_heartbeat_next(anima_dir: &Path, record: &Value) -> Result<()> {
    atomic_write_json(&heartbeat_next_path(anima_dir), record)
}

#[derive(Debug, Clone, PartialEq)]
pub struct NextWakeRecord {
    pub raw: Map<String, Value>,
    pub due_at: DateTime<FixedOffset>,
    pub set_at: DateTime<FixedOffset>,
}

/// Port of `read_next_wake`: validates `due_at >= set_at` and parses both.
pub fn read_next_wake(anima_dir: &Path) -> Option<NextWakeRecord> {
    let data = read_json_object_opt(&heartbeat_next_path(anima_dir))?;
    let due_at = parse_iso_aware(data.get("due_at").and_then(Value::as_str)?)?;
    let set_at = parse_iso_aware(data.get("set_at").and_then(Value::as_str)?)?;
    if due_at < set_at {
        return None;
    }
    Some(NextWakeRecord {
        raw: data,
        due_at,
        set_at,
    })
}

/// Port of `self_scheduled_due`.
pub fn self_scheduled_due(
    anima_dir: &Path,
    last_heartbeat_start: Option<&DateTime<FixedOffset>>,
    interval: i64,
    min_minutes: i64,
) -> Option<(DateTime<FixedOffset>, String)> {
    let record = read_next_wake(anima_dir)?;
    let start = *last_heartbeat_start?;
    if record.set_at < start {
        return None;
    }
    let earliest = record.set_at + Duration::minutes(min_minutes.max(1).min(interval.max(1)));
    let latest = start + Duration::minutes(interval);
    let due = earliest.max(record.due_at.min(latest));
    if due >= latest {
        return None;
    }
    let reason = record
        .raw
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some((due, reason))
}

/// Port of `MemoryManager.read_current_state`: missing/empty/unreadable files
/// fall back to `status: idle`.
pub fn read_current_state(anima_dir: &Path) -> String {
    match std::fs::read_to_string(current_state_path(anima_dir)) {
        Ok(content) if !content.is_empty() => content,
        _ => "status: idle".to_string(),
    }
}

/// Port of `MemoryManager.update_state`: atomic text replace.
pub fn update_current_state(anima_dir: &Path, content: &str) -> Result<()> {
    atomic_write_text(&current_state_path(anima_dir), content, None, false)
}

/// Port of `StateWriter.write_recovery_note`: raw text at `state/recovery_note.md`.
pub fn write_recovery_note(anima_dir: &Path, content: &str) -> Result<()> {
    let path = anima_dir.join("state").join("recovery_note.md");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }
    std::fs::write(&path, content).with_context(|| format!("write {}", path.display()))
}

/// Port of `MemoryManager.append_episode`: under `episodes/{date}.md.lock`,
/// write the localized header when the day file is new, then append
/// `\n{entry}\n` and fsync.
pub fn append_episode(anima_dir: &Path, date: &str, entry: &str) -> Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let episodes_dir = anima_dir.join("episodes");
    std::fs::create_dir_all(&episodes_dir)?;
    let path = episodes_dir.join(format!("{date}.md"));
    let lock_path = episodes_dir.join(format!("{date}.md.lock"));
    let _guard = crate::rt::locks::locked_path(&lock_path, true, true, true, false)?;
    if !path.exists() {
        let header = crate::rt::assets::t("manager.action_log_header", &[("date", date)]);
        std::fs::write(&path, header)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .open(&path)?;
    file.write_all(format!("\n{entry}\n").as_bytes())?;
    file.sync_all()?;
    Ok(path)
}
/// Format a serde_json parse error like Python's `json.JSONDecodeError`.
///
/// v1 surfaces these messages directly in several 4xx/5xx details, so the
/// wording and `(char N)` offset must match the Python decoder closely.
pub fn python_json_error(err: &serde_json::Error, text: &str) -> String {
    let line_start = |line: usize| -> usize {
        if line <= 1 {
            return 0;
        }
        let mut offset = 0usize;
        let mut current = 1usize;
        for segment in text.split_inclusive('\n') {
            offset += segment.chars().count();
            current += 1;
            if current == line {
                return offset;
            }
        }
        offset
    };
    let total_chars = text.chars().count();
    let eof_line = text.chars().filter(|c| *c == '\n').count() + 1;
    let eof_after = text
        .rsplit('\n')
        .next()
        .map(|s| s.chars().count())
        .unwrap_or(0);
    let eof_pos = format!(
        "line {eof_line} column {} (char {total_chars})",
        eof_after + 1
    );
    let raw = err.to_string();
    let lower = raw.to_lowercase();
    let line = err.line().max(1);
    let column = err.column().max(1);
    if lower.contains("eof while parsing") {
        let last = text.trim_end().chars().last();
        let prefix = if lower.contains("while parsing a string") {
            "Unterminated string starting at"
        } else if lower.contains("while parsing an object") {
            match last {
                Some('{') | Some(',') => "Expecting property name enclosed in double quotes",
                Some(':') => "Expecting value",
                _ => "Expecting ',' delimiter",
            }
        } else if lower.contains("while parsing a list") {
            match last {
                Some('[') | Some(',') => "Expecting value",
                _ => "Expecting ',' delimiter",
            }
        } else {
            "Expecting value"
        };
        return format!("{prefix}: {eof_pos}");
    }
    let prefix = if lower.contains("expected value") {
        "Expecting value"
    } else if lower.contains("key must be a string") {
        "Expecting property name enclosed in double quotes"
    } else if lower.contains("expected `:`") {
        "Expecting ':' delimiter"
    } else if lower.contains("expected `,`") {
        "Expecting ',' delimiter"
    } else if lower.contains("trailing characters") {
        "Extra data"
    } else if lower.contains("invalid escape") {
        "Invalid \\escape"
    } else if lower.contains("control character") {
        "Invalid control character at"
    } else if lower.contains("invalid number") {
        "Expecting value"
    } else {
        return raw;
    };
    let start = line_start(line);
    let char_offset = start + (column - 1);
    format!("{prefix}: line {line} column {column} (char {char_offset})")
}

#[cfg(test)]
mod py_timestamp_tests {
    use super::*;

    /// Expected values from CPython 3.12.13 (v1 venv):
    /// `datetime.fromtimestamp(s + ns * 1e-9, tz=timezone.utc)` seconds and microsecond.
    #[test]
    fn fromtimestamp_parts_match_cpython() {
        let cases: [(i64, u32, i64, u32); 11] = [
            (1767290645, 0, 1767290645, 0),
            (1767290645, 123456789, 1767290645, 123457),
            (1767290645, 999999500, 1767290646, 0),
            (1767290645, 999999999, 1767290646, 0),
            (1766300000, 500, 1766300000, 0),
            (1766300000, 1500, 1766300000, 1),
            (1766300000, 2500, 1766300000, 2),
            (1766300000, 123456500, 1766300000, 123456),
            (1766300000, 654321499, 1766300000, 654321),
            (1700000000, 999999, 1700000000, 1000),
            (1767290645, 123456000, 1767290645, 123456),
        ];
        for (secs, nanos, want_secs, want_micros) in cases {
            let t = secs as f64 + f64::from(nanos) * 1e-9;
            assert_eq!(
                py_fromtimestamp_parts(t),
                (want_secs, want_micros),
                "{secs}.{nanos:09}"
            );
        }
    }

    #[test]
    fn mtime_iso_keeps_rounded_micros() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.md");
        std::fs::write(&path, "x").unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::new(1767290645, 123456789))
            .unwrap();
        assert_eq!(
            py_mtime_iso(&path).as_deref(),
            Some("2026-01-02T03:04:05.123457+09:00")
        );
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
