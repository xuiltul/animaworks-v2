//! v1 unified housekeeping framework and S2a rules.

mod rules;
#[cfg(test)]
mod tests;

use crate::rt::config::{HousekeepingConfig, InboxConfig, load_config};
use crate::rt::state::now_local;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, FixedOffset};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use crate::rt::system::JobFn;

/// v1 `_WORKSPACE_SWEEP_RULE_KEYS`: rules whose run collects workspace in-use paths.
const WORKSPACE_SWEEP_RULE_KEYS: [&str; 3] =
    ["codex_sessions", "anima_scratch", "shared_worktrees"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Root {
    Data,
    Animas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSection {
    Housekeeping,
    Inbox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgeMode {
    Mtime,
    Filename,
    Archive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    PromptLogs,
    DaemonLog,
    AnimaLogs,
    FrontendLogs,
    Shortterm,
    RuntimeTmp,
    BackupDirs,
    CodexExecutionLogs,
    DeleteOldFiles,
    CodexSessions,
    CodexTmp,
    AnimaScratch,
    SharedWorktrees,
    AnimaRuntimeArtifacts,
    TaskboardStale,
    SuppressedMessages,
    ArchiveVersions,
    SharedInbox,
}

#[derive(Debug, Clone)]
struct Rule {
    result_key: &'static str,
    root: Root,
    path: &'static str,
    pattern: &'static str,
    method: Method,
    settings: &'static [&'static str],
    config_section: ConfigSection,
    error_message: String,
    count_target_file: bool,
    age_mode: AgeMode,
    filename_prefix: &'static str,
    retention_cap_days: Option<i64>,
    files_only: bool,
    error_label: &'static str,
    success_log: &'static str,
}

impl Rule {
    fn new(
        result_key: &'static str,
        pattern: &'static str,
        method: Method,
        settings: &'static [&'static str],
    ) -> Self {
        Self {
            result_key,
            root: Root::Animas,
            path: ".",
            pattern,
            method,
            settings,
            config_section: ConfigSection::Housekeeping,
            error_message: format!("{result_key} cleanup failed"),
            count_target_file: false,
            age_mode: AgeMode::Mtime,
            filename_prefix: "",
            retention_cap_days: None,
            files_only: false,
            error_label: "file",
            success_log: "",
        }
    }

    fn data(mut self) -> Self {
        self.root = Root::Data;
        self
    }

    fn path(mut self, path: &'static str) -> Self {
        self.path = path;
        self
    }

    fn inbox(mut self) -> Self {
        self.config_section = ConfigSection::Inbox;
        self
    }

    fn filename_age(mut self) -> Self {
        self.age_mode = AgeMode::Filename;
        self
    }

    fn archive_age(mut self) -> Self {
        self.age_mode = AgeMode::Archive;
        self
    }

    fn prefix(mut self, prefix: &'static str) -> Self {
        self.filename_prefix = prefix;
        self
    }

    fn cap_days(mut self, days: i64) -> Self {
        self.retention_cap_days = Some(days);
        self
    }

    fn files_only(mut self) -> Self {
        self.files_only = true;
        self
    }

    fn error_label(mut self, label: &'static str) -> Self {
        self.error_label = label;
        self
    }

    fn success_log(mut self, log: &'static str) -> Self {
        self.success_log = log;
        self
    }

    fn count_target_file(mut self) -> Self {
        self.count_target_file = true;
        self
    }
}

/// Ordered table mirroring v1 `_HOUSEKEEPING_RULES` (`housekeeping.py:66-105`).
fn housekeeping_rules() -> Vec<Rule> {
    vec![
        Rule::new(
            "prompt_logs",
            "*/prompt_logs/*.jsonl",
            Method::PromptLogs,
            &["prompt_log_retention_days"],
        ),
        Rule::new(
            "daemon_log",
            "server-daemon.log[.N]",
            Method::DaemonLog,
            &["daemon_log_max_size_mb", "daemon_log_keep_generations"],
        )
        .data()
        .path("logs/server-daemon.log"),
        Rule::new(
            "anima_logs",
            "<anima>/*",
            Method::AnimaLogs,
            &["anima_log_retention_days", "anima_log_total_max_size_mb"],
        )
        .data()
        .path("logs/animas"),
        Rule::new(
            "frontend_logs",
            "dated backups",
            Method::FrontendLogs,
            &["frontend_log_backup_count"],
        )
        .data()
        .path("logs/frontend"),
        Rule::new(
            "cron_logs",
            "*/state/cron_logs/*.jsonl",
            Method::DeleteOldFiles,
            &["cron_log_retention_days"],
        )
        .filename_age()
        .cap_days(14)
        .error_label("cron log")
        .success_log("Cron log cleanup: deleted %d files"),
        Rule::new(
            "shortterm",
            "*/shortterm/{chat,heartbeat,cron,inbox,task}/**/*",
            Method::Shortterm,
            &[
                "shortterm_retention_days",
                "shortterm_archive_retention_days",
                "shortterm_thread_gc_days",
            ],
        ),
        Rule::new(
            "curator_reports",
            "*/state/skill_curator/report-*.json",
            Method::DeleteOldFiles,
            &["curator_report_retention_days"],
        )
        .filename_age()
        .prefix("report-")
        .error_label("curator report")
        .success_log("Curator report cleanup: deleted %d files"),
        Rule::new(
            "task_results",
            "*/state/task_results/*.md",
            Method::DeleteOldFiles,
            &["task_results_retention_days"],
        )
        .error_label("task result")
        .success_log("Task results cleanup: deleted %d files"),
        Rule::new(
            "runtime_tmp",
            "*",
            Method::RuntimeTmp,
            &["tmp_retention_days"],
        )
        .data()
        .path("tmp"),
        Rule::new(
            "backup_dirs",
            "*/*_backup_*",
            Method::BackupDirs,
            &["backup_retention_days"],
        ),
        Rule::new(
            "codex_execution_logs",
            "*/.codex_home/logs_2.sqlite[-wal|-shm]",
            Method::CodexExecutionLogs,
            &["codex_log_max_size_mb"],
        ),
        Rule::new(
            "codex_sessions",
            "*/.codex_home/sessions/**/*",
            Method::CodexSessions,
            &["codex_sessions_retention_days"],
        ),
        Rule::new(
            "codex_tmp",
            "*/.codex_home/{.tmp,tmp}/*",
            Method::CodexTmp,
            &["codex_tmp_retention_hours"],
        ),
        Rule::new(
            "anima_scratch",
            "*/scratch/*",
            Method::AnimaScratch,
            &["anima_scratch_retention_hours"],
        ),
        Rule::new(
            "shared_worktrees",
            "companies/*/shared/worktrees/* and shared/worktrees/*",
            Method::SharedWorktrees,
            &["shared_worktrees_idle_hours"],
        )
        .data(),
        Rule::new(
            "anima_runtime_artifacts",
            "*/tmp_gitdirs/* and */logs/**/*",
            Method::AnimaRuntimeArtifacts,
            &[
                "anima_tmp_gitdirs_retention_days",
                "anima_local_log_retention_days",
            ],
        ),
        Rule::new(
            "taskboard_stale",
            "animas/*/state/{background_tasks,current_state.md}",
            Method::TaskboardStale,
            &[
                "pending_processing_stale_hours",
                "background_running_stale_hours",
                "current_state_stale_hours",
            ],
        )
        .data(),
        Rule::new(
            "suppressed_messages",
            "**/suppressed_messages.jsonl[.N]",
            Method::SuppressedMessages,
            &[
                "suppressed_messages_max_size_mb",
                "suppressed_messages_keep_generations",
            ],
        )
        .data(),
        Rule::new(
            "sdk_bash_injection",
            "sdk_bash_injection.jsonl[.N]",
            Method::DaemonLog,
            &[
                "sdk_bash_injection_max_size_mb",
                "suppressed_messages_keep_generations",
            ],
        )
        .data()
        .path("logs/sdk_bash_injection.jsonl")
        .count_target_file(),
        Rule::new(
            "archive_superseded",
            "*/archive/superseded/*",
            Method::DeleteOldFiles,
            &["archive_superseded_retention_days"],
        )
        .archive_age()
        .files_only()
        .error_label("archived file")
        .success_log("Archive/superseded cleanup: deleted %d files"),
        Rule::new(
            "archive_versions",
            "*/archive/versions/*",
            Method::ArchiveVersions,
            &["archive_versions_keep_per_file"],
        ),
        Rule::new(
            "shared_inbox",
            "*/{pending,processed,expired,quarantine}/*",
            Method::SharedInbox,
            &[
                "ttl_hours",
                "expired_retention_days",
                "processed_retention_days",
                "quarantine_retention_days",
            ],
        )
        .data()
        .path("shared/inbox")
        .inbox(),
    ]
}

fn setting_i64(
    config: &ConfigSection,
    key: &str,
    hk: &HousekeepingConfig,
    inbox: &InboxConfig,
) -> Result<i64> {
    let value = match (config, key) {
        (_, "prompt_log_retention_days") => hk.prompt_log_retention_days,
        (_, "daemon_log_max_size_mb") => hk.daemon_log_max_size_mb,
        (_, "daemon_log_keep_generations") => hk.daemon_log_keep_generations,
        (_, "anima_log_retention_days") => hk.anima_log_retention_days,
        (_, "anima_log_total_max_size_mb") => hk.anima_log_total_max_size_mb,
        (_, "frontend_log_backup_count") => hk.frontend_log_backup_count,
        (_, "cron_log_retention_days") => hk.cron_log_retention_days,
        (_, "shortterm_retention_days") => hk.shortterm_retention_days,
        (_, "shortterm_archive_retention_days") => hk.shortterm_archive_retention_days,
        (_, "shortterm_thread_gc_days") => hk.shortterm_thread_gc_days,
        (_, "curator_report_retention_days") => hk.curator_report_retention_days,
        (_, "task_results_retention_days") => hk.task_results_retention_days,
        (_, "tmp_retention_days") => hk.tmp_retention_days,
        (_, "backup_retention_days") => hk.backup_retention_days,
        (_, "codex_log_max_size_mb") => hk.codex_log_max_size_mb,
        (_, "codex_tmp_retention_hours") => hk.codex_tmp_retention_hours,
        (_, "codex_sessions_retention_days") => hk.codex_sessions_retention_days,
        (_, "anima_scratch_retention_hours") => hk.anima_scratch_retention_hours,
        (_, "shared_worktrees_idle_hours") => hk.shared_worktrees_idle_hours,
        (_, "anima_tmp_gitdirs_retention_days") => hk.anima_tmp_gitdirs_retention_days,
        (_, "anima_local_log_retention_days") => hk.anima_local_log_retention_days,
        (_, "pending_processing_stale_hours") => hk.pending_processing_stale_hours,
        (_, "background_running_stale_hours") => hk.background_running_stale_hours,
        (_, "current_state_stale_hours") => hk.current_state_stale_hours,
        (_, "suppressed_messages_max_size_mb") => hk.suppressed_messages_max_size_mb,
        (_, "suppressed_messages_keep_generations") => hk.suppressed_messages_keep_generations,
        (_, "sdk_bash_injection_max_size_mb") => hk.sdk_bash_injection_max_size_mb,
        (_, "archive_superseded_retention_days") => hk.archive_superseded_retention_days,
        (_, "archive_versions_keep_per_file") => hk.archive_versions_keep_per_file,
        (ConfigSection::Inbox, "expired_retention_days") => inbox.expired_retention_days,
        (ConfigSection::Inbox, "processed_retention_days") => inbox.processed_retention_days,
        (ConfigSection::Inbox, "quarantine_retention_days") => inbox.quarantine_retention_days,
        (_, unknown) => bail!("unknown integer housekeeping setting: {unknown}"),
    };
    Ok(value)
}

fn setting_f64(config: &ConfigSection, key: &str, inbox: &InboxConfig) -> Result<f64> {
    match (config, key) {
        (ConfigSection::Inbox, "ttl_hours") => Ok(inbox.ttl_hours),
        (_, unknown) => bail!("unknown float housekeeping setting: {unknown}"),
    }
}

/// Run all v1 housekeeping rules or the subset named in `only`.
pub fn run_housekeeping(
    data_dir: &Path,
    housekeeping: &HousekeepingConfig,
    inbox: &InboxConfig,
    only: Option<&[&str]>,
) -> Result<Map<String, Value>> {
    run_housekeeping_at(data_dir, housekeeping, inbox, only, now_local())
}

/// Injectable-clock variant used by tests and golden comparisons.
pub fn run_housekeeping_at(
    data_dir: &Path,
    housekeeping: &HousekeepingConfig,
    inbox: &InboxConfig,
    only: Option<&[&str]>,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    run_housekeeping_at_with_workspace_in_use(data_dir, housekeeping, inbox, only, now, None)
}

/// Injectable-clock variant with an optional override for workspace in-use paths.
pub fn run_housekeeping_at_with_workspace_in_use(
    data_dir: &Path,
    housekeeping: &HousekeepingConfig,
    inbox: &InboxConfig,
    only: Option<&[&str]>,
    now: DateTime<FixedOffset>,
    workspace_in_use_override: Option<HashSet<PathBuf>>,
) -> Result<Map<String, Value>> {
    let rules = housekeeping_rules();
    if let Some(only) = only {
        let known: HashSet<&str> = rules.iter().map(|rule| rule.result_key).collect();
        let mut unknown: Vec<&str> = only
            .iter()
            .copied()
            .filter(|key| !known.contains(key))
            .collect();
        unknown.sort_unstable();
        unknown.dedup();
        if !unknown.is_empty() {
            bail!("Unknown housekeeping rule(s): {}", unknown.join(", "));
        }
    }
    let needs_workspace_in_use = rules.iter().any(|rule| {
        let selected = match only {
            Some(only) => only.contains(&rule.result_key),
            None => true,
        };
        selected && WORKSPACE_SWEEP_RULE_KEYS.contains(&rule.result_key)
    });
    let workspace_in_use = if needs_workspace_in_use {
        Some(workspace_in_use_override.unwrap_or_else(rules::collect_workspace_in_use_paths))
    } else {
        workspace_in_use_override
    };
    let mut results = Map::new();
    for rule in rules {
        if let Some(only) = only
            && !only.contains(&rule.result_key)
        {
            continue;
        }
        let value = match execute_rule(
            &rule,
            data_dir,
            housekeeping,
            inbox,
            workspace_in_use.as_ref(),
            now,
        ) {
            Ok(result) => Value::Object(result),
            Err(err) => {
                eprintln!("Housekeeping: {}: {err:#}", rule.error_message);
                json!({"error": true})
            }
        };
        results.insert(rule.result_key.to_string(), value);
    }
    Ok(results)
}

fn execute_rule(
    rule: &Rule,
    data_dir: &Path,
    housekeeping: &HousekeepingConfig,
    inbox: &InboxConfig,
    workspace_in_use: Option<&HashSet<PathBuf>>,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let root = match rule.root {
        Root::Data => data_dir.to_path_buf(),
        Root::Animas => data_dir.join("animas"),
    };
    let target = if rule.path == "." {
        root
    } else {
        root.join(rule.path)
    };
    let settings: Vec<i64> = rule
        .settings
        .iter()
        .filter(|key| !(rule.config_section == ConfigSection::Inbox && **key == "ttl_hours"))
        .map(|key| setting_i64(&rule.config_section, key, housekeeping, inbox))
        .collect::<Result<Vec<_>>>()?;

    let mut result = match rule.method {
        Method::DeleteOldFiles => delete_old_files(
            &target,
            DeleteOptions {
                pattern: rule.pattern,
                retention_days: settings[0],
                age_mode: rule.age_mode,
                filename_prefix: rule.filename_prefix,
                retention_cap_days: rule.retention_cap_days,
                files_only: rule.files_only,
                error_label: rule.error_label,
                success_log: rule.success_log,
            },
            now,
        )?,
        Method::PromptLogs => rules::rotate_prompt_logs_all(&target, settings[0], now)?,
        Method::DaemonLog => rules::rotate_daemon_log(&target, settings[0], settings[1])?,
        Method::AnimaLogs => {
            rules::cleanup_anima_runtime_logs(&target, settings[0], settings[1], now)?
        }
        Method::FrontendLogs => rules::cleanup_frontend_logs(&target, settings[0])?,
        Method::Shortterm => {
            rules::cleanup_shortterm(&target, settings[0], settings[1], settings[2], now)?
        }
        Method::RuntimeTmp => rules::cleanup_runtime_tmp(&target, settings[0], now)?,
        Method::BackupDirs => rules::cleanup_backup_dirs(&target, settings[0], now)?,
        Method::CodexExecutionLogs => rules::cleanup_codex_execution_logs(&target, settings[0])?,
        Method::CodexSessions => rules::cleanup_codex_sessions(&target, settings[0], now)?,
        Method::CodexTmp => rules::cleanup_codex_tmp_dirs(&target, settings[0], now)?,
        Method::AnimaScratch => {
            rules::cleanup_anima_scratch(&target, settings[0], workspace_in_use, now)?
        }
        Method::SharedWorktrees => {
            rules::cleanup_shared_worktrees(&target, settings[0], workspace_in_use, now)?
        }
        Method::AnimaRuntimeArtifacts => {
            rules::cleanup_anima_runtime_artifacts(&target, settings[0], settings[1], now)?
        }
        Method::TaskboardStale => {
            crate::rt::board::housekeeping::cleanup_taskboard_stale_artifacts_at(
                &target,
                settings[0],
                settings[1],
                settings[2],
                now,
            )
        }
        Method::SuppressedMessages => {
            rules::rotate_suppressed_message_logs(&target, settings[0], settings[1])?
        }
        Method::ArchiveVersions => rules::prune_archive_versions(&target, settings[0])?,
        Method::SharedInbox => {
            let ttl = setting_f64(&rule.config_section, "ttl_hours", inbox)?;
            rules::cleanup_shared_inbox(&target, ttl, settings[0], settings[1], settings[2], now)?
        }
    };
    if rule.count_target_file {
        let files = if target.is_file() { 1 } else { 0 };
        result.insert("files".to_string(), json!(files));
    }
    Ok(result)
}

/// Options for the generic `_delete_old_files` helper.
struct DeleteOptions<'a> {
    pattern: &'a str,
    retention_days: i64,
    age_mode: AgeMode,
    filename_prefix: &'a str,
    retention_cap_days: Option<i64>,
    files_only: bool,
    error_label: &'a str,
    success_log: &'a str,
}

