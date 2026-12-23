//! Monthly token budget status and one-per-month notification, ported from v1
//! `core/usage/token_budget.py` and
//! `core/platform/state_writer.py::write_token_budget_notification` (513-545).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value, json};

use crate::rt::config;
use crate::rt::paths;
use crate::rt::state::format_iso;
use crate::rt::usage::token_usage::TokenUsageLogger;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBudgetStatus {
    pub budget: Option<i64>,
    pub consumed: i64,
    pub remaining: Option<i64>,
    pub exceeded: bool,
}

/// v1 `calculate_token_budget_status`.
pub fn calculate_token_budget_status(budget: Option<i64>, consumed: i64) -> TokenBudgetStatus {
    TokenBudgetStatus {
        budget,
        consumed,
        remaining: budget.map(|limit| (limit - consumed).max(0)),
        exceeded: budget.is_some_and(|limit| consumed >= limit),
    }
}

fn infer_data_dir(anima_dir: &Path) -> std::path::PathBuf {
    if anima_dir
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n == "animas")
        .unwrap_or(false)
        && let Some(data) = anima_dir.parent().and_then(|p| p.parent())
    {
        return data.to_path_buf();
    }
    paths::data_dir()
}

/// v1 `read_token_budget_status` with an explicit DATA directory.
pub fn read_token_budget_status_in(
    anima_dir: &Path,
    data_dir: &Path,
    now: DateTime<FixedOffset>,
) -> Result<TokenBudgetStatus> {
    let model_config = config::load_model_config_in(data_dir, anima_dir)?;
    let consumed = TokenUsageLogger::new(anima_dir, data_dir).monthly_total(now)?;
    Ok(calculate_token_budget_status(
        model_config.token_budget_monthly,
        consumed,
    ))
}

/// v1 `read_token_budget_status` reporting helper (uses the anima layout to
/// infer DATA when possible).
pub fn read_token_budget_status(
    anima_dir: &Path,
    now: Option<DateTime<FixedOffset>>,
) -> Result<TokenBudgetStatus> {
    let now = now.unwrap_or_else(crate::rt::state::now_local);
    let data_dir = infer_data_dir(anima_dir);
    read_token_budget_status_in(anima_dir, &data_dir, now)
}

/// v1 `read_budget_fields`: JSON-ready current-month reporting overlay.
pub fn read_budget_fields(
    anima_dir: &Path,
    now: Option<DateTime<FixedOffset>>,
) -> Result<Map<String, Value>> {
    let current = now.unwrap_or_else(crate::rt::state::now_local);
    let status = read_token_budget_status(anima_dir, Some(current))?;
    let mut out = Map::new();
    out.insert("month".into(), json!(current.format("%Y-%m").to_string()));
    out.insert("budget".into(), json!(status.budget));
    out.insert("consumed".into(), json!(status.consumed));
    out.insert("remaining".into(), json!(status.remaining));
    out.insert("exceeded".into(), json!(status.exceeded));
    Ok(out)
}

fn py_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn valid_month(month: &str) -> bool {
    month.len() == 7
        && month.as_bytes()[..4].iter().all(u8::is_ascii_digit)
        && month.as_bytes()[4] == b'-'
        && month.as_bytes()[5..].iter().all(u8::is_ascii_digit)
}

/// v1 StateWriter `write_token_budget_notification` (513-545).
///
/// Creates `state/token_budget_notifications/{month}.notified` exclusively
/// (returning `false` if already present), then writes
/// `state/background_notifications/token_budget_exceeded_{month}.md`. A failed
/// notification write removes the marker and returns the error.
pub fn write_token_budget_notification(
    anima_dir: &Path,
    month: &str,
    metadata: &Map<String, Value>,
    now: DateTime<FixedOffset>,
) -> Result<bool> {
    if !valid_month(month) {
        bail!("invalid budget month: {month:?}");
    }
    let marker = anima_dir
        .join("state/token_budget_notifications")
        .join(format!("{month}.notified"));
    let notification = anima_dir
        .join("state/background_notifications")
        .join(format!("token_budget_exceeded_{month}.md"));
    let budget = metadata
        .get("budget")
        .map(py_display)
        .ok_or_else(|| anyhow!("missing budget metadata"))?;
    let consumed = metadata
        .get("consumed")
        .map(py_display)
        .ok_or_else(|| anyhow!("missing consumed metadata"))?;
    let trigger = metadata
        .get("trigger")
        .map(py_display)
        .ok_or_else(|| anyhow!("missing trigger metadata"))?;
    let content = format!(
        "# Monthly token budget reached\n\n- month: {month}\n- budget: {budget}\n- consumed: {consumed}\n- trigger: {trigger}\n"
    );

    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut marker_file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    marker_file.write_all(format!("{}\n", format_iso(&now)).as_bytes())?;
    drop(marker_file);

    if let Some(parent) = notification.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        let _ = std::fs::remove_file(&marker);
        return Err(err.into());
    }
    if let Err(err) = std::fs::write(&notification, content) {
        let _ = std::fs::remove_file(&marker);
        return Err(err.into());
    }
    Ok(true)
}
