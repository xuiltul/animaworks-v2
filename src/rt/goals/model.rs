//! Goal data model and pure state transitions (no filesystem access).
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fmt;

use crate::rt::state::format_iso;

/// Errors returned by goal validation and transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalError {
    InvalidAnima(String),
    InvalidGoalId(String),
    InvalidMessageId(String),
    NotTopLevel(String),
    NotFound(String),
    StaleRevision { expected: i64, actual: i64 },
    InvalidStatus { action: String, status: GoalStatus },
    HumanOnly { field: String },
    Validation(String),
    Io(String),
}

impl GoalError {
    pub fn detail(&self) -> String {
        match self {
            Self::InvalidAnima(name) => format!("Invalid anima name: {name}"),
            Self::InvalidGoalId(id) => format!("Invalid goal id: {id}"),
            Self::InvalidMessageId(id) => format!("Invalid message id: {id}"),
            Self::NotTopLevel(name) => format!("Anima {name} is not a top-level anima"),
            Self::NotFound(what) => format!("Goal not found: {what}"),
            Self::StaleRevision { expected, actual } => {
                format!("Stale revision: expected {expected}, current is {actual}")
            }
            Self::InvalidStatus { action, status } => {
                format!("Action {action} is not allowed while goal is {status}")
            }
            Self::HumanOnly { field } => {
                format!("{field} can only be changed by a human (current turn has no human input)")
            }
            Self::Validation(msg) => msg.clone(),
            Self::Io(msg) => msg.clone(),
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidAnima(_) | Self::InvalidGoalId(_) | Self::InvalidMessageId(_) => 400,
            Self::NotTopLevel(_) | Self::Validation(_) => 422,
            Self::NotFound(_) => 404,
            Self::StaleRevision { .. } | Self::InvalidStatus { .. } | Self::HumanOnly { .. } => 409,
            Self::Io(_) => 500,
        }
    }
}

impl fmt::Display for GoalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail())
    }
}

impl std::error::Error for GoalError {}

impl From<anyhow::Error> for GoalError {
    fn from(err: anyhow::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoalStatus {
    Active,
    Waiting,
    Paused,
    Review,
    Closed,
}

impl fmt::Display for GoalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Review => "review",
            Self::Closed => "closed",
        })
    }
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Review => "review",
            Self::Closed => "closed",
        }
    }
}

