//! Port of v1 heartbeat prompt assembly and its pre-run maintenance
//! (`core/anima/heartbeat.py:192-510`, `heartbeat_inputs.py`).

use super::activity::ActivityReader;
use super::heartbeat_digest::{
    build_digest, extract_objectives, human_quota, parse_digest_command, previous_heartbeat_start,
    read_digest_state, render_digest_command, render_initiatives, render_wake_reason,
    save_digest_state, task_snapshot,
};
use super::inbox::Env;
use crate::rt::assets::{prompt, t};
use crate::rt::prompt_inputs::config::Config;
use crate::rt::prompt_inputs::fsutil::{
    FileLockGuard, atomic_write_text, json_quote, py_str, py_truthy, read_text_or_empty,
};
use crate::rt::prompt_inputs::tasks::{Task, TaskStore};
use anyhow::{Result, anyhow};
use chrono::FixedOffset;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Result of building a heartbeat prompt, including files archived/trimmed
/// by the pre-run maintenance.
#[derive(Clone, Debug, Default)]
pub struct HeartbeatPrep {
    pub prompt: String,
    pub archived: Vec<PathBuf>,
}

fn local_date(now: chrono::DateTime<FixedOffset>, fmt: &str) -> String {
    let offset = *now.offset();
    now.with_timezone(&offset).format(fmt).to_string()
}

fn read_hb_config(anima_dir: &Path) -> String {
    fs::read_to_string(anima_dir.join("HEARTBEAT.md")).unwrap_or_default()
}

fn archive_heartbeat_md_snapshot(env: &Env<'_>) -> Option<PathBuf> {
    let source = env.anima_dir.join("HEARTBEAT.md");
    if !source.is_file() {
        return None;
    }
    let archive_dir = env.anima_dir.join("archive").join("heartbeat");
    let date = local_date(env.now, "%Y%m%d");
    let target = archive_dir.join(format!("HEARTBEAT.md.{date}"));
    if fs::create_dir_all(&archive_dir).is_err() {
        return None;
    }
    if !target.exists() {
        if fs::copy(&source, &target).is_err() {
            return None;
        }
        if let Ok(meta) = fs::metadata(&source) {
            let _ = fs::set_permissions(&target, meta.permissions());
        }
    }
    if !target.is_file() {
        return None;
    }
    Some(target)
}

fn canonical_compact(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&json_quote(s)),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_compact(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&json_quote(key));
                out.push(':');
                if let Some(v) = map.get(*key) {
                    canonical_compact(v, out);
                }
            }
            out.push('}');
        }
    }
}

fn reject_notice(env: &Env<'_>) -> Option<String> {
    let registration_path = env.anima_dir.join("state").join("cron_registration.json");
    let marker_path = env
        .anima_dir
        .join("state")
        .join("cron_rejected_notice.sha256");
    let raw = fs::read_to_string(&registration_path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let rejected = value.as_object()?.get("rejected")?.as_array()?;
    let mut canonical = String::new();
    canonical_compact(&Value::Array(rejected.clone()), &mut canonical);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    if marker_path.is_file() {
        let marker = fs::read_to_string(&marker_path).ok()?;
        if marker.trim() == digest {
            return None;
        }
    }
    let notice = if !rejected.is_empty() {
        let jobs: Vec<String> = rejected
            .iter()
            .filter_map(|item| item.as_object())
            .map(|item| {
                let name = match item.get("name") {
                    Some(v) => py_str(v),
                    None => "(unnamed)".to_string(),
                };
                let reason = match item.get("reason") {
                    Some(v) => py_str(v),
                    None => "unknown reason".to_string(),
                };
                format!("- {name}: {reason}")
            })
            .collect();
        Some(
            prompt(
                "fragments/cron_rejected_notice",
                &[("rejected_jobs", &jobs.join("\n"))],
            )
            .unwrap_or_default(),
        )
    } else {
        None
    };
    let marker_text = format!("{digest}\n");
    if atomic_write_text(&marker_path, &marker_text).is_err() {
        return None;
    }
    notice
}

fn consume_recovery_note(env: &Env<'_>) -> String {
    let path = env.anima_dir.join("state").join("recovery_note.md");
    if !path.exists() {
        return String::new();
    }
    let content = match fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return String::new(),
    };
    let _ = fs::remove_file(&path);
    content
}

fn consume_background_notifications(env: &Env<'_>) -> Vec<String> {
    let dir = env.anima_dir.join("state").join("background_notifications");
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut names: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(iter) => iter
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| n.ends_with(".md"))
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return Vec::new(),
    };
    names.sort();
    let mut notifications = Vec::new();
    for path in names {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if fs::remove_file(&path).is_err() {
            continue;
        }
        notifications.push(content);
    }
    notifications
}

