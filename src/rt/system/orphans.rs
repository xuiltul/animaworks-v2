//! Orphan anima detection and archive cleanup, ported from v1
//! `core/org/org_sync.py:200-483` and `core/config/anima_registry.py:203-234`.
//!
//! v1's `shared_dir` argument is unused (kept for backward compatibility), so
//! the Rust entry point takes only `animas_dir`. The in-memory roster refresh
//! after config unregistering (`refresh_anima_roster`) is omitted because this
//! process does not own the server roster.

use crate::rt::paths;
use crate::rt::system::JobFn;
use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Identity marker file of an anima directory (`workspace_files.py`).
pub const IDENTITY_FILE: &str = "IDENTITY.md";
/// v1 default `age_threshold_s` (5 minutes).
pub const DEFAULT_AGE_THRESHOLD_SECONDS: f64 = 300.0;
/// v1 `_ARCHIVE_MAX_AGE_DAYS` (30 days).
pub const ARCHIVE_MAX_AGE_DAYS: i64 = 30;

/// Entries that carry no user-meaningful state (`_TRIVIAL_ENTRIES`).
const TRIVIAL_ENTRIES: [&str; 7] = [
    ".orphan_notified",
    "vectordb",
    "status.json",
    "index_meta.json",
    "shared_index_meta.json",
    "shared_index_meta.json.lock",
    IDENTITY_FILE,
];

/// One result entry, serialized with v1's `name`, `action` key order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrphanResult {
    pub name: String,
    pub action: String,
}

impl OrphanResult {
    fn new(name: impl Into<String>, action: &str) -> Self {
        Self {
            name: name.into(),
            action: action.to_string(),
        }
    }
}

/// Port of `detect_orphan_animas(animas_dir, shared_dir, age_threshold_s=300)`.
///
/// Processes orphan directories in sorted name order, then purges archives
/// older than 30 days. Returns the processed orphan results; expired archive
/// cleanup uses the same injected clock.
pub fn detect_orphan_animas(
    animas_dir: &Path,
    age_threshold_s: f64,
    now: DateTime<FixedOffset>,
) -> Vec<OrphanResult> {
    if !animas_dir.is_dir() {
        return Vec::new();
    }
    let now_secs = timestamp_secs(now.timestamp_micros());
    let mut results = Vec::new();
    let entries = match sorted_dir_entries(animas_dir) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!(
                "Orphan detection: failed to list {}: {err}",
                animas_dir.display()
            );
            return Vec::new();
        }
    };

    for entry in entries {
        if !entry.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('_') || name.starts_with('.') {
            continue;
        }
        match is_orphan(&entry) {
            Some(true) => {}
            Some(false) => continue,
            None => {
                eprintln!(
                    "Orphan detection: '{name}' has an IDENTITY.md that is not valid UTF-8; \
                     stopping this pass like v1"
                );
                return results;
            }
        }
        let Some(dir_mtime) = mtime_secs(&entry) else {
            continue;
        };
        if (now_secs - dir_mtime) < age_threshold_s {
            continue;
        }
        if is_trivial_orphan(&entry) {
            let removed = auto_cleanup_orphan(&entry, name);
            results.push(OrphanResult::new(
                name,
                if removed { "auto_removed" } else { "skipped" },
            ));
            continue;
        }
        let contents = sorted_child_names(&entry).join(", ");
        eprintln!(
            "Orphan detection: non-trivial orphan '{name}' — archiving (contents: {contents})"
        );
        let archived = archive_and_remove_orphan(&entry, name, now);
        results.push(OrphanResult::new(
            name,
            if archived { "archived" } else { "skipped" },
        ));
    }

    if results.is_empty() {
        eprintln!("Orphan detection: no orphans found");
    } else {
        eprintln!("Orphan detection: processed {} orphan(s)", results.len());
    }

    if let Some(data_dir) = animas_dir.parent() {
        let removed = cleanup_orphan_archives(data_dir, ARCHIVE_MAX_AGE_DAYS, now);
        if removed > 0 {
            eprintln!("Orphan archive cleanup: removed {removed} expired archive(s)");
        }
    }

    results
}

