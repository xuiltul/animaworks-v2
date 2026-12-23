//! S2a housekeeping rule handlers ported from v1 `housekeeping.py`.

use super::{
    collect_open_file_paths, collect_open_paths, glob_paths, path_has_open_files, path_mtime,
    path_size, remove_path, resolve_path, stat_mtime,
};
use crate::rt::assets::t;
use crate::rt::locks::locked_path;
use crate::rt::messenger::Messenger;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, FixedOffset};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

const PROTECTED_PREFIXES: [&str; 2] = ["current_session_", "streaming_journal"];
const PRESERVED_TMP_SUBDIRS: [&str; 2] = ["attachments", "skill_hub"];

fn sorted_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    paths.sort();
    Ok(paths)
}

fn sorted_children(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    Ok(paths)
}

fn file_name_string(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn map_insert_i64(map: &mut Map<String, Value>, key: &str, amount: i64) {
    map.insert(key.to_string(), json!(amount));
}

fn increment_subdir(map: &mut Map<String, Value>, key: &str, amount: i64) {
    let previous = map.get(key).and_then(Value::as_i64).unwrap_or_default();
    map.insert(key.to_string(), json!(previous + amount));
}

fn round_one(value: f64) -> f64 {
    (value * 10.0).round_ties_even() / 10.0
}

/// Port of `rotate_all_prompt_logs` (`prompt_log.py:126-151`) through v1
/// `_rotate_prompt_logs_all` (`housekeeping.py:234-249`).
pub fn rotate_prompt_logs_all(
    animas_dir: &Path,
    retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !animas_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let cutoff = now - Duration::days(retention_days);
    let cutoff_str = cutoff.format("%Y-%m-%d").to_string();
    let mut per_anima = Map::new();
    let mut total: i64 = 0;
    for anima_dir in sorted_dirs(animas_dir)? {
        let log_dir = anima_dir.join("prompt_logs");
        if !log_dir.is_dir() {
            continue;
        }
        let mut deleted: i64 = 0;
        let entries = sorted_children(&log_dir)?;
        for path in entries {
            let name = file_name_string(&path);
            if !name.ends_with(".jsonl") {
                continue;
            }
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            if stem.as_str() < cutoff_str.as_str() {
                match fs::remove_file(&path) {
                    Ok(()) => deleted += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => deleted += 1,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        if deleted > 0 {
            per_anima.insert(file_name_string(&anima_dir), json!(deleted));
            total += deleted;
        }
    }
    map_insert_i64(&mut result, "deleted_files", total);
    result.insert("per_anima".to_string(), Value::Object(per_anima));
    Ok(result)
}

fn delete_daemon_log_generations(parent: &Path, stem: &str, keep_generations: i64) -> Result<i64> {
    let mut deleted = 0;
    for generation in (keep_generations + 1)..(keep_generations + 20) {
        let old = parent.join(format!("{stem}.{generation}"));
        if old.exists() {
            fs::remove_file(&old)?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Port of `_rotate_daemon_log` / `_delete_daemon_log_generations`
/// (`housekeeping.py:250-334`).
pub fn rotate_daemon_log(
    log_path: &Path,
    max_size_mb: i64,
    keep_generations: i64,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !log_path.exists() {
        result.insert("skipped".to_string(), json!(true));
        result.insert("reason".to_string(), json!("file_not_found"));
        return Ok(result);
    }
    let parent = log_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("log path has no parent: {}", log_path.display()))?;
    let stem = file_name_string(log_path);
    let mut deleted = delete_daemon_log_generations(parent, &stem, keep_generations)?;
    let size_mb = fs::metadata(log_path)?.len() as f64 / (1024.0 * 1024.0);
    if size_mb < max_size_mb as f64 {
        result.insert("skipped".to_string(), json!(true));
        result.insert("current_size_mb".to_string(), json!(round_one(size_mb)));
        result.insert("deleted_generations".to_string(), json!(deleted));
        return Ok(result);
    }
    for generation in (1..=keep_generations).rev() {
        let src = parent.join(format!("{stem}.{generation}"));
        let dst = parent.join(format!("{stem}.{}", generation + 1));
        if src.exists() {
            if generation >= keep_generations {
                fs::remove_file(&src)?;
            } else {
                fs::rename(&src, &dst)?;
            }
        }
    }
    let gen1 = parent.join(format!("{stem}.1"));
    fs::copy(log_path, &gen1)?;
    let file = OpenOptions::new().write(true).open(log_path)?;
    file.set_len(0)?;
    deleted += delete_daemon_log_generations(parent, &stem, keep_generations)?;
    result.insert("rotated".to_string(), json!(true));
    result.insert("size_mb".to_string(), json!(round_one(size_mb)));
    result.insert("deleted_generations".to_string(), json!(deleted));
    Ok(result)
}

fn is_old_anima_log(
    log_file: &Path,
    cutoff_date: chrono::NaiveDate,
    cutoff_ts: f64,
) -> Result<bool> {
    let name = file_name_string(log_file);
    let date_re = Regex::new(r"(20\d{6})")?;
    if let Some(captures) = date_re.captures(&name)
        && let Some(compact) = captures.get(1)
        && let Ok(date) = chrono::NaiveDate::parse_from_str(compact.as_str(), "%Y%m%d")
    {
        return Ok(date < cutoff_date);
    }
    let meta = fs::metadata(log_file)?;
    Ok(stat_mtime(&meta) < cutoff_ts)
}

fn protected_anima_log_paths(anima_log_dir: &Path) -> HashSet<PathBuf> {
    let mut protected: HashSet<PathBuf> = HashSet::new();
    let current_link = anima_log_dir.join("current.log");
    let stderr_log = anima_log_dir.join("stderr.log");
    if stderr_log.exists() {
        protected.insert(resolve_path(&stderr_log));
    }
    if current_link.is_symlink() {
        if let Ok(target) = fs::read_link(&current_link) {
            protected.insert(resolve_path(&anima_log_dir.join(target)));
        }
    } else if current_link.is_file()
        && let Ok(text) = fs::read_to_string(&current_link)
    {
        let target_name = text.trim();
        if !target_name.is_empty() {
            protected.insert(resolve_path(&anima_log_dir.join(target_name)));
        }
    }
    protected.iter().map(|path| resolve_path(path)).collect()
}

fn anima_log_files(anima_log_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in sorted_children(anima_log_dir)? {
        if !path.is_file() || path.is_symlink() {
            continue;
        }
        let name = file_name_string(&path);
        if name == "current.log" || name == "stderr.log" {
            continue;
        }
        files.push(path);
    }
    Ok(files)
}

fn anima_log_sort_key(path: &Path) -> (f64, String) {
    let name = file_name_string(path);
    match fs::metadata(path) {
        Ok(meta) => (stat_mtime(&meta), name),
        Err(_) => (0.0, name),
    }
}

/// Port of `_cleanup_anima_runtime_logs` and helpers (`housekeeping.py:341-489`).
pub fn cleanup_anima_runtime_logs(
    animas_log_dir: &Path,
    retention_days: i64,
    max_total_size_mb: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !animas_log_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let cutoff_date = (now - Duration::days(retention_days)).date_naive();
    let cutoff_ts = (now - Duration::days(retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let max_total_bytes = max_total_size_mb * 1024 * 1024;
    let open_paths = collect_open_paths(animas_log_dir);
    let mut deleted_files: i64 = 0;
    let mut capped_files: i64 = 0;
    let mut freed_bytes: i64 = 0;
    let mut skipped_open: i64 = 0;
    let mut per_anima = Map::new();
    for anima_log_dir in sorted_dirs(animas_log_dir)? {
        let protected = protected_anima_log_paths(&anima_log_dir);
        let mut anima_deleted: i64 = 0;
        let mut anima_capped: i64 = 0;
        let mut anima_freed: i64 = 0;
        for log_file in anima_log_files(&anima_log_dir)? {
            if protected.contains(&resolve_path(&log_file)) {
                continue;
            }
            let outcome: Result<Option<u64>> = (|| {
                if !is_old_anima_log(&log_file, cutoff_date, cutoff_ts)? {
                    return Ok(None);
                }
                if path_has_open_files(&log_file, &open_paths) {
                    return Ok(Some(u64::MAX));
                }
                let size = fs::metadata(&log_file)?.len();
                fs::remove_file(&log_file)?;
                Ok(Some(size))
            })();
            match outcome {
                Ok(Some(size)) if size == u64::MAX => skipped_open += 1,
                Ok(Some(size)) => {
                    deleted_files += 1;
                    anima_deleted += 1;
                    freed_bytes += size as i64;
                    anima_freed += size as i64;
                }
                Ok(None) | Err(_) => {}
            }
        }
        if max_total_bytes > 0 {
            let mut total_size: i64 = 0;
            let mut candidates: Vec<PathBuf> = Vec::new();
            for log_file in anima_log_files(&anima_log_dir)? {
                let Ok(meta) = fs::metadata(&log_file) else {
                    continue;
                };
                total_size += meta.len() as i64;
                if !protected.contains(&resolve_path(&log_file)) {
                    candidates.push(log_file);
                }
            }
            candidates.sort_by(|a, b| {
                let ka = anima_log_sort_key(a);
                let kb = anima_log_sort_key(b);
                ka.0.total_cmp(&kb.0).then_with(|| ka.1.cmp(&kb.1))
            });
            for log_file in candidates {
                if total_size <= max_total_bytes {
                    break;
                }
                let outcome: Result<Option<u64>> = (|| {
                    if path_has_open_files(&log_file, &open_paths) {
                        return Ok(Some(u64::MAX));
                    }
                    let size = fs::metadata(&log_file)?.len();
                    fs::remove_file(&log_file)?;
                    Ok(Some(size))
                })();
                match outcome {
                    Ok(Some(size)) if size == u64::MAX => skipped_open += 1,
                    Ok(Some(size)) => {
                        total_size -= size as i64;
                        deleted_files += 1;
                        capped_files += 1;
                        anima_deleted += 1;
                        anima_capped += 1;
                        freed_bytes += size as i64;
                        anima_freed += size as i64;
                    }
                    Ok(None) | Err(_) => {}
                }
            }
        }
        if anima_deleted > 0 {
            let mut entry = Map::new();
            entry.insert("deleted_files".to_string(), json!(anima_deleted));
            entry.insert("capped_files".to_string(), json!(anima_capped));
            entry.insert("freed_bytes".to_string(), json!(anima_freed));
            per_anima.insert(file_name_string(&anima_log_dir), Value::Object(entry));
        }
    }
    map_insert_i64(&mut result, "deleted_files", deleted_files);
    map_insert_i64(&mut result, "capped_files", capped_files);
    map_insert_i64(&mut result, "freed_bytes", freed_bytes);
    map_insert_i64(&mut result, "skipped_open", skipped_open);
    result.insert("per_anima".to_string(), Value::Object(per_anima));
    Ok(result)
}

fn frontend_log_sort_key(path: &Path) -> Option<(String, String)> {
    let name = file_name_string(path);
    if let Some(stamp) = name.strip_prefix("frontend.jsonl.")
        && stamp.len() == 8
        && stamp.chars().all(|c| c.is_ascii_digit())
    {
        return Some((stamp.to_string(), name));
    }
    if name.ends_with(".jsonl") {
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if stem.len() == 8 && stem.chars().all(|c| c.is_ascii_digit()) {
            return Some((stem, name));
        }
    }
    None
}

/// Port of `_cleanup_frontend_logs` (`housekeeping.py:492-535`).
pub fn cleanup_frontend_logs(
    frontend_log_dir: &Path,
    backup_count: i64,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !frontend_log_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let mut backups: Vec<(PathBuf, (String, String))> = Vec::new();
    for path in sorted_children(frontend_log_dir)? {
        if !path.is_file() || path.is_symlink() {
            continue;
        }
        if file_name_string(&path) == "frontend.jsonl" {
            continue;
        }
        let Some(key) = frontend_log_sort_key(&path) else {
            continue;
        };
        backups.push((path, key));
    }
    backups.sort_by(|a, b| b.1.cmp(&a.1));
    let keep = backup_count.max(0) as usize;
    let delete_start = keep.min(backups.len());
    let to_delete: Vec<PathBuf> = backups[delete_start..]
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    let open_paths = collect_open_file_paths(&to_delete);
    let mut deleted_files: i64 = 0;
    let mut freed_bytes: i64 = 0;
    let mut skipped_open: i64 = 0;
    for log_file in &to_delete {
        let outcome: Result<Option<u64>> = (|| {
            if path_has_open_files(log_file, &open_paths) {
                return Ok(Some(u64::MAX));
            }
            let size = fs::metadata(log_file)?.len();
            fs::remove_file(log_file)?;
            Ok(Some(size))
        })();
        match outcome {
            Ok(Some(size)) if size == u64::MAX => skipped_open += 1,
            Ok(Some(size)) => {
                deleted_files += 1;
                freed_bytes += size as i64;
            }
            Ok(None) | Err(_) => {}
        }
    }
    map_insert_i64(&mut result, "deleted_files", deleted_files);
    map_insert_i64(&mut result, "freed_bytes", freed_bytes);
    map_insert_i64(&mut result, "skipped_open", skipped_open);
    Ok(result)
}

fn rglob_entries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                if fs::metadata(&path)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false)
                {
                    out.push(path);
                }
            } else if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn value_trimmed_string(value: Option<&Value>, key: &str) -> Result<String> {
    let Some(value) = value else {
        return Ok(String::new());
    };
    match value {
        Value::Null => Ok(String::new()),
        Value::Bool(false) => Ok(String::new()),
        Value::String(text) => Ok(text.trim().to_string()),
        Value::Number(number) if number.as_f64() == Some(0.0) => Ok(String::new()),
        Value::Array(items) if items.is_empty() => Ok(String::new()),
        Value::Object(object) if object.is_empty() => Ok(String::new()),
        other => bail!("shortterm session field {key} is not a string: {other}"),
    }
}

fn ensure_memory_dirs(anima_dir: &Path) -> Result<()> {
    for subdir in ["episodes", "knowledge", "procedures", "skills", "state"] {
        fs::create_dir_all(anima_dir.join(subdir))?;
    }
    Ok(())
}

fn append_episode(anima_dir: &Path, entry: &str, date: &str) -> Result<()> {
    let episodes_dir = anima_dir.join("episodes");
    let path = episodes_dir.join(format!("{date}.md"));
    let lock_path = episodes_dir.join(format!("{date}.md.lock"));
    let _guard = locked_path(&lock_path, true, true, true, false)?;
    if !path.exists() {
        let header = t("manager.action_log_header", &[("date", date)]);
        fs::write(&path, header)?;
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .open(&path)?;
    file.write_all(format!("\n{entry}\n").as_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn episodeify_abandoned_session(
    anima_dir: &Path,
    json_path: &Path,
    now: DateTime<FixedOffset>,
) -> Result<bool> {
    let text = match fs::read_to_string(json_path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!(
                "Failed to read abandoned shortterm session {}; deferring deletion: {err}",
                json_path.display()
            );
            return Ok(false);
        }
    };
    let data: Value = match serde_json::from_str(&text) {
        Ok(data) => data,
        Err(_) => return Ok(true),
    };
    let Value::Object(object) = data else {
        return Ok(true);
    };
    let prompt = value_trimmed_string(object.get("original_prompt"), "original_prompt")?;
    let response =
        value_trimmed_string(object.get("accumulated_response"), "accumulated_response")?;
    let notes = value_trimmed_string(object.get("notes"), "notes")?;
    if prompt.is_empty() && response.is_empty() && notes.is_empty() {
        return Ok(true);
    }
    let mut body_parts: Vec<String> = Vec::new();
    if !prompt.is_empty() {
        body_parts.push(format!(
            "{}\n{}",
            t("shortterm.original_request", &[]),
            prompt
        ));
    }
    if !response.is_empty() {
        body_parts.push(format!("{}\n{}", t("shortterm.work_so_far", &[]), response));
    }
    if !notes.is_empty() {
        body_parts.push(format!("{}\n{}", t("shortterm.notes_header", &[]), notes));
    }
    let entry = format!(
        "## {}\n\n{}\n",
        t("shortterm.title", &[]),
        body_parts.join("\n\n")
    );
    let date = now.date_naive().format("%Y-%m-%d").to_string();
    if let Err(err) = ensure_memory_dirs(anima_dir) {
        eprintln!(
            "Failed to episode-ify abandoned shortterm session {}; deferring deletion: {err:#}",
            json_path.display()
        );
        return Ok(false);
    }
    if let Err(err) = append_episode(anima_dir, &entry, &date) {
        // MemoryManager.append_episode catches OSError internally and returns
        // None; episodeify still reports success and removes the state file.
        eprintln!(
            "Failed to append episode for abandoned shortterm session {}: {err:#}",
            json_path.display()
        );
    }
    Ok(true)
}

struct ThreadSnapshot {
    files: Vec<PathBuf>,
    max_mtime: Option<f64>,
    recent_protected: bool,
}

fn scan_shortterm_thread_for_gc(thread_dir: &Path, cutoff_ts: f64) -> Option<ThreadSnapshot> {
    let files = match rglob_entries(thread_dir) {
        Ok(files) => files,
        Err(err) => {
            eprintln!(
                "Failed to scan shortterm thread directory {}: {err}",
                thread_dir.display()
            );
            return None;
        }
    };
    let mut max_mtime: Option<f64> = None;
    let mut recent_protected = false;
    for path in &files {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) => {
                eprintln!(
                    "Failed to stat shortterm thread file {}: {err}",
                    path.display()
                );
                return None;
            }
        };
        let mtime = stat_mtime(&meta);
        max_mtime = Some(match max_mtime {
            Some(current) if current >= mtime => current,
            _ => mtime,
        });
        let name = file_name_string(path);
        if mtime >= cutoff_ts
            && PROTECTED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            recent_protected = true;
        }
    }
    Some(ThreadSnapshot {
        files,
        max_mtime,
        recent_protected,
    })
}

fn has_archive_component(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root)
        .map(|rel| {
            rel.components()
                .any(|component| component.as_os_str() == "archive")
        })
        .unwrap_or(false)
}

/// Port of `_cleanup_shortterm`, `_episodeify_abandoned_session` and
/// `_scan_shortterm_thread_for_gc` (`housekeeping.py:584-829`).
pub fn cleanup_shortterm(
    animas_dir: &Path,
    retention_days: i64,
    archive_retention_days: i64,
    thread_gc_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !animas_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let retention_days = retention_days.max(0);
    let archive_cleanup_enabled = archive_retention_days > 0;
    let thread_gc_enabled = thread_gc_days > 0;
    let mut skipped_substeps = Map::new();
    if !archive_cleanup_enabled {
        skipped_substeps.insert(
            "archive_cleanup".to_string(),
            json!("archive_retention_days_must_be_positive"),
        );
    }
    if !thread_gc_enabled {
        skipped_substeps.insert(
            "thread_gc".to_string(),
            json!("thread_gc_days_must_be_positive"),
        );
    }
    let cutoff_ts = (now - Duration::days(retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let archive_cutoff_ts = if archive_cleanup_enabled {
        Some((now - Duration::days(archive_retention_days)).timestamp_micros() as f64 / 1_000_000.0)
    } else {
        None
    };
    let thread_gc_cutoff_ts = if thread_gc_enabled {
        Some((now - Duration::days(thread_gc_days)).timestamp_micros() as f64 / 1_000_000.0)
    } else {
        None
    };
    let mut total_deleted: i64 = 0;
    let mut total_episodified: i64 = 0;
    let mut archive_deleted: i64 = 0;
    let mut thread_dirs_deleted: i64 = 0;
    let mut deleted_by_subdir = Map::new();
    for sub in ["chat", "heartbeat", "cron", "inbox", "task"] {
        deleted_by_subdir.insert(sub.to_string(), json!(0));
    }
    for anima_dir in sorted_dirs(animas_dir)? {
        let shortterm_dir = anima_dir.join("shortterm");
        if !shortterm_dir.is_dir() {
            continue;
        }
        let mut gc_protected_thread_dirs: HashSet<PathBuf> = HashSet::new();
        for sub in ["chat", "heartbeat", "cron", "inbox", "task"] {
            let sub_dir = shortterm_dir.join(sub);
            if !sub_dir.is_dir() {
                continue;
            }
            let files = rglob_entries(&sub_dir)?;
            for f in files {
                let relative = f
                    .strip_prefix(&sub_dir)
                    .with_context(|| format!("strip prefix {}", sub_dir.display()))?;
                let relative_parts: Vec<String> = relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect();
                let is_archive = relative_parts.iter().any(|part| part == "archive");
                if is_archive && !archive_cleanup_enabled {
                    continue;
                }
                let name = file_name_string(&f);
                if PROTECTED_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                {
                    continue;
                }
                let file_cutoff_ts = if is_archive {
                    archive_cutoff_ts
                } else {
                    Some(cutoff_ts)
                };
                let Some(file_cutoff_ts) = file_cutoff_ts else {
                    continue;
                };
                let meta = match fs::metadata(&f) {
                    Ok(meta) => meta,
                    Err(err) => {
                        eprintln!("Failed to stat shortterm file {}: {err}", f.display());
                        continue;
                    }
                };
                if stat_mtime(&meta) >= file_cutoff_ts {
                    continue;
                }
                let mut episodified = false;
                if sub == "chat" && name == "session_state.json" {
                    if !episodeify_abandoned_session(&anima_dir, &f, now)? {
                        if relative_parts.len() > 1 && relative_parts[0] != "archive" {
                            gc_protected_thread_dirs.insert(sub_dir.join(&relative_parts[0]));
                        }
                        continue;
                    }
                    episodified = true;
                }
                match fs::remove_file(&f) {
                    Ok(()) => {
                        total_deleted += 1;
                        increment_subdir(&mut deleted_by_subdir, sub, 1);
                        if is_archive {
                            archive_deleted += 1;
                        }
                        if episodified {
                            total_episodified += 1;
                        }
                    }
                    Err(_) => {
                        if episodified {
                            let backup = f.with_file_name(format!("{name}.episodified.bak"));
                            if fs::rename(&f, &backup).is_ok() {
                                total_episodified += 1;
                            } else {
                                eprintln!(
                                    "Failed to delete or rename episodified shortterm state {}",
                                    f.display()
                                );
                            }
                        } else {
                            eprintln!("Failed to delete shortterm file: {}", f.display());
                        }
                    }
                }
            }
        }
        let chat_dir = shortterm_dir.join("chat");
        let Some(thread_gc_cutoff_ts) = thread_gc_cutoff_ts else {
            continue;
        };
        if !thread_gc_enabled || !chat_dir.is_dir() {
            continue;
        }
        for thread_dir in sorted_dirs(&chat_dir)? {
            if file_name_string(&thread_dir) == "archive"
                || gc_protected_thread_dirs.contains(&thread_dir)
            {
                continue;
            }
            let Some(snapshot) = scan_shortterm_thread_for_gc(&thread_dir, thread_gc_cutoff_ts)
            else {
                continue;
            };
            let ThreadSnapshot {
                max_mtime,
                recent_protected,
                ..
            } = snapshot;
            if recent_protected {
                continue;
            }
            if max_mtime.is_some_and(|mtime| mtime >= thread_gc_cutoff_ts) {
                continue;
            }
            let Some(rechecked) = scan_shortterm_thread_for_gc(&thread_dir, thread_gc_cutoff_ts)
            else {
                continue;
            };
            if rechecked.recent_protected
                || rechecked
                    .max_mtime
                    .is_some_and(|mtime| mtime >= thread_gc_cutoff_ts)
            {
                continue;
            }
            let deleted_file_count = rechecked.files.len() as i64;
            let deleted_archive_count = rechecked
                .files
                .iter()
                .filter(|path| has_archive_component(path, &thread_dir))
                .count() as i64;
            if fs::remove_dir_all(&thread_dir).is_err() {
                eprintln!(
                    "Failed to delete stale shortterm thread directory: {}",
                    thread_dir.display()
                );
                continue;
            }
            thread_dirs_deleted += 1;
            total_deleted += deleted_file_count;
            archive_deleted += deleted_archive_count;
            increment_subdir(&mut deleted_by_subdir, "chat", deleted_file_count);
        }
    }
    map_insert_i64(&mut result, "deleted_files", total_deleted);
    map_insert_i64(&mut result, "archive_deleted", archive_deleted);
    map_insert_i64(&mut result, "thread_dirs_deleted", thread_dirs_deleted);
    result.insert(
        "deleted_by_subdir".to_string(),
        Value::Object(deleted_by_subdir),
    );
    map_insert_i64(&mut result, "episodified_sessions", total_episodified);
    result.insert(
        "skipped_substeps".to_string(),
        Value::Object(skipped_substeps),
    );
    Ok(result)
}

struct TreeResult {
    deleted_entries: i64,
    freed_bytes: u64,
    skipped_count: i64,
    skipped_open: i64,
    errors: Vec<String>,
}

impl TreeResult {
    fn zero() -> Self {
        Self {
            deleted_entries: 0,
            freed_bytes: 0,
            skipped_count: 0,
            skipped_open: 0,
            errors: Vec::new(),
        }
    }
}

fn tree_descendants_older_than(dir: &Path, cutoff_ts: f64) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("Failed to scan runtime tmp tree {}: {err}", dir.display());
            return Ok(false);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                eprintln!("Failed to scan runtime tmp tree {}: {err}", dir.display());
                return Ok(false);
            }
        };
        let path = entry.path();
        let link_meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Ok(false),
        };
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Ok(false),
        };
        if stat_mtime(&meta) >= cutoff_ts {
            return Ok(false);
        }
        if link_meta.is_dir()
            && !link_meta.file_type().is_symlink()
            && !tree_descendants_older_than(&path, cutoff_ts)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn path_tree_older_than(path: &Path, cutoff_ts: f64) -> Result<bool> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Ok(false),
    };
    if stat_mtime(&meta) >= cutoff_ts {
        return Ok(false);
    }
    let link_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Ok(false),
    };
    if meta.is_dir() && !link_meta.file_type().is_symlink() {
        return tree_descendants_older_than(path, cutoff_ts);
    }
    Ok(true)
}