#[derive(Clone, Debug)]
struct DialogueTurn {
    role: String,
    content: String,
    timestamp: String,
}

fn load_dialogue_turns(anima_dir: &Path) -> Vec<DialogueTurn> {
    let path = anima_dir.join("state").join("conversation.json");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let value: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    let Some(turns) = obj.get("turns").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for turn in turns {
        let Some(turn_obj) = turn.as_object() else {
            return Vec::new();
        };
        let Some(role) = turn_obj.get("role").and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        let Some(content) = turn_obj.get("content").and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        let timestamp = turn_obj
            .get("timestamp")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(DialogueTurn {
            role: role.to_string(),
            content: content.to_string(),
            timestamp,
        });
    }
    out
}

fn dialogue_is_recent(
    turns: &[DialogueTurn],
    max_age_hours: i64,
    offset: FixedOffset,
    now: chrono::DateTime<FixedOffset>,
) -> bool {
    if max_age_hours <= 0 {
        return true;
    }
    let Some(last) = turns.last() else {
        return true;
    };
    if last.timestamp.is_empty() {
        return true;
    }
    let Some(last_at) = crate::rt::prompt_inputs::fsutil::parse_timestamp(&last.timestamp, offset)
    else {
        return true;
    };
    (now - last_at).num_milliseconds() as f64 / 1000.0 <= max_age_hours as f64 * 3600.0
}

fn recent_dialogue_part(env: &Env<'_>, config: &Config) -> Option<String> {
    let turns = load_dialogue_turns(env.anima_dir);
    if turns.is_empty() {
        return None;
    }
    let start = turns.len().saturating_sub(5);
    let recent = &turns[start..];
    if !dialogue_is_recent(
        recent,
        config.recent_dialogue_max_age_hours(),
        *env.now.offset(),
        env.now,
    ) {
        return None;
    }
    let lines: Vec<String> = recent
        .iter()
        .map(|turn| {
            let snippet: String = turn.content.chars().take(200).collect();
            format!("- [{}] {snippet}", turn.role)
        })
        .collect();
    Some(format!(
        "{}\n\n{}\n{}\n\n{}",
        t("agent.recent_dialogue_header", &[]),
        t("agent.recent_dialogue_intro", &[]),
        t("agent.recent_dialogue_consider", &[]),
        lines.join("\n")
    ))
}

pub(crate) fn background_parts(
    env: &Env<'_>,
    config: &Config,
    include_dialogue: bool,
) -> Vec<String> {
    let mut parts = Vec::new();
    let recovery = consume_recovery_note(env);
    if !recovery.is_empty() {
        let header = prompt("fragments/recovery_note_header", &[]).unwrap_or_default();
        parts.push(format!("{header}\n\n{recovery}"));
    }
    let notifications = consume_background_notifications(env);
    if !notifications.is_empty() {
        let header = prompt("fragments/bg_task_notification", &[]).unwrap_or_default();
        parts.push(format!("{header}\n\n{}", notifications.join("\n\n")));
    }
    if include_dialogue && let Some(dialogue) = recent_dialogue_part(env, config) {
        parts.push(dialogue);
    }
    parts
}

