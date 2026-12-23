//! Port of v1 `core/tasks/pending_executor.py` task prompt assembly.

use super::inbox::Env;
use crate::rt::assets::{prompt, t};
use crate::rt::prompt_inputs::config::{Config, resolve_default_workspace};
use crate::rt::prompt_inputs::fsutil::{format_local, py_str, py_truthy};
use crate::rt::prompt_inputs::tasks::TaskStore;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{Value, json};
use std::collections::HashMap;

fn parse_submitted_at(text: &str) -> Option<DateTime<FixedOffset>> {
    if text.is_empty() {
        return None;
    }
    let normalized = text.trim().replace('Z', "+00:00");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt);
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive).fixed_offset());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive).fixed_offset());
    }
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt);
    }
    None
}

/// v1 `_submission_line`: e.g. `提出: 2026-...（経過 1時間2分）`.
pub fn submission_line(submitted_at: &str, now: DateTime<FixedOffset>) -> String {
    let Some(dt) = parse_submitted_at(submitted_at) else {
        return String::new();
    };
    let now_utc = now.with_timezone(&Utc);
    let dt_utc = dt.with_timezone(&Utc);
    let seconds = (now_utc - dt_utc).num_seconds().max(0);
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let time_str = format_local(dt, "%Y-%m-%d %H:%M", *now.offset());
    let elapsed = t(
        "pending_executor.elapsed",
        &[
            ("hours", &hours.to_string()),
            ("minutes", &minutes.to_string()),
        ],
    );
    t(
        "pending_executor.submitted_line",
        &[("time", &time_str), ("elapsed", &elapsed)],
    )
}

fn task_identity(task_desc: &Value) -> (String, String, String) {
    let get = |key: &str| task_desc.get(key);
    let task_id = get("task_id")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "unknown".to_string());
    let description = get("description")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let mut title = get("title")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if title.is_empty() {
        title = description
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.trim().chars().take(100).collect::<String>())
            .unwrap_or_default();
    }
    if title.is_empty() {
        title = task_id.clone();
    }
    (task_id, title, description)
}

fn list_lines(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return t("pending_executor.none_value", &[]);
    };
    let items: Vec<String> = match value {
        Value::Array(arr) => arr.iter().map(py_str).collect(),
        Value::String(s) => vec![s.clone()],
        other => {
            if py_truthy(other) {
                vec![py_str(other)]
            } else {
                Vec::new()
            }
        }
    };
    if items.is_empty() {
        t("pending_executor.none_value", &[])
    } else {
        items
            .iter()
            .map(|item| format!("- {item}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn active_sibling_tasks(anima_dir: &std::path::Path, current_task_id: &str) -> String {
    let store = TaskStore::new(anima_dir);
    let entries = store.list_tasks(anima_dir, Some("in_progress"));
    let mut lines: Vec<String> = Vec::new();
    for entry in entries {
        if entry.task_id == current_task_id {
            continue;
        }
        let trimmed = entry.summary.trim().to_string();
        let mut summary = trimmed
            .lines()
            .next()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "-".to_string());
        if summary.chars().count() > 160 {
            summary = format!("{}...", summary.chars().take(160).collect::<String>());
        }
        let updated: String = entry.updated_at.chars().take(16).collect();
        let short_id: String = entry.task_id.chars().take(8).collect();
        lines.push(format!("- [{short_id}] {summary} ({updated})"));
        if lines.len() >= 8 {
            break;
        }
    }
    lines.join("\n")
}

fn task_desc_from_board_row(row: &crate::rt::prompt_inputs::tasks::Task) -> Value {
    let description = row
        .raw_entry
        .get("original_instruction")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    json!({
        "task_id": row.task_id,
        "title": row.summary,
        "description": description,
    })
}

fn dependency_context(task_desc: &Value, completed: Option<&HashMap<String, String>>) -> String {
    let Some(completed) = completed else {
        return String::new();
    };
    let Some(depends_on) = task_desc.get("depends_on").and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for dep in depends_on {
        let dep_id = py_str(dep);
        let result = completed.get(&dep_id).cloned().unwrap_or_default();
        if !result.is_empty() {
            let header = t("pending_executor.dep_result_header", &[("dep_id", &dep_id)]);
            parts.push(format!("{header}\n{result}"));
        }
    }
    parts.join("\n\n")
}

/// Build the `task_exec` user prompt for a stored task input.
pub fn task_prompt(env: &Env<'_>, task_id: &str) -> anyhow::Result<String> {
    task_prompt_with_completed_results(env, task_id, None)
}

/// Build the `task_exec` prompt, adding completed dependency results when given.
pub fn task_prompt_with_completed_results(
    env: &Env<'_>,
    task_id: &str,
    completed_results: Option<&HashMap<String, String>>,
) -> anyhow::Result<String> {
    let store = TaskStore::new(env.anima_dir);
    if !store.has_database() {
        anyhow::bail!("task database missing for {}", env.anima_dir.display());
    }
    let task_desc = match store.get_input(env.anima_dir, task_id) {
        Some(desc) => desc,
        None => {
            let row = store
                .get_task_by_id(env.anima_dir, task_id)
                .ok_or_else(|| anyhow::anyhow!("task input not found: {task_id}"))?;
            task_desc_from_board_row(&row)
        }
    };
    let (resolved_task_id, title, description) = task_identity(&task_desc);
    let none = t("pending_executor.none_value", &[]);
    let context = task_desc
        .get("context")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| none.clone());
    let dep_context = dependency_context(&task_desc, completed_results);
    let context = if dep_context.is_empty() {
        context
    } else {
        format!("{context}\n\n{dep_context}")
    };
    let criteria = list_lines(task_desc.get("acceptance_criteria"));
    let constraints = list_lines(task_desc.get("constraints"));
    let paths = list_lines(task_desc.get("file_paths"));
    let submitted_by = task_desc
        .get("submitted_by")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "unknown".to_string());
    let submitted_at = task_desc
        .get("submitted_at")
        .filter(|v| !matches!(v, Value::Null))
        .map(py_str)
        .unwrap_or_default();
    let mut working_directory = task_desc
        .get("working_directory")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if working_directory.is_empty() {
        let config = Config::load(env.data_dir);
        let (resolved, _) = resolve_default_workspace(&config, env.anima_dir);
        working_directory = resolved
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
    }
    let workspace = if working_directory.is_empty() {
        t("pending_executor.workspace_not_specified", &[])
    } else {
        working_directory
    };
    let active_workers = active_sibling_tasks(env.anima_dir, &resolved_task_id);
    let active_workers = if active_workers.is_empty() {
        none.clone()
    } else {
        active_workers
    };
    let submission = submission_line(&submitted_at, env.now);
    prompt(
        "task_exec",
        &[
            ("task_id", &resolved_task_id),
            ("title", &title),
            ("submitted_by", &submitted_by),
            ("workspace", &workspace),
            ("description", &description),
            ("context", &context),
            ("acceptance_criteria", &criteria),
            ("constraints", &constraints),
            ("file_paths", &paths),
            ("active_workers", &active_workers),
            ("submission_line", &submission),
        ],
    )
    .ok_or_else(|| anyhow::anyhow!("missing task_exec prompt template"))
}
