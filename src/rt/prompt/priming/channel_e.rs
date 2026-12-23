//! Channel E: Heartbeat overflow and completed task notices.
//! Ported from v1 `core/memory/priming/channel_e.py`.

use anyhow::Result;
use chrono::{DateTime, Duration, FixedOffset};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::rt::assets::t;
use crate::rt::paths;
use crate::rt::prompt::priming::channel_a::{find_denied_root, load_denied_roots};
use crate::rt::prompt::priming::items::{MemoryItem, render_items};
use crate::rt::state::format_iso;

fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    absolute
}

/// Resolve a prompt source and reject explicit deny roots before use.
fn resolved_readable_path(path: &Path, denied_roots: &[PathBuf]) -> Option<PathBuf> {
    if denied_roots.is_empty() {
        return Some(path.to_path_buf());
    }
    let resolved = resolve_path(path);
    if find_denied_root(&resolved, denied_roots).is_none() {
        Some(resolved)
    } else {
        None
    }
}

/// v1 `core/tasks/board/tasks.py:144` `task_database_path`, using the paths
/// layout helpers.
fn task_database_path(anima_dir: &Path) -> PathBuf {
    let resolved = resolve_path(anima_dir);
    let parent = resolved.parent().unwrap_or(Path::new(""));
    let root = if parent.file_name().and_then(|n| n.to_str()) == Some("animas") {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    paths::taskboard_db_path_in(root)
}

/// v1 `TaskStore.recent_result_refs` (`core/tasks/board/tasks.py:405`),
/// reading the SQLite taskboard directly in read-only mode.
fn recent_result_refs(
    db_path: &Path,
    anima: &str,
    since: DateTime<FixedOffset>,
) -> Vec<(String, String)> {
    if !db_path.is_file() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    ) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(30_000));
    let Ok(mut stmt) = conn.prepare(
        "SELECT task_id,json_extract(entry_json,'$.meta.last_attempt_token') AS token \
         FROM tasks WHERE anima=? AND json_extract(entry_json,'$.status')='done' \
         AND julianday(json_extract(entry_json,'$.updated_at')) >= julianday(?)",
    ) else {
        return Vec::new();
    };
    let since_iso = format_iso(&since);
    let Ok(rows) = stmt.query_map(rusqlite::params![anima, since_iso], |row| {
        let task_id: String = row.get(0)?;
        let token: Option<String> = row.get(1)?;
        Ok((task_id, token))
    }) else {
        return Vec::new();
    };
    rows.filter_map(|row| row.ok())
        .filter_map(|(task_id, token)| token.map(|token| (task_id, token)))
        .collect()
}

/// Return whether a task_results entry is fresh enough for Channel E injection.
fn should_show_task_result(result_file: &Path, now: DateTime<FixedOffset>) -> bool {
    let Ok(meta) = fs::metadata(result_file) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    let modified_at = DateTime::<chrono::Utc>::from(modified).with_timezone(now.offset());
    now.signed_duration_since(modified_at) <= Duration::hours(24)
}