/// Port of `_delete_old_files` (`housekeeping.py:185-233`).
fn delete_old_files(
    directory: &Path,
    options: DeleteOptions<'_>,
    now: DateTime<FixedOffset>,
) -> Result<Map<String, Value>> {
    let DeleteOptions {
        pattern,
        retention_days,
        age_mode,
        filename_prefix,
        retention_cap_days,
        files_only,
        error_label,
        success_log,
    } = options;
    let mut result = Map::new();
    if !directory.exists() {
        result.insert("skipped".to_string(), json!(true));
        return Ok(result);
    }
    let days = retention_cap_days
        .map(|cap| retention_days.min(cap))
        .unwrap_or(retention_days);
    let cutoff_date = (now.date_naive() - Duration::days(days))
        .format("%Y-%m-%d")
        .to_string();
    let cutoff_ts = (now - Duration::days(days)).timestamp_micros() as f64 / 1_000_000.0;
    let mut matches = glob_paths(directory, pattern);
    if files_only {
        matches.retain(|path| path.is_file());
    }
    let prefix_len = filename_prefix.chars().count();
    let mut deleted: i64 = 0;
    for path in matches {
        let should_delete = match age_mode {
            AgeMode::Filename => {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let age: String = stem.chars().skip(prefix_len).collect();
                age.as_str() < cutoff_date.as_str()
            }
            AgeMode::Mtime | AgeMode::Archive => match fs::metadata(&path) {
                Ok(meta) => {
                    let mtime = stat_mtime(&meta);
                    let age = if age_mode == AgeMode::Archive {
                        mtime.max(meta.ctime() as f64)
                    } else {
                        mtime
                    };
                    age < cutoff_ts
                }
                Err(_) => false,
            },
        };
        if !should_delete {
            continue;
        }
        // Match v1: stat failures are treated as "keep" (caught OSError), and
        // unlink failures are logged per file without failing the rule.
        if matches!(age_mode, AgeMode::Mtime | AgeMode::Archive) && fs::metadata(&path).is_err() {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => deleted += 1,
            Err(err) => eprintln!("Failed to delete {error_label} {}: {err}", path.display()),
        }
    }
    if deleted > 0 && !success_log.is_empty() {
        eprintln!("{}", success_log.replace("%d", &deleted.to_string()));
    }
    result.insert("deleted_files".to_string(), json!(deleted));
    Ok(result)
}