/// Port of `cleanup_orphan_archives(data_dir, max_age_days=30)`.
pub fn cleanup_orphan_archives(
    data_dir: &Path,
    max_age_days: i64,
    now: DateTime<FixedOffset>,
) -> usize {
    let archive_root = data_dir.join("archive").join("orphans");
    if !archive_root.is_dir() {
        return 0;
    }
    let now_secs = timestamp_secs(now.timestamp_micros());
    let max_age_s = max_age_days as f64 * 86400.0;
    let mut removed = 0;
    let entries = match sorted_dir_entries(&archive_root) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    for entry in entries {
        if !entry.is_dir() {
            continue;
        }
        let Some(mtime) = mtime_secs(&entry) else {
            continue;
        };
        if (now_secs - mtime) > max_age_s {
            match fs::remove_dir_all(&entry) {
                Ok(()) => {
                    eprintln!(
                        "Orphan archive cleanup: removed expired archive '{}'",
                        entry.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    );
                    removed += 1;
                }
                Err(_) => {
                    eprintln!(
                        "Orphan archive cleanup: failed to remove '{}'",
                        entry.file_name().and_then(|n| n.to_str()).unwrap_or("")
                    );
                }
            }
        }
    }
    removed
}

/// Configured scheduler job for the 10-minute orphan detection interval.
pub fn configured_job(data_dir: &Path) -> JobFn {
    let data_dir = data_dir.to_path_buf();
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || run_configured(&data_dir))
                .await
                .context("orphan detection task failed")?
        })
    })
}

fn run_configured(data_dir: &Path) -> Result<()> {
    let animas_dir = paths::animas_dir_in(data_dir);
    let results = detect_orphan_animas(
        &animas_dir,
        DEFAULT_AGE_THRESHOLD_SECONDS,
        crate::rt::state::now_local(),
    );
    if !results.is_empty() {
        eprintln!(
            "Orphan detection complete: {}",
            serde_json::to_string(&results).unwrap_or_else(|_| "[]".to_string())
        );
    }
    Ok(())
}

/// `Some(orphan?)`, or `None` when `IDENTITY.md` is not valid UTF-8: v1 reads it with
/// `read_text(encoding="utf-8")` and only catches `OSError`, so the `UnicodeDecodeError` ends the
/// whole pass before anything else is removed or archived. Other read errors count as orphan.
fn is_orphan(entry: &Path) -> Option<bool> {
    let identity_path = entry.join(IDENTITY_FILE);
    if !identity_path.exists() {
        return Some(true);
    }
    match fs::read_to_string(&identity_path) {
        Ok(content) => {
            let content = content.trim();
            Some(content.is_empty() || content == "未定義")
        }
        Err(err) if err.kind() == io::ErrorKind::InvalidData => None,
        Err(_) => Some(true),
    }
}

fn is_trivial_orphan(entry: &Path) -> bool {
    let Ok(children) = fs::read_dir(entry) else {
        return false;
    };
    for child in children {
        let Ok(child) = child else {
            return false;
        };
        let name = child.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        if !TRIVIAL_ENTRIES.contains(&name) {
            return false;
        }
    }
    true
}

/// v1 `shutil.rmtree` refuses a symbolic link (`OSError`), so a symlinked anima directory is
/// never removed and stays registered; Rust's `remove_dir_all` would delete the link instead.
fn refuse_symlink(entry: &Path, name: &str) -> bool {
    if entry.is_symlink() {
        eprintln!(
            "Orphan detection: '{name}' is a symbolic link; not removing it (v1 rmtree refuses)"
        );
        return true;
    }
    false
}

fn auto_cleanup_orphan(entry: &Path, name: &str) -> bool {
    if refuse_symlink(entry, name) {
        return false;
    }
    if let Err(err) = fs::remove_dir_all(entry) {
        eprintln!("Orphan detection: failed to auto-remove '{name}': {err}");
        return false;
    }
    eprintln!("Orphan detection: auto-removed trivial orphan '{name}'");
    if let Some(data_dir) = entry.parent().and_then(Path::parent)
        && unregister_anima_from_config(data_dir, name)
    {
        eprintln!("Orphan detection: unregistered '{name}' from config.json");
    }
    true
}

