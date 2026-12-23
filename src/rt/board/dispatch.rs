//! v1 task update dispatch (`core/tasks/dispatch.py:77-248`). Persists status,
//! resume, waiting_for and scope-note updates inside one transaction. Host
//! notification side effects (`board_actions.notify_*`) are outside this layer.
use crate::rt::board::actions::{notify_task_delegator, notify_task_owner};
use crate::rt::board::entry::TaskEntry;
use crate::rt::board::queue::TaskQueueManager;
use crate::rt::board::view::py_repr;
use crate::rt::board::waits::normalize_waiting_for;
use anyhow::{Result, bail};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;

/// v1 `is_task_permission_error` (`dispatch.py:51-74`): proxy only permission
/// denial, never lock contention or malformed SQL.
pub fn is_task_permission_error(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && matches!(io.raw_os_error(), Some(1) | Some(13) | Some(30))
        {
            return true;
        }
        if let Some(sqlite) = cause.downcast_ref::<rusqlite::Error>()
            && let rusqlite::Error::SqliteFailure(err, _) = sqlite
        {
            let denied = matches!(
                err.code,
                rusqlite::ErrorCode::ReadOnly
                    | rusqlite::ErrorCode::PermissionDenied
                    | rusqlite::ErrorCode::CannotOpen
            );
            let text = sqlite.to_string().to_lowercase();
            let denied_text = [
                "readonly",
                "read-only",
                "permission denied",
                "access denied",
                "operation not permitted",
            ]
            .iter()
            .any(|needle| text.contains(needle));
            if denied && denied_text {
                return true;
            }
        }
    }
    false
}

/// Storage-read fallback trigger. v1 classifies normal permission denials via
/// `is_task_permission_error`; Rust additionally treats SQLite's canonical
/// CANTOPEN message ("unable to open database file") as a denied read so
/// sandbox/FUSE permission errors still reach the host GET fallback.
pub fn is_task_storage_unavailable(error: &anyhow::Error) -> bool {
    if is_task_permission_error(error) {
        return true;
    }
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::CannotOpen
                    && cause
                        .to_string()
                        .to_lowercase()
                        .contains("unable to open database file")
        )
    })
}

/// Validation failure raised by task publication (v1 `ValueError`).
#[derive(Debug, Clone)]
pub struct ValidationError(pub String);

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationError {}

fn validation(message: impl Into<String>) -> anyhow::Error {
    ValidationError(message.into()).into()
}

