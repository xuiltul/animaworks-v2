//! GoalStore: atomic on-disk storage with one process-wide lock per anima.
use crate::rt::activity::Clock;
use crate::rt::board::util::py_truthy;
use crate::rt::config::{ContinuousModeConfig, config_path, load_config};
use crate::rt::internal_auth::valid_anima_name;
use crate::rt::locks::{PathLockGuard, locked_path};
use crate::rt::state::{append_jsonl_locked, atomic_write_json, atomic_write_text, format_iso, now_local};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::model::{
    Goal, GoalEdit, GoalError, GoalMessage, GoalReport, GoalStatus, TurnUsage, Wait, Wake,
    action_goal, apply_report_goal, begin_turn_goal, edit_goal, event_value, fail_turn_goal,
    finish_turn_goal, mark_human_input_goal, new_goal, new_turn_id, normalize_iso,
    normalize_wait_fields, recover_cut_off_turn_goal, set_waiting_goal,
};

const KEEP_DELIVERED_MESSAGES: usize = 200;

#[derive(Clone)]
pub struct GoalStore {
    data_dir: PathBuf,
    clock: Clock,
}

impl GoalStore {
    pub fn new(data_dir: impl Into<PathBuf>, clock: Clock) -> Self {
        Self {
            data_dir: data_dir.into(),
            clock,
        }
    }