fn cleanup_tree_children(
    root: &Path,
    cutoff_ts: f64,
    open_paths: &HashSet<PathBuf>,
    skip_hidden: bool,
    count_skipped_symlinks: bool,
    preserved_roots: &[&str],
    error_label: &str,
) -> Result<TreeResult> {
    enum Outcome {
        Keep,
        SkippedOpen,
        Deleted(u64),
    }
    let mut result = TreeResult::zero();
    let mut entries: Vec<PathBuf> = fs::read_dir(root)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for entry in entries {
        let name = file_name_string(&entry);
        if skip_hidden && name.starts_with('.') {
            continue;
        }
        if entry.is_symlink() {
            if count_skipped_symlinks {
                result.skipped_count += 1;
            }
            continue;
        }
        if preserved_roots.contains(&name.as_str()) && entry.is_dir() {
            let nested = cleanup_tree_children(
                &entry,
                cutoff_ts,
                open_paths,
                skip_hidden,
                count_skipped_symlinks,
                &[],
                error_label,
            )?;
            result.deleted_entries += nested.deleted_entries;
            result.freed_bytes += nested.freed_bytes;
            result.skipped_count += nested.skipped_count;
            result.skipped_open += nested.skipped_open;
            result.errors.extend(nested.errors);
            continue;
        }
        let outcome: Result<Outcome> = (|| {
            if !path_tree_older_than(&entry, cutoff_ts)? {
                return Ok(Outcome::Keep);
            }
            if path_has_open_files(&entry, open_paths) {
                return Ok(Outcome::SkippedOpen);
            }
            let size = path_size(&entry)?;
            remove_path(&entry)?;
            Ok(Outcome::Deleted(size))
        })();
        match outcome {
            Ok(Outcome::Keep) => {}
            Ok(Outcome::SkippedOpen) => {
                result.skipped_count += 1;
                result.skipped_open += 1;
            }
            Ok(Outcome::Deleted(size)) => {
                result.deleted_entries += 1;
                result.freed_bytes += size;
            }
            Err(err) => {
                eprintln!("Failed to delete {error_label} {}: {err}", entry.display());
                result.skipped_count += 1;
                result.errors.push(format!("{}: {err}", entry.display()));
            }
        }
    }
    Ok(result)
}