/// Wake condition of a wait. Unknown fields and unknown wake types survive a rewrite.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Wake {
    #[serde(rename = "type", default = "default_wake_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_wake_kind() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wait {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub what: String,
    #[serde(default)]
    pub who: String,
    #[serde(default)]
    pub due_at: Option<String>,
    #[serde(default)]
    pub on_due: String,
    #[serde(default)]
    pub for_human: bool,
    #[serde(default = "default_wake")]
    pub wake: Wake,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_wake() -> Wake {
    Wake::default()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Turn {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub human_input: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageDay {
    #[serde(default)]
    pub turns: i64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub cache_read_tokens: i64,
    #[serde(default)]
    pub cache_write_tokens: i64,
    #[serde(default)]
    pub duration_ms: i64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Usage payload supplied by the runner for one turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub duration_ms: i64,
}

impl TurnUsage {
    pub fn from_value(value: Option<&Value>) -> Self {
        let Some(obj) = value.and_then(Value::as_object) else {
            return Self::default();
        };
        let num = |key: &str| obj.get(key).and_then(Value::as_i64).unwrap_or(0);
        Self {
            input_tokens: num("input_tokens"),
            output_tokens: num("output_tokens"),
            cache_read_tokens: num("cache_read_tokens"),
            cache_write_tokens: num("cache_write_tokens"),
            duration_ms: num("duration_ms"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub anima: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub done_when: String,
    #[serde(default = "default_revision")]
    pub revision: i64,
    pub status: GoalStatus,
    #[serde(default)]
    pub status_reason: String,
    #[serde(default)]
    pub thread_id: String,
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub waits: Vec<Wait>,
    #[serde(default)]
    pub next_wake_at: Option<String>,
    #[serde(default)]
    pub last_check_at: Option<String>,
    #[serde(default)]
    pub stalled_turns: i64,
    #[serde(default)]
    pub failures: i64,
    #[serde(default)]
    pub retry_at: Option<String>,
    #[serde(default)]
    pub turn: Option<Turn>,
    #[serde(default)]
    pub last_summary: String,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub usage: BTreeMap<String, UsageDay>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_revision() -> i64 {
    1
}

/// Patch accepted by PATCH /api/goals/{anima}/{id}.
#[derive(Debug, Clone, Default)]
pub struct GoalEdit {
    pub title: Option<String>,
    pub objective: Option<String>,
    pub done_when: Option<String>,
}

/// Report accepted from the anima tool/internal API.
#[derive(Debug, Clone, Default)]
pub struct GoalReport {
    pub outcome: Option<String>,
    pub summary: Option<String>,
    pub evidence: Vec<String>,
    pub waits: Option<Vec<Wait>>,
    pub next_wake_at: Option<Option<String>>,
    pub new_title: Option<String>,
    pub new_objective: Option<String>,
    pub new_done_when: Option<String>,
    pub action: Option<String>,
}

impl GoalReport {
    pub fn from_value(value: &Value) -> Result<Self, GoalError> {
        let Some(obj) = value.as_object() else {
            return Err(GoalError::Validation(
                "Report body must be a JSON object".into(),
            ));
        };
        let opt_string = |key: &str| -> Result<Option<String>, GoalError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(GoalError::Validation(format!("{key} must be a string"))),
            }
        };
        let outcome = opt_string("outcome")?;
        let summary = opt_string("summary")?;
        let evidence = match obj.get("evidence") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let Some(s) = item.as_str() else {
                        return Err(GoalError::Validation(
                            "evidence must contain only strings".into(),
                        ));
                    };
                    out.push(s.to_string());
                }
                out
            }
            Some(_) => return Err(GoalError::Validation("evidence must be an array".into())),
        };
        let waits = match obj.get("waits") {
            None => None,
            Some(Value::Null) => Some(Vec::new()),
            Some(Value::Array(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let wait: Wait = serde_json::from_value(item.clone())
                        .map_err(|e| GoalError::Validation(format!("Invalid wait: {e}")))?;
                    out.push(wait);
                }
                Some(out)
            }
            Some(_) => return Err(GoalError::Validation("waits must be an array".into())),
        };
        let next_wake_at = match obj.get("next_wake_at") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => {
                return Err(GoalError::Validation(
                    "next_wake_at must be a string or null".into(),
                ));
            }
        };
        Ok(Self {
            outcome,
            summary,
            evidence,
            waits,
            next_wake_at,
            new_title: opt_string("new_title")?,
            new_objective: opt_string("new_objective")?,
            new_done_when: opt_string("new_done_when")?,
            action: opt_string("action")?,
        })
    }
}

/// Flattened message stored under messages/<id>.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalMessage {
    pub id: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub received_at: String,
    #[serde(default)]
    pub delivered: bool,
    #[serde(default)]
    pub delivered_at: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Parse an ISO timestamp without an offset using the given local offset.
pub fn parse_iso_with_offset(raw: &str, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    let value = raw.trim();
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
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return offset.from_local_datetime(&naive).single();
        }
    }
    for format in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(date) = NaiveDate::parse_from_str(value, format) {
            let naive = date.and_hms_opt(0, 0, 0)?;
            return offset.from_local_datetime(&naive).single();
        }
    }
    None
}

pub fn normalize_iso(raw: &str, offset: FixedOffset) -> Result<String, GoalError> {
    parse_iso_with_offset(raw, offset)
        .map(|dt| format_iso(&dt))
        .ok_or_else(|| GoalError::Validation(format!("Invalid ISO timestamp: {raw}")))
}

pub fn event_value(ts: &str, kind: &str, actor: &str, data: Value) -> Value {
    json!({"ts": ts, "type": kind, "actor": actor, "data": data})
}