    pub fn with_local_clock(data_dir: impl Into<PathBuf>) -> Self {
        Self::new(data_dir, Arc::new(now_local))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn now_dt(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    pub fn now_iso(&self) -> String {
        format_iso(&self.now_dt())
    }

    pub fn today_key(&self) -> String {
        self.now_dt().date_naive().format("%Y-%m-%d").to_string()
    }

    fn goals_root(&self) -> PathBuf {
        self.data_dir.join("goals")
    }

    fn goal_dir(&self, anima: &str, id: &str) -> PathBuf {
        self.goals_root().join(anima).join(id)
    }

    fn goal_path(&self, anima: &str, id: &str) -> PathBuf {
        self.goal_dir(anima, id).join("goal.json")
    }

    fn events_path(&self, anima: &str, id: &str) -> PathBuf {
        self.goal_dir(anima, id).join("events.jsonl")
    }

    fn messages_dir(&self, anima: &str, id: &str) -> PathBuf {
        self.goal_dir(anima, id).join("messages")
    }

    fn lock_anima(&self, anima: &str) -> Result<PathLockGuard, GoalError> {
        let path = self.goals_root().join(anima).join(".lock");
        locked_path(&path, true, true, true, false).map_err(GoalError::from)
    }

    fn validate_anima(&self, anima: &str) -> Result<(), GoalError> {
        if valid_anima_name(anima) {
            Ok(())
        } else {
            Err(GoalError::InvalidAnima(anima.to_string()))
        }
    }

    fn validate_goal_id(&self, id: &str) -> Result<(), GoalError> {
        if is_valid_goal_id(id) {
            Ok(())
        } else {
            Err(GoalError::InvalidGoalId(id.to_string()))
        }
    }

    fn validate_message_id(&self, id: &str) -> Result<(), GoalError> {
        if is_valid_message_id(id) {
            Ok(())
        } else {
            Err(GoalError::InvalidMessageId(id.to_string()))
        }
    }

    fn read_goal_path(
        &self,
        path: &Path,
        expected_anima: Option<&str>,
        expected_id: Option<&str>,
    ) -> Result<Goal, GoalError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(GoalError::NotFound(path.display().to_string()));
            }
            Err(err) => return Err(GoalError::Io(err.to_string())),
        };
        let goal: Goal = serde_json::from_str(&text)
            .map_err(|err| GoalError::Io(format!("corrupt goal.json {}: {err}", path.display())))?;
        if let Some(anima) = expected_anima
            && goal.anima != anima
        {
            return Err(GoalError::Io(format!(
                "goal.json anima mismatch in {}",
                path.display()
            )));
        }
        if let Some(id) = expected_id
            && goal.id != id
        {
            return Err(GoalError::Io(format!(
                "goal.json id mismatch in {}",
                path.display()
            )));
        }
        Ok(goal)
    }

    fn read_goal_locked(&self, anima: &str, id: &str) -> Result<Goal, GoalError> {
        self.read_goal_path(&self.goal_path(anima, id), Some(anima), Some(id))
    }

    fn persist_locked(&self, anima: &str, goal: &Goal, events: &[Value]) -> Result<(), GoalError> {
        let value = serde_json::to_value(goal).map_err(|e| GoalError::Io(e.to_string()))?;
        atomic_write_json(&self.goal_path(anima, &goal.id), &value)?;
        let events_path = self.events_path(anima, &goal.id);
        for event in events {
            append_jsonl_locked(&events_path, Some(event), None, false, true)?;
        }
        Ok(())
    }

    fn read_events_unlocked(&self, anima: &str, id: &str) -> Vec<Value> {
        let path = self.events_path(anima, id);
        let Ok(text) = fs::read_to_string(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) if value.is_object() => out.push(value),
                _ => {}
            }
        }
        out.reverse();
        out
    }

    fn read_messages_unlocked(
        &self,
        anima: &str,
        id: &str,
        offset: FixedOffset,
    ) -> Vec<GoalMessage> {
        let dir = self.messages_dir(anima, id);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) => {
                    eprintln!(
                        "goals: skipping unreadable message {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            match serde_json::from_str::<GoalMessage>(&text) {
                Ok(message) => out.push(message),
                Err(err) => eprintln!("goals: skipping corrupt message {}: {err}", path.display()),
            }
        }
        let parsed_time = |message: &GoalMessage| {
            super::model::parse_iso_with_offset(&message.received_at, offset)
                .map(|dt| dt.timestamp_micros())
                .unwrap_or(0)
        };
        out.sort_by(|a, b| {
            parsed_time(a)
                .cmp(&parsed_time(b))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn list(&self, anima: &str) -> Result<Vec<Goal>, GoalError> {
        self.validate_anima(anima)?;
        let _lock = self.lock_anima(anima)?;
        let dir = self.goals_root().join(anima);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(GoalError::Io(err.to_string())),
        };
        let mut goals = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_valid_goal_id(name) {
                continue;
            }
            let goal_path = path.join("goal.json");
            match self.read_goal_path(&goal_path, Some(anima), Some(name)) {
                Ok(goal) => goals.push(goal),
                Err(err) => {
                    if !matches!(&err, GoalError::NotFound(_) if !goal_path.exists()) {
                        eprintln!(
                            "goals: skipping corrupt goal.json {}: {}",
                            goal_path.display(),
                            err
                        );
                    }
                }
            }
        }
        goals.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(goals)
    }

    pub fn get(&self, anima: &str, id: &str) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        self.read_goal_locked(anima, id)
    }

    pub fn create(
        &self,
        anima: &str,
        title: &str,
        objective: &str,
        done_when: &str,
        created_by: &str,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        if !is_top_level(&self.data_dir, anima) {
            return Err(GoalError::NotTopLevel(anima.to_string()));
        }
        let title = title.trim();
        let objective = objective.trim();
        if title.is_empty() {
            return Err(GoalError::Validation("title must not be empty".into()));
        }
        if objective.is_empty() {
            return Err(GoalError::Validation("objective must not be empty".into()));
        }
        let _lock = self.lock_anima(anima)?;
        let id = loop {
            let id = format!("g{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            if !self.goal_dir(anima, &id).exists() {
                break id;
            }
        };
        let now_iso = self.now_iso();
        let goal = new_goal(
            anima,
            &id,
            title,
            objective,
            done_when.trim(),
            created_by,
            &now_iso,
        );
        let events = vec![event_value(
            &now_iso,
            "created",
            created_by,
            json!({"title": goal.title, "objective": goal.objective}),
        )];
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn edit(
        &self,
        anima: &str,
        id: &str,
        revision: i64,
        patch: GoalEdit,
        actor: &str,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        if goal.revision != revision {
            return Err(GoalError::StaleRevision {
                expected: revision,
                actual: goal.revision,
            });
        }
        let now_iso = self.now_iso();
        let events = edit_goal(&mut goal, &patch, actor, &now_iso)?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn action(
        &self,
        anima: &str,
        id: &str,
        action: &str,
        note: Option<&str>,
        actor: &str,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let events = action_goal(&mut goal, action, note, actor, &now_iso)?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn begin_turn(
        &self,
        anima: &str,
        id: &str,
        reason: &str,
        human_input: bool,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let events = begin_turn_goal(&mut goal, &new_turn_id(), reason, human_input, &now_iso)?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn mark_human_input(&self, anima: &str, id: &str) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let events = mark_human_input_goal(&mut goal, "server", &now_iso)?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn finish_turn(
        &self,
        anima: &str,
        id: &str,
        outcome: Option<&str>,
        usage: TurnUsage,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now = self.now_dt();
        let now_iso = format_iso(&now);
        let events = finish_turn_goal(&mut goal, outcome, &usage, now, &now_iso, "server")?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn fail_turn(
        &self,
        anima: &str,
        id: &str,
        reason: &str,
        retry_at: Option<&str>,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let offset = self.now_dt().offset().clone();
        let retry = match retry_at.map(str::trim) {
            None | Some("") => None,
            Some(raw) => Some(normalize_iso(raw, offset)?),
        };
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let events = fail_turn_goal(&mut goal, reason, retry.as_deref(), "server", &now_iso)?;
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }


    /// Persist silent runner metadata changes without appending an event.
    pub fn update_silent(
        &self,
        anima: &str,
        id: &str,
        f: impl FnOnce(&mut Goal),
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        f(&mut goal);
        let value = serde_json::to_value(&goal).map_err(|e| GoalError::Io(e.to_string()))?;
        atomic_write_json(&self.goal_path(anima, &goal.id), &value)?;
        Ok(goal)
    }

    /// Record that a waiting goal's wake condition fired.
    pub fn record_wake(&self, anima: &str, id: &str, data: Value) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let event = event_value(&now_iso, "wake", "server", data);
        append_jsonl_locked(
            &self.events_path(anima, id),
            Some(&event),
            None,
            false,
            true,
        )?;
        Ok(goal)
    }

    /// Set `status=waiting` with a runner reason, emitting a status event only on change.
    pub fn set_waiting(
        &self,
        anima: &str,
        id: &str,
        reason: &str,
        actor: &str,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        let events = set_waiting_goal(&mut goal, reason, actor, &now_iso);
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    /// Recover a turn left set by a stopped server so the next prompt knows it was cut off.
    pub fn recover_cut_off_turn(&self, anima: &str, id: &str) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        if goal.turn.is_none() {
            return Ok(goal);
        }
        let now_iso = self.now_iso();
        let events = recover_cut_off_turn_goal(&mut goal, &now_iso);
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    /// Record a quiet interval: update the latest `check_quiet` event in place (or append the
    /// first one) and advance `last_check_at`, with no unbounded events growth.
    pub fn record_check_quiet(&self, anima: &str, id: &str) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now_iso = self.now_iso();
        goal.last_check_at = Some(now_iso.clone());
        let value = serde_json::to_value(&goal).map_err(|e| GoalError::Io(e.to_string()))?;
        atomic_write_json(&self.goal_path(anima, &goal.id), &value)?;
        let events_path = self.events_path(anima, id);
        let text = fs::read_to_string(&events_path).unwrap_or_default();
        let mut lines: Vec<String> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect();
        let mut count = 1i64;
        let mut replaced = false;
        if let Some(last) = lines.last() {
            if let Ok(prev) = serde_json::from_str::<Value>(last)
                && prev.get("type").and_then(Value::as_str) == Some("check_quiet")
            {
                count = prev
                    .get("data")
                    .and_then(|d| d.get("count"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    + 1;
                lines.pop();
                replaced = true;
            }
        }
        let _ = replaced;
        let event = event_value(
            &now_iso,
            "check_quiet",
            "server",
            json!({"count": count, "status": goal.status, "reason": goal.status_reason}),
        );
        lines.push(serde_json::to_string(&event).map_err(|e| GoalError::Io(e.to_string()))?);
        let mut out = lines.join("\n");
        out.push('\n');
        atomic_write_text(&events_path, &out, None, false)?;
        Ok(goal)
    }

    fn prepare_waits(&self, anima: &str, waits: Vec<Wait>) -> Result<Vec<Wait>, GoalError> {
        let offset = self.now_dt().offset().clone();
        let mut used = HashSet::new();
        let mut out = Vec::with_capacity(waits.len());
        for mut wait in waits {
            normalize_wait_fields(&mut wait, offset, &mut used)?;
            if wait.wake.kind == "file" {
                let raw = wait.wake.path.as_deref().unwrap_or("");
                let resolved = resolve_wake_path(&self.data_dir, anima, raw)?;
                wait.wake.fingerprint = Some(file_fingerprint(&resolved));
            }
            out.push(wait);
        }
        Ok(out)
    }

    fn prepare_report(&self, anima: &str, mut report: GoalReport) -> Result<GoalReport, GoalError> {
        let offset = self.now_dt().offset().clone();
        if let Some(waits) = report.waits.take() {
            report.waits = Some(self.prepare_waits(anima, waits)?);
        }
        if let Some(next) = report.next_wake_at.take() {
            report.next_wake_at = Some(match next {
                None => None,
                Some(raw) if raw.trim().is_empty() => None,
                Some(raw) => Some(normalize_iso(&raw, offset)?),
            });
        }
        Ok(report)
    }

    pub fn apply_report(
        &self,
        anima: &str,
        id: &str,
        actor: &str,
        report: GoalReport,
    ) -> Result<Goal, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let report = self.prepare_report(anima, report)?;
        let _lock = self.lock_anima(anima)?;
        let mut goal = self.read_goal_locked(anima, id)?;
        let now = self.now_dt();
        let now_iso = format_iso(&now);
        let outcome = report.outcome.as_deref().map(str::trim);
        let mut events = apply_report_goal(&mut goal, &report, actor, now, &now_iso)?;
        if outcome == Some("continue")
            && goal.status == GoalStatus::Active
            && goal.stalled_turns >= continuous_mode_config(&self.data_dir)
                .max_turns_without_progress
                .max(1)
        {
            let old_status = goal.status;
            goal.status = GoalStatus::Waiting;
            goal.status_reason = "stalled".to_string();
            goal.retry_at = None;
            goal.updated_at = now_iso.clone();
            events.push(event_value(
                &now_iso,
                "status",
                actor,
                json!({
                    "from": old_status,
                    "to": goal.status,
                    "status": goal.status,
                    "reason": "stalled",
                }),
            ));
        }
        self.persist_locked(anima, &goal, &events)?;
        Ok(goal)
    }

    pub fn enqueue_message_status(
        &self,
        anima: &str,
        id: &str,
        message_id: &str,
        content: &str,
        sender: &str,
    ) -> Result<(GoalMessage, bool), GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        self.validate_message_id(message_id)?;
        let _lock = self.lock_anima(anima)?;
        if !self.goal_path(anima, id).is_file() {
            return Err(GoalError::NotFound(format!("{anima}/{id}")));
        }
        let path = self
            .messages_dir(anima, id)
            .join(format!("{message_id}.json"));
        if path.is_file() {
            let text = fs::read_to_string(&path).map_err(|e| GoalError::Io(e.to_string()))?;
            let message = serde_json::from_str::<GoalMessage>(&text)
                .map_err(|e| GoalError::Io(format!("corrupt message {}: {e}", path.display())))?;
            return Ok((message, false));
        }
        // Checked under the lock: a message must not vanish into a goal closed a moment ago.
        if self.read_goal_locked(anima, id)?.status == GoalStatus::Closed {
            return Err(GoalError::InvalidStatus {
                action: "message".to_string(),
                status: GoalStatus::Closed,
            });
        }
        let now_iso = self.now_iso();
        let message = GoalMessage {
            id: message_id.to_string(),
            sender: sender.to_string(),
            content: content.to_string(),
            received_at: now_iso.clone(),
            delivered: false,
            delivered_at: None,
            extra: Map::new(),
        };
        let value = serde_json::to_value(&message).map_err(|e| GoalError::Io(e.to_string()))?;
        atomic_write_json(&path, &value)?;
        append_jsonl_locked(
            &self.events_path(anima, id),
            Some(&event_value(
                &now_iso,
                "message_received",
                sender,
                json!({
                    "message_id": message_id,
                    "sender": sender,
                    "content": content,
                }),
            )),
            None,
            false,
            true,
        )?;
        Ok((message, true))
    }

    pub fn enqueue_message(
        &self,
        anima: &str,
        id: &str,
        message_id: &str,
        content: &str,
        sender: &str,
    ) -> Result<GoalMessage, GoalError> {
        Ok(self
            .enqueue_message_status(anima, id, message_id, content, sender)?
            .0)
    }

    pub fn unread_messages(&self, anima: &str, id: &str) -> Result<Vec<GoalMessage>, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let offset = self.now_dt().offset().clone();
        Ok(self
            .read_messages_unlocked(anima, id, offset)
            .into_iter()
            .filter(|message| !message.delivered)
            .collect())
    }

    /// Every scan reads all message files, so only the newest delivered ones are kept. Their
    /// text also stands in `events.jsonl`.
    fn drop_old_delivered_locked(&self, anima: &str, id: &str) {
        let offset = *self.now_dt().offset();
        let delivered: Vec<_> = self
            .read_messages_unlocked(anima, id, offset)
            .into_iter()
            .filter(|message| message.delivered)
            .collect();
        let excess = delivered.len().saturating_sub(KEEP_DELIVERED_MESSAGES);
        for message in &delivered[..excess] {
            let _ = fs::remove_file(
                self.messages_dir(anima, id).join(format!("{}.json", message.id)),
            );
        }
    }

    pub fn mark_delivered(
        &self,
        anima: &str,
        id: &str,
        message_ids: &[String],
    ) -> Result<usize, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        for message_id in message_ids {
            self.validate_message_id(message_id)?;
        }
        let _lock = self.lock_anima(anima)?;
        let now_iso = self.now_iso();
        let mut count = 0usize;
        for message_id in message_ids {
            let path = self
                .messages_dir(anima, id)
                .join(format!("{message_id}.json"));
            let text = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(GoalError::NotFound(format!(
                        "{anima}/{id}/messages/{message_id}"
                    )));
                }
                Err(err) => return Err(GoalError::Io(err.to_string())),
            };
            let mut message: GoalMessage = serde_json::from_str(&text)
                .map_err(|e| GoalError::Io(format!("corrupt message {}: {e}", path.display())))?;
            if message.delivered {
                continue;
            }
            message.delivered = true;
            message.delivered_at = Some(now_iso.clone());
            let value = serde_json::to_value(&message).map_err(|e| GoalError::Io(e.to_string()))?;
            atomic_write_json(&path, &value)?;
            append_jsonl_locked(
                &self.events_path(anima, id),
                Some(&event_value(
                    &now_iso,
                    "message_delivered",
                    "server",
                    json!({"message_id": message_id}),
                )),
                None,
                false,
                true,
            )?;
            count += 1;
        }
        if count > 0 {
            self.drop_old_delivered_locked(anima, id);
        }
        Ok(count)
    }

    pub fn messages(&self, anima: &str, id: &str) -> Result<Vec<GoalMessage>, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let offset = self.now_dt().offset().clone();
        let mut messages = self.read_messages_unlocked(anima, id, offset);
        messages.reverse();
        Ok(messages)
    }

    pub fn recent_messages(
        &self,
        anima: &str,
        id: &str,
        limit: usize,
    ) -> Result<Vec<GoalMessage>, GoalError> {
        let mut messages = self.messages(anima, id)?;
        messages.truncate(limit);
        Ok(messages)
    }

    pub fn unread_count(&self, anima: &str, id: &str) -> Result<usize, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        let offset = self.now_dt().offset().clone();
        Ok(self
            .read_messages_unlocked(anima, id, offset)
            .iter()
            .filter(|m| !m.delivered)
            .count())
    }

    pub fn events(&self, anima: &str, id: &str) -> Result<Vec<Value>, GoalError> {
        self.validate_anima(anima)?;
        self.validate_goal_id(id)?;
        let _lock = self.lock_anima(anima)?;
        Ok(self.read_events_unlocked(anima, id))
    }

    pub fn recent_events(
        &self,
        anima: &str,
        id: &str,
        limit: usize,
    ) -> Result<Vec<Value>, GoalError> {
        let mut events = self.events(anima, id)?;
        events.truncate(limit);
        Ok(events)
    }

    pub fn runnable(&self, anima: &str) -> Result<Vec<Goal>, GoalError> {
        self.validate_anima(anima)?;
        let config = continuous_mode_config(&self.data_dir);
        if !config.enabled {
            return Ok(Vec::new());
        }
        let max = config.max_active_goals.max(1) as usize;
        let mut goals: Vec<Goal> = self
            .list(anima)?
            .into_iter()
            .filter(|goal| matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting))
            .collect();
        let offset = self.now_dt().offset().clone();
        let created = |goal: &Goal| {
            super::model::parse_iso_with_offset(&goal.created_at, offset)
                .map(|dt| dt.timestamp_micros())
                .unwrap_or(0)
        };
        goals.sort_by(|a, b| created(a).cmp(&created(b)).then_with(|| a.id.cmp(&b.id)));
        goals.truncate(max);
        Ok(goals)
    }
}

