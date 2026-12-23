//! Initiative evaluation, ported from v1
//! `core/anima/initiatives.py:1-475` (ledger fold, evaluate, GitHub helpers)
//! and `server/supervisor/_mgr_scheduler.py:193-253` (enabled-anima iteration
//! and per-anima error isolation).
//!
//! The ledger writer is the `evaluate` append only; `open`/`record_step` are
//! written by heartbeats outside this WP. `load` folds every event type so
//! evaluation sees the same records as v1, including legacy `no_signal`,
//! reviewer (`source == "review"`), step artifacts, and state changes.
//!
//! `gh_issue_state` runs the same `gh api ... --jq ...` command with a 20 s
//! timeout and PATH lookup as v1. `evaluate_initiatives` takes an injectable
//! lookup function and fixed clock provider for deterministic tests.

use crate::rt::paths;
use crate::rt::state::{self, append_jsonl_locked};
use crate::rt::system::JobFn;
use crate::rt::system::orphans::IDENTITY_FILE;
use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const STATES: [&str; 4] = ["open", "waiting", "done", "dropped"];
pub const VERDICTS: [&str; 3] = ["accepted", "ignored", "rejected"];
pub const REVIEW_SOURCE: &str = "review";
pub const MAX_GITHUB_LOOKUPS: usize = 50;

const MAX_TEXT: usize = 500;
const MAX_ARTIFACTS: usize = 20;
const MAX_STEPS_KEPT: usize = 20;
const GITHUB_URL_PATTERN: &str = r"https?://github\.com/([\w.-]+)/([\w.-]+)/(pull|issues)/(\d+)";
const GH_JQ_FILTER: &str =
    "{state: .state, state_reason: .state_reason, merged_at: .pull_request.merged_at}";

static GITHUB_URL_RE: OnceLock<Regex> = OnceLock::new();

/// One step folded into an initiative record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeStep {
    pub ts: String,
    pub step: String,
    pub artifacts: Vec<String>,
}

/// Latest evaluation folded into an initiative record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitiativeEvaluation {
    pub verdict: String,
    pub note: String,
    pub source: String,
    pub by: String,
    pub ts: String,
}

/// Folded record (matches v1 `Initiative` fields and defaults).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Initiative {
    pub id: String,
    pub objective: String,
    pub evidence: String,
    pub trigger: String,
    pub state: String,
    pub next_step: String,
    pub steps: Vec<InitiativeStep>,
    pub artifacts: Vec<String>,
    pub evaluation: Option<InitiativeEvaluation>,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: String,
}

impl Initiative {
    fn new(
        id: String,
        objective: String,
        evidence: String,
        trigger: String,
        next_step: String,
        ts: String,
    ) -> Self {
        Self {
            id,
            objective,
            evidence,
            trigger,
            state: "open".to_string(),
            next_step,
            steps: Vec::new(),
            artifacts: Vec::new(),
            evaluation: None,
            created_at: ts.clone(),
            updated_at: ts,
            closed_at: String::new(),
        }
    }
}

/// Append-only ledger for one anima (`state/initiatives.jsonl`).
#[derive(Debug, Clone)]
pub struct InitiativeLedger {
    path: PathBuf,
    lock_path: PathBuf,
}

impl InitiativeLedger {
    pub fn new(anima_dir: &Path) -> Self {
        let path = anima_dir.join("state").join("initiatives.jsonl");
        let lock_path = path.with_extension("lock");
        Self { path, lock_path }
    }