/// Port of `_cleanup_runtime_tmp`, `_cleanup_tree_children`,
/// `_path_tree_older_than` and lsof helpers (`housekeeping.py:897-1070`).
pub fn cleanup_runtime_tmp(
    tmp_dir: &Path,
    retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !tmp_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let cutoff = (now - Duration::days(retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let open_paths = collect_open_paths(tmp_dir);
    let tree = cleanup_tree_children(
        tmp_dir,
        cutoff,
        &open_paths,
        true,
        true,
        &PRESERVED_TMP_SUBDIRS,
        "runtime tmp entry",
    )?;
    map_insert_i64(&mut result, "deleted_entries", tree.deleted_entries);
    map_insert_i64(&mut result, "freed_bytes", tree.freed_bytes as i64);
    map_insert_i64(&mut result, "skipped_count", tree.skipped_count);
    result.insert(
        "errors".to_string(),
        Value::Array(tree.errors.into_iter().map(Value::String).collect()),
    );
    Ok(result)
}

/// Port of `_cleanup_backup_dirs` (`housekeeping.py:1071-1098`).
pub fn cleanup_backup_dirs(
    animas_dir: &Path,
    retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !animas_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let cutoff_ts = (now - Duration::days(retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let mut deleted_dirs: i64 = 0;
    let mut freed_bytes: i64 = 0;
    for anima_dir in sorted_dirs(animas_dir)? {
        let mut backup_dirs: Vec<PathBuf> = fs::read_dir(&anima_dir)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir() && !path.is_symlink())
            .collect();
        backup_dirs.sort();
        for backup_dir in backup_dirs {
            if !file_name_string(&backup_dir).contains("_backup_") {
                continue;
            }
            let outcome: Result<Option<u64>> = (|| {
                let meta = fs::metadata(&backup_dir)?;
                if stat_mtime(&meta) >= cutoff_ts {
                    return Ok(None);
                }
                let size = path_size(&backup_dir)?;
                remove_path(&backup_dir)?;
                Ok(Some(size))
            })();
            if let Ok(Some(size)) = outcome {
                deleted_dirs += 1;
                freed_bytes += size as i64;
            }
        }
    }
    map_insert_i64(&mut result, "deleted_dirs", deleted_dirs);
    map_insert_i64(&mut result, "freed_bytes", freed_bytes);
    Ok(result)
}

/// Port of `_cleanup_codex_execution_logs` (`housekeeping.py:1099-1147`).
pub fn cleanup_codex_execution_logs(
    animas_dir: &Path,
    max_size_mb: i64,
) -> Result<Map<String, Value>> {
    let mut result = Map::new();
    if !animas_dir.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    enum Outcome {
        Keep,
        SkippedOpen,
        Deleted(u64),
    }
    let max_bytes = max_size_mb * 1024 * 1024;
    let mut deleted_databases: i64 = 0;
    let mut deleted_files: i64 = 0;
    let mut freed_bytes: i64 = 0;
    let mut skipped_open: i64 = 0;
    let mut databases = glob_paths(animas_dir, "*/.codex_home/logs_2.sqlite");
    databases.sort();
    for db in databases {
        let outcome: Result<Outcome> = (|| {
            if fs::metadata(&db)?.len() as i64 <= max_bytes {
                return Ok(Outcome::Keep);
            }
            let mut bundle = Vec::new();
            for path in [
                db.clone(),
                db.with_file_name("logs_2.sqlite-wal"),
                db.with_file_name("logs_2.sqlite-shm"),
            ] {
                if path.exists() {
                    bundle.push(path);
                }
            }
            let open_paths = collect_open_file_paths(&bundle);
            if bundle
                .iter()
                .any(|path| path_has_open_files(path, &open_paths))
            {
                return Ok(Outcome::SkippedOpen);
            }
            let mut bundle_size: u64 = 0;
            for path in &bundle {
                bundle_size += path_size(path)?;
            }
            for path in &bundle {
                match fs::remove_file(path) {
                    Ok(()) => deleted_files += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        deleted_files += 1;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            deleted_databases += 1;
            Ok(Outcome::Deleted(bundle_size))
        })();
        match outcome {
            Ok(Outcome::Keep) => {}
            Ok(Outcome::SkippedOpen) => skipped_open += 1,
            Ok(Outcome::Deleted(size)) => freed_bytes += size as i64,
            Err(err) => eprintln!(
                "Failed to delete Codex execution log DB {}: {err}",
                db.display()
            ),
        }
    }
    map_insert_i64(&mut result, "deleted_databases", deleted_databases);
    map_insert_i64(&mut result, "deleted_files", deleted_files);
    map_insert_i64(&mut result, "freed_bytes", freed_bytes);
    map_insert_i64(&mut result, "skipped_open", skipped_open);
    Ok(result)
}

// ---------------------------------------------------------------------------
// S2b rules (12-22)
// ---------------------------------------------------------------------------

struct CommandOutput {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run a subprocess with a timeout, capturing stdout/stderr as UTF-8 (lossy).
fn run_command(
    program: &str,
    args: &[OsString],
    envs: &[(&str, &str)],
    timeout: StdDuration,
) -> Result<CommandOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(anyhow!("command timed out"));
                }
                thread::sleep(StdDuration::from_millis(5));
            }
        }
    };
    let out = out_reader.join().unwrap_or_default();
    let err = err_reader.join().unwrap_or_default();
    Ok(CommandOutput {
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

fn collect_tree_entries(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            out.push(path.clone());
            if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(path);
            }
        }
    }
    Ok(out)
}

/// Port of `_cleanup_codex_sessions` (`housekeeping.py:1175-1253`).
pub fn cleanup_codex_sessions(
    animas_dir: &Path,
    retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let cutoff_ts = (now - Duration::days(retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let mut deleted_files = 0i64;
    let mut deleted_dirs = 0i64;
    let mut freed_bytes = 0u64;
    let mut skipped = 0i64;
    let mut failed = 0i64;
    if animas_dir.is_dir() {
        let anima_dirs = match sorted_dir_entries(animas_dir) {
            Ok(entries) => entries
                .into_iter()
                .filter(|p| p.is_dir() && !p.is_symlink())
                .collect::<Vec<_>>(),
            Err(_) => {
                failed += 1;
                Vec::new()
            }
        };
        for anima_dir in anima_dirs {
            let sessions_dir = anima_dir.join(".codex_home").join("sessions");
            if !sessions_dir.is_dir() || sessions_dir.is_symlink() {
                continue;
            }
            let open_paths = collect_open_paths(&sessions_dir);
            let entries = match collect_tree_entries(&sessions_dir) {
                Ok(entries) => entries,
                Err(_) => {
                    failed += 1;
                    continue;
                }
            };
            let mut files: Vec<PathBuf> = entries.iter().filter(|p| p.is_file()).cloned().collect();
            files.sort();
            for session_file in files {
                if session_file.is_symlink() {
                    skipped += 1;
                    continue;
                }
                match path_mtime(&session_file) {
                    Ok(mtime) if mtime >= cutoff_ts => {
                        skipped += 1;
                        continue;
                    }
                    Err(_) => {
                        failed += 1;
                        continue;
                    }
                    Ok(_) => {}
                }
                if path_has_open_files(&session_file, &open_paths) {
                    skipped += 1;
                    continue;
                }
                let size = match fs::metadata(&session_file) {
                    Ok(meta) => meta.len(),
                    Err(_) => {
                        failed += 1;
                        continue;
                    }
                };
                match fs::remove_file(&session_file) {
                    Ok(()) => {
                        deleted_files += 1;
                        freed_bytes += size;
                    }
                    Err(_) => failed += 1,
                }
            }
            let mut dirs: Vec<PathBuf> = entries
                .iter()
                .filter(|p| p.is_dir() && !p.is_symlink())
                .cloned()
                .collect();
            dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
            for directory in dirs {
                match fs::remove_dir(&directory) {
                    Ok(()) => deleted_dirs += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) if err.raw_os_error() == Some(libc::ENOTEMPTY) => {}
                    Err(_) => failed += 1,
                }
            }
            match fs::remove_dir(&sessions_dir) {
                Ok(()) => deleted_dirs += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) if err.raw_os_error() == Some(libc::ENOTEMPTY) => {}
                Err(_) => failed += 1,
            }
        }
    }
    let mut result = Map::new();
    result.insert("deleted_files".to_string(), json!(deleted_files));
    result.insert("deleted_dirs".to_string(), json!(deleted_dirs));
    result.insert("freed_bytes".to_string(), json!(freed_bytes));
    result.insert("skipped".to_string(), json!(skipped));
    result.insert("failed".to_string(), json!(failed));
    Ok(result)
}

/// Port of `_cleanup_codex_tmp_dirs` (`housekeeping.py:1148-1174`).
pub fn cleanup_codex_tmp_dirs(
    animas_dir: &Path,
    retention_hours: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    if !animas_dir.exists() {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let cutoff_ts =
        (now - Duration::hours(retention_hours)).timestamp_micros() as f64 / 1_000_000.0;
    let mut deleted_entries = 0i64;
    let mut freed_bytes = 0u64;
    let mut skipped_open = 0i64;
    let mut homes = glob_paths(animas_dir, "*/.codex_home");
    homes.sort();
    for codex_home in homes {
        for name in [".tmp", "tmp"] {
            let tmp_root = codex_home.join(name);
            if !tmp_root.is_dir() {
                continue;
            }
            let open_paths = collect_open_paths(&tmp_root);
            let tree = cleanup_tree_children(
                &tmp_root,
                cutoff_ts,
                &open_paths,
                false,
                false,
                &[],
                "Codex tmp entry",
            )?;
            deleted_entries += tree.deleted_entries;
            freed_bytes += tree.freed_bytes;
            skipped_open += tree.skipped_open;
        }
    }
    let mut result = Map::new();
    result.insert("deleted_entries".to_string(), json!(deleted_entries));
    result.insert("freed_bytes".to_string(), json!(freed_bytes));
    result.insert("skipped_open".to_string(), json!(skipped_open));
    Ok(result)
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn path_tree_older_than_depth(path: &Path, cutoff_ts: f64, max_depth: usize) -> Option<bool> {
    let mut pending = vec![(path.to_path_buf(), 0usize)];
    while let Some((current, depth)) = pending.pop() {
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if stat_mtime(&meta) >= cutoff_ts {
            return Some(false);
        }
        if meta.is_dir() && depth < max_depth {
            match fs::read_dir(&current) {
                Ok(entries) => {
                    for entry in entries {
                        match entry {
                            Ok(entry) => pending.push((entry.path(), depth + 1)),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return None,
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    Some(true)
}

/// Port of `_path_is_in_use` (`housekeeping.py:1312-1322`).
fn path_is_in_use(path: &Path, in_use_paths: Option<&HashSet<PathBuf>>) -> bool {
    let Some(in_use) = in_use_paths else {
        return false;
    };
    if in_use.is_empty() {
        return false;
    }
    let resolved = resolve_path(path);
    in_use.iter().any(|candidate| {
        let candidate = resolve_path(candidate);
        candidate == resolved || candidate.starts_with(&resolved)
    })
}

/// Port of `_linked_worktree_common_dirs` + `remove_scratch_entry`
/// (`core/platform/scratch.py`).
fn remove_scratch_entry(path: &Path) -> Result<()> {
    if path.is_symlink() || !path.is_dir() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }
    let mut common_dirs = std::collections::BTreeSet::new();
    let mut pending = vec![(path.to_path_buf(), 0usize)];
    while let Some((current, depth)) = pending.pop() {
        let git_file = current.join(".git");
        let meta = fs::symlink_metadata(&git_file);
        if let Ok(meta) = meta
            && meta.is_file()
            && !meta.file_type().is_symlink()
        {
            let text = fs::read_to_string(&git_file)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if let Some(rest) = text.strip_prefix("gitdir:") {
                let rest = PathBuf::from(rest.trim());
                let gitdir = if rest.is_absolute() {
                    rest
                } else {
                    current.join(rest)
                };
                if let Some(parent) = gitdir.parent()
                    && parent.file_name() == Some(std::ffi::OsStr::new("worktrees"))
                    && let Some(common) = parent.parent()
                {
                    common_dirs.insert(resolve_path(common));
                }
            }
            continue;
        }
        if depth >= 3 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                pending.push((child, depth + 1));
            }
        }
    }
    fs::remove_dir_all(path)?;
    for common_dir in common_dirs {
        if !common_dir.is_dir() {
            continue;
        }
        let args = vec![
            OsString::from(format!("--git-dir={}", common_dir.display())),
            OsString::from("worktree"),
            OsString::from("prune"),
        ];
        let envs = [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", "*"),
        ];
        let _ = run_command("git", &args, &envs, StdDuration::from_secs(10));
    }
    Ok(())
}

/// Port of `_cleanup_anima_scratch` (`housekeeping.py:1323-1384`).
pub fn cleanup_anima_scratch(
    animas_dir: &Path,
    retention_hours: i64,
    in_use_paths: Option<&HashSet<PathBuf>>,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let cutoff_ts =
        (now - Duration::hours(retention_hours)).timestamp_micros() as f64 / 1_000_000.0;
    let mut deleted_entries = 0i64;
    let mut freed_bytes = 0u64;
    let mut skipped = 0i64;
    let mut failed = 0i64;
    if animas_dir.is_dir() {
        let anima_dirs = match sorted_dir_entries(animas_dir) {
            Ok(entries) => entries
                .into_iter()
                .filter(|p| p.is_dir() && !p.is_symlink())
                .collect::<Vec<_>>(),
            Err(_) => {
                failed += 1;
                Vec::new()
            }
        };
        for anima_dir in anima_dirs {
            let scratch_dir = anima_dir.join("scratch");
            if !scratch_dir.is_dir() || scratch_dir.is_symlink() {
                continue;
            }
            let entries = match sorted_dir_entries(&scratch_dir) {
                Ok(entries) => entries,
                Err(_) => {
                    failed += 1;
                    continue;
                }
            };
            for entry in entries {
                if entry.is_symlink() {
                    skipped += 1;
                    continue;
                }
                if path_is_in_use(&entry, in_use_paths) {
                    skipped += 1;
                    continue;
                }
                match path_tree_older_than_depth(&entry, cutoff_ts, 3) {
                    None => {
                        failed += 1;
                        continue;
                    }
                    Some(false) => {
                        skipped += 1;
                        continue;
                    }
                    Some(true) => {}
                }
                let size = match path_size(&entry) {
                    Ok(size) => size,
                    Err(_) => {
                        failed += 1;
                        continue;
                    }
                };
                match remove_scratch_entry(&entry) {
                    Ok(()) => {
                        deleted_entries += 1;
                        freed_bytes += size;
                    }
                    Err(_) => failed += 1,
                }
            }
        }
    }
    let mut result = Map::new();
    result.insert("deleted_entries".to_string(), json!(deleted_entries));
    result.insert("freed_bytes".to_string(), json!(freed_bytes));
    result.insert("skipped".to_string(), json!(skipped));
    result.insert("failed".to_string(), json!(failed));
    Ok(result)
}

/// Port of `_cleanup_anima_runtime_artifacts` (`housekeeping.py:1642-1702`).
pub fn cleanup_anima_runtime_artifacts(
    animas_dir: &Path,
    tmp_gitdirs_retention_days: i64,
    local_log_retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    if !animas_dir.exists() {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let tmp_cutoff =
        (now - Duration::days(tmp_gitdirs_retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let log_cutoff =
        (now - Duration::days(local_log_retention_days)).timestamp_micros() as f64 / 1_000_000.0;
    let mut tmp_gitdirs_deleted = 0i64;
    let mut local_logs_deleted = 0i64;
    let mut freed_bytes = 0u64;
    let mut skipped_open = 0i64;
    let anima_dirs: Vec<PathBuf> = fs::read_dir(animas_dir)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    let mut anima_dirs = anima_dirs;
    anima_dirs.sort();
    for anima_dir in anima_dirs {
        let tmp_gitdirs = anima_dir.join("tmp_gitdirs");
        if tmp_gitdirs.is_dir() {
            let open_paths = collect_open_paths(&tmp_gitdirs);
            let tree = cleanup_tree_children(
                &tmp_gitdirs,
                tmp_cutoff,
                &open_paths,
                false,
                false,
                &[],
                "tmp gitdir artifact",
            )?;
            tmp_gitdirs_deleted += tree.deleted_entries;
            freed_bytes += tree.freed_bytes;
            skipped_open += tree.skipped_open;
        }
        let local_logs = anima_dir.join("logs");
        if local_logs.is_dir() {
            let open_paths = collect_open_paths(&local_logs);
            let files = rglob_entries(&local_logs)?;
            for log_file in files {
                if !log_file.is_file() || log_file.is_symlink() {
                    continue;
                }
                let Ok(mtime) = path_mtime(&log_file) else {
                    continue;
                };
                if mtime >= log_cutoff {
                    continue;
                }
                if path_has_open_files(&log_file, &open_paths) {
                    skipped_open += 1;
                    continue;
                }
                let Ok(size) = fs::metadata(&log_file).map(|m| m.len()) else {
                    continue;
                };
                if fs::remove_file(&log_file).is_ok() {
                    local_logs_deleted += 1;
                    freed_bytes += size;
                }
            }
        }
    }
    let mut result = Map::new();
    result.insert(
        "tmp_gitdirs_deleted".to_string(),
        json!(tmp_gitdirs_deleted),
    );
    result.insert("local_logs_deleted".to_string(), json!(local_logs_deleted));
    result.insert("freed_bytes".to_string(), json!(freed_bytes));
    result.insert("skipped_open".to_string(), json!(skipped_open));
    Ok(result)
}

/// Port of `_rotate_suppressed_message_logs` (`housekeeping.py:312-340`).
pub fn rotate_suppressed_message_logs(
    data_dir: &Path,
    max_size_mb: i64,
    keep_generations: i64,
) -> Result<Map<String, Value>> {
    if !data_dir.exists() {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let files: Vec<PathBuf> = rglob_entries(data_dir)?
        .into_iter()
        .filter(|path| path.file_name() == Some(std::ffi::OsStr::new("suppressed_messages.jsonl")))
        .collect();
    let mut rotated = 0i64;
    let mut skipped = 0i64;
    let mut deleted_generations = 0i64;
    for path in &files {
        let result = rotate_daemon_log(path, max_size_mb, keep_generations)?;
        if result.get("rotated").and_then(Value::as_bool) == Some(true) {
            rotated += 1;
        }
        if result.get("skipped").and_then(Value::as_bool) == Some(true) {
            skipped += 1;
        }
        deleted_generations += result
            .get("deleted_generations")
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }
    let mut result = Map::new();
    result.insert("files".to_string(), json!(files.len() as i64));
    result.insert("rotated".to_string(), json!(rotated));
    result.insert("skipped".to_string(), json!(skipped));
    result.insert(
        "deleted_generations".to_string(),
        json!(deleted_generations),
    );
    Ok(result)
}

struct ArchiveVersionEntry {
    ts: String,
    version: i64,
    path: PathBuf,
}

/// Port of `_prune_archive_versions` (`housekeeping.py:830-881`).
pub fn prune_archive_versions(animas_dir: &Path, keep_per_file: i64) -> Result<Map<String, Value>> {
    if !animas_dir.is_dir() {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let regex =
        Regex::new(r"^(?P<stem>.+)_v(?P<version>\d+)_(?P<ts>\d{8}_\d{6})(?P<suffix>\.[^.]+)$")?;
    let mut found_versions_dir = false;
    let mut total_files = 0i64;
    let mut deleted_files = 0i64;
    let mut groups: BTreeMap<(String, String), Vec<ArchiveVersionEntry>> = BTreeMap::new();
    for anima_dir in sorted_dir_entries(animas_dir)? {
        if !anima_dir.is_dir() {
            continue;
        }
        let versions_dir = anima_dir.join("archive").join("versions");
        if !versions_dir.is_dir() {
            continue;
        }
        found_versions_dir = true;
        for path in sorted_dir_entries(&versions_dir)? {
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(caps) = regex.captures(name) else {
                continue;
            };
            let stem = caps
                .name("stem")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let suffix = caps
                .name("suffix")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let version = caps
                .name("version")
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(0);
            let ts = caps
                .name("ts")
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            groups
                .entry((stem, suffix))
                .or_default()
                .push(ArchiveVersionEntry { ts, version, path });
        }
    }
    if !found_versions_dir {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    for versions in groups.values_mut() {
        total_files += versions.len() as i64;
        versions.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.version.cmp(&a.version)));
        let start = if keep_per_file < 0 {
            (versions.len() as i64 + keep_per_file).max(0) as usize
        } else {
            keep_per_file.max(0) as usize
        };
        if start >= versions.len() {
            continue;
        }
        for entry in &versions[start..] {
            let path = &entry.path;
            if fs::remove_file(path).is_ok() {
                deleted_files += 1;
            }
        }
    }
    let mut result = Map::new();
    result.insert("deleted_files".to_string(), json!(deleted_files));
    result.insert("kept_files".to_string(), json!(total_files - deleted_files));
    Ok(result)
}

/// Port of `_cleanup_shared_inbox` (`housekeeping.py:536-583`).
pub fn cleanup_shared_inbox(
    inbox_root: &Path,
    ttl_hours: f64,
    expired_retention_days: i64,
    processed_retention_days: i64,
    quarantine_retention_days: i64,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    if !inbox_root.exists() {
        let mut result = Map::new();
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let shared_dir = inbox_root.parent().unwrap_or_else(|| Path::new("."));
    let mut totals = Map::new();
    for key in [
        "animas",
        "expired",
        "protected",
        "quarantined",
        "deleted_expired",
        "deleted_processed",
        "deleted_quarantine",
        "errors",
    ] {
        totals.insert(key.to_string(), json!(0i64));
    }
    let mut per_anima = Map::new();
    for inbox_dir in sorted_dir_entries(inbox_root)? {
        if !inbox_dir.is_dir() {
            continue;
        }
        let Some(name) = inbox_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let messenger = Messenger::new(shared_dir, name)?;
        let result = messenger.sweep_expired(
            Some(now),
            ttl_hours,
            expired_retention_days,
            processed_retention_days,
            quarantine_retention_days,
        );
        let animas = totals.get("animas").and_then(Value::as_i64).unwrap_or(0);
        totals.insert("animas".to_string(), json!(animas + 1));
        let mut any_nonzero = false;
        for (key, value) in &result {
            let amount = value.as_i64().unwrap_or(0);
            if amount != 0 {
                any_nonzero = true;
            }
            let prev = totals.get(key).and_then(Value::as_i64).unwrap_or(0);
            totals.insert(key.clone(), json!(prev + amount));
        }
        if any_nonzero {
            per_anima.insert(name.to_string(), Value::Object(result));
        }
    }
    totals.insert("per_anima".to_string(), Value::Object(per_anima));
    Ok(totals)
}

/// Port of `_collect_workspace_in_use_paths` (`housekeeping.py:1254-1311`).
pub(crate) fn collect_workspace_in_use_paths() -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    let proc_dir = Path::new("/proc");
    if !proc_dir.is_dir() {
        return paths;
    }
    let mut pid_dirs: Vec<u32> = Vec::new();
    if let Ok(entries) = fs::read_dir(proc_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && let Ok(pid) = name.parse::<u32>()
            {
                pid_dirs.push(pid);
            }
        }
    }
    pid_dirs.sort_unstable();
    for pid in pid_dirs {
        let cwd_link = proc_dir.join(pid.to_string()).join("cwd");
        if let Ok(target) = fs::read_link(&cwd_link) {
            let target_str = target.to_string_lossy();
            if target_str.ends_with(" (deleted)") {
                continue;
            }
            paths.insert(resolve_path(&target));
        }
    }
    let Some(docker) = which_executable("docker") else {
        return paths;
    };
    let ps = run_command(
        docker.to_str().unwrap_or("docker"),
        &[OsString::from("ps"), OsString::from("-q")],
        &[],
        StdDuration::from_secs(5),
    );
    let Ok(ps) = ps else {
        return paths;
    };
    if ps.code != 0 {
        return paths;
    }
    let ids: Vec<String> = ps
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        return paths;
    }
    let mut args = vec![
        OsString::from("inspect"),
        OsString::from("--format"),
        OsString::from(
            "{{range .Mounts}}{{if eq .Type \"bind\"}}{{println .Source}}{{end}}{{end}}",
        ),
    ];
    args.extend(ids.into_iter().map(OsString::from));
    let inspect = run_command(
        docker.to_str().unwrap_or("docker"),
        &args,
        &[],
        StdDuration::from_secs(10),
    );
    if let Ok(inspect) = inspect
        && inspect.code == 0
    {
        for line in inspect.stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            paths.insert(resolve_path(Path::new(line)));
        }
    }
    paths
}

fn which_executable(name: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

struct GitWorktreeInfo {
    common_dir: PathBuf,
    last_activity_ts: f64,
    changed_paths: Vec<PathBuf>,
    linked: bool,
}

fn git_command(worktree: &Path, args: &[&str]) -> Result<CommandOutput> {
    let mut all: Vec<OsString> = vec![OsString::from("-C"), worktree.as_os_str().to_os_string()];
    all.extend(args.iter().map(OsString::from));
    let envs = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "safe.directory"),
        ("GIT_CONFIG_VALUE_0", "*"),
    ];
    run_command("git", &all, &envs, StdDuration::from_secs(10))
}

fn git_worktree_info(worktree: &Path) -> Result<Option<GitWorktreeInfo>> {
    let git_marker = worktree.join(".git");
    if !git_marker.is_file() && !git_marker.is_dir() {
        return Ok(None);
    }
    let top = git_command(worktree, &["rev-parse", "--show-toplevel"])?;
    if top.code != 0 {
        return Ok(None);
    }
    let git_dir_result = git_command(worktree, &["rev-parse", "--absolute-git-dir"])?;
    let common_result = git_command(worktree, &["rev-parse", "--git-common-dir"])?;
    if git_dir_result.code != 0 || common_result.code != 0 {
        return Ok(None);
    }
    let git_dir = resolve_path(Path::new(git_dir_result.stdout.trim()));
    let common_raw = PathBuf::from(common_result.stdout.trim());
    let common_dir = if common_raw.is_absolute() {
        resolve_path(&common_raw)
    } else {
        resolve_path(&worktree.join(common_raw))
    };
    let commit = git_command(worktree, &["log", "-1", "--format=%ct"])?;
    let commit_trimmed = commit.stdout.trim();
    let last_commit_ts = if commit.code == 0 && !commit_trimmed.is_empty() {
        match commit_trimmed.parse::<f64>() {
            Ok(value) => value,
            Err(_) => return Ok(None),
        }
    } else if commit.code == 128 {
        0.0
    } else {
        return Ok(None);
    };
    let status = git_command(
        worktree,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if status.code != 0 {
        return Ok(None);
    }
    let records: Vec<&str> = status.stdout.split('\0').collect();
    let mut changed_paths = Vec::new();
    let mut index = 0usize;
    while index < records.len() {
        let record = records[index];
        let chars: Vec<char> = record.chars().collect();
        if chars.len() >= 4 {
            let state: String = chars[..2].iter().collect();
            let rel: String = chars[3..].iter().collect();
            changed_paths.push(worktree.join(rel));
            if state.contains('R') || state.contains('C') {
                index += 1;
                if index < records.len() {
                    let other = records[index];
                    if !other.is_empty() {
                        changed_paths.push(worktree.join(other));
                    }
                }
            }
        }
        index += 1;
    }
    let head_log_mtime = fs::metadata(git_dir.join("logs").join("HEAD"))
        .map(|meta| stat_mtime(&meta))
        .unwrap_or(0.0);
    let last_activity_ts = last_commit_ts.max(head_log_mtime);
    let linked = git_marker.is_file();
    Ok(Some(GitWorktreeInfo {
        common_dir,
        last_activity_ts,
        changed_paths,
        linked,
    }))
}

fn is_debug_worktree_name(name: &str) -> bool {
    let Ok(regex) = Regex::new(r"^[A-Za-z0-9._-]+-debug\d+") else {
        return false;
    };
    regex.is_match(name)
}

/// Port of `_cleanup_shared_worktrees` (`housekeeping.py:1254-1641`).
pub fn cleanup_shared_worktrees(
    data_dir: &Path,
    idle_hours: i64,
    in_use_paths: Option<&HashSet<PathBuf>>,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let cutoff_ts = (now - Duration::hours(idle_hours)).timestamp_micros() as f64 / 1_000_000.0;
    let mut deleted_entries = 0i64;
    let mut freed_bytes = 0u64;
    let mut skipped = 0i64;
    let mut failed = 0i64;
    let mut root_candidates = glob_paths(data_dir, "companies/*/shared/worktrees");
    root_candidates.push(data_dir.join("shared").join("worktrees"));
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut seen_roots = HashSet::new();
    for candidate in root_candidates {
        if !candidate.is_dir() {
            continue;
        }
        let resolved = resolve_path(&candidate);
        if seen_roots.insert(resolved.clone()) {
            roots.push(resolved);
        }
    }
    roots.sort();
    let root_set: HashSet<PathBuf> = roots.iter().cloned().collect();
    let mut candidates: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for root in &roots {
        let children = match sorted_dir_entries(root) {
            Ok(children) => children,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        for entry in children {
            if !entry.is_dir() {
                continue;
            }
            let worktree = resolve_path(&entry);
            if !worktree
                .parent()
                .is_some_and(|parent| root_set.contains(parent))
            {
                continue;
            }
            candidates.entry(worktree).or_default().push(entry);
        }
    }
    for (worktree, aliases) in candidates {
        if aliases.iter().any(|alias| {
            alias
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_debug_worktree_name)
        }) || worktree.join(".rig-permanent-do-not-delete").exists()
        {
            skipped += 1;
            continue;
        }
        if path_is_in_use(&worktree, in_use_paths) {
            skipped += 1;
            continue;
        }
        match path_tree_older_than_depth(&worktree, cutoff_ts, 3) {
            None => {
                failed += 1;
                continue;
            }
            Some(false) => {
                skipped += 1;
                continue;
            }
            Some(true) => {}
        }
        let git_info = match git_worktree_info(&worktree) {
            Ok(info) => info,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        if let Some(info) = &git_info {
            if info.last_activity_ts >= cutoff_ts {
                skipped += 1;
                continue;
            }
            let mut recent_change = false;
            for changed in &info.changed_paths {
                match fs::symlink_metadata(changed) {
                    Ok(meta) if stat_mtime(&meta) >= cutoff_ts => {
                        recent_change = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => {
                        recent_change = true;
                        break;
                    }
                }
            }
            if recent_change {
                skipped += 1;
                continue;
            }
        }
        let size = match path_size(&worktree) {
            Ok(size) => size,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        let remove_result: Result<()> = (|| {
            if let Some(info) = &git_info
                && info.linked
            {
                let args = vec![
                    OsString::from(format!("--git-dir={}", info.common_dir.display())),
                    OsString::from("worktree"),
                    OsString::from("remove"),
                    OsString::from("--force"),
                    worktree.as_os_str().to_os_string(),
                ];
                let envs = [
                    ("GIT_CONFIG_COUNT", "1"),
                    ("GIT_CONFIG_KEY_0", "safe.directory"),
                    ("GIT_CONFIG_VALUE_0", "*"),
                ];
                let output = run_command("git", &args, &envs, StdDuration::from_secs(10))?;
                if output.code != 0 || worktree.exists() {
                    bail!("git worktree remove failed: {}", output.stderr.trim());
                }
            } else {
                fs::remove_dir_all(&worktree)?;
            }
            Ok(())
        })();
        match remove_result {
            Ok(()) => {
                deleted_entries += 1;
                freed_bytes += size;
                for alias in aliases {
                    if alias != worktree && alias.is_symlink() && fs::remove_file(&alias).is_err() {
                        failed += 1;
                    }
                }
            }
            Err(_) => failed += 1,
        }
    }
    let mut result = Map::new();
    result.insert("deleted_entries".to_string(), json!(deleted_entries));
    result.insert("freed_bytes".to_string(), json!(freed_bytes));
    result.insert("skipped".to_string(), json!(skipped));
    result.insert("failed".to_string(), json!(failed));
    Ok(result)
}