pub fn data_dir_for_anima(anima_dir: &Path) -> std::path::PathBuf {
    let db_path = crate::rt::board::util::task_database_path(anima_dir);
    db_path
        .parent()
        .and_then(|shared| shared.parent())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

pub(crate) fn validate_model_override(
    data_dir: &Path,
    anima_name: &str,
    requested: &str,
) -> Option<String> {
    crate::web_chat::validate_chat_model(data_dir, anima_name, Some(requested))
}

/// v1 `validate_task_payloads` (`dispatch.py:285-364`).
pub fn validate_task_payloads(
    anima_dir: &Path,
    payloads: &[Value],
    known_ids: Option<&HashSet<String>>,
    check_dependencies: bool,
) -> Result<Vec<Value>> {
    if payloads.is_empty() {
        return Err(validation("At least one task is required"));
    }
    let anima_name = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let data_dir = data_dir_for_anima(anima_dir);
    let mut prepared = Vec::new();
    for raw in payloads {
        let Some(payload) = raw.as_object() else {
            return Err(validation("Each task must be an object"));
        };
        let resume = payload.get("resume").and_then(Value::as_bool) == Some(true);
        let fields: &[&str] = if resume {
            &["task_id"]
        } else {
            &["task_id", "title", "description"]
        };
        for field in fields {
            let ok = payload
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !ok {
                return Err(validation(format!("Task missing required field: {field}")));
            }
        }
        let task_id = payload.get("task_id").and_then(Value::as_str).unwrap_or("");
        if !valid_task_id(task_id) {
            return Err(validation("Invalid task_id"));
        }
        if let Some(resume_value) = payload.get("resume")
            && !resume_value.is_boolean()
        {
            return Err(validation("resume must be a boolean"));
        }
        if resume {
            if payload.len() != 2
                || !payload.contains_key("task_id")
                || !payload.contains_key("resume")
            {
                return Err(validation(
                    "Resume accepts only task_id and resume; saved execution input is immutable",
                ));
            }
            prepared.push(Value::Object(payload.clone()));
            continue;
        }
        let mut task = payload.clone();
        if let Some(waiting) = task.get("waiting_for").cloned() {
            let wait = normalize_waiting_for(&waiting, Some("pending"))?;
            if let Some(until) = wait.get("until").and_then(Value::as_str) {
                let has_tz = until.ends_with('Z')
                    || until
                        .get(10..)
                        .is_some_and(|rest| rest.contains('+') || rest.contains('-'));
                if !has_tz {
                    return Err(validation("Use a future waiting_for.until with a timezone"));
                }
                let parsed = crate::rt::state::parse_iso_aware(until)
                    .ok_or_else(|| validation("Use a future waiting_for.until with a timezone"))?;
                if parsed <= chrono::Utc::now().fixed_offset() {
                    return Err(validation("Use a future waiting_for.until with a timezone"));
                }
            }
            if wait.get("kind").and_then(Value::as_str) == Some("task")
                && wait.get("ref").and_then(Value::as_str) == Some(task_id)
            {
                return Err(validation("A task cannot wait for itself"));
            }
            task.insert("waiting_for".into(), wait);
        }
        if !task.contains_key("task_type") {
            task.insert("task_type".into(), Value::String("llm".into()));
        }
        if task.get("task_type").and_then(Value::as_str) != Some("llm") {
            return Err(validation(
                "Only LLM tasks can be published through this endpoint",
            ));
        }
        let model = match task.get("model") {
            None => "",
            Some(Value::String(value)) => value.as_str(),
            Some(_) => return Err(validation("Task model must be a string")),
        };
        if let Some(error) = validate_model_override(&data_dir, anima_name, model) {
            let hint =
                crate::rt::assets::t("tooling.model_list_hint", &[("error", error.as_str())]);
            return Err(validation(format!("Task {task_id}: {hint}")));
        }
        if task.contains_key("workspace") && !task.contains_key("working_directory") {
            task.insert("working_directory".into(), Value::String(String::new()));
        }
        let wd_truthy = task
            .get("working_directory")
            .is_some_and(crate::rt::board::util::py_truthy);
        let workspace = if wd_truthy {
            task.get("working_directory").cloned()
        } else {
            task.shift_remove("workspace")
        };
        let workspace_text = workspace
            .as_ref()
            .map(crate::rt::board::util::py_str)
            .unwrap_or_default();
        if !workspace_text.is_empty() {
            let resolved = resolve_workspace_with_config(&data_dir, &workspace_text)?;
            task.insert(
                "working_directory".into(),
                Value::String(resolved.to_string_lossy().to_string()),
            );
        }
        let deps_ok = match task.get("depends_on") {
            None => true,
            Some(Value::Array(items)) => items.iter().all(Value::is_string),
            Some(_) => false,
        };
        if !deps_ok {
            return Err(validation("depends_on must be a list of task IDs"));
        }
        prepared.push(Value::Object(task));
    }
    validate_task_dependencies(&prepared, known_ids, check_dependencies)?;
    Ok(prepared)
}

fn valid_task_id(task_id: &str) -> bool {
    let mut chars = task_id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    if rest.len() > 199 {
        return false;
    }
    rest.iter()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '#' | '-'))
}

