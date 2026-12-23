//! External task collector ported from v1 `core/tasks/external/*`.
pub mod chatwork;
pub mod github;
pub mod gmail;
#[cfg(test)]
mod golden_tests;
pub mod http;
pub mod slack;

use crate::rt::config::{Config, ExternalTasksConfig};
use crate::rt::paths::external_tasks_store_path_in;
use crate::rt::state::{atomic_write_text, serialize_json};
use anyhow::Result;
use chrono::{DateTime, Duration, FixedOffset};
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const TITLE_MAX_LEN: usize = 200;
pub const URL_MAX_LEN: usize = 2048;
pub const PRIORITY_AGE_DAYS: i64 = 3;
pub const PRIORITY_DECAY: i64 = 20;
pub const PRIORITY_FLOOR: i64 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTask {
    pub id: String,
    pub title: String,
    pub status: String,
    pub source_type: String,
    pub source_icon: String,
    #[serde(default)]
    pub source_url: Option<String>,
    pub created_at: String,
    pub last_updated_at: String,
    pub priority: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceHealth {
    pub status: String,
    #[serde(default)]
    pub collected_at: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default = "snapshot_version_default")]
    pub version: i64,
    #[serde(default)]
    pub last_collected_at: Option<String>,
    #[serde(default)]
    pub sources: IndexMap<String, SourceHealth>,
    #[serde(default)]
    pub tasks: Vec<ExternalTask>,
}

fn snapshot_version_default() -> i64 {
    1
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            version: 1,
            last_collected_at: None,
            sources: IndexMap::new(),
            tasks: Vec::new(),
        }
    }
}

pub struct ExternalTaskStore {
    pub path: PathBuf,
}

impl ExternalTaskStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self::new(external_tasks_store_path_in(data_dir))
    }

    pub fn load(&self) -> Snapshot {
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return Snapshot::default();
        };
        serde_json::from_str::<Snapshot>(&raw).unwrap_or_default()
    }

    pub fn save(&self, snapshot: &Snapshot) -> Result<()> {
        let value = serde_json::to_value(snapshot)?;
        let text = serialize_json(&value, Some(2), false);
        atomic_write_text(&self.path, &text, None, false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    CredentialMissing(String),
    CollectionFailed(String),
}

impl SourceError {
    pub fn credential_missing(message: impl Into<String>) -> Self {
        Self::CredentialMissing(message.into())
    }
    pub fn collection_failed(message: impl Into<String>) -> Self {
        Self::CollectionFailed(message.into())
    }
    pub fn error_code(&self) -> &'static str {
        match self {
            Self::CredentialMissing(_) => "credential_missing",
            Self::CollectionFailed(_) => "collection_failed",
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CredentialMissing(msg) | Self::CollectionFailed(msg) => f.write_str(msg),
        }
    }
}
impl std::error::Error for SourceError {}

pub type SourceResult<T> = std::result::Result<T, SourceError>;

pub trait TaskSource: Send + Sync {
    fn collect(&self, now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>>;
}

impl<F> TaskSource for F
where
    F: Fn(DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> + Send + Sync,
{
    fn collect(&self, now: DateTime<FixedOffset>) -> SourceResult<Vec<ExternalTask>> {
        self(now)
    }
}

pub struct Sources {
    github: Option<Arc<dyn TaskSource>>,
    slack: Option<Arc<dyn TaskSource>>,
    chatwork: Option<Arc<dyn TaskSource>>,
    gmail: Option<Arc<dyn TaskSource>>,
}

impl Default for Sources {
    fn default() -> Self {
        Self::new()
    }
}

impl Sources {
    pub fn new() -> Self {
        Self {
            github: None,
            slack: None,
            chatwork: None,
            gmail: None,
        }
    }

    pub fn with(mut self, name: &str, source: impl TaskSource + 'static) -> Self {
        let source: Arc<dyn TaskSource> = Arc::new(source);
        match name {
            "github" => self.github = Some(source),
            "slack" => self.slack = Some(source),
            "chatwork" => self.chatwork = Some(source),
            "gmail" => self.gmail = Some(source),
            _ => {}
        }
        self
    }

    pub fn production(config: &Config, data_dir: &Path, env: &BTreeMap<String, String>) -> Self {
        Self::new()
            .with(
                "github",
                github::GithubSource::new(data_dir, env).expect_source(),
            )
            .with("slack", slack::SlackSource::new(config, data_dir, env))
            .with("chatwork", chatwork::ChatworkSource::new(data_dir, env))
            .with("gmail", gmail::GmailSource::new(config, data_dir, env))
    }

    fn source(&self, name: &str) -> Option<&Arc<dyn TaskSource>> {
        match name {
            "github" => self.github.as_ref(),
            "slack" => self.slack.as_ref(),
            "chatwork" => self.chatwork.as_ref(),
            "gmail" => self.gmail.as_ref(),
            _ => None,
        }
    }
}

trait ExpectSource {
    fn expect_source(self) -> Self;
}
impl ExpectSource for github::GithubSource {
    fn expect_source(self) -> Self {
        self
    }
}

fn control_chars_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\x00-\x1f\x7f]").expect("valid regex"))
}