    /// Port of `_read_events`: missing/unreadable ledger is empty; blank,
    /// invalid JSON, non-object, missing string `id`, and falsy `op` lines are
    /// skipped. Invalid UTF-8 bytes are replaced (Python `errors="replace"`).
    fn read_events(&self) -> Vec<Value> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(err) => {
                eprintln!(
                    "Failed to read initiative ledger {}: {err}",
                    self.path.display()
                );
                return Vec::new();
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut events = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let is_object = value.is_object();
            let has_id = value.get("id").is_some_and(Value::is_string);
            let has_op = value.get("op").is_some_and(py_truthy);
            if is_object && has_id && has_op {
                events.push(value);
            }
        }
        events
    }

    /// Port of `load`: folds all events and never raises.
    pub fn load(&self) -> IndexMap<String, Initiative> {
        fold_events(&self.read_events())
    }

    /// Port of `get`.
    pub fn get(&self, initiative_id: &str) -> Option<Initiative> {
        let mut records = self.load();
        records.shift_remove(initiative_id)
    }

    /// Port of `evaluate(initiative_id, verdict=..., note=..., source=..., by=...)`
    /// with an injected timestamp provider (v1 uses `now_iso()` in `_append`).
    pub fn evaluate_at(
        &self,
        initiative_id: &str,
        verdict: &str,
        note: &str,
        source: &str,
        by: &str,
        now_iso: &str,
    ) -> Result<()> {
        if !VERDICTS.contains(&verdict) {
            bail!("verdict must be one of {}", VERDICTS.join(", "));
        }
        if self.get(initiative_id).is_none() {
            bail!("unknown initiative: {initiative_id}");
        }
        let mut event = Map::new();
        event.insert("ts".to_string(), Value::String(now_iso.to_string()));
        event.insert("op".to_string(), Value::String("evaluate".to_string()));
        event.insert("id".to_string(), Value::String(initiative_id.to_string()));
        event.insert("verdict".to_string(), Value::String(verdict.to_string()));
        event.insert("note".to_string(), Value::String(clip_str(note, 300)));
        event.insert("source".to_string(), Value::String(clip_str(source, 40)));
        event.insert("by".to_string(), Value::String(clip_str(by, 80)));
        let _guard = crate::rt::locks::locked_path(&self.lock_path, true, true, false, false)?;
        append_jsonl_locked(&self.path, Some(&Value::Object(event)), None, false, true)
    }
}

/// GitHub lookup callback signature: `(owner, repo, kind, number) -> state`.
pub type GithubStateLookup = dyn Fn(&str, &str, &str, u64) -> Option<String>;

/// Port of `github_links`: extract unique `(owner, repo, kind, number)` URLs
/// preserving first-seen order.
pub fn github_links(values: &[String]) -> Vec<(String, String, String, u64)> {
    let re = GITHUB_URL_RE
        .get_or_init(|| Regex::new(GITHUB_URL_PATTERN).expect("valid GitHub URL regex"));
    let mut links: Vec<(String, String, String, u64)> = Vec::new();
    for value in values {
        for caps in re.captures_iter(value) {
            let Some(owner) = caps.get(1) else { continue };
            let Some(repo) = caps.get(2) else { continue };
            let Some(kind) = caps.get(3) else { continue };
            let Some(number) = caps.get(4) else { continue };
            let Ok(number) = number.as_str().parse::<u64>() else {
                continue;
            };
            let link = (
                owner.as_str().to_string(),
                repo.as_str().to_string(),
                kind.as_str().to_string(),
                number,
            );
            if !links.contains(&link) {
                links.push(link);
            }
        }
    }
    links
}

/// Port of `gh_issue_state`: find `gh` on PATH and run the same API command.
/// Returns `None` when gh is missing, times out, exits non-zero, or outputs
/// invalid JSON. Empty successful stdout behaves like Python `stdout or "{}"`
/// (parsed as `{}` -> `"open"`).
pub fn gh_issue_state(owner: &str, repo: &str, _kind: &str, number: u64) -> Option<String> {
    let gh = find_in_path("gh")?;
    let endpoint = format!("repos/{owner}/{repo}/issues/{number}");
    let mut child = Command::new(gh)
        .arg("api")
        .arg(&endpoint)
        .arg("--jq")
        .arg(GH_JQ_FILTER)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        let _ = child.wait();
        return None;
    }
    let output = child.wait_with_output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw = if stdout.is_empty() {
        "{}"
    } else {
        stdout.as_ref()
    };
    let data: Value = serde_json::from_str(raw).ok()?;
    if data.get("merged_at").is_some_and(py_truthy) {
        return Some("merged".to_string());
    }
    if data.get("state").and_then(Value::as_str) != Some("closed") {
        return Some("open".to_string());
    }
    let reason = data.get("state_reason").and_then(Value::as_str);
    match reason {
        Some("completed") => Some("closed_completed".to_string()),
        Some("not_planned") => Some("closed_not_planned".to_string()),
        _ => Some("closed".to_string()),
    }
}