pub fn new_turn_id() -> String {
    format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

pub fn new_wait_id() -> String {
    format!("w{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

pub fn new_goal(
    anima: &str,
    id: &str,
    title: &str,
    objective: &str,
    done_when: &str,
    actor: &str,
    now_iso: &str,
) -> Goal {
    Goal {
        id: id.to_string(),
        anima: anima.to_string(),
        title: title.to_string(),
        objective: objective.to_string(),
        done_when: done_when.to_string(),
        revision: 1,
        status: GoalStatus::Active,
        status_reason: String::new(),
        thread_id: format!("goal-{id}"),
        created_at: now_iso.to_string(),
        updated_at: now_iso.to_string(),
        created_by: actor.to_string(),
        waits: Vec::new(),
        next_wake_at: None,
        last_check_at: None,
        stalled_turns: 0,
        failures: 0,
        retry_at: None,
        turn: None,
        last_summary: String::new(),
        evidence: Vec::new(),
        usage: BTreeMap::new(),
        extra: Map::new(),
    }
}

fn push_cleared_waits(events: &mut Vec<Value>, waits: &[Wait], actor: &str, now_iso: &str) {
    for wait in waits {
        events.push(event_value(
            now_iso,
            "wait_cleared",
            actor,
            json!({"wait_id": wait.id, "what": wait.what}),
        ));
    }
}

fn push_added_waits(events: &mut Vec<Value>, waits: &[Wait], actor: &str, now_iso: &str) {
    for wait in waits {
        events.push(event_value(
            now_iso,
            "wait_added",
            actor,
            json!({
                "wait_id": wait.id,
                "what": wait.what,
                "who": wait.who,
                "for_human": wait.for_human,
                "wake": &wait.wake,
            }),
        ));
    }
}

/// Pure edit transition: validates title/objective and bumps revision once per changed field.
pub fn edit_goal(
    goal: &mut Goal,
    patch: &GoalEdit,
    actor: &str,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    let mut events = Vec::new();
    let mut changed = false;
    if let Some(raw) = &patch.title {
        let title = raw.trim();
        if title.is_empty() {
            return Err(GoalError::Validation("title must not be empty".into()));
        }
        if goal.title != title {
            goal.title = title.to_string();
            goal.revision += 1;
            changed = true;
        }
    }
    if let Some(raw) = &patch.objective {
        let objective = raw.trim();
        if objective.is_empty() {
            return Err(GoalError::Validation("objective must not be empty".into()));
        }
        if goal.objective != objective {
            goal.objective = objective.to_string();
            goal.revision += 1;
            changed = true;
        }
    }
    if let Some(raw) = &patch.done_when {
        let done_when = raw.trim();
        if goal.done_when != done_when {
            goal.done_when = done_when.to_string();
            goal.revision += 1;
            changed = true;
        }
    }
    if changed {
        goal.updated_at = now_iso.to_string();
        events.push(event_value(
            now_iso,
            "edited",
            actor,
            json!({"revision": goal.revision}),
        ));
    }
    Ok(events)
}

/// What the human wrote when resuming or sending back, for the briefs until a turn has reported.
pub const HUMAN_NOTE: &str = "_human_note";

fn keep_human_note(goal: &mut Goal, note: &str) {
    if !note.trim().is_empty() {
        goal.extra.insert(HUMAN_NOTE.into(), Value::String(note.trim().to_string()));
    }
}

/// Pure action transition used by both the human web API and human-input reports.
pub fn action_goal(
    goal: &mut Goal,
    action: &str,
    note: Option<&str>,
    actor: &str,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    let action = action.trim();
    let from = goal.status;
    let note = note.unwrap_or("");
    let mut events = Vec::new();
    match action {
        "pause" => {
            if !matches!(from, GoalStatus::Active | GoalStatus::Waiting) {
                return Err(GoalError::InvalidStatus {
                    action: action.to_string(),
                    status: from,
                });
            }
            goal.status = GoalStatus::Paused;
            goal.status_reason = note.to_string();
            goal.retry_at = None;
            goal.next_wake_at = None;
        }
        "resume" => {
            keep_human_note(goal, note);
            if from != GoalStatus::Paused {
                return Err(GoalError::InvalidStatus {
                    action: action.to_string(),
                    status: from,
                });
            }
            goal.status = GoalStatus::Active;
            goal.status_reason = note.to_string();
            goal.retry_at = None;
            goal.next_wake_at = None;
        }
        "close" => {
            if from == GoalStatus::Closed {
                return Err(GoalError::InvalidStatus {
                    action: action.to_string(),
                    status: from,
                });
            }
            let old_waits = std::mem::take(&mut goal.waits);
            push_cleared_waits(&mut events, &old_waits, actor, now_iso);
            goal.status = GoalStatus::Closed;
            goal.status_reason = note.to_string();
            goal.next_wake_at = None;
            goal.retry_at = None;
            goal.turn = None;
            goal.stalled_turns = 0;
        }
        "send_back" => {
            keep_human_note(goal, note);
            if from != GoalStatus::Review {
                return Err(GoalError::InvalidStatus {
                    action: action.to_string(),
                    status: from,
                });
            }
            goal.status = GoalStatus::Active;
            goal.status_reason = note.to_string();
            goal.retry_at = None;
            goal.next_wake_at = None;
            goal.stalled_turns = 0;
            goal.turn = None;
        }
        _ => {
            return Err(GoalError::InvalidStatus {
                action: action.to_string(),
                status: from,
            });
        }
    }
    goal.updated_at = now_iso.to_string();
    events.push(event_value(
        now_iso,
        "status",
        actor,
        json!({
            "action": action,
            "from": from,
            "to": goal.status,
            "status": goal.status,
            "note": note,
        }),
    ));
    Ok(events)
}

pub fn begin_turn_goal(
    goal: &mut Goal,
    turn_id: &str,
    reason: &str,
    human_input: bool,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    if goal.turn.is_some() {
        return Err(GoalError::Validation(
            "goal already has an active turn".into(),
        ));
    }
    let mut extra = Map::new();
    extra.insert(
        "_evidence_before".into(),
        serde_json::to_value(&goal.evidence).unwrap_or_else(|_| json!([])),
    );
    extra.insert("_stalled_before".into(), json!(goal.stalled_turns));
    goal.turn = Some(Turn {
        id: turn_id.to_string(),
        started_at: now_iso.to_string(),
        reason: reason.to_string(),
        human_input,
        extra,
    });
    goal.updated_at = now_iso.to_string();
    Ok(vec![event_value(
        now_iso,
        "turn_started",
        "server",
        json!({
            "turn_id": turn_id,
            "reason": reason,
            "human_input": human_input,
        }),
    )])
}

pub fn mark_human_input_goal(
    goal: &mut Goal,
    actor: &str,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    let Some(turn) = goal.turn.as_mut() else {
        return Err(GoalError::Validation(
            "goal has no active turn to mark human input".into(),
        ));
    };
    if turn.human_input {
        return Ok(Vec::new());
    }
    turn.human_input = true;
    goal.updated_at = now_iso.to_string();
    Ok(vec![event_value(
        now_iso,
        "progress",
        actor,
        json!({"human_input": true, "turn_id": turn.id}),
    )])
}


/// Mark a goal waiting with a runner-assigned reason (`stalled` / `no_report`). Keeps waits
/// and next_wake_at so the revisit rule can decide the next look time.
pub fn set_waiting_goal(
    goal: &mut Goal,
    reason: &str,
    actor: &str,
    now_iso: &str,
) -> Vec<Value> {
    let mut events = Vec::new();
    let old_status = goal.status;
    let old_reason = goal.status_reason.clone();
    if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
        goal.status = GoalStatus::Waiting;
        goal.status_reason = reason.to_string();
    }
    goal.retry_at = None;
    goal.updated_at = now_iso.to_string();
    if old_status != goal.status || old_reason != goal.status_reason {
        events.push(event_value(
            now_iso,
            "status",
            actor,
            json!({
                "from": old_status,
                "to": goal.status,
                "status": goal.status,
                "reason": goal.status_reason,
            }),
        ));
    }
    events
}

/// Server restart recovery: a lingering turn was cut off. Clear it and remember that the
/// next prompt must say the previous turn was cut off and side effects need checking.
pub fn recover_cut_off_turn_goal(goal: &mut Goal, now_iso: &str) -> Vec<Value> {
    let mut events = Vec::new();
    let Some(turn) = goal.turn.take() else {
        return events;
    };
    if !matches!(goal.status, GoalStatus::Closed) {
        goal.extra.insert("_cut_off".into(), Value::Bool(true));
    }
    goal.updated_at = now_iso.to_string();
    events.push(event_value(
        now_iso,
        "turn_failed",
        "server",
        json!({
            "turn_id": turn.id,
            "reason": "cut_off",
            "retry_at": Value::Null,
            "failures": goal.failures,
        }),
    ));
    events
}

pub fn finish_turn_goal(
    goal: &mut Goal,
    outcome: Option<&str>,
    usage: &TurnUsage,
    now: DateTime<FixedOffset>,
    now_iso: &str,
    actor: &str,
) -> Result<Vec<Value>, GoalError> {
    let mut events = Vec::new();
    let stored_outcome = goal
        .turn
        .as_ref()
        .and_then(|turn| turn.extra.get("_report_outcome"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let effective_outcome = outcome.or(stored_outcome.as_deref());
    let turn = goal.turn.take();
    let turn_id = turn.as_ref().map(|t| t.id.clone()).unwrap_or_default();
    goal.updated_at = now_iso.to_string();
    goal.retry_at = None;
    goal.failures = 0;

    let today_key = now.date_naive().format("%Y-%m-%d").to_string();
    let day = goal.usage.entry(today_key).or_default();
    day.turns += 1;
    day.input_tokens += usage.input_tokens;
    day.output_tokens += usage.output_tokens;
    day.cache_read_tokens += usage.cache_read_tokens;
    day.cache_write_tokens += usage.cache_write_tokens;
    day.duration_ms += usage.duration_ms;

    prune_usage(&mut goal.usage, now.date_naive());

    let old_status = goal.status;
    // A waiting goal that finished a turn with no reported outcome resumes work. The runner
    // still controls asking for a missing report; this covers the human-message case too.
    if effective_outcome.is_none() && old_status == GoalStatus::Waiting {
        goal.status = GoalStatus::Active;
        goal.status_reason = String::new();
    }
    events.push(event_value(
        now_iso,
        "turn_finished",
        actor,
        json!({
            "turn_id": turn_id,
            "outcome": effective_outcome,
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_read_tokens": usage.cache_read_tokens,
            "cache_write_tokens": usage.cache_write_tokens,
            "duration_ms": usage.duration_ms,
        }),
    ));
    if old_status != goal.status {
        events.push(event_value(
            now_iso,
            "status",
            actor,
            json!({
                "from": old_status,
                "to": goal.status,
                "status": goal.status,
                "reason": "waiting_finished",
            }),
        ));
    }
    Ok(events)
}

fn prune_usage(usage: &mut BTreeMap<String, UsageDay>, today: NaiveDate) {
    let cutoff = today - Duration::days(29);
    usage.retain(|key, _| {
        NaiveDate::parse_from_str(key, "%Y-%m-%d")
            .map(|date| date >= cutoff)
            .unwrap_or(false)
    });
    while usage.len() > 30 {
        if let Some(first) = usage.keys().next().cloned() {
            usage.remove(&first);
        } else {
            break;
        }
    }
}

pub fn fail_turn_goal(
    goal: &mut Goal,
    reason: &str,
    retry_at: Option<&str>,
    actor: &str,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    let mut events = Vec::new();
    let turn_id = goal.turn.take().map(|t| t.id).unwrap_or_default();
    goal.failures += 1;
    goal.retry_at = retry_at.map(str::to_string);
    goal.updated_at = now_iso.to_string();
    let old_status = goal.status;
    if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
        goal.status = GoalStatus::Active;
        goal.status_reason = reason.to_string();
    }
    events.push(event_value(
        now_iso,
        "turn_failed",
        actor,
        json!({
            "turn_id": turn_id,
            "reason": reason,
            "retry_at": goal.retry_at,
            "failures": goal.failures,
        }),
    ));
    if old_status != goal.status {
        events.push(event_value(
            now_iso,
            "status",
            actor,
            json!({
                "from": old_status,
                "to": goal.status,
                "status": goal.status,
                "reason": reason,
            }),
        ));
    }
    Ok(events)
}

/// Pure report transition. Waits/times in `report` must already be normalized by the store.
pub fn apply_report_goal(
    goal: &mut Goal,
    report: &GoalReport,
    actor: &str,
    _now: DateTime<FixedOffset>,
    now_iso: &str,
) -> Result<Vec<Value>, GoalError> {
    let mut events = Vec::new();
    let outcome = report.outcome.as_deref().map(str::trim);
    if let Some(outcome) = outcome {
        if !matches!(outcome, "continue" | "wait" | "achieved") {
            return Err(GoalError::Validation(format!("Invalid outcome: {outcome}")));
        }
    }

    let human_input = goal.turn.as_ref().is_some_and(|turn| turn.human_input);
    if !human_input {
        for (field, present) in [
            ("new_title", report.new_title.is_some()),
            ("new_objective", report.new_objective.is_some()),
            ("new_done_when", report.new_done_when.is_some()),
            ("action", report.action.is_some()),
        ] {
            if present {
                return Err(GoalError::HumanOnly {
                    field: field.to_string(),
                });
            }
        }
    }

    if outcome == Some("achieved") && !report.evidence.iter().any(|s| !s.trim().is_empty()) {
        return Err(GoalError::Validation("achieved requires evidence".into()));
    }

    if let Some(summary) = &report.summary {
        goal.last_summary = summary.clone();
    }

    // Evidence is de-duplicated and kept newest-first/oldest-dropped as the latest 20.
    // Evidence counts as new to the turn only when it was not stored before the turn began,
    // so repeating the same report in one turn never inflates `stalled_turns`.
    let baseline_evidence: HashSet<String> = goal
        .turn
        .as_ref()
        .and_then(|turn| turn.extra.get("_evidence_before"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| goal.evidence.iter().cloned().collect());
    let stalled_before = goal
        .turn
        .as_ref()
        .and_then(|turn| turn.extra.get("_stalled_before"))
        .and_then(Value::as_i64)
        .unwrap_or(goal.stalled_turns);
    let mut new_evidence = 0usize;
    let mut new_evidence_for_turn = 0usize;
    for evidence in &report.evidence {
        let evidence = evidence.trim();
        if evidence.is_empty() {
            continue;
        }
        if !baseline_evidence.contains(evidence) {
            new_evidence_for_turn += 1;
        }
        if goal.evidence.iter().any(|e| e == evidence) {
            continue;
        }
        goal.evidence.push(evidence.to_string());
        new_evidence += 1;
    }
    while goal.evidence.len() > 20 {
        goal.evidence.remove(0);
    }

    if let Some(new_title) = &report.new_title {
        let title = new_title.trim();
        if title.is_empty() {
            return Err(GoalError::Validation("title must not be empty".into()));
        }
        if goal.title != title {
            goal.title = title.to_string();
            goal.revision += 1;
            events.push(event_value(
                now_iso,
                "edited",
                actor,
                json!({"field": "title", "revision": goal.revision}),
            ));
        }
    }
    if let Some(new_objective) = &report.new_objective {
        let objective = new_objective.trim();
        if objective.is_empty() {
            return Err(GoalError::Validation("objective must not be empty".into()));
        }
        if goal.objective != objective {
            goal.objective = objective.to_string();
            goal.revision += 1;
            events.push(event_value(
                now_iso,
                "edited",
                actor,
                json!({"field": "objective", "revision": goal.revision}),
            ));
        }
    }
    if let Some(new_done_when) = &report.new_done_when {
        let done_when = new_done_when.trim();
        if goal.done_when != done_when {
            goal.done_when = done_when.to_string();
            goal.revision += 1;
            events.push(event_value(
                now_iso,
                "edited",
                actor,
                json!({"field": "done_when", "revision": goal.revision}),
            ));
        }
    }

    if let Some(waits_ref) = &report.waits {
        let mut waits = waits_ref.clone();
        let old = std::mem::take(&mut goal.waits);
        let old_ids: HashSet<String> = old.iter().map(|w| w.id.clone()).collect();
        // Tool reports omit wait ids, so re-reported waits get fresh ids during normalization.
        // Adopt the old id when a wait is unchanged so its wake markers (and wait identity)
        // survive; otherwise an already-woken overdue wait would wake again every turn.
        let mut taken: HashSet<String> = waits
            .iter()
            .filter(|w| old_ids.contains(&w.id))
            .map(|w| w.id.clone())
            .collect();
        for wait in &mut waits {
            if old_ids.contains(&wait.id) {
                continue;
            }
            if let Some(old_wait) = old.iter().find(|old_wait| {
                !taken.contains(&old_wait.id)
                    && old_wait.what == wait.what
                    && old_wait.who == wait.who
                    && old_wait.due_at == wait.due_at
                    && old_wait.on_due == wait.on_due
                    && old_wait.for_human == wait.for_human
                    && old_wait.wake == wait.wake
            }) {
                wait.id = old_wait.id.clone();
                taken.insert(old_wait.id.clone());
            }
        }
        let old_ids: HashSet<&str> = old.iter().map(|w| w.id.as_str()).collect();
        let new_ids: HashSet<&str> = waits.iter().map(|w| w.id.as_str()).collect();
        for wait in &old {
            if !new_ids.contains(wait.id.as_str()) {
                events.push(event_value(
                    now_iso,
                    "wait_cleared",
                    actor,
                    json!({"wait_id": wait.id, "what": wait.what}),
                ));
            }
        }
        for wait in &waits {
            if !old_ids.contains(wait.id.as_str()) {
                events.push(event_value(
                    now_iso,
                    "wait_added",
                    actor,
                    json!({
                        "wait_id": wait.id,
                        "what": wait.what,
                        "who": wait.who,
                        "for_human": wait.for_human,
                        "wake": &wait.wake,
                    }),
                ));
            }
        }
        goal.waits = waits.clone();
        // Drop wake markers for waits that were removed or changed, while keeping markers
        // for waits that were re-reported unchanged so a woken overdue wait does not fire
        // again on every report.
        let old_by_id: BTreeMap<&str, &Wait> =
            old.iter().map(|wait| (wait.id.as_str(), wait)).collect();
        let new_by_id: BTreeMap<&str, &Wait> =
            waits.iter().map(|wait| (wait.id.as_str(), wait)).collect();
        let mut kept = Map::new();
        if let Some(Value::Object(markers)) = goal.extra.get("_woken_waits").cloned() {
            for (wait_id, tokens) in markers {
                let unchanged = match (old_by_id.get(wait_id.as_str()), new_by_id.get(wait_id.as_str())) {
                    (Some(old_wait), Some(new_wait)) => {
                        old_wait.due_at == new_wait.due_at && old_wait.wake == new_wait.wake
                    }
                    _ => false,
                };
                if unchanged {
                    kept.insert(wait_id, tokens);
                }
            }
        }
        if kept.is_empty() {
            goal.extra.remove("_woken_waits");
        } else {
            goal.extra.insert("_woken_waits".into(), Value::Object(kept));
        }
    }

    if let Some(next_wake_at) = &report.next_wake_at {
        goal.next_wake_at = next_wake_at.clone();
        let marked = goal
            .extra
            .get("_woken_next_wake")
            .and_then(Value::as_str)
            .map(str::to_string);
        if marked.is_some() && marked.as_deref() != goal.next_wake_at.as_deref() {
            goal.extra.remove("_woken_next_wake");
        }
    }

    if let Some(outcome) = outcome
        && let Some(turn) = goal.turn.as_mut()
    {
        turn.extra
            .insert("_report_outcome".into(), Value::String(outcome.to_string()));
    }
    // Without an outcome nothing says how to go on; the runner asks once more.
    if (outcome.is_some() || report.action.is_some())
        && let Some(turn) = goal.turn.as_mut()
    {
        turn.extra.insert("_report_seen".into(), Value::Bool(true));
    }
    let old_status = goal.status;
    goal.retry_at = None;
    match outcome {
        Some("continue") => {
            if new_evidence_for_turn > 0 {
                goal.stalled_turns = 0;
            } else {
                goal.stalled_turns = stalled_before + 1;
            }
            if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
                goal.status = GoalStatus::Active;
                goal.status_reason = String::new();
            }
        }
        Some("wait") => {
            if new_evidence_for_turn > 0 {
                goal.stalled_turns = 0;
            }
            // An answer from the human always starts a turn, so a question needs no other wake.
            let has_wake_wait = goal.waits.iter().any(|wait| {
                wait.for_human || wait.wake.kind != "none" || wait.due_at.as_deref().is_some_and(|s| !s.is_empty())
            });
            let has_next_wake = goal
                .next_wake_at
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if !has_wake_wait && !has_next_wake {
                return Err(GoalError::Validation(
                    "wait requires a wait with a wake condition, next_wake_at, or due_at".into(),
                ));
            }
            if matches!(goal.status, GoalStatus::Active | GoalStatus::Waiting) {
                goal.status = GoalStatus::Waiting;
                goal.status_reason = String::new();
            }
        }
        Some("achieved") => {
            goal.stalled_turns = 0;
            if !matches!(goal.status, GoalStatus::Paused | GoalStatus::Closed) {
                goal.status = GoalStatus::Review;
                goal.status_reason = String::new();
            }
        }
        _ => {}
    }

    if let Some(action) = &report.action {
        events.extend(action_goal(
            goal,
            action,
            report.summary.as_deref(),
            actor,
            now_iso,
        )?);
    }
    if outcome.is_some() || report.action.is_some() {
        goal.extra.remove(HUMAN_NOTE);
    }

    let made_progress = new_evidence_for_turn > 0
        || report.action.is_some()
        || matches!(outcome, Some("achieved"));
    if made_progress {
        goal.extra.remove("_revisit_level");
        goal.extra.remove("_last_progress_at");
    }
    goal.updated_at = now_iso.to_string();
    if old_status != goal.status
        && !events
            .iter()
            .any(|e| e["type"] == "status" && e["data"]["to"] == goal.status.as_str())
    {
        events.push(event_value(
            now_iso,
            "status",
            actor,
            json!({
                "from": old_status,
                "to": goal.status,
                "status": goal.status,
                "reason": goal.status_reason,
            }),
        ));
    }
    events.push(event_value(
        now_iso,
        "progress",
        actor,
        json!({
            "outcome": outcome,
            "summary": report.summary,
            "new_evidence": new_evidence,
            "evidence_count": goal.evidence.len(),
            "status": goal.status,
        }),
    ));
    Ok(events)
}

/// Normalize the non-filesystem parts of a wait (times, wake fields, id assignment).
pub fn normalize_wait_fields(
    wait: &mut Wait,
    offset: FixedOffset,
    used_ids: &mut HashSet<String>,
) -> Result<(), GoalError> {
    wait.what = wait.what.trim().to_string();
    if wait.what.is_empty() {
        return Err(GoalError::Validation("wait.what must not be empty".into()));
    }
    wait.who = wait.who.trim().to_string();
    wait.on_due = wait.on_due.trim().to_string();
    wait.due_at = match wait.due_at.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(normalize_iso(raw, offset)?),
    };
    if wait.id.trim().is_empty() || used_ids.contains(wait.id.trim()) {
        let mut id = new_wait_id();
        while used_ids.contains(&id) {
            id = new_wait_id();
        }
        wait.id = id;
    } else {
        wait.id = wait.id.trim().to_string();
    }
    used_ids.insert(wait.id.clone());

    let kind = wait.wake.kind.trim().to_ascii_lowercase();
    wait.wake.kind = kind.clone();
    match kind.as_str() {
        "message" => {
            let from = wait.wake.from.take().unwrap_or_default();
            let from: Vec<String> = from
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            wait.wake.from = Some(from);
            wait.wake.task_id = None;
            wait.wake.at = None;
            wait.wake.path = None;
            wait.wake.fingerprint = None;
        }
        "task" => {
            let id = wait
                .wake
                .task_id
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() {
                return Err(GoalError::Validation(
                    "task wait requires wake.task_id".into(),
                ));
            }
            wait.wake.task_id = Some(id);
            wait.wake.from = None;
            wait.wake.at = None;
            wait.wake.path = None;
            wait.wake.fingerprint = None;
        }
        "time" => {
            let raw = wait.wake.at.as_deref().unwrap_or("");
            if raw.trim().is_empty() {
                return Err(GoalError::Validation("time wait requires wake.at".into()));
            }
            wait.wake.at = Some(normalize_iso(raw, offset)?);
            wait.wake.from = None;
            wait.wake.task_id = None;
            wait.wake.path = None;
            wait.wake.fingerprint = None;
        }
        "file" => {
            let path = wait.wake.path.as_deref().unwrap_or("").trim().to_string();
            if path.is_empty() {
                return Err(GoalError::Validation("file wait requires wake.path".into()));
            }
            wait.wake.path = Some(path);
            wait.wake.from = None;
            wait.wake.task_id = None;
            wait.wake.at = None;
            wait.wake.fingerprint = None;
        }
        "none" => {
            wait.wake.from = None;
            wait.wake.task_id = None;
            wait.wake.at = None;
            wait.wake.path = None;
            wait.wake.fingerprint = None;
        }
        other => {
            return Err(GoalError::Validation(format!("Unknown wake type: {other}")));
        }
    }
    Ok(())
}