fn parse_datetime(value: &str) -> Option<DateTime<FixedOffset>> {
    let normalized = if let Some(prefix) = value.strip_suffix('Z') {
        format!("{prefix}+00:00")
    } else {
        value.to_string()
    };
    DateTime::parse_from_rfc3339(&normalized).ok().or_else(|| {
        // Python `datetime.fromisoformat` accepts naive values; interpret
        // them as UTC when adjusting the age against an aware `now`.
        chrono::NaiveDateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f")
            .ok()
            .map(|naive| naive.and_utc().fixed_offset())
    })
}

/// Format a UTC epoch as Python `datetime.fromtimestamp(ts, tz=UTC).isoformat()`.
pub fn epoch_micros_iso(secs: i64, micros: u32) -> String {
    let micros = micros % 1_000_000;
    let Some(dt) = chrono::DateTime::from_timestamp(secs, micros.saturating_mul(1000)) else {
        return EPOCH_EPOCH_ISO.to_string();
    };
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let frac = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{base}{frac}+00:00")
}

pub const EPOCH_EPOCH_ISO: &str = "1970-01-01T00:00:00+00:00";

/// Parse a decimal seconds string (`slack ts` style) into Python microseconds.
pub fn decimal_micros(value: &str) -> Option<(i64, u32)> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let negative = trimmed.starts_with('-');
    let body = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let (whole, frac) = body.split_once('.').unwrap_or((body, ""));
    if whole.is_empty() || !whole.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let secs: i64 = whole.parse().ok()?;
    let mut frac_digits = frac.to_string();
    if frac_digits.len() > 6 {
        // Python's float conversion rounds; use the nearest microsecond.
        let round_up = frac_digits.as_bytes()[6] >= b'5';
        frac_digits.truncate(6);
        let mut micros: u32 = frac_digits.parse().ok()?;
        if round_up {
            micros += 1;
        }
        if micros >= 1_000_000 {
            return Some((if negative { -(secs + 1) } else { secs + 1 }, 0));
        }
        return Some((if negative { -secs } else { secs }, micros));
    }
    frac_digits.push_str(&"0".repeat(6 - frac_digits.len()));
    let micros: u32 = frac_digits.parse().ok()?;
    Some((if negative { -secs } else { secs }, micros))
}

/// Format an aware datetime the way Python's `datetime.isoformat()` does.
pub fn python_isoformat(dt: &DateTime<FixedOffset>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.timestamp_subsec_micros();
    let frac = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    let offset = dt.offset().local_minus_utc();
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    format!(
        "{base}{frac}{sign}{:02}:{:02}",
        abs / 3600,
        (abs % 3600) / 60
    )
}

/// Format a UTC datetime as Python `datetime.now(UTC).isoformat()`.
pub fn now_utc_python_iso() -> String {
    let now = Utc::now();
    let micros = now.timestamp_subsec_micros();
    let base = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    let frac = if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}")
    };
    format!("{base}{frac}+00:00")
}

use chrono::Utc;

pub fn normalize_title(title: &str) -> String {
    let cleaned = control_chars_re().replace_all(title, "");
    if cleaned.chars().count() > TITLE_MAX_LEN {
        cleaned.chars().take(TITLE_MAX_LEN).collect()
    } else {
        cleaned.into_owned()
    }
}

pub fn sanitize_url(url: Option<&str>) -> Option<String> {
    let url = url?;
    let stripped = url.trim();
    if stripped.is_empty() || stripped.chars().count() > URL_MAX_LEN {
        return None;
    }
    if control_chars_re().is_match(stripped) {
        return None;
    }
    // Match Python urlparse's scheme/netloc requirements without pulling in a
    // new URL crate.
    let (scheme, rest) = stripped.split_once(':')?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(stripped.to_string())
}