/// Port of `verdict_from_github_states`: acceptance wins over rejection.
pub fn verdict_from_github_states(states: &[(String, Option<String>)]) -> Option<&'static str> {
    let mut accepted = false;
    let mut rejected = false;
    for (kind, state) in states {
        let state = state.as_deref();
        if state == Some("merged") || state == Some("closed_completed") {
            accepted = true;
        } else if state == Some("closed_not_planned") || (state == Some("closed") && kind == "pull")
        {
            rejected = true;
        }
    }
    if accepted {
        Some("accepted")
    } else if rejected {
        Some("rejected")
    } else {
        None
    }
}

/// Port of `evaluate_initiatives`: loops folded records in insertion order;
/// reviewer-sourced records stay unchanged; GitHub links are looked up (max
/// `max_github_lookups` total) and a changed verdict appends an evaluate event
/// with note `GitHub`, source `github`, by `""`. Returns counts with v1 key
/// order: `accepted`, `rejected`, `ignored`, `unchanged`.
pub fn evaluate_initiatives(
    anima_dir: &Path,
    github_state: Option<&GithubStateLookup>,
    max_github_lookups: usize,
    now_iso: &dyn Fn() -> String,
) -> Result<IndexMap<String, i64>> {
    let ledger = InitiativeLedger::new(anima_dir);
    let mut counts: IndexMap<String, i64> = IndexMap::new();
    counts.insert("accepted".to_string(), 0);
    counts.insert("rejected".to_string(), 0);
    counts.insert("ignored".to_string(), 0);
    counts.insert("unchanged".to_string(), 0);
    let mut lookups = 0usize;

    for record in ledger.load().values() {
        let evaluation = record.evaluation.as_ref();
        if evaluation.is_some_and(|e| e.source == REVIEW_SOURCE) {
            counts["unchanged"] += 1;
            continue;
        }
        let mut verdict: Option<&'static str> = None;
        let links = github_links(&record.artifacts);
        if !links.is_empty()
            && let Some(lookup) = github_state
        {
            let mut states: Vec<(String, Option<String>)> = Vec::new();
            for (owner, repo, kind, number) in links {
                if lookups >= max_github_lookups {
                    break;
                }
                lookups += 1;
                let state = lookup(&owner, &repo, &kind, number);
                states.push((kind, state));
            }
            verdict = verdict_from_github_states(&states);
        }
        if let Some(v) = verdict
            && evaluation.map(|e| e.verdict.as_str()) != Some(v)
        {
            ledger.evaluate_at(&record.id, v, "GitHub", "github", "", &now_iso())?;
            counts[v] += 1;
            continue;
        }
        counts["unchanged"] += 1;
    }
    Ok(counts)
}

/// Port of `_iter_enabled_animas`: sorted directories with `IDENTITY.md` and
/// `status.json` where `bool(status.get("enabled", True))` is true.
pub fn iter_enabled_animas(animas_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if !animas_dir.exists() {
        return out;
    }
    let mut entries: Vec<PathBuf> = match fs::read_dir(animas_dir) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).collect(),
        Err(err) => {
            eprintln!(
                "Initiative evaluation: failed to list {}: {err}",
                animas_dir.display()
            );
            return out;
        }
    };
    entries.sort();
    for anima_dir in entries {
        if !anima_dir.is_dir() {
            continue;
        }
        if !anima_dir.join(IDENTITY_FILE).exists() {
            continue;
        }
        if !anima_dir.join("status.json").exists() {
            continue;
        }
        let status = state::read_status(&anima_dir);
        let enabled = status.get("enabled").map(py_truthy).unwrap_or(true);
        if enabled {
            let name = anima_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push((name, anima_dir));
        }
    }
    out
}

/// Configured scheduler job for weekly initiative evaluation.
pub fn configured_job(data_dir: &Path) -> JobFn {
    let data_dir = data_dir.to_path_buf();
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || run_configured(&data_dir))
                .await
                .context("initiative evaluation task failed")?
        })
    })
}

fn run_configured(data_dir: &Path) -> Result<()> {
    let animas_dir = paths::animas_dir_in(data_dir);
    let lookup: &GithubStateLookup = &gh_issue_state;
    let now_fn = || state::now_iso();
    for (name, anima_dir) in iter_enabled_animas(&animas_dir) {
        match evaluate_initiatives(&anima_dir, Some(lookup), MAX_GITHUB_LOOKUPS, &now_fn) {
            Ok(counts) => {
                eprintln!(
                    "Initiative evaluation ({name}): accepted={} rejected={} ignored={} unchanged={}",
                    counts.get("accepted").copied().unwrap_or(0),
                    counts.get("rejected").copied().unwrap_or(0),
                    counts.get("ignored").copied().unwrap_or(0),
                    counts.get("unchanged").copied().unwrap_or(0),
                );
            }
            Err(err) => {
                eprintln!("Initiative evaluation failed for {name}: {err:#}");
            }
        }
    }
    Ok(())
}

