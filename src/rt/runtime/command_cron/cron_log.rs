//! Cron audit / command log writer, ported from v1
//! `core/memory/maintenance/cron_logger.py`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde_json::{Map, Value, json};

use crate::rt::activity::Clock;
use crate::rt::locks::{locked_path, sibling_lock_path};
use crate::rt::state::{format_iso, now_local, serialize_json_compact};

pub const LOG_DIR: &str = "state/cron_logs";

pub struct CronLogger {
    anima_dir: PathBuf,
    clock: Clock,
    last_cleanup_date: Mutex<Option<NaiveDate>>,
}

impl CronLogger {
    pub fn new(anima_dir: impl AsRef<Path>) -> Self {
        Self::with_clock_arc(anima_dir, std::sync::Arc::new(now_local))
    }

    pub fn with_clock<F>(anima_dir: impl AsRef<Path>, clock: F) -> Self
    where
        F: Fn() -> chrono::DateTime<chrono::FixedOffset> + Send + Sync + 'static,
    {
        Self::with_clock_arc(anima_dir, std::sync::Arc::new(clock))
    }

    pub fn with_clock_arc(anima_dir: impl AsRef<Path>, clock: Clock) -> Self {
        Self {
            anima_dir: anima_dir.as_ref().to_path_buf(),
            clock,
            last_cleanup_date: Mutex::new(None),
        }
    }

    fn log_dir(&self) -> PathBuf {
        self.anima_dir.join(LOG_DIR)
    }

    fn rotate_if_needed(&self, today: NaiveDate) {
        let mut last = self
            .last_cleanup_date
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *last == Some(today) {
            return;
        }
        let cutoff = (today - chrono::Duration::days(14))
            .format("%Y-%m-%d")
            .to_string();
        if let Ok(entries) = fs::read_dir(self.log_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if stem.as_str() < cutoff.as_str() {
                    let _ = fs::remove_file(&path);
                }
            }
        }
        *last = Some(today);
    }

    fn append_line(&self, today: NaiveDate, line: &str) -> Result<()> {
        let dir = self.log_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("create cron log dir {}", dir.display()))?;
        let path = dir.join(format!("{today}.jsonl"));
        self.rotate_if_needed(today);
        let lock_path = sibling_lock_path(&path);
        let _guard = locked_path(&lock_path, true, true, true, false)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open cron log {}", path.display()))?;
        file.write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("append cron log {}", path.display()))?;
        Ok(())
    }

    /// `append_cron_log` (`cron_logger.py:85-108`): the result of an LLM cron run.
    pub fn append_cron_log(
        &self,
        task_name: &str,
        summary: &str,
        duration_ms: i64,
        skill_rejections: &[Value],
    ) -> Result<()> {
        let now = (self.clock)();
        let today = now.date_naive();
        let mut map = Map::new();
        map.insert("timestamp".into(), json!(format_iso(&now)));
        map.insert("task".into(), json!(task_name));
        map.insert("summary".into(), json!(truncate_chars(summary, 500)));
        map.insert("duration_ms".into(), json!(duration_ms));
        map.insert(
            "skill_rejections".into(),
            Value::Array(skill_rejections.to_vec()),
        );
        self.append_line(today, &serialize_json_compact(&Value::Object(map)))
    }

    /// `append_cron_event` (`cron_logger.py:66-106`).
    pub fn append_cron_event(
        &self,
        task_name: &str,
        event: &str,
        reason: &str,
        schedule: &str,
    ) -> Result<()> {
        let now = (self.clock)();
        let today = now.date_naive();
        let mut map = Map::new();
        map.insert("timestamp".into(), json!(format_iso(&now)));
        map.insert("task".into(), json!(task_name));
        map.insert("event".into(), json!(event));
        if !reason.is_empty() {
            map.insert("reason".into(), json!(reason));
        }
        if !schedule.is_empty() {
            map.insert("schedule".into(), json!(schedule));
        }
        self.append_line(today, &serialize_json_compact(&Value::Object(map)))
    }

    /// `append_cron_command_log` (`cron_logger.py:110-159`).
    pub fn append_cron_command_log(
        &self,
        task_name: &str,
        exit_code: i32,
        stdout: &str,
        stderr: &str,
        duration_ms: i64,
    ) -> Result<()> {
        let now = (self.clock)();
        let today = now.date_naive();
        let stdout_lines: Vec<&str> = stdout.lines().collect();
        let stderr_lines: Vec<&str> = stderr.lines().collect();
        let stdout_preview = make_preview(&stdout_lines);
        let stderr_preview = make_preview(&stderr_lines);
        let mut map = Map::new();
        map.insert("timestamp".into(), json!(format_iso(&now)));
        map.insert("task".into(), json!(task_name));
        map.insert("exit_code".into(), json!(exit_code));
        map.insert("stdout_lines".into(), json!(stdout_lines.len()));
        map.insert("stderr_lines".into(), json!(stderr_lines.len()));
        map.insert("stdout_preview".into(), json!(stdout_preview));
        map.insert("stderr_preview".into(), json!(stderr_preview));
        map.insert("duration_ms".into(), json!(duration_ms));
        self.append_line(today, &serialize_json_compact(&Value::Object(map)))
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn make_preview(lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let joined = if lines.len() <= 10 {
        lines.join("\n")
    } else {
        let mut selected: Vec<&str> = Vec::with_capacity(11);
        selected.extend_from_slice(&lines[..5]);
        selected.push("...");
        selected.extend_from_slice(&lines[lines.len() - 5..]);
        selected.join("\n")
    };
    truncate_chars(&joined, 1000)
}