pub(crate) fn resolve_workspace_with_config(
    data_dir: &Path,
    alias: &str,
) -> Result<std::path::PathBuf> {
    if alias.trim().is_empty() {
        return Err(validation(crate::rt::assets::t(
            "workspace.not_found",
            &[("alias", "(empty)")],
        )));
    }
    let config = crate::rt::prompt_inputs::config::Config::load(data_dir);
    let registry: Vec<(String, String)> = config
        .at(&["workspaces"])
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let qualified =
        |reg_alias: &str, reg_path: &str| format!("{reg_alias}#{}", workspace_hash(reg_path));
    let ensure_dir = |reg_path: &str| -> Result<std::path::PathBuf> {
        let path = std::path::PathBuf::from(reg_path);
        if !path.is_dir() {
            return Err(validation(crate::rt::assets::t(
                "workspace.dir_not_found",
                &[("path", reg_path)],
            )));
        }
        Ok(path)
    };
    if let Some((alias_part, hash_part)) = alias.rsplit_once('#') {
        for (reg_alias, reg_path) in &registry {
            if reg_alias == alias_part && workspace_hash(reg_path) == hash_part {
                return ensure_dir(reg_path);
            }
        }
    }
    if let Some((_, reg_path)) = registry.iter().find(|(name, _)| name == alias) {
        return ensure_dir(reg_path);
    }
    let norm = |s: &str| -> String {
        s.chars()
            .filter_map(|c| {
                if c.is_alphanumeric() {
                    Some(c.to_lowercase().collect::<String>())
                } else {
                    None
                }
            })
            .collect()
    };
    let needle = norm(alias);
    if !needle.is_empty() {
        let norm_matches: Vec<&(String, String)> = registry
            .iter()
            .filter(|(name, _)| norm(name) == needle)
            .collect();
        if norm_matches.len() == 1 {
            return ensure_dir(&norm_matches[0].1);
        }
        if norm_matches.len() > 1 {
            let all_ws = if registry.is_empty() {
                "(none)".to_string()
            } else {
                registry
                    .iter()
                    .map(|(name, path)| qualified(name, path))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(validation(crate::rt::assets::t(
                "workspace.not_found_with_list",
                &[("alias", alias), ("available", all_ws.as_str())],
            )));
        }
    }
    for (_, reg_path) in &registry {
        if workspace_hash(reg_path) == alias {
            return ensure_dir(reg_path);
        }
    }
    let expanded = if let Some(rest) = alias.strip_prefix("~/") {
        std::env::var("HOME")
            .ok()
            .map(|home| std::path::PathBuf::from(home).join(rest))
            .unwrap_or_else(|| std::path::PathBuf::from(alias))
    } else {
        std::path::PathBuf::from(alias)
    };
    if expanded.is_absolute() && expanded.is_dir() {
        return expanded.canonicalize().or(Ok(expanded));
    }
    let mut candidates: Vec<(f64, String)> = Vec::new();
    for (reg_alias, reg_path) in &registry {
        let ratio = sequence_ratio(&alias.to_lowercase(), &reg_alias.to_lowercase());
        if ratio >= 0.5 {
            candidates.push((ratio, qualified(reg_alias, reg_path)));
        }
    }
    candidates.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let all_ws = if registry.is_empty() {
        "(none)".to_string()
    } else {
        registry
            .iter()
            .map(|(name, path)| qualified(name, path))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !candidates.is_empty() {
        let suggestions = candidates
            .iter()
            .take(3)
            .map(|(_, qa)| qa.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(validation(crate::rt::assets::t(
            "workspace.not_found_with_suggestions",
            &[
                ("alias", alias),
                ("suggestions", suggestions.as_str()),
                ("available", all_ws.as_str()),
            ],
        )));
    }
    Err(validation(crate::rt::assets::t(
        "workspace.not_found_with_list",
        &[("alias", alias), ("available", all_ws.as_str())],
    )))
}

/// SequenceMatcher.ratio approximation using matching blocks.
fn sequence_ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    fn matching(a: &[char], b: &[char]) -> usize {
        let mut best = (0usize, 0usize, 0usize);
        for i in 0..a.len() {
            for j in 0..b.len() {
                let mut k = 0usize;
                while i + k < a.len() && j + k < b.len() && a[i + k] == b[j + k] {
                    k += 1;
                }
                if k > best.0 {
                    best = (k, i, j);
                }
            }
        }
        if best.0 == 0 {
            return 0;
        }
        let (len, i, j) = best;
        len + matching(&a[..i], &b[..j]) + matching(&a[i + len..], &b[j + len..])
    }
    let matched = matching(&a, &b);
    (2.0 * matched as f64) / ((a.len() + b.len()) as f64)
}

fn workspace_hash(path: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(path.as_bytes());
    let digest = h.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..8].to_string()
}

/// v1 `_validate_task_dependencies` (`dispatch.py:366-386`).
pub fn validate_task_dependencies(
    prepared: &[Value],
    known_ids: Option<&HashSet<String>>,
    check_membership: bool,
) -> Result<()> {
    let mut ids: HashSet<String> = HashSet::new();
    for task in prepared {
        let Some(obj) = task.as_object() else {
            continue;
        };
        let Some(task_id) = obj.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        if !ids.insert(task_id.to_string()) {
            return Err(validation("Duplicate task_id found in batch"));
        }
    }
    for task in prepared {
        let Some(obj) = task.as_object() else {
            continue;
        };
        let task_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
        if check_membership {
            let deps = obj
                .get("depends_on")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for dep in deps {
                let dep = dep.as_str().unwrap_or("");
                let known = ids.contains(dep) || known_ids.is_some_and(|known| known.contains(dep));
                if !known {
                    return Err(validation(format!(
                        "Task '{task_id}' depends on unknown task_id"
                    )));
                }
            }
        }
    }
    let mut tasks: Vec<(String, Vec<String>)> = Vec::new();
    for task in prepared {
        let Some(obj) = task.as_object() else {
            continue;
        };
        let task_id = obj
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let deps: Vec<String> = obj
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|dep| ids.contains(*dep))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        tasks.push((task_id, deps));
    }
    let order: Vec<String> = tasks.iter().map(|(id, _)| id.clone()).collect();
    let mut in_degree: HashMap<String, usize> = order.iter().map(|id| (id.clone(), 0)).collect();
    for (id, deps) in &tasks {
        for dep in deps {
            if in_degree.contains_key(dep) {
                *in_degree.get_mut(id).unwrap() += 1;
            }
        }
    }
    let mut queue: VecDeque<String> = order
        .iter()
        .filter(|id| in_degree.get(*id) == Some(&0))
        .cloned()
        .collect();
    let mut sorted = 0usize;
    while let Some(id) = queue.pop_front() {
        sorted += 1;
        for (other_id, deps) in &tasks {
            if deps.iter().any(|dep| dep == &id) {
                let degree = in_degree.get_mut(other_id).unwrap();
                *degree = degree.saturating_sub(1);
                if *degree == 0 {
                    queue.push_back(other_id.clone());
                }
            }
        }
    }
    if sorted != tasks.len() {
        return Err(validation("Cycle detected in task dependencies"));
    }
    Ok(())
}

