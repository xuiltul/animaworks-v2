//! GitHub webhook gateway compatible with v1
//! `server/gateways/github_gateway.py`.
//!
//! State lives in `shared/pr-review-dispatch-state.json` (locked through
//! `shared/pr-review-dispatch-state.lock`), notifications are sent through the
//! file Messenger using v1's `github-gateway` sender identity, and PR push
//! notifications are debounced per `repo#number` key.
use anyhow::{Context, Result, anyhow};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

use crate::rt::activity::Clock;
use crate::rt::assets::t;
use crate::rt::board::Board;
use crate::rt::board::util::{py_str, py_truthy};
use crate::rt::config::GitHubWebhookConfig;
use crate::rt::locks::locked_path;
use crate::rt::messenger::{Messenger, SendOptions};
use crate::rt::state::{atomic_write_text, now_local, serialize_json};

pub const STATE_FILENAME: &str = "pr-review-dispatch-state.json";
const FAILING_CI_CONCLUSIONS: [&str; 4] = ["FAILURE", "CANCELLED", "TIMED_OUT", "STARTUP_FAILURE"];
const AI_SYSTEM_NOTE: &str = "_You are interacting with an AI system._";
const REVIEW_RESOLVED_MARKER: &str = "review thread resolved";

/// Injectable sleep used by debounce tasks; tests replace it with an
/// immediately-completing future or a manually released gate.
pub type SleepFn = Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

fn default_sleep() -> SleepFn {
    Arc::new(|duration| Box::pin(tokio::time::sleep(duration)))
}

struct DebounceEntry {
    id: u64,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct DebounceState {
    latest: HashMap<String, u64>,
    handles: HashMap<String, DebounceEntry>,
}

struct DebounceJob {
    key: String,
    action: String,
    sha: String,
    title: String,
    author: String,
    url: String,
    body: String,
}

#[derive(Clone)]
pub struct GitHubWebhookManager {
    config: Arc<Mutex<GitHubWebhookConfig>>,
    shared_dir: Arc<PathBuf>,
    state_file: Arc<PathBuf>,
    clock: Clock,
    sleep: SleepFn,
    debounce: Arc<Mutex<DebounceState>>,
    event_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    next_id: Arc<AtomicU64>,
}

struct NotifyRequest {
    repo: String,
    number: i64,
    sha: String,
    title: String,
    category: String,
    event_label: String,
    author: String,
    url: String,
    body: String,
    item_id: String,
    ci_name: String,
    ci_conclusion: String,
    require_sha: Option<String>,
}

impl NotifyRequest {
    fn key(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }
}

impl GitHubWebhookManager {
    pub fn new(
        config: GitHubWebhookConfig,
        shared_dir: impl Into<PathBuf>,
        state_file: impl Into<PathBuf>,
    ) -> Self {
        Self::with_runtime(
            config,
            shared_dir,
            state_file,
            Arc::new(now_local),
            default_sleep(),
        )
    }