fn archive_and_remove_orphan(entry: &Path, name: &str, now: DateTime<FixedOffset>) -> bool {
    if refuse_symlink(entry, name) {
        return false;
    }
    let Some(data_dir) = entry.parent().and_then(Path::parent) else {
        return false;
    };
    let ts = now.with_timezone(&Utc).format("%Y%m%d_%H%M%S").to_string();
    let archive_dir = data_dir
        .join("archive")
        .join("orphans")
        .join(format!("{name}_{ts}"));
    if archive_dir.exists() {
        eprintln!(
            "Orphan detection: failed to archive '{name}' to '{}': destination exists",
            archive_dir.display()
        );
        return false;
    }
    if let Some(parent) = archive_dir.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!(
            "Orphan detection: failed to archive '{name}' to '{}': {err}",
            archive_dir.display()
        );
        return false;
    }
    if let Err(err) = copy_dir_all(entry, &archive_dir) {
        eprintln!(
            "Orphan detection: failed to archive '{name}' to '{}': {err}",
            archive_dir.display()
        );
        return false;
    }
    if let Err(err) = fs::remove_dir_all(entry) {
        eprintln!("Orphan detection: archived '{name}' but failed to remove original: {err}");
        return false;
    }
    eprintln!("Orphan detection: archived and removed non-trivial orphan '{name}'");
    if unregister_anima_from_config(data_dir, name) {
        eprintln!("Orphan detection: unregistered '{name}' from config.json");
    }
    true
}

/// Port of `unregister_anima_from_config(data_dir, anima_name)`.
///
/// Returns true only when the anima existed in `config.animas` and was removed.
/// Errors (missing/malformed config, lock failures) are logged and treated as
/// "not unregistered", matching v1's caller-level `except Exception`.
pub fn unregister_anima_from_config(data_dir: &Path, anima_name: &str) -> bool {
    let config_path = data_dir.join("config.json");
    if !config_path.exists() {
        return false;
    }
    let mut removed = false;
    let result = crate::rt::config::update_config_at(&config_path, |config| {
        if config.animas.shift_remove(anima_name).is_some() {
            removed = true;
        }
        Ok(())
    });
    if let Err(err) = result {
        eprintln!("Orphan detection: config cleanup skipped for '{anima_name}': {err:#}");
        return false;
    }
    removed
}

fn sorted_dir_entries(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    Ok(entries)
}

fn sorted_child_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn timestamp_secs(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0
}

fn mtime_secs(path: &Path) -> Option<f64> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => Some(duration.as_secs_f64()),
        Err(err) => Some(-err.duration().as_secs_f64()),
    }
}

/// Recursive copy equivalent to `shutil.copytree(src, dst)` with default
/// `symlinks=False`, including `copystat` metadata on files and directories.
fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let metadata = fs::metadata(&src_path)?;
        if metadata.is_dir() {
            copy_dir_all(&src_path, &dst_path)?;
        } else if metadata.is_file() {
            fs::copy(&src_path, &dst_path)?;
            copy_stat(&metadata, &dst_path)?;
        } else {
            // v1 copytree copy2 handles special files best-effort; skip sockets/fifos.
            continue;
        }
    }
    let src_meta = fs::metadata(src)?;
    copy_stat(&src_meta, dst)
}

fn copy_stat(metadata: &fs::Metadata, dst: &Path) -> io::Result<()> {
    fs::set_permissions(dst, metadata.permissions())?;
    let file = fs::File::open(dst)?;
    let mut times = fs::FileTimes::new();
    if let Ok(modified) = metadata.modified() {
        times = times.set_modified(modified);
    }
    if let Ok(accessed) = metadata.accessed() {
        times = times.set_accessed(accessed);
    }
    file.set_times(times)
}