/// v1 `publish_tasks` (`dispatch.py:375-460`).
pub fn publish_tasks(
    manager: &TaskQueueManager,
    payloads: &[Value],
    source: &str,
    meta: Option<&Map<String, Value>>,
) -> Result<Vec<TaskEntry>> {
    let prepared = validate_task_payloads(&manager.anima_dir, payloads, None, false)?;
    if source != "human" && source != "anima" {
        return Err(validation("Invalid task source"));
    }
    let anima = manager
        .anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let store = &manager.store;
    let mut required: HashSet<String> = HashSet::new();
    for payload in &prepared {
        let obj = payload.as_object().unwrap();
        if obj.get("resume").and_then(Value::as_bool) == Some(true)
            && let Some(task_id) = obj.get("task_id").and_then(Value::as_str)
        {
            required.insert(task_id.to_string());
        }
        if let Some(Value::Array(deps)) = obj.get("depends_on") {
            for dep in deps {
                if let Some(dep) = dep.as_str() {
                    required.insert(dep.to_string());
                }
            }
        }
    }
    let mut existing: HashMap<String, TaskEntry> = HashMap::new();
    for task_id in &required {
        if let Some(task) = store.get(&anima, task_id, true)? {
            existing.insert(task_id.clone(), task);
        }
    }
    let mut originals: HashMap<String, Value> = HashMap::new();
    for payload in &prepared {
        let obj = payload.as_object().unwrap();
        if obj.get("resume").and_then(Value::as_bool) == Some(true) {
            let task_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
            let original = store.get_input(&anima, task_id)?;
            let previous = existing.get(task_id);
            if previous.is_none() {
                return Err(validation(format!("Task not found: {task_id}")));
            }
            let Some(original) = original else {
                return Err(validation(format!(
                    "Task has no saved execution input: {task_id}"
                )));
            };
            if previous.is_some_and(|prev| prev.status != "pending") {
                return Err(validation(
                    "Only an ended pending task may be resumed. \
                     A cancelled or done task can be reopened with \
                     update_task(status='pending', resume=true).",
                ));
            }
            validate_task_payloads(
                &manager.anima_dir,
                std::slice::from_ref(&original),
                None,
                false,
            )?;
            if let Some(Value::Array(deps)) = original.get("depends_on") {
                for dep in deps {
                    if let Some(dep) = dep.as_str()
                        && !existing.contains_key(dep)
                        && let Some(task) = store.get(&anima, dep, true)?
                    {
                        existing.insert(dep.to_string(), task);
                    }
                }
            }
            originals.insert(task_id.to_string(), original);
        }
    }
    let known_ids: HashSet<String> = existing.keys().cloned().collect();
    let prepared_for_deps: Vec<Value> = prepared
        .iter()
        .map(|payload| {
            let obj = payload.as_object().unwrap();
            if obj.get("resume").and_then(Value::as_bool) == Some(true)
                && let Some(task_id) = obj.get("task_id").and_then(Value::as_str)
                && let Some(original) = originals.get(task_id)
            {
                original.clone()
            } else {
                payload.clone()
            }
        })
        .collect();
    validate_task_dependencies(&prepared_for_deps, Some(&known_ids), true)?;
    let mut entries = Vec::new();
    for payload in &prepared {
        let obj = payload.as_object().unwrap();
        let task_id = obj.get("task_id").and_then(Value::as_str).unwrap_or("");
        if obj.get("resume").and_then(Value::as_bool) == Some(true) {
            let previous = existing
                .get(task_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{task_id}"))?;
            let original = originals
                .get(task_id)
                .ok_or_else(|| anyhow::anyhow!("{task_id}"))?;
            let original_map = original.as_object().cloned().unwrap_or_default();
            store.submit(&anima, previous, &original_map, true)?;
            let resumed = store
                .get(&anima, task_id, true)?
                .ok_or_else(|| anyhow::anyhow!("{task_id}"))?;
            entries.push(resumed);
            continue;
        }
        let mut execution = obj.clone();
        let wait = execution.shift_remove("waiting_for");
        let mut task_meta = meta.cloned().unwrap_or_default();
        if let Some(wait) = wait
            && crate::rt::board::util::py_truthy(&wait)
        {
            task_meta.insert("waiting_for".into(), wait);
        }
        for key in ["model", "batch_id", "depends_on", "parallel"] {
            if let Some(value) = obj.get(key) {
                task_meta.insert(key.to_string(), value.clone());
            }
        }
        let published = manager.submit(&execution, source, Some(&task_meta), false)?;
        entries.push(published);
    }
    Ok(entries)
}

/// v1 `DelegationResult` (`dispatch.py:462-467`).
#[derive(Debug, Clone)]
pub struct DelegationResult {
    pub task_id: String,
    pub status: String,
    pub deduplicated: bool,
    pub via_host: bool,
}

/// v1 `publish_delegation` (`dispatch.py:470-547`) without host fallback.
pub fn publish_delegation(
    target_manager: &TaskQueueManager,
    payload: &Value,
    delegator: &str,
    tracking_task_id: &str,
) -> Result<DelegationResult> {
    let prepared = validate_task_payloads(
        &target_manager.anima_dir,
        std::slice::from_ref(payload),
        None,
        true,
    )?;
    let mut prepared_map = prepared
        .into_iter()
        .next()
        .and_then(|value| value.as_object().cloned())
        .ok_or_else(|| anyhow::anyhow!("invalid task payload"))?;
    if !prepared_map.contains_key("relay_chain") {
        prepared_map.insert(
            "relay_chain".into(),
            Value::Array(vec![Value::String(delegator.to_string())]),
        );
    }
    let prepared_value = Value::Object(prepared_map.clone());
    let subject = prepared_map
        .get("subject")
        .map(crate::rt::board::util::py_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let version = prepared_map
        .get("version")
        .map(crate::rt::board::util::py_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let target_name = target_manager
        .anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let prepared_task_id = prepared_map
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !subject.is_empty()
        && let Some((task_id, status)) = target_manager.store.active_delegation_key(
            delegator,
            &target_name,
            &subject,
            &version,
        )?
    {
        return Ok(DelegationResult {
            task_id,
            status,
            deduplicated: true,
            via_host: false,
        });
    }
    let model = payload
        .get("model")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let mut submit_meta = Map::new();
    submit_meta.insert("model".into(), model);
    target_manager.submit(&prepared_map, "anima", Some(&submit_meta), false)?;
    target_manager
        .store
        .alias(delegator, tracking_task_id, &target_name, &prepared_task_id)?;
    if !subject.is_empty() {
        target_manager.store.remember_delegation_key(
            delegator,
            &target_name,
            &subject,
            &version,
            &target_name,
            &prepared_task_id,
        )?;
    }
    let _ = prepared_value;
    Ok(DelegationResult {
        task_id: prepared_task_id,
        status: "pending".into(),
        deduplicated: false,
        via_host: false,
    })
}

/// v1 `update_task` (`dispatch.py:77-151`).
#[allow(clippy::too_many_arguments)]
pub fn update_task(
    manager: &TaskQueueManager,
    task_id: &str,
    status: Option<&str>,
    summary: Option<&str>,
    result: Option<&str>,
    resume: bool,
    waiting_for: Option<&Value>,
    scope_note: Option<&str>,
) -> Result<Option<TaskEntry>> {
    let summary = if result.is_some() { result } else { summary };
    let mut meta = Map::new();
    if status == Some("done") {
        meta.insert(
            "completed_by".into(),
            Value::String("agent_declaration".into()),
        );
        meta.insert("declared_at".into(), Value::String(manager.store.now_iso()));
        if let Some(summary) = summary {
            meta.insert("result_note".into(), Value::String(summary.to_string()));
        }
    }
    let meta_patch = if meta.is_empty() { None } else { Some(&meta) };
    persist_task_update(
        manager,
        task_id,
        status,
        summary,
        resume,
        meta_patch,
        waiting_for,
        scope_note,
    )
}

/// v1 `persist_task_update` (`dispatch.py:153-248`).
#[allow(clippy::too_many_arguments)]
pub fn persist_task_update(
    manager: &TaskQueueManager,
    task_id: &str,
    status: Option<&str>,
    summary: Option<&str>,
    resume: bool,
    meta_patch: Option<&Map<String, Value>>,
    waiting_for: Option<&Value>,
    scope_note: Option<&str>,
) -> Result<Option<TaskEntry>> {
    let actor = manager
        .anima_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    if status.is_none() && scope_note.is_none() {
        return Err(validation(
            "status is required unless scope_note is provided",
        ));
    }
    let normalized_wait = match waiting_for {
        Some(waiting_for) => Some(
            normalize_waiting_for(waiting_for, status)
                .map_err(|err| validation(err.to_string()))?,
        ),
        None => None,
    };
    let note = match scope_note {
        Some(scope_note) => {
            let trimmed = scope_note.trim();
            if trimmed.is_empty() {
                return Err(validation("scope_note must be a non-empty string"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let (entry, delegated_target) = manager.store.with_write(|db, logs| {
        if let Some(status) = status {
            if resume && status != "pending" {
                return Err(validation("resume requires status='pending'"));
            }
            if status == "blocked" || status == "failed" {
                return Err(validation(format!(
                    "Status {} was retired: use 'cancelled' and message the requester with the reason.",
                    py_repr(&Value::String(status.into()))
                )));
            }
            if status == "in_progress" {
                return Err(validation(
                    "status 'in_progress' is written only by the running TaskExec. \
                     To (re)start a task, submit it with the submit_tasks tool. \
                     To close it, use --status done or cancelled.",
                ));
            }
            if !["pending", "delegated", "done", "cancelled"].contains(&status) {
                return Err(validation(format!("Invalid task update status: {status}")));
            }
        }
        let mut patch = meta_patch.cloned().unwrap_or_default();
        if let Some(note) = &note {
            let current = manager.store.lookup(db, &actor, task_id, true)?.0;
            let Some(current) = current else {
                return Ok((None, None));
            };
            if let Some((owner, _)) = manager.store.alias_target_conn(db, &actor, task_id)? {
                bail!("Task is owned by {owner}");
            }
            let mut updated_notes = match current.meta.get("scope_notes") {
                Some(Value::Array(items)) => items.clone(),
                _ => Vec::new(),
            };
            let mut note_entry = Map::new();
            note_entry.insert("note".into(), Value::String(note.clone()));
            note_entry.insert(
                "at".into(),
                Value::String(manager.store.now_iso()),
            );
            updated_notes.push(Value::Object(note_entry));
            patch.insert("scope_notes".into(), Value::Array(updated_notes));
        }
        if let Some(normalized_wait) = &normalized_wait
            && !resume {
                patch.insert("waiting_for".into(), normalized_wait.clone());
            }
        let patch_opt = if patch.is_empty() { None } else { Some(&patch) };
        let mut entry =
            manager.update_conn(db, logs, task_id, status, summary, patch_opt)?;
        if entry.is_none() {
            return Ok((None, None));
        }
        if resume {
            entry = Some(
                manager
                    .store
                    .resume_conn(db, logs, &actor, task_id)?,
            );
        }
        if let Some(normalized_wait) = &normalized_wait {
            if resume {
                let mut meta = Map::new();
                meta.insert("waiting_for".into(), normalized_wait.clone());
                let updated =
                    manager.update_meta_conn(db, logs, task_id, &meta, None)?;
                if updated.is_none() {
                    return Ok((None, None));
                }
                entry = updated;
            }
            let Some(current) = &entry else {
                return Ok((None, None));
            };
            let resolved_task_id = current.task_id.clone();
            manager.store.set_waiting_for_conn(
                db,
                &actor,
                &resolved_task_id,
                normalized_wait,
                logs,
            )?;
            // A completed dependency may already have woken the waiter.
            if normalized_wait
                .get("kind")
                .and_then(Value::as_str)
                == Some("task")
            {
                entry = manager.store.lookup(db, &actor, task_id, true)?.0;
            }
        }
        let mut delegated_target = None;
        if status == Some("cancelled") {
            delegated_target =
                manager.store.alias_target_conn(db, &actor, task_id)?;
        }
        Ok((entry, delegated_target))
    })?;
    if let Some(entry) = &entry {
        let shared_dir = manager
            .store
            .database_path()
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let animas_dir = manager
            .anima_dir
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();
        let ts = manager.store.now_iso();
        if let Some(note) = &note {
            let payload = manager.store.get_input(&actor, task_id)?;
            let raw_requester = payload.as_ref().and_then(|value| value.get("reply_to"));
            let requester = match raw_requester {
                Some(Value::Object(map)) => map
                    .get("name")
                    .map(crate::rt::board::util::py_str)
                    .unwrap_or_default(),
                Some(value) => crate::rt::board::util::py_str(value),
                None => String::new(),
            };
            if !requester.is_empty() && requester != actor {
                let title = if entry.summary.is_empty() {
                    task_id.to_string()
                } else {
                    entry.summary.clone()
                };
                let content = crate::rt::assets::t(
                    "task_update.scope_note_notify",
                    &[
                        ("owner", actor.as_str()),
                        ("title", title.as_str()),
                        ("note", note.as_str()),
                    ],
                );
                let mut meta = Map::new();
                meta.insert("event".into(), Value::String("task_scope_note".into()));
                meta.insert("task_id".into(), Value::String(task_id.to_string()));
                let options = crate::rt::messenger::SendOptions {
                    msg_type: "message".into(),
                    intent: "report".into(),
                    meta,
                    source: "anima".into(),
                    ..Default::default()
                };
                if let Ok(messenger) = crate::rt::messenger::Messenger::with_clock_arc(
                    &shared_dir,
                    &actor,
                    manager.store.clock_fn(),
                ) {
                    let _ = messenger.send_with(&requester, &content, options);
                }
            }
        }
        if status == Some("cancelled") {
            let reason = summary
                .map(str::to_string)
                .unwrap_or_else(|| crate::rt::assets::t("task_update.cancel_reason_missing", &[]));
            if let Some((owner, canonical_id)) = &delegated_target {
                let detail = crate::rt::assets::t(
                    "task_update.cancelled_by_requester",
                    &[("requester", actor.as_str()), ("reason", reason.as_str())],
                );
                let _ = notify_task_owner(
                    &shared_dir,
                    &actor,
                    owner,
                    canonical_id,
                    "cancel",
                    &detail,
                    &ts,
                );
            } else {
                let detail = crate::rt::assets::t(
                    "task_update.cancelled_by_owner",
                    &[("owner", actor.as_str()), ("reason", reason.as_str())],
                );
                let entry_value = serde_json::to_value(entry)?;
                let _ = notify_task_delegator(
                    &shared_dir,
                    &animas_dir,
                    &actor,
                    &actor,
                    &entry_value,
                    task_id,
                    "cancel",
                    &detail,
                    &ts,
                );
            }
        }
    }
    Ok(entry)
}