fn stale_task_scoreboard(env: &Env<'_>, tasks: &[Task]) -> Option<String> {
    let mut rows: Vec<(bool, f64, String)> = Vec::new();
    for task in tasks {
        if task.status == "delegated"
            || task.meta_get("waiting_for").map(py_truthy).unwrap_or(false)
        {
            continue;
        }
        let timestamp = if !task.updated_at.is_empty() {
            task.updated_at.as_str()
        } else {
            task.ts.as_str()
        };
        let elapsed =
            match crate::rt::prompt_inputs::fsutil::parse_timestamp(timestamp, *env.now.offset()) {
                Some(dt) => {
                    let secs = (env.now - dt).num_milliseconds() as f64 / 1000.0;
                    if secs > 0.0 { secs } else { 0.0 }
                }
                None => -1.0,
            };
        let marker = if elapsed > 24.0 * 60.0 * 60.0 {
            "⚠️ "
        } else {
            ""
        };
        let hours = std::cmp::max(0, (elapsed / 3600.0).floor() as i64);
        let summary_replaced = task.summary.replace('\n', " ");
        let summary: String = summary_replaced.chars().take(80).collect();
        let human = task.source == "human";
        let short_id: String = task.task_id.chars().take(12).collect();
        let row = format!(
            "- {marker}{short_id} | {} | {hours}h | {summary}",
            task.status
        );
        let row = if human { format!("{row} 🔴") } else { row };
        rows.push((human, elapsed, row));
    }
    if rows.is_empty() {
        return None;
    }
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    let overflow = rows.len() as i64 - 20;
    let tasks_text = rows
        .iter()
        .take(20)
        .map(|(_, _, row)| row.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let overflow_text = if overflow > 0 {
        let text = t(
            "heartbeat.stale_task_overflow",
            &[("count", &overflow.to_string())],
        );
        format!("\n- {text}")
    } else {
        String::new()
    };
    prompt(
        "fragments/stale_task_scoreboard",
        &[("tasks", &tasks_text), ("overflow", &overflow_text)],
    )
}

pub(crate) fn append_episode(env: &Env<'_>, entry: &str) -> Option<PathBuf> {
    let date = local_date(env.now, "%Y-%m-%d");
    crate::rt::state::append_episode(env.anima_dir, &date, entry).ok()
}

pub(crate) fn enforce_state_size_limit(env: &Env<'_>, max_chars: i64) -> Result<Option<PathBuf>> {
    if max_chars <= 0 {
        return Ok(None);
    }
    let max = max_chars as usize;
    let lock_path = env.anima_dir.join("state").join(".current_state.lock");
    let _guard = FileLockGuard::lock_exclusive(&lock_path)?;
    let raw = read_text_or_empty(&env.anima_dir.join("state").join("current_state.md"));
    let state = if raw.is_empty() {
        "status: idle".to_string()
    } else {
        raw
    };
    let state_len = state.chars().count();
    if state_len <= max {
        return Ok(None);
    }
    let mut trimmed: String = state.chars().skip(state_len - max).collect();
    if let Some(first_nl) = trimmed.chars().position(|c| c == '\n')
        && (first_nl as f64) < (max as f64) * 0.2
    {
        trimmed = trimmed.chars().skip(first_nl + 1).collect();
    }
    let trimmed_len = trimmed.chars().count();
    let overflow: String = state.chars().take(state_len - trimmed_len).collect();
    let entry = format!("## current_state.md overflow archived\n\n{overflow}");
    let episode = match append_episode(env, &entry) {
        Some(p) => p,
        None => return Ok(None),
    };
    atomic_write_text(
        &env.anima_dir.join("state").join("current_state.md"),
        &trimmed,
    )?;
    Ok(Some(episode))
}

fn cleanup_instruction(
    env: &Env<'_>,
    config: &Config,
    hb_config: &str,
    archived: &mut Vec<PathBuf>,
) -> Option<String> {
    let max_bytes = config.heartbeat_md_max_bytes();
    if max_bytes <= 0 || hb_config.is_empty() {
        return None;
    }
    let current_bytes = hb_config.len() as i64;
    if current_bytes <= max_bytes {
        return None;
    }
    let archived_path = archive_heartbeat_md_snapshot(env);
    if let Some(path) = archived_path.as_ref() {
        archived.push(path.clone());
    }
    let archive_notice = archived_path
        .as_ref()
        .and_then(|p| p.strip_prefix(env.anima_dir).ok())
        .map(|rel| {
            t(
                "heartbeat.heartbeat_md_archive_notice",
                &[("path", &rel.to_string_lossy())],
            )
        })
        .unwrap_or_default();
    let current_kb = format!("{:.1}", current_bytes as f64 / 1024.0);
    let max_kb = format!("{:.0}", max_bytes as f64 / 1024.0);
    let target_kb = format!("{:.0}", max_bytes as f64 / 2048.0);
    Some(t(
        "heartbeat.heartbeat_md_cleanup_required",
        &[
            ("current_kb", current_kb.as_str()),
            ("max_kb", max_kb.as_str()),
            ("target_kb", target_kb.as_str()),
            ("archive_notice", archive_notice.as_str()),
        ],
    ))
}

fn build_heartbeat_main(
    env: &Env<'_>,
    config: &Config,
    hb_config: &str,
    wake: Option<&Value>,
    digest_command: Option<&Value>,
) -> Result<String> {
    let activity = ActivityReader::new(env.anima_dir, env.now);
    let since = previous_heartbeat_start(&activity);
    let digest_state = read_digest_state(env.anima_dir);
    let previous_tasks = digest_state.get("tasks").filter(|&v| v.is_object());
    let store = TaskStore::new(env.anima_dir);
    let tasks: Option<Vec<Task>> = if store.has_database() {
        Some(store.list_tasks(env.anima_dir, None))
    } else {
        None
    };
    let current_snapshot = tasks
        .as_ref()
        .map(|list| task_snapshot(list, previous_tasks.and_then(|v| v.as_object()), env.now));
    let digest = build_digest(
        env.anima_dir,
        &activity,
        since,
        previous_tasks.and_then(|v| v.as_object()),
        current_snapshot.as_ref(),
        config.digest_max_chars(),
    );
    if let Some(snapshot) = current_snapshot.as_ref() {
        let _ = save_digest_state(env.anima_dir, env.now, snapshot);
    }
    let command_part = render_digest_command(digest_command, *env.now.offset());
    let digest = if command_part.is_empty() {
        digest
    } else {
        format!("{digest}\n{command_part}")
    };
    let objectives = if !hb_config.is_empty() {
        extract_objectives(hb_config)
    } else {
        prompt("heartbeat_default_checklist", &[]).unwrap_or_default()
    };
    let objectives = if objectives.is_empty() {
        t("heartbeat.objectives_missing", &[])
    } else {
        objectives
    };
    let (initiatives, top_initiative) = render_initiatives(env.anima_dir, 5);
    let per_day = config.human_messages_per_day();
    let (used, remaining) = human_quota(&activity, per_day);
    let profile = config.heartbeat_harness_profile(env.data_dir, env.anima_dir);
    let steps_template = if profile == "lean" {
        "fragments/heartbeat_steps_lean"
    } else {
        "fragments/heartbeat_steps_full"
    };
    let steps = prompt(
        steps_template,
        &[("top_initiative", top_initiative.as_deref().unwrap_or("-"))],
    )
    .unwrap_or_default()
    .trim()
    .to_string();
    let since_label = match since {
        Some(dt) => {
            let ts = dt
                .with_timezone(env.now.offset())
                .format("%m/%d %H:%M")
                .to_string();
            t("heartbeat.since_label", &[("ts", &ts)])
        }
        None => t("heartbeat.no_previous", &[]),
    };
    prompt(
        "heartbeat",
        &[
            ("wake_reason", &render_wake_reason(wake)),
            ("since", &since_label),
            ("digest", &digest),
            ("objectives", &objectives),
            ("initiatives", &initiatives),
            (
                "human_quota",
                &t(
                    "heartbeat.human_quota",
                    &[
                        ("remaining", &remaining.to_string()),
                        ("limit", &per_day.to_string()),
                        ("used", &used.to_string()),
                    ],
                ),
            ),
            ("steps", &steps),
        ],
    )
    .ok_or_else(|| anyhow!("missing heartbeat prompt template"))
}

/// Build the heartbeat user prompt and perform v1's pre-run maintenance.
pub fn heartbeat_prompt(
    env: &Env<'_>,
    wake: Option<&Value>,
    digest_command: Option<&Value>,
) -> Result<HeartbeatPrep> {
    let config = Config::load(env.data_dir);
    let hb_config = read_hb_config(env.anima_dir);
    let main = build_heartbeat_main(env, &config, &hb_config, wake, digest_command)?;
    let mut archived: Vec<PathBuf> = Vec::new();
    let mut parts: Vec<String> = vec![main];
    if let Some(cleanup) = cleanup_instruction(env, &config, &hb_config, &mut archived) {
        parts.push(cleanup);
    }
    if let Some(notice) = reject_notice(env) {
        parts.push(notice);
    }
    parts.extend(background_parts(env, &config, true));
    let store = TaskStore::new(env.anima_dir);
    let tasks: Vec<Task> = if store.has_database() {
        store.list_tasks(env.anima_dir, None)
    } else {
        Vec::new()
    };
    if let Some(scoreboard) = stale_task_scoreboard(env, &tasks) {
        parts.push(scoreboard);
    }
    let anima_name = env
        .anima_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let goal_lines = crate::rt::goals::goal_reminder_lines(env.data_dir, anima_name, env.now);
    if !goal_lines.is_empty() {
        parts.push(goal_lines.join("\n"));
    }
    let prompt_text = parts.join("\n\n");
    if let Some(episode) = enforce_state_size_limit(env, config.current_state_max_chars())? {
        archived.push(episode);
    }
    Ok(HeartbeatPrep {
        prompt: prompt_text,
        archived,
    })
}

/// Parse the `digest_command:` line from HEARTBEAT.md, if present.
pub fn heartbeat_digest_command(env: &Env<'_>) -> Result<Option<String>> {
    let hb_config = read_hb_config(env.anima_dir);
    Ok(parse_digest_command(&hb_config))
}
