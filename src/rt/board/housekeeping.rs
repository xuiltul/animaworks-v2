//! v1 `core/tasks/board/housekeeping.py` stale runtime artifact cleanup.
use crate::rt::board::queue::TaskQueueManager;
use anyhow::{Result, bail};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// v1 `cleanup_taskboard_stale_artifacts` (`housekeeping.py:22-37`).
///
/// Cleans stale runtime artifacts (stale running background task markers and
/// stale `state/current_state.md` whose anima has no active canonical task).
/// Returns the same flat result map keys as v1.
pub fn cleanup_taskboard_stale_artifacts(
    data_dir: &Path,
    pending_processing_stale_hours: i64,
    background_running_stale_hours: i64,
    current_state_stale_hours: i64,
) -> Map<String, Value> {
    let _ = pending_processing_stale_hours;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    cleanup_with_now(
        data_dir,
        background_running_stale_hours,
        current_state_stale_hours,
        now,
        &today,
    )
}

/// Injectable-clock variant for housekeeping rule dispatch.
pub fn cleanup_taskboard_stale_artifacts_at(
    data_dir: &Path,
    pending_processing_stale_hours: i64,
    background_running_stale_hours: i64,
    current_state_stale_hours: i64,
    now: DateTime<FixedOffset>,
) -> Map<String, Value> {
    let _ = pending_processing_stale_hours;
    let now_ts = now.timestamp_micros() as f64 / 1_000_000.0;
    let today = now.date_naive().format("%Y-%m-%d").to_string();
    cleanup_with_now(
        data_dir,
        background_running_stale_hours,
        current_state_stale_hours,
        now_ts,
        &today,
    )
}

fn cleanup_with_now(
    data_dir: &Path,
    background_running_stale_hours: i64,
    current_state_stale_hours: i64,
    now: f64,
    today: &str,
) -> Map<String, Value> {
    let mut results = Map::new();
    let animas_dir = data_dir.join("animas");
    if !animas_dir.exists() {
        results.insert("skipped".into(), json!(true));
        return results;
    }
    let background_cutoff = now - (background_running_stale_hours as f64 * 3600.0);
    let background = cleanup_background_running(&animas_dir, background_cutoff);
    results.insert("background_running_deleted".into(), json!(background.0));
    results.insert("background_errors".into(), json!(background.1));

    let state_cutoff = now - (current_state_stale_hours as f64 * 3600.0);
    let state = cleanup_current_state(&animas_dir, state_cutoff, today);
    results.insert("current_state_archived".into(), json!(state.archived));
    results.insert(
        "current_state_active_visible".into(),
        json!(state.active_visible),
    );
    results.insert(
        "current_state_skipped_idle".into(),
        json!(state.skipped_idle),
    );
    results.insert("current_state_changed".into(), json!(state.changed));
    results.insert("current_state_errors".into(), json!(state.errors));
    results
}

fn iter_anima_dirs(animas_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(animas_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn cleanup_background_running(animas_dir: &Path, cutoff: f64) -> (u64, u64) {
    let mut deleted = 0;
    let mut errors = 0;
    for anima_dir in iter_anima_dirs(animas_dir) {
        let background_dir = anima_dir.join("state").join("background_tasks");
        if !background_dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&background_dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".json"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let Some(payload) = read_json_object(&path) else {
                continue;
            };
            if payload.get("status") != Some(&json!("running")) {
                continue;
            }
            let Some(created_at) = float_or_none(payload.get("created_at")) else {
                continue;
            };
            if created_at < cutoff {
                if fs::remove_file(&path).is_ok() {
                    deleted += 1;
                } else {
                    errors += 1;
                }
            }
        }
    }
    (deleted, errors)
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(obj)) => Some(obj),
        _ => None,
    }
}