fn mtime_rank(path: &Path) -> f64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn render_task_notices(items: &[MemoryItem]) -> String {
    let parts: Vec<MemoryItem> = items
        .iter()
        .filter(|item| item.source == "overflow")
        .cloned()
        .collect();
    let results: Vec<MemoryItem> = items
        .iter()
        .filter(|item| item.source != "overflow")
        .cloned()
        .collect();
    let text = render_items(&parts, "");
    let completed = render_items(&results, &t("priming.completed_bg_tasks_header", &[]));
    [text, completed]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Collect overflow and result notice items. Heartbeat owns the queue snapshot.
pub(crate) fn channel_e_pending_task_items(
    anima_dir: &Path,
    now: DateTime<FixedOffset>,
) -> Result<Vec<MemoryItem>> {
    let mut items: Vec<MemoryItem> = Vec::new();
    let denied_roots = load_denied_roots(anima_dir)?;
    let unresolved_queue_path = anima_dir.join("state").join("task_queue.jsonl");
    let mut queue_path = resolved_readable_path(&unresolved_queue_path, &denied_roots);
    if !denied_roots.is_empty()
        && fs::symlink_metadata(&unresolved_queue_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    {
        queue_path = None;
    }
    let task_store_path = resolved_readable_path(&task_database_path(anima_dir), &denied_roots);
    let manager_available = queue_path.is_some() && task_store_path.is_some();

    // ── Overflow inbox summary ──
    let overflow_dir = resolved_readable_path(
        &anima_dir.join("state").join("overflow_inbox"),
        &denied_roots,
    );
    if let Some(overflow_dir) = overflow_dir
        && overflow_dir.is_dir()
    {
        let mut files: Vec<PathBuf> = fs::read_dir(&overflow_dir)
            .map(|rd| {
                rd.filter_map(|entry| entry.ok().map(|e| e.path()))
                    .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("md"))
                    .filter_map(|path| resolved_readable_path(&path, &denied_roots))
                    .collect()
            })
            .unwrap_or_default();
        files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        if !files.is_empty() {
            let count = files.len().to_string();
            items.push(MemoryItem {
                source: "overflow".to_string(),
                key: "overflow".to_string(),
                text: t("dedup.overflow_inbox_summary", &[("count", count.as_str())]),
                ref_: String::new(),
                updated: String::new(),
                rank: 1.0,
            });
        }
    }

    let results_dir =
        resolved_readable_path(&anima_dir.join("state").join("task_results"), &denied_roots);
    if let Some(results_dir) = results_dir
        && results_dir.is_dir()
    {
        let mut readable_result_files: Vec<PathBuf> = fs::read_dir(&results_dir)
            .map(|rd| {
                rd.filter_map(|entry| entry.ok().map(|e| e.path()))
                    .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("md"))
                    .filter_map(|path| resolved_readable_path(&path, &denied_roots))
                    .collect()
            })
            .unwrap_or_default();
        let mut canonical_ids: HashMap<PathBuf, String> = HashMap::new();
        if manager_available && let Some(task_store_path) = task_store_path.as_deref() {
            let anima_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let refs = recent_result_refs(task_store_path, anima_name, now - Duration::hours(24));
            let results_root = resolve_path(&results_dir);
            for (task_id, token) in refs {
                let candidate = results_dir.join(&task_id).join(format!("{token}.md"));
                if let Some(resolved) = resolved_readable_path(&candidate, &denied_roots)
                    && resolved.starts_with(&results_root)
                    && resolved.is_file()
                {
                    readable_result_files.push(resolved.clone());
                    canonical_ids.insert(resolved, task_id);
                }
            }
        }
        readable_result_files.sort_by(|a, b| {
            mtime_rank(b)
                .partial_cmp(&mtime_rank(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut result_files: Vec<PathBuf> = Vec::new();
        for rf in readable_result_files {
            if should_show_task_result(&rf, now) {
                result_files.push(rf);
            }
            if result_files.len() >= 5 {
                break;
            }
        }
        if !result_files.is_empty() {
            for rf in result_files {
                let Ok(content) = fs::read_to_string(&rf) else {
                    continue;
                };
                let content = content.trim();
                let task_id = canonical_ids.get(&rf).cloned().unwrap_or_else(|| {
                    rf.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string()
                });
                let preview = content.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview: String = preview.chars().take(80).collect();
                items.push(MemoryItem {
                    source: "pending_tasks".to_string(),
                    key: task_id.clone(),
                    text: format!("- [{task_id}] {preview}"),
                    ref_: String::new(),
                    updated: String::new(),
                    rank: -(items.len() as f64),
                });
            }
        }
    }

    Ok(items)
}

/// Collect overflow and result notices.
pub fn channel_e_pending_tasks(anima_dir: &Path, now: DateTime<FixedOffset>) -> Result<String> {
    let items = channel_e_pending_task_items(anima_dir, now)?;
    Ok(render_task_notices(&items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn overflow_and_results_are_rendered() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas/alpha");
        fs::create_dir_all(anima.join("state/overflow_inbox")).unwrap();
        fs::write(anima.join("state/overflow_inbox/b.md"), "x").unwrap();
        fs::create_dir_all(anima.join("state/task_results")).unwrap();
        fs::write(anima.join("state/task_results/t1.md"), "done   result").unwrap();
        let now = FixedOffset::east_opt(9 * 3600)
            .unwrap()
            .with_ymd_and_hms(2026, 1, 2, 12, 0, 0)
            .unwrap();
        let out = channel_e_pending_tasks(&anima, now).unwrap();
        assert!(out.contains("⚠️ 未処理メッセージ 1件"));
        assert!(out.contains("- [t1] done result"));
    }
}