pub(crate) fn stat_mtime(meta: &fs::Metadata) -> f64 {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1_000_000_000.0
}

/// Return timestamp seconds for a path, mirroring Python `st_mtime`.
pub(crate) fn path_mtime(path: &Path) -> Result<f64> {
    let meta = fs::metadata(path)?;
    Ok(stat_mtime(&meta))
}

/// Port of `Path.resolve(strict=False)` for existing and missing paths.
pub(crate) fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => {
            let mut resolved = resolve_path(parent);
            resolved.push(name);
            resolved
        }
        _ => absolute,
    }
}

/// Port of `_path_size` (`housekeeping.py:882-889`).
pub(crate) fn path_size(path: &Path) -> Result<u64> {
    if path.is_symlink() || !path.exists() {
        return Ok(0);
    }
    if path.is_file() {
        return Ok(fs::metadata(path)?.len());
    }
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let child = entry.path();
            let meta = fs::symlink_metadata(&child)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() {
                total += meta.len();
            } else if meta.is_dir() {
                stack.push(child);
            }
        }
    }
    Ok(total)
}

/// Port of `_remove_path` (`housekeeping.py:890-895`).
pub(crate) fn remove_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::remove_file(path)?;
            Ok(())
        }
        Ok(meta) if meta.is_dir() => {
            fs::remove_dir_all(path)?;
            Ok(())
        }
        Ok(_) => {
            fs::remove_file(path)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Port of `_collect_open_paths` / `_collect_open_tmp_paths`.
pub(crate) fn collect_open_paths(root: &Path) -> HashSet<PathBuf> {
    let mut args = vec![
        OsString::from("-F"),
        OsString::from("n"),
        OsString::from("+D"),
        root.as_os_str().to_os_string(),
    ];
    let _ = &mut args;
    run_lsof(args, 10_000)
}

/// Port of `_collect_open_file_paths`.
pub(crate) fn collect_open_file_paths(paths: &[PathBuf]) -> HashSet<PathBuf> {
    let existing: Vec<&PathBuf> = paths.iter().filter(|path| path.exists()).collect();
    if existing.is_empty() {
        return HashSet::new();
    }
    let mut args = vec![
        OsString::from("-F"),
        OsString::from("n"),
        OsString::from("--"),
    ];
    for path in existing {
        args.push(path.as_os_str().to_os_string());
    }
    run_lsof(args, 5_000)
}

fn which_lsof() -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let candidate = dir.join("lsof");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Port of `_run_lsof` (`housekeeping.py:1031-1060`): parse `-F n` output into
/// resolved paths, returning an empty set on missing lsof, spawn failure or
/// timeout.
fn run_lsof(args: Vec<OsString>, timeout_ms: u64) -> HashSet<PathBuf> {
    let Some(lsof) = which_lsof() else {
        return HashSet::new();
    };
    let mut child = match Command::new(lsof)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return HashSet::new(),
    };
    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.wait();
            return HashSet::new();
        }
    };
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + StdDuration::from_millis(timeout_ms);
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                thread::sleep(StdDuration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break;
            }
        }
    }
    let output = reader.join().unwrap_or_default();
    if timed_out {
        return HashSet::new();
    }
    let text = String::from_utf8_lossy(&output);
    let mut paths = HashSet::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('n') {
            let raw = rest.split(" (").next().unwrap_or("");
            if !raw.is_empty() {
                paths.insert(resolve_path(Path::new(raw)));
            }
        }
    }
    paths
}