fn fold_events(events: &[Value]) -> IndexMap<String, Initiative> {
    let mut records: IndexMap<String, Initiative> = IndexMap::new();
    for event in events {
        let Some(op) = event.get("op").and_then(Value::as_str) else {
            continue;
        };
        let Some(iid) = event.get("id").and_then(Value::as_str) else {
            continue;
        };
        let ts = py_str_or_empty(event.get("ts"));
        if op == "open" {
            let record = Initiative::new(
                iid.to_string(),
                clip_value(event.get("objective"), MAX_TEXT),
                clip_value(event.get("evidence"), MAX_TEXT),
                clip_value(event.get("trigger"), MAX_TEXT),
                clip_value(event.get("next_step"), MAX_TEXT),
                ts,
            );
            records.insert(iid.to_string(), record);
            continue;
        }
        let Some(record) = records.get_mut(iid) else {
            continue;
        };
        if op == "evaluate" && event.get("source").and_then(Value::as_str) == Some("no_signal") {
            continue;
        }
        if !ts.is_empty() {
            record.updated_at = ts.clone();
        }
        match op {
            "step" => {
                let artifacts = clean_artifacts(event.get("artifacts"));
                let step = InitiativeStep {
                    ts: ts.clone(),
                    step: clip_value(event.get("step"), MAX_TEXT),
                    artifacts: artifacts.clone(),
                };
                record.steps.push(step);
                if record.steps.len() > MAX_STEPS_KEPT {
                    let excess = record.steps.len() - MAX_STEPS_KEPT;
                    record.steps.drain(0..excess);
                }
                for artifact in artifacts {
                    if !record.artifacts.contains(&artifact) {
                        record.artifacts.push(artifact);
                    }
                }
                if event.get("next_step").is_some_and(|v| !v.is_null()) {
                    record.next_step = clip_value(event.get("next_step"), MAX_TEXT);
                }
                if event.get("trigger").is_some_and(py_truthy) {
                    record.trigger = clip_value(event.get("trigger"), MAX_TEXT);
                }
            }
            "state" => {
                if let Some(state) = event.get("state").and_then(Value::as_str)
                    && STATES.contains(&state)
                {
                    record.state = state.to_string();
                    record.closed_at = if state == "done" || state == "dropped" {
                        ts.clone()
                    } else {
                        String::new()
                    };
                }
            }
            "evaluate" => {
                if let Some(verdict) = event.get("verdict").and_then(Value::as_str)
                    && VERDICTS.contains(&verdict)
                {
                    record.evaluation = Some(InitiativeEvaluation {
                        verdict: verdict.to_string(),
                        note: clip_value(event.get("note"), 300),
                        source: clip_value(event.get("source"), 40),
                        by: clip_value(event.get("by"), 80),
                        ts: ts.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    records
}

fn clip_value(value: Option<&Value>, limit: usize) -> String {
    match value {
        Some(value) if py_truthy(value) => clip_str(&py_str(value), limit),
        _ => String::new(),
    }
}

fn clip_str(value: &str, limit: usize) -> String {
    value.trim().chars().take(limit).collect()
}

fn clean_artifacts(value: Option<&Value>) -> Vec<String> {
    let mut cleaned: Vec<String> = Vec::new();
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                add_artifact(&mut cleaned, item);
            }
        }
        Some(Value::String(text)) => {
            // Python iterates a string character-by-character when passed as values.
            for ch in text.chars() {
                let item = Value::String(ch.to_string());
                add_artifact(&mut cleaned, &item);
            }
        }
        _ => {}
    }
    cleaned.truncate(MAX_ARTIFACTS);
    cleaned
}

fn add_artifact(cleaned: &mut Vec<String>, value: &Value) {
    let text = clip_value(Some(value), 300);
    if !text.is_empty() && !cleaned.contains(&text) {
        cleaned.push(text);
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(value) if py_truthy(value) => py_str(value),
        _ => String::new(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let candidate = dir.join(program);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}
