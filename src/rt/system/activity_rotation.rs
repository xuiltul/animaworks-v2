//! Activity log rotation, ported from v1 `core/activity/rotation.py:1-187`
//! and `server/supervisor/_mgr_scheduler.py:255-339` / `77-112`.
//!
//! The job loads `activity_log` from `config.json` and falls back to
//! `ActivityLogConfig::default()` if config loading fails, matching v1's
//! supervisor. `rotation_enabled` controls scheduling only (handled in
//! `schedule.rs`); the rotation routine itself always applies the configured
//! mode/size/age limits. `ActivityLogger.__init__`'s event-export spool
//! startup is intentionally omitted because it does not affect rotation.
//!
//! Result key order matches v1's dict literal:
//! `deleted_files`, `freed_bytes`, `bloated_rotated_files`, `bloated_bytes`.

use crate::rt::config::{Config, load_config};
use crate::rt::state;
use crate::rt::system::JobFn;
use anyhow::{Context, Result};
use chrono::NaiveDate;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Result of rotating one anima's log directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotationResult {
    pub deleted_files: i64,
    pub freed_bytes: i64,
    pub bloated_rotated_files: i64,
    pub bloated_bytes: i64,
}

/// Port of `RotationMixin.rotate`.
pub fn rotate_logs(
    log_dir: &Path,
    mode: &str,
    max_size_mb: i64,
    max_file_size_mb: i64,
    max_age_days: i64,
    today: NaiveDate,
) -> Result<RotationResult> {
    if !log_dir.exists() {
        return Ok(RotationResult::default());
    }

    let today_str = today.format("%Y-%m-%d").to_string();
    let mut files = sorted_jsonl_files(log_dir)?;
    let mut result = RotationResult::default();

    if max_file_size_mb > 0 {
        let max_file_bytes = max_file_size_mb
            .checked_mul(1024 * 1024)
            .context("max_file_size_mb overflow")?;
        let mut remaining = Vec::new();
        for file in files {
            let size = file_size(&file)?;
            if size <= max_file_bytes {
                remaining.push(file);
                continue;
            }
            let backup = bloated_backup_path(&file);
            fs::rename(&file, &backup)
                .with_context(|| format!("rename {} -> {}", file.display(), backup.display()))?;
            result.bloated_rotated_files += 1;
            result.bloated_bytes += size;
        }
        files = remaining;
    }

    if mode == "time" || mode == "both" {
        let cutoff = today - chrono::Duration::days(max_age_days);
        let mut remaining = Vec::new();
        for file in files {
            let Some(stem) = jsonl_stem(&file) else {
                remaining.push(file);
                continue;
            };
            if stem == today_str {
                remaining.push(file);
                continue;
            }
            let Ok(file_date) = parse_log_date(&stem) else {
                remaining.push(file);
                continue;
            };
            if file_date < cutoff {
                let size = file_size(&file)?;
                fs::remove_file(&file).with_context(|| format!("remove {}", file.display()))?;
                result.deleted_files += 1;
                result.freed_bytes += size;
            } else {
                remaining.push(file);
            }
        }
        files = remaining;
    }

    if mode == "size" || mode == "both" {
        let max_bytes = max_size_mb
            .max(0)
            .checked_mul(1024 * 1024)
            .context("max_size_mb overflow")?;
        let mut sizes = HashMap::new();
        let mut total = 0i64;
        for file in &files {
            let size = file_size(file)?;
            sizes.insert(file.clone(), size);
            total += size;
        }
        for file in &files {
            if total <= max_bytes {
                break;
            }
            if jsonl_stem(file).as_deref() == Some(today_str.as_str()) {
                continue;
            }
            let size = sizes.get(file).copied().unwrap_or(0);
            fs::remove_file(file).with_context(|| format!("remove {}", file.display()))?;
            total -= size;
            result.deleted_files += 1;
            result.freed_bytes += size;
        }
    }

    Ok(result)
}