/// Port of `_path_has_open_files` (`housekeeping.py:1060-1070`).
pub(crate) fn path_has_open_files(path: &Path, open_paths: &HashSet<PathBuf>) -> bool {
    if open_paths.is_empty() {
        return false;
    }
    let resolved = resolve_path(path);
    if open_paths.contains(&resolved) {
        return true;
    }
    if path.is_dir() {
        return open_paths
            .iter()
            .any(|open_path| open_path.starts_with(&resolved));
    }
    false
}

/// Minimal `Path.glob` port supporting `*`, `?`, literal segments and `**`.
pub(crate) fn glob_paths(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let segments: Vec<&str> = pattern.split('/').filter(|seg| !seg.is_empty()).collect();
    let mut current = vec![base.to_path_buf()];
    for (index, segment) in segments.iter().enumerate() {
        let mut next = Vec::new();
        if *segment == "**" {
            let is_last = index + 1 == segments.len();
            let mut expanded = Vec::new();
            for root in &current {
                collect_tree(root, is_last, &segments[index + 1..], &mut expanded);
            }
            if is_last {
                next = expanded;
            } else {
                current = expanded;
                continue;
            }
        } else if segment.contains('*') || segment.contains('?') {
            for dir in &current {
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if segment_matches(segment, &name.to_string_lossy()) {
                            next.push(entry.path());
                        }
                    }
                }
            }
        } else {
            for dir in &current {
                let candidate = dir.join(segment);
                if candidate.exists() {
                    next.push(candidate);
                }
            }
        }
        current = next;
    }
    current
}