pub fn adjust_priority(priority: i64, last_updated_at: &str, now: DateTime<FixedOffset>) -> i64 {
    let Some(updated) = parse_datetime(last_updated_at) else {
        return priority;
    };
    let age = now.signed_duration_since(updated);
    if age > Duration::days(PRIORITY_AGE_DAYS) {
        (priority - PRIORITY_DECAY).max(PRIORITY_FLOOR)
    } else {
        priority
    }
}

pub fn normalize_task(
    task: &ExternalTask,
    now: DateTime<FixedOffset>,
    apply_priority_decay: bool,
) -> ExternalTask {
    let title = normalize_title(&task.title);
    let source_url = sanitize_url(task.source_url.as_deref());
    let priority = if apply_priority_decay {
        adjust_priority(task.priority, &task.last_updated_at, now)
    } else {
        task.priority
    };
    if title == task.title && source_url == task.source_url && priority == task.priority {
        return task.clone();
    }
    let mut out = task.clone();
    out.title = title;
    out.source_url = source_url;
    out.priority = priority;
    out
}

const SOURCE_ATTRS: [&str; 4] = ["github", "slack", "chatwork", "gmail"];

fn source_enabled(sources: &crate::rt::config::ExternalTasksSourcesConfig, name: &str) -> bool {
    match name {
        "github" => sources.github,
        "slack" => sources.slack,
        "chatwork" => sources.chatwork,
        "gmail" => sources.gmail,
        _ => false,
    }
}

pub fn collect_all(
    cfg: &Config,
    previous: &Snapshot,
    now: DateTime<FixedOffset>,
    sources: &Sources,
) -> Snapshot {
    collect_external(&cfg.external_tasks, previous, now, sources)
}

pub fn collect_external(
    cfg: &ExternalTasksConfig,
    previous: &Snapshot,
    now: DateTime<FixedOffset>,
    sources: &Sources,
) -> Snapshot {
    let resolved_now = now.fixed_offset();
    let collected_at = python_isoformat(&resolved_now);
    let mut previous_by_source: IndexMap<String, Vec<ExternalTask>> = IndexMap::new();
    for task in &previous.tasks {
        previous_by_source
            .entry(task.source_type.clone())
            .or_default()
            .push(task.clone());
    }
    let mut new_sources: IndexMap<String, SourceHealth> = IndexMap::new();
    let mut new_tasks: Vec<ExternalTask> = Vec::new();

    for source_name in SOURCE_ATTRS {
        if !source_enabled(&cfg.sources, source_name) {
            continue;
        }
        let Some(collector) = sources.source(source_name) else {
            let err_code = "collection_failed";
            let prev_health = previous.sources.get(source_name);
            for task in previous_by_source
                .get(source_name)
                .cloned()
                .unwrap_or_default()
            {
                new_tasks.push(normalize_task(&task, resolved_now, false));
            }
            new_sources.insert(
                source_name.to_string(),
                SourceHealth {
                    status: "unavailable".to_string(),
                    collected_at: prev_health.and_then(|h| h.collected_at.clone()),
                    error: Some(err_code.to_string()),
                },
            );
            continue;
        };
        match collector.collect(resolved_now) {
            Ok(source_tasks) => {
                for task in source_tasks {
                    new_tasks.push(normalize_task(&task, resolved_now, true));
                }
                new_sources.insert(
                    source_name.to_string(),
                    SourceHealth {
                        status: "ok".to_string(),
                        collected_at: Some(collected_at.clone()),
                        error: None,
                    },
                );
            }
            Err(exc) => {
                let err_code = exc.error_code().to_string();
                let prev_health = previous.sources.get(source_name);
                for task in previous_by_source
                    .get(source_name)
                    .cloned()
                    .unwrap_or_default()
                {
                    new_tasks.push(normalize_task(&task, resolved_now, false));
                }
                new_sources.insert(
                    source_name.to_string(),
                    SourceHealth {
                        status: "unavailable".to_string(),
                        collected_at: prev_health.and_then(|h| h.collected_at.clone()),
                        error: Some(err_code),
                    },
                );
            }
        }
    }

    Snapshot {
        version: 1,
        last_collected_at: Some(collected_at),
        sources: new_sources,
        tasks: new_tasks,
    }
}

/// Run one collection cycle against `data_dir` (load, collect, save).
pub fn run_collection_cycle(
    data_dir: &Path,
    config: &Config,
    now: DateTime<FixedOffset>,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let store = ExternalTaskStore::for_data_dir(data_dir);
    let previous = store.load();
    let sources = Sources::production(config, data_dir, env);
    let snapshot = collect_all(config, &previous, now, &sources);
    store.save(&snapshot)
}