/// Port of `ActivityLogger.rotate_all`, including its per-anima exception
/// swallowing and inclusion condition (`deleted_files > 0` or
/// `bloated_rotated_files > 0`). Animas are processed in sorted name order;
/// the returned map preserves that order.
pub fn rotate_all(
    animas_dir: &Path,
    mode: &str,
    max_size_mb: i64,
    max_file_size_mb: i64,
    max_age_days: i64,
    today: NaiveDate,
) -> IndexMap<String, RotationResult> {
    let mut results = IndexMap::new();
    if !animas_dir.exists() {
        return results;
    }
    let mut entries: Vec<PathBuf> = match fs::read_dir(animas_dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).collect(),
        Err(err) => {
            eprintln!(
                "Activity log rotation: failed to list {}: {err}",
                animas_dir.display()
            );
            return results;
        }
    };
    entries.sort();
    for anima_dir in entries {
        if !anima_dir.is_dir() {
            continue;
        }
        let log_dir = anima_dir.join("activity_log");
        if !log_dir.exists() {
            continue;
        }
        let name = anima_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match rotate_logs(
            &log_dir,
            mode,
            max_size_mb,
            max_file_size_mb,
            max_age_days,
            today,
        ) {
            Ok(result) => {
                if result.deleted_files > 0 || result.bloated_rotated_files > 0 {
                    results.insert(name, result);
                }
            }
            Err(err) => {
                eprintln!("Activity log rotation failed for {name}: {err:#}");
            }
        }
    }
    results
}

/// Configured scheduler job for daily/configured activity log rotation.
pub fn configured_job(data_dir: &Path) -> JobFn {
    let data_dir = data_dir.to_path_buf();
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || run_configured(&data_dir))
                .await
                .context("activity log rotation task failed")?
        })
    })
}

fn run_configured(data_dir: &Path) -> Result<()> {
    let config = match load_config(Some(data_dir)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("Config load failed for activity_log rotation: {err:#}");
            Config::default()
        }
    };
    let activity = &config.activity_log;
    let animas_dir = crate::rt::paths::animas_dir_in(data_dir);
    let results = rotate_all(
        &animas_dir,
        &activity.rotation_mode,
        activity.max_size_mb,
        activity.max_file_size_mb,
        activity.max_age_days,
        state::today_local(),
    );
    let total_deleted: i64 = results.values().map(|r| r.deleted_files).sum();
    let total_freed: i64 = results.values().map(|r| r.freed_bytes).sum();
    let total_bloated: i64 = results.values().map(|r| r.bloated_rotated_files).sum();
    let total_bloated_bytes: i64 = results.values().map(|r| r.bloated_bytes).sum();
    eprintln!(
        "Activity log rotation complete: deleted {total_deleted} files ({total_freed} bytes), \
         rotated {total_bloated} bloated files ({total_bloated_bytes} bytes)"
    );
    Ok(())
}

fn sorted_jsonl_files(log_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(log_dir)
        .with_context(|| format!("read directory {}", log_dir.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    Ok(files)
}

fn file_size(path: &Path) -> Result<i64> {
    let size = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    i64::try_from(size).context("file size exceeds i64")
}

fn jsonl_stem(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    if name == ".jsonl" {
        return Some(name.to_string());
    }
    name.strip_suffix(".jsonl").map(str::to_string)
}

fn parse_log_date(stem: &str) -> Result<NaiveDate, chrono::ParseError> {
    match NaiveDate::parse_from_str(stem, "%Y-%m-%d") {
        Ok(date) => Ok(date),
        Err(err) => {
            if stem.len() == 8 && stem.bytes().all(|b| b.is_ascii_digit()) {
                NaiveDate::parse_from_str(stem, "%Y%m%d")
            } else {
                Err(err)
            }
        }
    }
}

fn bloated_backup_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new("."));
    let first = parent.join(format!("{file_name}.bloated.bak"));
    if !first.exists() {
        return first;
    }
    let mut index: u64 = 1;
    loop {
        let candidate = parent.join(format!("{file_name}.bloated.{index}.bak"));
        if !candidate.exists() {
            return candidate;
        }
        index += 1;
    }
}