fn collect_tree(root: &Path, is_last: bool, remaining: &[&str], out: &mut Vec<PathBuf>) {
    if !remaining.is_empty() {
        let mut next = vec![root.to_path_buf()];
        for segment in remaining {
            let mut after = Vec::new();
            if *segment == "**" {
                let mut expanded = Vec::new();
                for dir in &next {
                    collect_tree(dir, true, &[], &mut expanded);
                }
                next = expanded;
            } else if segment.contains('*') || segment.contains('?') {
                for dir in &next {
                    if let Ok(entries) = fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            if segment_matches(segment, &entry.file_name().to_string_lossy()) {
                                after.push(entry.path());
                            }
                        }
                    }
                }
                next = after;
            } else {
                for dir in &next {
                    let candidate = dir.join(segment);
                    if candidate.exists() {
                        after.push(candidate);
                    }
                }
                next = after;
            }
        }
        out.extend(next);
        return;
    }
    if is_last {
        out.push(root.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            collect_tree(&path, is_last, remaining, out);
        }
    }
}

fn segment_matches(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = name.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_ti = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Configured housekeeping job for `Jobs.housekeeping`: loads typed config from
/// `data_dir` (v1 falls back to defaults) and runs all rules.
pub fn configured_job(data_dir: &Path) -> JobFn {
    configured_job_for(data_dir, None)
}

/// Rules of v1's hourly workspace sweep (`server/supervisor/_mgr_scheduler.py:340-350`).
pub const WORKSPACE_SWEEP_RULES: [&str; 3] =
    ["codex_sessions", "anima_scratch", "shared_worktrees"];

/// Configured job for `Jobs.workspace_sweep`: the three workspace rules only. The scheduler
/// does not write the housekeeping marker for it, as in v1 (`mark_complete=False`).
pub fn configured_workspace_sweep_job(data_dir: &Path) -> JobFn {
    configured_job_for(data_dir, Some(&WORKSPACE_SWEEP_RULES))
}

fn configured_job_for(data_dir: &Path, only: Option<&'static [&'static str]>) -> JobFn {
    let data_dir = data_dir.to_path_buf();
    Box::new(move || {
        let data_dir = data_dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || run_configured(&data_dir, only))
                .await
                .context("housekeeping task failed")?
                .map_err(|err| {
                    eprintln!("Housekeeping failed: {err:#}");
                    err
                })
        })
    })
}

fn run_configured(data_dir: &Path, only: Option<&[&str]>) -> Result<()> {
    eprintln!(
        "{}",
        if only.is_none() {
            "Starting system-wide housekeeping"
        } else {
            "Starting workspace sweep"
        }
    );
    let config = load_config(Some(data_dir));
    let (housekeeping, inbox) = match config {
        Ok(config) => (config.housekeeping, config.inbox),
        Err(err) => {
            eprintln!("Config load failed for housekeeping: {err:#}");
            (HousekeepingConfig::default(), InboxConfig::default())
        }
    };
    let results = run_housekeeping(data_dir, &housekeeping, &inbox, only)?;
    eprintln!(
        "Housekeeping complete: {}",
        serde_json::to_string(&results).unwrap_or_else(|_| "{}".to_string())
    );
    Ok(())
}