/// Default job used by the system scheduler; exceptions are logged by caller.
pub fn configured_job(data_dir: &Path) -> crate::rt::system::JobFn {
    let dir = data_dir.to_path_buf();
    Box::new(move || {
        let dir = dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || job_body(dir))
                .await
                .map_err(|e| anyhow::anyhow!("external_tasks task failed: {e}"))?
        })
    })
}

fn job_body(data_dir: PathBuf) -> Result<()> {
    let config = match crate::rt::config::load_config(Some(data_dir.as_path())) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("external_tasks: load_config failed, using defaults: {err:#}");
            Config::default()
        }
    };
    if !config.external_tasks.enabled {
        return Ok(());
    }
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let now = crate::rt::state::now_local();
    run_collection_cycle(&data_dir, &config, now, &env)
}

pub fn snapshot_to_value(snapshot: &Snapshot) -> Value {
    serde_json::to_value(snapshot).expect("snapshot serializes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 7, 20, 12, 0, 0)
            .unwrap()
    }

    #[test]
    fn normalize_sanitizes_title_url_and_decays_priority() {
        let task = ExternalTask {
            id: "github-pr-1".into(),
            title: format!("bad\u{0001}title{}", "x".repeat(250)),
            status: "open".into(),
            source_type: "github".into(),
            source_icon: "github".into(),
            source_url: Some("javascript:alert(1)".into()),
            created_at: "2026-07-01T00:00:00+00:00".into(),
            last_updated_at: "2026-07-01T00:00:00+00:00".into(),
            priority: 90,
        };
        let out = normalize_task(&task, fixed_now(), true);
        assert_eq!(out.title.chars().count(), 200);
        assert!(!out.title.contains('\u{0001}'));
        assert_eq!(out.source_url, None);
        assert_eq!(out.priority, 70);
    }

    #[test]
    fn collect_all_isolates_failures_and_carries_previous_tasks() {
        let mut cfg = Config::default();
        cfg.external_tasks.sources.slack = false;
        let previous = Snapshot {
            version: 1,
            last_collected_at: Some("2026-07-19T00:00:00+00:00".into()),
            sources: IndexMap::from([(
                "chatwork".to_string(),
                SourceHealth {
                    status: "ok".into(),
                    collected_at: Some("2026-07-19T00:00:00+00:00".into()),
                    error: None,
                },
            )]),
            tasks: vec![ExternalTask {
                id: "chatwork-task-1".into(),
                title: "old".into(),
                status: "open".into(),
                source_type: "chatwork".into(),
                source_icon: "chatwork".into(),
                source_url: Some("https://example.test/x".into()),
                created_at: "2026-07-01T00:00:00+00:00".into(),
                last_updated_at: "2026-07-01T00:00:00+00:00".into(),
                priority: 85,
            }],
        };
        let sources = Sources::new()
            .with("github", |_| {
                Err(SourceError::credential_missing("missing gh"))
            })
            .with("chatwork", |_| Err(SourceError::collection_failed("boom")))
            .with("gmail", |_| Ok(vec![]));
        let snapshot = collect_all(&cfg, &previous, fixed_now(), &sources);
        assert_eq!(
            snapshot.sources.keys().cloned().collect::<Vec<_>>(),
            vec!["github", "chatwork", "gmail"]
        );
        assert_eq!(
            snapshot.sources["github"].error.as_deref(),
            Some("credential_missing")
        );
        assert_eq!(snapshot.sources["chatwork"].status, "unavailable");
        assert_eq!(
            snapshot.sources["chatwork"].collected_at.as_deref(),
            Some("2026-07-19T00:00:00+00:00")
        );
        assert_eq!(snapshot.tasks.len(), 1);
        // Carry-over keeps priority (no re-decay) but sanitizes URL/title.
        assert_eq!(snapshot.tasks[0].priority, 85);
    }

    #[test]
    fn store_roundtrip_uses_v1_json_shape_without_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let store = ExternalTaskStore::for_data_dir(dir.path());
        let snapshot = Snapshot {
            version: 1,
            last_collected_at: Some("2026-07-20T12:00:00+00:00".into()),
            sources: IndexMap::from([(
                "github".to_string(),
                SourceHealth {
                    status: "ok".into(),
                    collected_at: Some("2026-07-20T12:00:00+00:00".into()),
                    error: None,
                },
            )]),
            tasks: vec![],
        };
        store.save(&snapshot).unwrap();
        let raw = std::fs::read_to_string(&store.path).unwrap();
        assert!(!raw.ends_with('\n'));
        assert!(raw.contains("\"source_url\": null") || raw.contains("\"tasks\": []"));
        assert_eq!(store.load(), snapshot);
    }
}