fn float_or_none(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

#[derive(Default)]
struct StateResult {
    archived: u64,
    active_visible: u64,
    skipped_idle: u64,
    changed: u64,
    errors: u64,
}

fn cleanup_current_state(animas_dir: &Path, cutoff: f64, today: &str) -> StateResult {
    let mut result = StateResult::default();
    for anima_dir in iter_anima_dirs(animas_dir) {
        let state_path = anima_dir.join("state").join("current_state.md");
        if !state_path.is_file() {
            continue;
        }
        let Ok(metadata) = fs::metadata(&state_path) else {
            result.errors += 1;
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            result.errors += 1;
            continue;
        };
        let observed_mtime = system_time_to_secs(modified);
        if observed_mtime >= cutoff {
            continue;
        }
        let Ok(content) = fs::read_to_string(&state_path) else {
            result.errors += 1;
            continue;
        };
        let stripped = content.trim();
        if stripped.is_empty() || stripped == "status: idle" {
            result.skipped_idle += 1;
            continue;
        }
        if has_active_visible_task(&anima_dir) {
            result.active_visible += 1;
            continue;
        }
        match archive_current_state_for_housekeeping(
            &anima_dir,
            &state_path,
            &content,
            Some(modified),
            today,
        ) {
            Ok("archived") => result.archived += 1,
            Ok("changed") => result.changed += 1,
            _ => result.errors += 1,
        }
    }
    result
}

fn has_active_visible_task(anima_dir: &Path) -> bool {
    let Ok(manager) = TaskQueueManager::new(anima_dir, true) else {
        return true;
    };
    match manager.load_active_tasks() {
        Ok(active) => !active.is_empty(),
        Err(_) => true,
    }
}

fn archive_current_state_for_housekeeping(
    anima_dir: &Path,
    state_path: &Path,
    content: &str,
    expected_mtime: Option<SystemTime>,
    today: &str,
) -> Result<&'static str> {
    let outcome = (|| -> Result<&'static str> {
        let _state_lock = acquire_flock(&anima_dir.join("state").join(".current_state.lock"))?;
        if let Some(expected) = expected_mtime {
            let current = fs::metadata(state_path)?.modified()?;
            if current != expected {
                return Ok("changed");
            }
        }
        let episodes_dir = anima_dir.join("episodes");
        fs::create_dir_all(&episodes_dir)?;
        let episode_path = episodes_dir.join(format!("{today}.md"));
        let lock_path = episode_path.with_file_name(format!(
            "{}.lock",
            episode_path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid episode file name"))?
        ));
        let _episode_lock = acquire_flock(&lock_path)?;
        let existing = if episode_path.exists() {
            fs::read_to_string(&episode_path)?
        } else {
            format!("# {today}\n")
        };
        let entry = format!(
            "\n## Working notes archived by TaskBoard housekeeping\n\n{}\n",
            content.trim_end()
        );
        let combined = format!("{}\n\n{}", existing.trim_end(), entry.trim_start());
        atomic_write_text(&episode_path, combined.as_bytes())?;
        atomic_write_text(state_path, b"status: idle\n")?;
        Ok("archived")
    })();
    match outcome {
        Ok(value) => Ok(value),
        Err(_) => Ok("error"),
    }
}

struct FileLock {
    file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn acquire_flock(path: &Path) -> Result<FileLock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(FileLock { file });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        bail!("flock failed for {}: {err}", path.display());
    }
}

fn atomic_write_text(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid file name: {}", path.display()))?;
    let pid = std::process::id();
    let mut temp_path = None;
    let mut file = None;
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.{pid}.{counter}.tmp"));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let temp_path = temp_path
        .ok_or_else(|| anyhow::anyhow!("could not create temporary file for {}", path.display()))?;
    let mut temp_file = file
        .ok_or_else(|| anyhow::anyhow!("could not open temporary file for {}", path.display()))?;
    let write_result = (|| -> Result<()> {
        temp_file.write_all(data)?;
        temp_file.sync_all()?;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    drop(temp_file);
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(err.into());
    }
    Ok(())
}

fn system_time_to_secs(time: SystemTime) -> f64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs_f64(),
        Err(err) => -err.duration().as_secs_f64(),
    }
}