    pub fn with_runtime(
        config: GitHubWebhookConfig,
        shared_dir: impl Into<PathBuf>,
        state_file: impl Into<PathBuf>,
        clock: Clock,
        sleep: SleepFn,
    ) -> Self {
        Self {
            config: Arc::new(Mutex::new(config)),
            shared_dir: Arc::new(shared_dir.into()),
            state_file: Arc::new(state_file.into()),
            clock,
            sleep,
            debounce: Arc::new(Mutex::new(DebounceState::default())),
            event_tasks: Arc::new(Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    fn config(&self) -> GitHubWebhookConfig {
        self.config
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// v1 `GitHubGatewayManager.reload()`: reload the config section from disk.
    pub fn reload(&self) -> Result<()> {
        let data_dir = self
            .shared_dir
            .parent()
            .map(|path| path.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let config = crate::rt::config::load_config(Some(data_dir.as_path()))?;
        *self.config.lock().unwrap_or_else(|err| err.into_inner()) = config.github_webhook;
        Ok(())
    }

    /// Schedule handling in a background task (v1 `dispatch_event`).
    pub fn dispatch_event(&self, event: &str, payload: Value) {
        if !self.config().enabled {
            return;
        }
        let manager = self.clone();
        let event = event.to_string();
        let handle = tokio::spawn(async move {
            if let Err(err) = manager.handle_event(&event, &payload).await {
                eprintln!("github-gateway: event {event} failed: {err:#}");
            }
        });
        let mut tasks = self
            .event_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    /// Cancel pending event and debounce tasks (v1 `GitHubWebhookManager.stop`).
    pub async fn stop(&self) {
        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        {
            let mut state = self
                .debounce
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.latest.clear();
            handles.extend(state.handles.drain().map(|(_, entry)| entry.handle));
        }
        {
            let mut tasks = self
                .event_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            handles.extend(tasks.drain(..));
        }
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Wait for all scheduled debounce tasks. Intended for deterministic tests.
    pub async fn flush_debounce(&self) {
        loop {
            let entries: Vec<(u64, JoinHandle<()>)> = {
                let mut state = self
                    .debounce
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.handles.is_empty() {
                    break;
                }
                state
                    .handles
                    .drain()
                    .map(|(_, entry)| (entry.id, entry.handle))
                    .collect()
            };
            for (_, handle) in entries {
                let _ = handle.await;
            }
        }
    }

    /// Port of v1 `handle_event`.
    pub async fn handle_event(&self, event: &str, payload: &Value) -> Result<()> {
        let config = self.config();
        if !config.enabled {
            return Ok(());
        }
        let payload_obj = payload.as_object();
        let repository = nested_obj(payload_obj, "repository");
        let repo = field_str(repository, "full_name");
        if !config.repos.iter().any(|configured| configured == &repo) {
            return Ok(());
        }
        match event {
            "pull_request" => self.handle_pull_request(&repo, payload),
            "pull_request_review" => self.handle_review(&repo, payload),
            "pull_request_review_comment" | "issue_comment" => {
                self.handle_comment(event, &repo, payload)
            }
            "workflow_run" => self.handle_workflow_run(&repo, payload),
            _ => Ok(()),
        }
    }

    fn handle_pull_request(&self, repo: &str, payload: &Value) -> Result<()> {
        let payload_obj = payload.as_object();
        let pr = nested_obj(payload_obj, "pull_request");
        let action = field_str(payload_obj, "action");
        let number = {
            let pr_number = field_int(pr, "number");
            if pr_number != 0 {
                pr_number
            } else {
                field_int(payload_obj, "number")
            }
        };
        if number == 0 {
            return Ok(());
        }
        let key = format!("{repo}#{number}");
        let sha = field_str(nested_obj(pr, "head"), "sha");
        let title: String = field_str(pr, "title").chars().take(120).collect();
        let url = {
            let raw = field_str(pr, "html_url");
            if raw.is_empty() {
                format!("https://github.com/{repo}/pull/{number}")
            } else {
                raw
            }
        };
        let author = field_str(nested_obj(pr, "user"), "login");
        let body = field_str(pr, "body");

        if action == "closed" {
            self.cancel_debounce(&key);
            self.notify_once(NotifyRequest {
                repo: repo.to_string(),
                number,
                sha,
                title: title.clone(),
                category: "closed".to_string(),
                event_label: "closed".to_string(),
                author: author.clone(),
                url: url.clone(),
                body: body.clone(),
                item_id: String::new(),
                ci_name: String::new(),
                ci_conclusion: String::new(),
                require_sha: None,
            })?;
            self.remove_pr_state(&key)?;
            return Ok(());
        }

        if !matches!(
            action.as_str(),
            "opened" | "synchronize" | "reopened" | "ready_for_review"
        ) {
            return Ok(());
        }
        let draft = pr
            .and_then(|value| value.get("draft"))
            .map(py_truthy)
            .unwrap_or(false);
        if draft && action != "ready_for_review" {
            return Ok(());
        }
        if sha.is_empty() {
            return Ok(());
        }
        self.record_pr_state(&key, &sha, &title)?;
        self.restart_debounce(DebounceJob {
            key,
            action,
            sha,
            title,
            author,
            url,
            body,
        });
        Ok(())
    }

    fn handle_review(&self, repo: &str, payload: &Value) -> Result<()> {
        let payload_obj = payload.as_object();
        let action = field_str(payload_obj, "action");
        if action != "submitted" {
            return Ok(());
        }
        let review = nested_obj(payload_obj, "review");
        let author = field_str(nested_obj(review, "user"), "login");
        let body = field_str(review, "body");
        if self.is_bot(&author) {
            return Ok(());
        }
        if self.should_drop_noise(&author, &body) {
            return Ok(());
        }
        let pr = nested_obj(payload_obj, "pull_request");
        let number = field_int(pr, "number");
        if number == 0 {
            return Ok(());
        }
        let sha = field_str(nested_obj(pr, "head"), "sha");
        let title = field_str(pr, "title");
        let state_word = field_str(review, "state");
        let event_label = format!("review:{state_word}")
            .trim_end_matches(':')
            .to_string();
        let url = field_str(review, "html_url");
        let item_id = field_str(review, "id");
        self.notify_once(NotifyRequest {
            repo: repo.to_string(),
            number,
            sha,
            title,
            category: "review".to_string(),
            event_label,
            author,
            url,
            body,
            item_id,
            ci_name: String::new(),
            ci_conclusion: String::new(),
            require_sha: None,
        })
    }

    fn handle_comment(&self, event: &str, repo: &str, payload: &Value) -> Result<()> {
        let payload_obj = payload.as_object();
        let action = field_str(payload_obj, "action");
        if action != "created" {
            return Ok(());
        }
        let comment = nested_obj(payload_obj, "comment");
        let author = field_str(nested_obj(comment, "user"), "login");
        let body = field_str(comment, "body");
        if self.is_bot(&author) {
            return Ok(());
        }
        if self.should_drop_noise(&author, &body) {
            return Ok(());
        }
        let (number, kind) = if event == "pull_request_review_comment" {
            (
                field_int(nested_obj(payload_obj, "pull_request"), "number"),
                "review-comment",
            )
        } else {
            (
                field_int(nested_obj(payload_obj, "issue"), "number"),
                "issue-comment",
            )
        };
        if number == 0 {
            return Ok(());
        }
        let url = field_str(comment, "html_url");
        let item_id = field_str(comment, "id");
        self.notify_once(NotifyRequest {
            repo: repo.to_string(),
            number,
            sha: String::new(),
            title: String::new(),
            category: "comment".to_string(),
            event_label: kind.to_string(),
            author,
            url,
            body,
            item_id,
            ci_name: String::new(),
            ci_conclusion: String::new(),
            require_sha: None,
        })
    }

    fn handle_workflow_run(&self, repo: &str, payload: &Value) -> Result<()> {
        let payload_obj = payload.as_object();
        let action = field_str(payload_obj, "action");
        let workflow = nested_obj(payload_obj, "workflow_run");
        let conclusion = field_str(workflow, "conclusion").to_uppercase();
        if action != "completed" {
            return Ok(());
        }
        if !FAILING_CI_CONCLUSIONS.contains(&conclusion.as_str()) && conclusion != "SUCCESS" {
            return Ok(());
        }
        let sha = field_str(workflow, "head_sha");
        if sha.is_empty() {
            return Ok(());
        }
        let mut numbers = Vec::new();
        if let Some(prs) = workflow
            .and_then(|w| w.get("pull_requests"))
            .and_then(Value::as_array)
        {
            for pr in prs {
                let pr_obj = pr.as_object();
                let number = field_int(pr_obj, "number");
                if number == 0 {
                    continue;
                }
                let head_sha = field_str(nested_obj(pr_obj, "head"), "sha");
                if head_sha.is_empty() || head_sha == sha {
                    numbers.push(number);
                }
            }
        }
        if numbers.is_empty() {
            return Ok(());
        }
        let name = {
            let raw = field_str(workflow, "name");
            if raw.is_empty() {
                "workflow".to_string()
            } else {
                raw
            }
        };
        let url = field_str(workflow, "html_url");
        let category = if conclusion == "SUCCESS" {
            "ci_success"
        } else {
            "ci"
        };
        for number in numbers {
            self.notify_once(NotifyRequest {
                repo: repo.to_string(),
                number,
                sha: sha.clone(),
                title: String::new(),
                category: category.to_string(),
                event_label: "workflow_run".to_string(),
                author: String::new(),
                url: url.clone(),
                body: String::new(),
                item_id: String::new(),
                ci_name: name.clone(),
                ci_conclusion: conclusion.clone(),
                require_sha: None,
            })?;
        }
        Ok(())
    }

    fn record_pr_state(&self, key: &str, sha: &str, title: &str) -> Result<()> {
        with_locked_state(&self.state_file, |state| {
            let prs = state_prs(state)?;
            let entry = prs.entry(key.to_string()).or_insert_with(|| {
                let mut entry = Map::new();
                entry.insert("notified".to_string(), Value::Object(Map::new()));
                Value::Object(entry)
            });
            let entry = entry
                .as_object_mut()
                .ok_or_else(|| anyhow!("invalid PR state entry for {key}"))?;
            entry.insert("sha".to_string(), Value::String(sha.to_string()));
            entry.insert("title".to_string(), Value::String(title.to_string()));
            Ok(())
        })
    }

    fn remove_pr_state(&self, key: &str) -> Result<()> {
        with_locked_state(&self.state_file, |state| {
            let Some(prs) = state.get_mut("prs") else {
                return Ok(());
            };
            if let Some(prs) = prs.as_object_mut() {
                prs.shift_remove(key);
            }
            Ok(())
        })
    }

    fn notify_once(&self, req: NotifyRequest) -> Result<()> {
        let mut matches = self.waiting_owners(&req.repo, req.number);
        let waiters_only = req.category == "ci_success";
        if waiters_only && matches.is_empty() {
            return Ok(());
        }
        let event_key_opt = with_locked_state(&self.state_file, |state| {
            let prs = state_prs(state)?;
            let entry = prs.entry(req.key()).or_insert_with(|| {
                let mut entry = Map::new();
                entry.insert("notified".to_string(), Value::Object(Map::new()));
                Value::Object(entry)
            });
            let entry = entry
                .as_object_mut()
                .ok_or_else(|| anyhow!("invalid PR state entry for {}", req.key()))?;
            let cur_sha_opt = entry.get("sha").and_then(Value::as_str);
            let cur_sha = cur_sha_opt.unwrap_or("");
            if waiters_only && !cur_sha.is_empty() && cur_sha != req.sha {
                return Ok(None);
            }
            if let Some(require_sha) = &req.require_sha
                && cur_sha_opt != Some(require_sha.as_str())
            {
                return Ok(None);
            }
            let effective_sha = if !req.sha.is_empty() {
                req.sha.clone()
            } else {
                cur_sha.to_string()
            };
            if !req.sha.is_empty() {
                entry.insert("sha".to_string(), Value::String(req.sha.clone()));
            }
            if !req.title.is_empty() {
                entry.insert("title".to_string(), Value::String(req.title.clone()));
            }
            if !entry.contains_key("notified") {
                entry.insert("notified".to_string(), Value::Object(Map::new()));
            }
            let dedup_sha = if effective_sha.is_empty() {
                "-".to_string()
            } else {
                effective_sha
            };
            let slot = if !req.item_id.is_empty() {
                format!("{}:{}", req.category, req.item_id)
            } else {
                req.category.clone()
            };
            let duplicate = {
                let notified = entry
                    .get("notified")
                    .and_then(Value::as_object)
                    .ok_or_else(|| anyhow!("invalid notified state for {}", req.key()))?;
                notified.get(&slot).and_then(Value::as_str) == Some(dedup_sha.as_str())
            };
            if duplicate {
                return Ok(None);
            }
            let short_sha: String = dedup_sha.chars().take(12).collect();
            let event_key = format!("{}:{}:{}", req.key(), slot, short_sha);
            if !waiters_only {
                let entry_title = entry.get("title").and_then(Value::as_str).unwrap_or("");
                let base_title = if !entry_title.is_empty() {
                    entry_title.to_string()
                } else if !req.title.is_empty() {
                    req.title.clone()
                } else {
                    format!("PR #{}", req.number)
                };
                let mut content = self.build_notification(&req, &base_title);
                let dispatcher = self.config().dispatcher_anima.clone();
                if let Some(ids) = matches.shift_remove(&dispatcher)
                    && !ids.is_empty()
                {
                    let ids_json = py_json_dumps_ids(&ids);
                    content.push('\n');
                    content.push_str(&t(
                        "task_wait.pr_change",
                        &[
                            ("pr", &req.key()),
                            ("event", &req.category),
                            ("ids", &ids_json),
                        ],
                    ));
                }
                self.send(&dispatcher, &content, &req.category, &event_key)?;
            }
            let notified = entry
                .get_mut("notified")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| anyhow!("invalid notified state for {}", req.key()))?;
            notified.insert(slot, Value::String(dedup_sha));
            Ok(Some(event_key))
        })?;
        let Some(event_key) = event_key_opt else {
            return Ok(());
        };
        for (owner, ids) in &matches {
            let ids_json = py_json_dumps_ids(ids);
            let hint = t(
                "task_wait.pr_change",
                &[
                    ("pr", &req.key()),
                    ("event", &req.category),
                    ("ids", &ids_json),
                ],
            );
            if let Err(err) = self.send(owner, &hint, &req.category, &event_key) {
                eprintln!("github-gateway: failed to notify waiter {owner}: {err:#}");
            }
        }
        Ok(())
    }

    fn waiting_owners(&self, repo: &str, number: i64) -> IndexMap<String, Vec<String>> {
        let data_dir = self
            .shared_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let board = match Board::open_read_only(data_dir) {
            Ok(board) => board,
            Err(_) => return IndexMap::new(),
        };
        let mut refs = HashSet::new();
        refs.insert(format!("{repo}#{number}").to_lowercase());
        let rows = match board.wait_candidates("external", &refs, None) {
            Ok(rows) => rows,
            Err(_) => return IndexMap::new(),
        };
        if rows.is_empty() {
            return IndexMap::new();
        }
        let animas_dir = data_dir.join("animas");
        let config = self.config();
        let dispatcher = &config.dispatcher_anima;
        let membership = read_anima_company_checked(&animas_dir.join(dispatcher));
        if !membership.0 {
            return IndexMap::new();
        }
        let mut grouped: IndexMap<String, Vec<String>> = IndexMap::new();
        for row in rows {
            let owner = py_str(row.get("anima").unwrap_or(&Value::Null));
            let task_id = py_str(row.get("task_id").unwrap_or(&Value::Null));
            grouped.entry(owner).or_default().push(task_id);
        }
        let mut filtered = IndexMap::new();
        for (name, ids) in grouped {
            if name.is_empty() || name == ".." {
                continue;
            }
            if Path::new(&name).file_name().and_then(|part| part.to_str()) != Some(name.as_str()) {
                continue;
            }
            if read_anima_company_checked(&animas_dir.join(&name)) == membership {
                filtered.insert(name, ids);
            }
        }
        filtered
    }

    fn build_notification(&self, req: &NotifyRequest, title: &str) -> String {
        let excerpt = clean_excerpt(&req.body);
        let ci_line = if req.ci_name.is_empty() {
            String::new()
        } else {
            t(
                "github_gateway.notify_ci_line",
                &[("name", &req.ci_name), ("conclusion", &req.ci_conclusion)],
            )
        };
        let author = if req.author.is_empty() {
            "unknown"
        } else {
            &req.author
        };
        let number = req.number.to_string();
        t(
            "github_gateway.notify",
            &[
                ("repo", &req.repo),
                ("number", &number),
                ("title", title),
                ("event_label", &req.event_label),
                ("author", author),
                ("url", &req.url),
                ("excerpt", &excerpt),
                ("ci_line", &ci_line),
            ],
        )
    }

    fn is_auto_bot(&self, author: &str) -> bool {
        !author.is_empty() && author.to_lowercase().ends_with("[bot]")
    }

    fn should_drop_noise(&self, author: &str, body: &str) -> bool {
        if !self.config().drop_bot_noise {
            return false;
        }
        if !self.is_auto_bot(author) {
            return false;
        }
        if body.trim().is_empty() {
            return true;
        }
        let flat = body.to_lowercase().replace(['\n', '\r'], " ");
        flat.contains(REVIEW_RESOLVED_MARKER)
    }

    fn is_bot(&self, author: &str) -> bool {
        if author.is_empty() {
            return false;
        }
        let login = author.to_lowercase();
        let config = self.config();
        if !config.bot_login.is_empty() && login == config.bot_login.to_lowercase() {
            return true;
        }
        !config.reviewer_login.is_empty() && login == config.reviewer_login.to_lowercase()
    }

    fn send(&self, to: &str, content: &str, kind: &str, key: &str) -> Result<()> {
        let mut meta = Map::new();
        meta.insert(
            "source".to_string(),
            Value::String("github-webhook".to_string()),
        );
        meta.insert("kind".to_string(), Value::String(kind.to_string()));
        meta.insert("key".to_string(), Value::String(key.to_string()));
        let options = SendOptions {
            intent: "report".to_string(),
            source: "system".to_string(),
            meta,
            ..Default::default()
        };
        let messenger = Messenger::with_clock_arc(
            self.shared_dir.as_path(),
            "github-gateway",
            self.clock.clone(),
        )?;
        messenger.send_with(to, content, options)?;
        Ok(())
    }

    fn restart_debounce(&self, job: DebounceJob) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let manager = self.clone();
        let key = job.key.clone();
        let mut state = self
            .debounce
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = state.handles.remove(&key) {
            previous.handle.abort();
        }
        state.latest.insert(key.clone(), id);
        let handle = tokio::spawn(async move {
            manager.run_debounce(job, id).await;
        });
        state.handles.insert(key, DebounceEntry { id, handle });
    }

    fn cancel_debounce(&self, key: &str) {
        let mut state = self
            .debounce
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = state.handles.remove(key) {
            previous.handle.abort();
        }
        state.latest.remove(key);
    }

    async fn run_debounce(&self, job: DebounceJob, id: u64) {
        let delay = Duration::from_secs_f64(self.config().quiet_seconds.max(0.0));
        (self.sleep)(delay).await;
        let key = job.key;
        let current = {
            let state = self
                .debounce
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.latest.get(&key) == Some(&id)
        };
        if current
            && let Some((repo, number_str)) = key.rsplit_once('#')
            && let Ok(number) = number_str.parse::<i64>()
        {
            let sha = job.sha.clone();
            let request = NotifyRequest {
                repo: repo.to_string(),
                number,
                sha: sha.clone(),
                title: job.title,
                category: "push".to_string(),
                event_label: job.action,
                author: job.author,
                url: job.url,
                body: job.body,
                item_id: String::new(),
                ci_name: String::new(),
                ci_conclusion: String::new(),
                require_sha: Some(sha),
            };
            if let Err(err) = self.notify_once(request) {
                eprintln!("github-gateway: debounce notify {key} failed: {err:#}");
            }
        }
        let mut state = self
            .debounce
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.latest.get(&key) == Some(&id) {
            state.latest.remove(&key);
        }
        if state.handles.get(&key).is_some_and(|entry| entry.id == id) {
            state.handles.remove(&key);
        }
    }
}

fn state_prs(state: &mut Map<String, Value>) -> Result<&mut Map<String, Value>> {
    let prs = state
        .entry("prs".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    prs.as_object_mut()
        .ok_or_else(|| anyhow!("state 'prs' is not an object"))
}

fn load_state(state_file: &Path) -> Result<Map<String, Value>> {
    let value = match std::fs::read_to_string(state_file) {
        Ok(text) => {
            if text.trim().is_empty() {
                Value::Object(Map::new())
            } else {
                match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(_) => Value::Object(Map::new()),
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("read state {}", state_file.display()));
        }
    };
    let mut state = match value {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if !state.contains_key("prs") {
        state.insert("prs".to_string(), Value::Object(Map::new()));
    }
    Ok(state)
}

fn save_state(state_file: &Path, state: &Map<String, Value>) -> Result<()> {
    let value = Value::Object(state.clone());
    let mut text = serialize_json(&value, Some(1), false);
    text.push('\n');
    atomic_write_text(state_file, &text, Some(0o600), false)
        .with_context(|| format!("write state {}", state_file.display()))
}

fn with_locked_state<T>(
    state_file: &Path,
    action: impl FnOnce(&mut Map<String, Value>) -> Result<T>,
) -> Result<T> {
    let lock_path = state_file.with_extension("lock");
    let _guard = locked_path(&lock_path, true, true, false, false)?;
    let mut state = load_state(state_file)?;
    let result = action(&mut state)?;
    save_state(state_file, &state)?;
    Ok(result)
}

fn nested_obj<'a>(
    parent: Option<&'a Map<String, Value>>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    parent
        .and_then(|value| value.get(key))
        .filter(|value| py_truthy(value))
        .and_then(Value::as_object)
}

fn py_or_str_value(value: Option<&Value>) -> String {
    match value {
        Some(value) if py_truthy(value) => match value {
            Value::String(text) => text.clone(),
            other => py_str(other),
        },
        _ => String::new(),
    }
}

fn field_str(obj: Option<&Map<String, Value>>, key: &str) -> String {
    py_or_str_value(obj.and_then(|map| map.get(key)))
}

fn field_int(obj: Option<&Map<String, Value>>, key: &str) -> i64 {
    let value = obj.and_then(|map| map.get(key));
    match value {
        Some(value) if py_truthy(value) => py_int(value),
        _ => 0,
    }
}

fn py_int(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float.trunc() as i64))
            .unwrap_or(0),
        Value::String(text) => {
            let trimmed = text.trim();
            trimmed
                .parse::<i64>()
                .ok()
                .or_else(|| {
                    trimmed
                        .parse::<f64>()
                        .ok()
                        .map(|float| float.trunc() as i64)
                })
                .unwrap_or(0)
        }
        Value::Bool(true) => 1,
        Value::Bool(false) => 0,
        _ => 0,
    }
}

pub(super) fn py_json_dumps_ids(ids: &[String]) -> String {
    let parts: Vec<String> = ids.iter().map(|id| py_json_string_ascii(id)).collect();
    format!("[{}]", parts.join(", "))
}

/// Python `json.dumps(str, ensure_ascii=True)` string literal.
fn py_json_string_ascii(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
    out
}

fn clean_excerpt(body: &str) -> String {
    static COMMENT_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?s)<!--.*?-->").expect("valid regex"));
    let without_comments = COMMENT_RE.replace_all(body, "");
    let kept: Vec<&str> = without_comments
        .lines()
        .filter(|line| !line.contains(AI_SYSTEM_NOTE))
        .collect();
    let joined = kept.join("\n");
    let trimmed = joined.trim();
    trimmed.chars().take(500).collect()
}

/// Port of v1 `read_anima_company_checked` (`core/config/anima_registry.py`).
fn read_anima_company_checked(anima_dir: &Path) -> (bool, Option<String>) {
    if !anima_dir.is_dir() {
        return (false, None);
    }
    let status_path = anima_dir.join("status.json");
    if !status_path.is_file() {
        return (false, None);
    }
    let text = match std::fs::read_to_string(&status_path) {
        Ok(text) => text,
        Err(_) => return (false, None),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return (false, None),
    };
    let Some(map) = value.as_object() else {
        return (false, None);
    };
    let Some(company) = map.get("company") else {
        return (true, None);
    };
    match company {
        Value::String(raw) => {
            let trimmed = raw.trim();
            (
                true,
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                },
            )
        }
        _ => (true, None),
    }
}