pub fn is_valid_goal_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 11
        && bytes[0] == b'g'
        && bytes[1..]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_message_id(id: &str) -> bool {
    let count = id.chars().count();
    (1..=160).contains(&count)
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A top-level anima has an existing anima dir and no truthy supervisor in status.json.
pub fn is_top_level(data_dir: &Path, anima: &str) -> bool {
    if !valid_anima_name(anima) {
        return false;
    }
    let dir = data_dir.join("animas").join(anima);
    if !dir.is_dir() {
        return false;
    }
    let status_path = dir.join("status.json");
    let Ok(text) = fs::read_to_string(&status_path) else {
        return true;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return true;
    };
    match value {
        Value::Object(map) => !map.get("supervisor").is_some_and(py_truthy),
        _ => true,
    }
}

pub fn top_level_owners(data_dir: &Path) -> Vec<String> {
    let mut owners = Vec::new();
    let animas_dir = data_dir.join("animas");
    let Ok(entries) = fs::read_dir(&animas_dir) else {
        return owners;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if valid_anima_name(name) && is_top_level(data_dir, name) {
            owners.push(name.to_string());
        }
    }
    owners.sort();
    owners
}

pub fn continuous_mode_config(data_dir: &Path) -> ContinuousModeConfig {
    load_config(config_path(Some(data_dir)))
        .map(|config| config.continuous_mode)
        .unwrap_or_default()
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_or_nearest(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return normalize_lexical(&canonical);
    }
    let mut cur = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(&cur) {
            let mut out = canonical;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return normalize_lexical(&out);
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !cur.pop() {
            break;
        }
    }
    normalize_lexical(path)
}

/// Resolve a file wake path to a concrete path inside `DATA/animas/<anima>` or `DATA/shared`.
pub fn resolve_wake_path(data_dir: &Path, anima: &str, raw: &str) -> Result<PathBuf, GoalError> {
    if !valid_anima_name(anima) {
        return Err(GoalError::InvalidAnima(anima.to_string()));
    }
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(GoalError::Validation("file wait requires wake.path".into()));
    }
    let anima_dir = data_dir.join("animas").join(anima);
    let shared_dir = data_dir.join("shared");
    let raw_path = Path::new(raw);
    let candidates: Vec<PathBuf> = if raw_path.is_absolute() {
        vec![normalize_lexical(raw_path)]
    } else if raw.starts_with("shared/") || raw == "shared" {
        vec![normalize_lexical(&data_dir.join(raw_path))]
    } else if raw.starts_with("animas/") || raw == "animas" {
        vec![normalize_lexical(&data_dir.join(raw_path))]
    } else {
        vec![
            normalize_lexical(&anima_dir.join(raw_path)),
            normalize_lexical(&data_dir.join(raw_path)),
        ]
    };
    let anima_root = canonical_or_nearest(&anima_dir);
    let shared_root = canonical_or_nearest(&shared_dir);
    for candidate in candidates {
        let canonical = canonical_or_nearest(&candidate);
        if canonical.starts_with(&anima_root) || canonical.starts_with(&shared_root) {
            return Ok(candidate);
        }
    }
    Err(GoalError::Validation(format!(
        "file wake path must be inside the anima dir or DATA/shared: {raw}"
    )))
}

/// Fingerprint used by file waits (existence, size, mtime).
pub fn file_fingerprint(path: &Path) -> Value {
    match fs::metadata(path) {
        Ok(meta) => {
            let (secs, nanos) = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|dur| (dur.as_secs(), dur.subsec_nanos()))
                .unwrap_or((0, 0));
            json!({
                "exists": true,
                "size": meta.len(),
                "mtime_secs": secs,
                "mtime_nanos": nanos,
            })
        }
        Err(_) => json!({
            "exists": false,
            "size": 0,
            "mtime_secs": 0,
            "mtime_nanos": 0,
        }),
    }
}

/// Compare a file wait's recorded fingerprint with the current file state.
pub fn wake_file_changed(data_dir: &Path, anima: &str, wake: &Wake) -> Option<bool> {
    if wake.kind != "file" {
        return None;
    }
    let raw = wake.path.as_deref()?;
    let path = resolve_wake_path(data_dir, anima, raw).ok()?;
    let current = file_fingerprint(&path);
    Some(wake.fingerprint.as_ref() != Some(&current))
}

/// Today's usage entry for a goal, if any.
pub fn usage_today<'a>(goal: &'a Goal, today: &str) -> Option<&'a super::model::UsageDay> {
    goal.usage.get(today)
}
