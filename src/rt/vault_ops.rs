//! Port of the value-free vault overview helpers from v1
//! `core/config/vault_sources.py`, `core/config/onepassword.py`, and
//! `core/config/vault_ops.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::rt::state::{JsonWriteOptions, atomic_write_json_opts};
use crate::rt::vault::{SHARED_VAULT_SECTION, VaultManager};

pub const SOURCES_FILENAME: &str = "vault_sources.json";
pub const META_FILENAME: &str = "vault_meta.json";

pub const CHECK_SAME: &str = "same";
pub const CHECK_DIFFERS: &str = "differs";
pub const CHECK_MISSING_LOCAL: &str = "missing_local";
pub const CHECK_MISSING_REMOTE: &str = "missing_remote";
pub const CHECK_ERROR: &str = "error";

pub const STATUS_UNCHANGED: &str = "unchanged";
pub const STATUS_NEW: &str = "new";
pub const STATUS_CHANGED: &str = "changed";
pub const STATUS_EMPTY_REMOTE: &str = "empty_remote";
pub const STATUS_ERROR: &str = "error";

pub const PREVIOUS_FILENAME: &str = "vault.previous.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSourceError(pub String);

impl fmt::Display for VaultSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VaultSourceError {}

/// Raised when an operator vault operation cannot be completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultOpsError(pub String);

impl fmt::Display for VaultOpsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VaultOpsError {}

/// Raised when a human write targets a 1Password-managed shared key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultOwnershipError(pub String);

impl fmt::Display for VaultOwnershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for VaultOwnershipError {}

/// Result error for value writes that can fail validation, ownership, or I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultWriteError {
    Ops(VaultOpsError),
    Ownership(VaultOwnershipError),
}

impl fmt::Display for VaultWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ops(error) => error.fmt(f),
            Self::Ownership(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for VaultWriteError {}

impl From<VaultOpsError> for VaultWriteError {
    fn from(error: VaultOpsError) -> Self {
        Self::Ops(error)
    }
}

impl From<VaultOwnershipError> for VaultWriteError {
    fn from(error: VaultOwnershipError) -> Self {
        Self::Ownership(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnePasswordError(pub String);

impl fmt::Display for OnePasswordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OnePasswordError {}

#[derive(Debug, Clone, PartialEq)]
pub struct OnePasswordSettings {
    pub command: Vec<String>,
    pub write_command: Option<Vec<String>>,
    pub timeout_s: f64,
}

impl Default for OnePasswordSettings {
    fn default() -> Self {
        Self {
            command: vec!["op".to_string()],
            write_command: None,
            timeout_s: 30.0,
        }
    }
}

impl OnePasswordSettings {
    pub fn effective_write_command(&self) -> Vec<String> {
        match &self.write_command {
            Some(command) if !command.is_empty() => command.clone(),
            _ => self.command.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultSourceEntry {
    pub ref_: String,
    pub added_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VaultSources {
    pub version: i64,
    pub onepassword: OnePasswordSettings,
    pub entries: BTreeMap<String, VaultSourceEntry>,
}

impl Default for VaultSources {
    fn default() -> Self {
        Self {
            version: 1,
            onepassword: OnePasswordSettings::default(),
            entries: BTreeMap::new(),
        }
    }
}

pub fn sources_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOURCES_FILENAME)
}

pub fn validate_ref(reference: &Value) -> Result<String, VaultSourceError> {
    let Some(reference) = reference.as_str() else {
        return Err(VaultSourceError(
            "1Password references must start with 'op://'".to_string(),
        ));
    };
    if !reference.starts_with("op://") {
        return Err(VaultSourceError(
            "1Password references must start with 'op://'".to_string(),
        ));
    }
    let parts: Vec<&str> = reference["op://".len()..].split('/').collect();
    if parts.len() < 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(VaultSourceError(
            "1Password references must have at least three '/'-separated parts".to_string(),
        ));
    }
    Ok(reference.to_string())
}

pub fn validate_key(key: &str) -> Result<(), VaultSourceError> {
    if key.is_empty() || key != key.trim() || key.contains('/') {
        return Err(VaultSourceError(
            "Vault key must be a non-empty string without surrounding whitespace or '/'"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_command(value: &Value, field_name: &str) -> Result<Vec<String>, VaultSourceError> {
    let Some(items) = value.as_array() else {
        return Err(VaultSourceError(format!(
            "{field_name} must be a non-empty array of strings"
        )));
    };
    if items.is_empty() {
        return Err(VaultSourceError(format!(
            "{field_name} must be a non-empty array of strings"
        )));
    }
    let mut command = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str() {
            Some(part) if !part.is_empty() => command.push(part.to_string()),
            _ => {
                return Err(VaultSourceError(format!(
                    "{field_name} must be a non-empty array of strings"
                )));
            }
        }
    }
    Ok(command)
}

fn parse_entry(key: &str, raw: &Value) -> Result<VaultSourceEntry, VaultSourceError> {
    validate_key(key)?;
    let Some(object) = raw.as_object() else {
        return Err(VaultSourceError(format!("Entry '{key}' must be an object")));
    };
    let ref_ = validate_ref(object.get("ref").unwrap_or(&Value::Null))?;
    let added_at = object.get("added_at").and_then(Value::as_str);
    match added_at {
        Some(value) if !value.is_empty() => Ok(VaultSourceEntry {
            ref_,
            added_at: value.to_string(),
        }),
        _ => Err(VaultSourceError(format!(
            "Entry '{key}' is missing added_at"
        ))),
    }
}

fn parse_sources(raw: &Value) -> Result<VaultSources, VaultSourceError> {
    let Some(object) = raw.as_object() else {
        return Err(VaultSourceError(
            "vault_sources.json must contain a JSON object".to_string(),
        ));
    };

    let version = object.get("version").cloned().unwrap_or(Value::from(1));
    let version_ok = match &version {
        Value::Number(number) => number.as_i64() == Some(1),
        _ => false,
    };
    if !version_ok {
        return Err(VaultSourceError(format!(
            "Unsupported vault_sources version: {version}"
        )));
    }

    let op_raw = object
        .get("onepassword")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let Some(op_object) = op_raw.as_object() else {
        return Err(VaultSourceError(
            "onepassword must be an object".to_string(),
        ));
    };
    let command_value = op_object
        .get("command")
        .cloned()
        .unwrap_or_else(|| serde_json::json!(["op"]));
    let command = validate_command(&command_value, "onepassword.command")?;
    let write_command = match op_object.get("write_command") {
        None | Some(Value::Null) => None,
        Some(value) => Some(validate_command(value, "onepassword.write_command")?),
    };

    let timeout_value = op_object
        .get("timeout_s")
        .cloned()
        .unwrap_or_else(|| Value::from(30.0));
    let timeout_s = match &timeout_value {
        Value::Number(number) => number.as_f64(),
        _ => None,
    };
    let Some(timeout_s) = timeout_s else {
        return Err(VaultSourceError(
            "onepassword.timeout_s must be a positive number".to_string(),
        ));
    };
    if !timeout_s.is_finite() || timeout_s <= 0.0 {
        return Err(VaultSourceError(
            "onepassword.timeout_s must be a positive number".to_string(),
        ));
    }

    let entries_raw = object
        .get("entries")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let Some(entries_object) = entries_raw.as_object() else {
        return Err(VaultSourceError("entries must be an object".to_string()));
    };
    let mut entries = BTreeMap::new();
    for (key, value) in entries_object {
        entries.insert(key.clone(), parse_entry(key, value)?);
    }

    Ok(VaultSources {
        version: 1,
        onepassword: OnePasswordSettings {
            command,
            write_command,
            timeout_s,
        },
        entries,
    })
}

/// Load ``vault_sources.json``, returning defaults when the file is absent.
pub fn load_sources(data_dir: &Path) -> Result<VaultSources, VaultSourceError> {
    let path = sources_path(data_dir);
    if !path.is_file() {
        return Ok(VaultSources::default());
    }
    let text = std::fs::read_to_string(&path).map_err(|exc| {
        VaultSourceError(format!(
            "Failed to load {}: {exc}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))
    })?;
    let raw: Value = serde_json::from_str(&text).map_err(|exc| {
        VaultSourceError(format!(
            "Failed to load {}: {exc}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ))
    })?;
    parse_sources(&raw)
}

/// Port of v1 `OnePasswordClient`'s injectable command and availability check.
#[derive(Debug, Clone)]
pub struct OnePasswordClient {
    pub command: Vec<String>,
    pub write_command: Vec<String>,
    pub timeout_s: f64,
    request_count: u64,
    /// The server's environment snapshot for the `op` child (v1 `subprocess.run` inherits
    /// the server environment). `None`: the child inherits this process's environment.
    env: Option<std::collections::BTreeMap<String, String>>,
}

impl OnePasswordClient {
    pub fn new(
        command: Vec<String>,
        timeout_s: f64,
        write_command: Option<Vec<String>>,
    ) -> Result<Self, String> {
        if command.is_empty() {
            return Err("1Password command must not be empty".to_string());
        }
        let effective_write = match write_command {
            Some(command) if !command.is_empty() => command,
            _ => command.clone(),
        };
        Ok(Self {
            command,
            write_command: effective_write,
            timeout_s,
            request_count: 0,
            env: None,
        })
    }

    /// Run `op` with the server's environment snapshot. An empty snapshot (test apps)
    /// keeps inheritance.
    pub fn with_env(mut self, env: std::collections::BTreeMap<String, String>) -> Self {
        if !env.is_empty() {
            self.env = Some(env);
        }
        self
    }

    /// v1 `OnePasswordClient.available`: `shutil.which(self.command[0]) is not None`, with
    /// the server's `PATH` as read at start (`None` when it had none).
    pub fn available(&self, path_env: Option<&str>) -> bool {
        let Some(program) = self.command.first() else {
            return false;
        };
        which_executable(program, path_env)
    }

    /// Number of CLI invocations made by this client.
    pub fn request_count(&self) -> u64 {
        self.request_count
    }

    fn failure_message(status: std::process::ExitStatus, stderr: &[u8]) -> String {
        let text = String::from_utf8_lossy(stderr);
        let trimmed = text.trim();
        let first = trimmed.lines().next().unwrap_or("");
        let first = if first.is_empty() {
            format!("exit code {}", status.code().unwrap_or(-1))
        } else {
            first.to_string()
        };
        format!("1Password CLI failed: {first}")
    }

    /// v1 `OnePasswordClient.read`: run `<command> read --no-newline <ref>`.
    ///
    /// v1 `subprocess.run` inherits the server environment: the child gets the server's
    /// snapshot ([`Self::with_env`]). On timeout the child is killed and its pipes are
    /// dropped without joining the reader threads.
    pub fn read(&mut self, reference: &str) -> Result<String, OnePasswordError> {
        self.request_count += 1;
        let program = self
            .command
            .first()
            .ok_or_else(|| OnePasswordError("1Password command must not be empty".to_string()))?;
        let mut command = Command::new(program);
        command
            .args(self.command.iter().skip(1))
            .args(["read", "--no-newline", reference])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = &self.env {
            command.env_clear().envs(env);
        }
        let mut child = command
            .spawn()
            .map_err(|exc| OnePasswordError(format!("Failed to run 1Password CLI: {exc}")))?;
        let mut stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| OnePasswordError("Failed to capture 1Password stdout".to_string()))?;
        let mut stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| OnePasswordError("Failed to capture 1Password stderr".to_string()))?;
        let stdout_thread = thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buffer);
            buffer
        });
        let stderr_thread = thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buffer);
            buffer
        });

        let timeout_s = if self.timeout_s.is_finite() && self.timeout_s > 0.0 {
            self.timeout_s
        } else {
            0.001
        };
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_s);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        return Err(OnePasswordError(format!(
                            "1Password CLI timed out after {}s",
                            format_timeout(timeout_s)
                        )));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(exc) => {
                    let _ = child.kill();
                    return Err(OnePasswordError(format!(
                        "Failed to run 1Password CLI: {exc}"
                    )));
                }
            }
        };
        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        if !status.success() {
            return Err(OnePasswordError(Self::failure_message(status, &stderr)));
        }
        String::from_utf8(stdout)
            .map_err(|exc| OnePasswordError(format!("1Password CLI returned invalid UTF-8: {exc}")))
    }
}

fn format_timeout(timeout_s: f64) -> String {
    if timeout_s.fract() == 0.0 {
        format!("{timeout_s:.0}")
    } else {
        format!("{timeout_s}")
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn which_executable(program: &str, path_env: Option<&str>) -> bool {
    if program.contains('/') {
        return is_executable_file(Path::new(program));
    }
    let path = path_env.unwrap_or(":/bin:/usr/bin").to_string();
    for dir in path.split(':') {
        let candidate = if dir.is_empty() {
            PathBuf::from(program)
        } else {
            Path::new(dir).join(program)
        };
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryInfo {
    pub section: String,
    pub key: String,
    pub owner: String,
    pub is_set: bool,
    pub updated_at: Value,
    pub updated_by: Value,
    pub last_synced_at: Value,
    pub last_check: Value,
}

fn meta_path(data_dir: &Path) -> PathBuf {
    data_dir.join(META_FILENAME)
}

fn read_json_object(path: &Path) -> Map<String, Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Map::new();
    };
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&text) else {
        return Map::new();
    };
    object
}

fn read_meta(data_dir: &Path) -> Map<String, Value> {
    let mut meta = read_json_object(&meta_path(data_dir));
    if !matches!(meta.get("entries"), Some(Value::Object(_))) {
        meta.insert("entries".to_string(), Value::Object(Map::new()));
    }
    meta
}

fn meta_key(section: &str, key: &str) -> String {
    format!("{section}/{key}")
}

fn meta_field(meta: &Map<String, Value>, section: &str, key: &str, field: &str) -> Value {
    let entries = meta.get("entries").and_then(Value::as_object);
    let entry = entries
        .and_then(|entries| entries.get(&meta_key(section, key)))
        .and_then(Value::as_object);
    entry
        .and_then(|entry| entry.get(field))
        .cloned()
        .unwrap_or(Value::Null)
}

fn last_check_results(meta: &Map<String, Value>) -> Map<String, Value> {
    let Some(last_check) = meta.get("last_check").and_then(Value::as_object) else {
        return Map::new();
    };
    match last_check.get("results") {
        Some(Value::Object(results)) => results.clone(),
        _ => Map::new(),
    }
}

/// Return value-free information about every vault entry.
pub fn entries_overview(data_dir: &Path) -> Vec<EntryInfo> {
    let vault = VaultManager::new(data_dir);
    let data = vault.load_vault();
    let meta = read_meta(data_dir);
    let check_results = last_check_results(&meta);
    let source_entries = load_sources(data_dir)
        .map(|sources| sources.entries)
        .unwrap_or_default();

    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    let mut sections: Vec<(&String, &Value)> = data.iter().collect();
    sections.sort_by(|a, b| a.0.cmp(b.0));
    for (section, entries_value) in sections {
        let Some(entries) = entries_value.as_object() else {
            continue;
        };
        let mut keys: Vec<(&String, &Value)> = entries.iter().collect();
        keys.sort_by(|a, b| a.0.cmp(b.0));
        for (key, value) in keys {
            let owner = if section == SHARED_VAULT_SECTION && source_entries.contains_key(key) {
                "onepassword"
            } else {
                "local"
            };
            let is_set = matches!(value, Value::String(text) if !text.is_empty());
            let last_check = if section == SHARED_VAULT_SECTION {
                check_results.get(key).cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            rows.push(EntryInfo {
                section: section.clone(),
                key: key.clone(),
                owner: owner.to_string(),
                is_set,
                updated_at: meta_field(&meta, section, key, "updated_at"),
                updated_by: meta_field(&meta, section, key, "updated_by"),
                last_synced_at: meta_field(&meta, section, key, "last_synced_at"),
                last_check,
            });
            if section == SHARED_VAULT_SECTION {
                seen.insert(key.clone());
            }
        }
    }

    for key in source_entries.keys() {
        if seen.contains(key) {
            continue;
        }
        rows.push(EntryInfo {
            section: SHARED_VAULT_SECTION.to_string(),
            key: key.clone(),
            owner: "onepassword".to_string(),
            is_set: false,
            updated_at: meta_field(&meta, SHARED_VAULT_SECTION, key, "updated_at"),
            updated_by: meta_field(&meta, SHARED_VAULT_SECTION, key, "updated_by"),
            last_synced_at: meta_field(&meta, SHARED_VAULT_SECTION, key, "last_synced_at"),
            last_check: check_results.get(key).cloned().unwrap_or(Value::Null),
        });
    }
    rows
}

#[derive(Debug, Clone, PartialEq)]
pub struct LastCheckSummary {
    pub at: Value,
    pub counts: BTreeMap<String, i64>,
}

/// Return a value-free summary of the most recent check, if any.
pub fn last_check_summary(data_dir: &Path) -> Option<LastCheckSummary> {
    let meta = read_meta(data_dir);
    let last_check = meta.get("last_check")?.as_object()?;
    let results = last_check.get("results").and_then(Value::as_object);
    let mut counts = BTreeMap::new();
    if let Some(results) = results {
        for status in results.values() {
            if let Some(status) = status.as_str() {
                *counts.entry(status.to_string()).or_insert(0) += 1;
            }
        }
    }
    Some(LastCheckSummary {
        at: last_check.get("at").cloned().unwrap_or(Value::Null),
        counts,
    })
}

fn vault_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

pub fn previous_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PREVIOUS_FILENAME)
}

fn write_json_file(path: &Path, payload: &Value) {
    let opts = JsonWriteOptions {
        indent: Some(2),
        trailing_newline: true,
        sort_keys: false,
        mode: Some(0o600),
        fsync_dir: false,
    };
    let _ = atomic_write_json_opts(path, payload, &opts);
}

fn write_meta(data_dir: &Path, meta: &Map<String, Value>) {
    write_json_file(&meta_path(data_dir), &Value::Object(meta.clone()));
}

fn read_previous(data_dir: &Path) -> Map<String, Value> {
    let mut previous = read_json_object(&previous_path(data_dir));
    if !matches!(previous.get("shared"), Some(Value::Object(_))) {
        previous.insert("shared".to_string(), Value::Object(Map::new()));
    }
    previous
}

fn map_remove_ordered(map: &mut Map<String, Value>, key: &str) -> Option<Value> {
    let existing = std::mem::take(map);
    let mut removed = None;
    for (entry_key, value) in existing {
        if entry_key == key {
            removed = Some(value);
        } else {
            map.insert(entry_key, value);
        }
    }
    removed
}

fn set_last_check_result(meta: &mut Map<String, Value>, key: &str, result: Option<&str>) {
    let Some(last_check) = meta.get_mut("last_check").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(results) = last_check.get_mut("results").and_then(Value::as_object_mut) else {
        return;
    };
    match result {
        None => {
            map_remove_ordered(results, key);
        }
        Some(result) => {
            results.insert(key.to_string(), Value::String(result.to_string()));
        }
    }
}

fn update_meta_entry_locked(
    data_dir: &Path,
    section: &str,
    key: &str,
    updated_at: Option<&str>,
    updated_by: Option<&str>,
    last_synced_at: Option<&str>,
) {
    let mut meta = read_meta(data_dir);
    let entry_key = meta_key(section, key);
    let mut entry = meta
        .get("entries")
        .and_then(Value::as_object)
        .and_then(|entries| entries.get(&entry_key))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(updated_at) = updated_at {
        entry.insert(
            "updated_at".to_string(),
            Value::String(updated_at.to_string()),
        );
    }
    if let Some(updated_by) = updated_by {
        entry.insert(
            "updated_by".to_string(),
            Value::String(updated_by.to_string()),
        );
    }
    if let Some(last_synced_at) = last_synced_at {
        entry.insert(
            "last_synced_at".to_string(),
            Value::String(last_synced_at.to_string()),
        );
    }
    if let Some(entries) = meta.get_mut("entries").and_then(Value::as_object_mut) {
        entries.insert(entry_key, Value::Object(entry));
    }
    if updated_at.is_some() && section == SHARED_VAULT_SECTION {
        set_last_check_result(&mut meta, key, None);
    }
    write_meta(data_dir, &meta);
}

fn update_meta_entry(
    data_dir: &Path,
    section: &str,
    key: &str,
    updated_at: Option<&str>,
    updated_by: Option<&str>,
    last_synced_at: Option<&str>,
) {
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    update_meta_entry_locked(
        data_dir,
        section,
        key,
        updated_at,
        updated_by,
        last_synced_at,
    );
}

/// Record a write made through the legacy `VaultManager` API as `unknown`.
pub fn record_direct_write(data_dir: &Path, section: &str, key: &str) {
    let timestamp = now_iso();
    update_meta_entry(
        data_dir,
        section,
        key,
        Some(&timestamp),
        Some("unknown"),
        None,
    );
}

fn is_onepassword_managed(data_dir: &Path, key: &str, section: &str) -> bool {
    if section != SHARED_VAULT_SECTION {
        return false;
    }
    load_sources(data_dir)
        .map(|sources| sources.entries.contains_key(key))
        .unwrap_or(false)
}

fn push_previous_locked(data_dir: &Path, section: &str, key: &str, value: &str, actor: &str) {
    if section != SHARED_VAULT_SECTION {
        return;
    }
    let vm = VaultManager::new(data_dir);
    let mut previous = read_previous(data_dir);
    let Some(shared) = previous.get_mut("shared").and_then(Value::as_object_mut) else {
        return;
    };
    shared.insert(
        key.to_string(),
        serde_json::json!({
            "value": vm.encrypt(value),
            "replaced_at": now_iso(),
            "replaced_by": actor,
        }),
    );
    write_json_file(&previous_path(data_dir), &Value::Object(previous));
}

/// Port of v1 `set_value`: store one value and keep one previous shared generation.
pub fn set_value(
    data_dir: &Path,
    section: &str,
    key: &str,
    value: &str,
    actor: &str,
) -> Result<(), VaultWriteError> {
    validate_key(key).map_err(|error| VaultWriteError::Ops(VaultOpsError(error.0)))?;
    if value.is_empty() {
        return Err(VaultWriteError::Ops(VaultOpsError(
            "Value must be a non-empty string".to_string(),
        )));
    }
    if section == SHARED_VAULT_SECTION
        && actor != "sync"
        && is_onepassword_managed(data_dir, key, section)
    {
        return Err(VaultWriteError::Ownership(VaultOwnershipError(format!(
            "{key} is managed by 1Password; change it in 1Password and run `animaworks vault sync`"
        ))));
    }
    let vm = VaultManager::new(data_dir);
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let existing = vm.get(section, key);
    if let Some(existing) = existing {
        push_previous_locked(data_dir, section, key, &existing, actor);
    }
    vm.store(section, key, value)
        .map_err(|error| VaultWriteError::Ops(VaultOpsError(error.to_string())))?;
    update_meta_entry_locked(data_dir, section, key, Some(&now_iso()), Some(actor), None);
    Ok(())
}

/// Port of v1 `delete_value`: remove one value, keeping it as previous when shared.
pub fn delete_value(
    data_dir: &Path,
    section: &str,
    key: &str,
    actor: &str,
) -> Result<bool, VaultWriteError> {
    validate_key(key).map_err(|error| VaultWriteError::Ops(VaultOpsError(error.0)))?;
    if section == SHARED_VAULT_SECTION && is_onepassword_managed(data_dir, key, section) {
        return Err(VaultWriteError::Ownership(VaultOwnershipError(format!(
            "{key} is managed by 1Password; change it in 1Password and run `animaworks vault sync`"
        ))));
    }
    let vm = VaultManager::new(data_dir);
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let existing = vm.get(section, key);
    let Some(existing) = existing else {
        return Ok(false);
    };
    push_previous_locked(data_dir, section, key, &existing, actor);
    let deleted = vm
        .delete(section, key)
        .map_err(|error| VaultWriteError::Ops(VaultOpsError(error.to_string())))?;
    if deleted {
        update_meta_entry_locked(data_dir, section, key, Some(&now_iso()), Some(actor), None);
    }
    Ok(deleted)
}

/// Port of v1 `rollback`: restore the previous shared value for *key*.
pub fn rollback(data_dir: &Path, key: &str, actor: &str) -> Result<bool, VaultOpsError> {
    validate_key(key).map_err(|error| VaultOpsError(error.0))?;
    let vm = VaultManager::new(data_dir);
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut previous = read_previous(data_dir);
    let Some(entry) = previous
        .get("shared")
        .and_then(Value::as_object)
        .and_then(|shared| shared.get(key))
        .and_then(Value::as_object)
    else {
        return Ok(false);
    };
    let Some(encrypted_previous) = entry.get("value").and_then(Value::as_str) else {
        return Ok(false);
    };
    if encrypted_previous.is_empty() {
        return Ok(false);
    }
    let current = vm.get(SHARED_VAULT_SECTION, key);
    let restored = vm.decrypt(encrypted_previous);
    vm.store(SHARED_VAULT_SECTION, key, &restored)
        .map_err(|error| VaultOpsError(error.to_string()))?;

    if let Some(shared) = previous.get_mut("shared").and_then(Value::as_object_mut) {
        if current.is_none() {
            map_remove_ordered(shared, key);
        } else if let Some(current) = current {
            shared.insert(
                key.to_string(),
                serde_json::json!({
                    "value": vm.encrypt(&current),
                    "replaced_at": now_iso(),
                    "replaced_by": actor,
                }),
            );
        }
    }
    write_json_file(&previous_path(data_dir), &Value::Object(previous));
    update_meta_entry_locked(
        data_dir,
        SHARED_VAULT_SECTION,
        key,
        Some(&now_iso()),
        Some(actor),
        None,
    );
    Ok(true)
}

fn selected_keys(
    keys: Option<&[String]>,
    sources_entries: &BTreeMap<String, VaultSourceEntry>,
) -> Vec<String> {
    match keys {
        None => sources_entries.keys().cloned().collect(),
        Some(keys) => {
            let mut ordered = Vec::new();
            let mut seen = BTreeSet::new();
            for key in keys {
                if seen.insert(key.clone()) {
                    ordered.push(key.clone());
                }
            }
            ordered
        }
    }
}

/// One key's sync state. The remote value is deliberately kept out of `Debug`.
pub struct SyncItem {
    pub key: String,
    pub status: String,
    pub error: Option<String>,
    remote_value: Option<String>,
}

impl fmt::Debug for SyncItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncItem")
            .field("key", &self.key)
            .field("status", &self.status)
            .field("error", &self.error)
            .finish()
    }
}

/// Port of v1 `check`: compare local and remote values and record metadata.
pub fn check(
    data_dir: &Path,
    client: &mut OnePasswordClient,
    keys: Option<&[String]>,
) -> Result<IndexMap<String, String>, VaultSourceError> {
    let sources = load_sources(data_dir)?;
    let vm = VaultManager::new(data_dir);
    let mut results: IndexMap<String, String> = IndexMap::new();
    for key in selected_keys(keys, &sources.entries) {
        let Some(entry) = sources.entries.get(&key) else {
            results.insert(key, CHECK_ERROR.to_string());
            continue;
        };
        let remote = match client.read(&entry.ref_) {
            Ok(remote) => remote,
            Err(_) => {
                results.insert(key, CHECK_ERROR.to_string());
                continue;
            }
        };
        let local = vm.get(SHARED_VAULT_SECTION, &key);
        let status = match local {
            None => CHECK_MISSING_LOCAL,
            Some(local) if local.is_empty() => CHECK_MISSING_LOCAL,
            Some(_) if remote.is_empty() => CHECK_MISSING_REMOTE,
            Some(local) => {
                let local_hash = Sha256::digest(local.as_bytes());
                let remote_hash = Sha256::digest(remote.as_bytes());
                if local_hash == remote_hash {
                    CHECK_SAME
                } else {
                    CHECK_DIFFERS
                }
            }
        };
        results.insert(key, status.to_string());
    }

    let mut sorted_results = Map::new();
    let mut sorted_keys: Vec<&String> = results.keys().collect();
    sorted_keys.sort();
    for key in sorted_keys {
        if let Some(status) = results.get(key) {
            sorted_results.insert(key.clone(), Value::String(status.clone()));
        }
    }
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = read_meta(data_dir);
    meta.insert(
        "last_check".to_string(),
        serde_json::json!({
            "at": now_iso(),
            "results": Value::Object(sorted_results),
        }),
    );
    write_meta(data_dir, &meta);
    Ok(results)
}

/// Port of v1 `plan_sync`: compare 1Password values without exposing them.
pub fn plan_sync(
    data_dir: &Path,
    client: &mut OnePasswordClient,
    keys: Option<&[String]>,
) -> Result<Vec<SyncItem>, VaultSourceError> {
    let sources = load_sources(data_dir)?;
    let vm = VaultManager::new(data_dir);
    let mut plan = Vec::new();
    for key in selected_keys(keys, &sources.entries) {
        let Some(entry) = sources.entries.get(&key) else {
            plan.push(SyncItem {
                key,
                status: STATUS_ERROR.to_string(),
                error: Some("not registered in vault_sources.json".to_string()),
                remote_value: None,
            });
            continue;
        };
        let remote = match client.read(&entry.ref_) {
            Ok(remote) => remote,
            Err(error) => {
                plan.push(SyncItem {
                    key,
                    status: STATUS_ERROR.to_string(),
                    error: Some(error.0),
                    remote_value: None,
                });
                continue;
            }
        };
        let status = if remote.is_empty() {
            STATUS_EMPTY_REMOTE
        } else {
            match vm.get(SHARED_VAULT_SECTION, &key) {
                None => STATUS_NEW,
                Some(local) if local.is_empty() => STATUS_NEW,
                Some(local) if local == remote => STATUS_UNCHANGED,
                Some(_) => STATUS_CHANGED,
            }
        };
        plan.push(SyncItem {
            key,
            status: status.to_string(),
            error: None,
            remote_value: Some(remote),
        });
    }
    Ok(plan)
}

fn record_sync_results(data_dir: &Path, plan: &[SyncItem], applied: &[String]) {
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut meta = read_meta(data_dir);
    for item in plan {
        if item.status == STATUS_UNCHANGED || applied.contains(&item.key) {
            set_last_check_result(&mut meta, &item.key, Some(CHECK_SAME));
        } else if item.status == STATUS_EMPTY_REMOTE {
            set_last_check_result(&mut meta, &item.key, Some(CHECK_MISSING_REMOTE));
        }
    }
    write_meta(data_dir, &meta);
}

/// Port of v1 `apply_sync`: write new/changed items and update sync metadata.
pub fn apply_sync(
    data_dir: &Path,
    plan: &[SyncItem],
    actor: &str,
) -> Result<Vec<String>, VaultOpsError> {
    let mut applied = Vec::new();
    let readable = [
        STATUS_UNCHANGED,
        STATUS_NEW,
        STATUS_CHANGED,
        STATUS_EMPTY_REMOTE,
    ];
    let synced_at = now_iso();
    for item in plan {
        if item.status == STATUS_NEW || item.status == STATUS_CHANGED {
            let Some(value) = item.remote_value.as_deref() else {
                continue;
            };
            set_value(data_dir, SHARED_VAULT_SECTION, &item.key, value, actor).map_err(
                |error| match error {
                    VaultWriteError::Ops(error) => error,
                    VaultWriteError::Ownership(error) => VaultOpsError(error.0),
                },
            )?;
            applied.push(item.key.clone());
        }
        if readable.contains(&item.status.as_str()) {
            update_meta_entry(
                data_dir,
                SHARED_VAULT_SECTION,
                &item.key,
                None,
                None,
                Some(&synced_at),
            );
        }
    }
    record_sync_results(data_dir, plan, &applied);
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn write_json(path: &Path, value: Value) {
        fs::write(path, serde_json::to_string_pretty(&value).unwrap() + "\n").unwrap();
    }

    fn write_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn make_data(tmp: &Path) -> (PathBuf, VaultManager) {
        let data = tmp.join("data");
        fs::create_dir_all(&data).unwrap();
        let vault = VaultManager::new(&data);
        assert!(vault.generate_key().unwrap());
        (data, vault)
    }

    fn read_meta(data: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(data.join(META_FILENAME)).unwrap()).unwrap()
    }

    #[test]
    fn load_sources_defaults_and_validates() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();

        let defaults = load_sources(&data).unwrap();
        assert_eq!(defaults.version, 1);
        assert_eq!(defaults.onepassword.command, vec!["op"]);
        assert_eq!(defaults.onepassword.timeout_s, 30.0);
        assert!(defaults.entries.is_empty());

        write_json(
            &data.join("vault_sources.json"),
            serde_json::json!({
                "version": 1,
                "onepassword": {
                    "command": ["made-up-op", "--flag"],
                    "write_command": ["made-up-write"],
                    "timeout_s": 7.5
                },
                "entries": {
                    "MADE_UP_KEY": {
                        "ref": "op://MadeUpVault/MadeUpItem/field",
                        "added_at": "2026-01-02T03:04:05+00:00"
                    }
                }
            }),
        );
        let loaded = load_sources(&data).unwrap();
        assert_eq!(loaded.onepassword.command, vec!["made-up-op", "--flag"]);
        assert_eq!(
            loaded.onepassword.write_command,
            Some(vec!["made-up-write".to_string()])
        );
        assert_eq!(loaded.onepassword.timeout_s, 7.5);
        assert_eq!(
            loaded.entries["MADE_UP_KEY"].ref_,
            "op://MadeUpVault/MadeUpItem/field"
        );
        assert_eq!(
            loaded.entries["MADE_UP_KEY"].added_at,
            "2026-01-02T03:04:05+00:00"
        );

        write_json(
            &data.join("vault_sources.json"),
            serde_json::json!({"onepassword": {"command": [], "timeout_s": 1}}),
        );
        assert!(load_sources(&data).is_err());

        write_json(
            &data.join("vault_sources.json"),
            serde_json::json!({"entries": {"BAD/KEY": {"ref": "op://V/I/f", "added_at": "x"}}}),
        );
        assert!(load_sources(&data).is_err());
    }

    #[test]
    fn onepassword_available_uses_injected_absolute_path() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("made_up_op");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let client =
            OnePasswordClient::new(vec![script.to_string_lossy().into_owned()], 3.0, None).unwrap();
        assert!(client.available(None));
        assert_eq!(client.write_command, client.command);

        let missing = OnePasswordClient::new(
            vec![tmp.path().join("missing_op").to_string_lossy().into_owned()],
            3.0,
            Some(vec!["made-up-write".to_string()]),
        )
        .unwrap();
        assert!(!missing.available(None));
        assert_eq!(missing.write_command, vec!["made-up-write"]);

        assert!(OnePasswordClient::new(vec![], 1.0, None).is_err());
    }

    #[test]
    fn overview_and_last_check_summary_are_ordered_and_value_free() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();

        write_json(
            &data.join("vault.json"),
            serde_json::json!({
                "zeta": {"ZED_KEY": "made-up-z"},
                "shared": {
                    "BETA_TOKEN": "",
                    "ALPHA_API_KEY": "made-up-a"
                },
                "alice": {"ALICE_KEY": "made-up-alice"}
            }),
        );
        write_json(
            &data.join("vault_sources.json"),
            serde_json::json!({
                "entries": {
                    "ALPHA_API_KEY": {
                        "ref": "op://Vault/Alpha/field",
                        "added_at": "2026-01-01T00:00:00+00:00"
                    },
                    "GHOST_KEY": {
                        "ref": "op://Vault/Ghost/field",
                        "added_at": "2026-01-02T00:00:00+00:00"
                    }
                }
            }),
        );
        write_json(
            &data.join("vault_meta.json"),
            serde_json::json!({
                "entries": {
                    "shared/ALPHA_API_KEY": {
                        "updated_at": "2026-01-03T00:00:00+00:00",
                        "updated_by": "owner",
                        "last_synced_at": "2026-01-04T00:00:00+00:00"
                    },
                    "shared/GHOST_KEY": {
                        "updated_by": "owner"
                    }
                },
                "last_check": {
                    "at": "2026-01-05T00:00:00+00:00",
                    "results": {
                        "ALPHA_API_KEY": "same",
                        "BETA_TOKEN": "differs",
                        "GHOST_KEY": "same"
                    }
                }
            }),
        );

        let rows = entries_overview(&data);
        assert_eq!(
            rows.iter()
                .map(|row| (row.section.as_str(), row.key.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("alice", "ALICE_KEY"),
                ("shared", "ALPHA_API_KEY"),
                ("shared", "BETA_TOKEN"),
                ("zeta", "ZED_KEY"),
                ("shared", "GHOST_KEY"),
            ]
        );
        let alpha = &rows[1];
        assert_eq!(alpha.owner, "onepassword");
        assert!(alpha.is_set);
        assert_eq!(alpha.updated_by, serde_json::json!("owner"));
        assert_eq!(alpha.last_check, serde_json::json!("same"));
        let beta = &rows[2];
        assert_eq!(beta.owner, "local");
        assert!(!beta.is_set);
        assert_eq!(beta.last_check, serde_json::json!("differs"));
        let ghost = &rows[4];
        assert_eq!(ghost.owner, "onepassword");
        assert!(!ghost.is_set);
        assert_eq!(ghost.updated_by, serde_json::json!("owner"));
        assert!(ghost.updated_at.is_null());
        assert_eq!(rows[3].owner, "local");
        assert!(rows[3].last_check.is_null());

        let summary = last_check_summary(&data).unwrap();
        assert_eq!(summary.at, serde_json::json!("2026-01-05T00:00:00+00:00"));
        assert_eq!(
            summary.counts,
            BTreeMap::from([("differs".to_string(), 1), ("same".to_string(), 2)])
        );

        write_json(
            &data.join("vault_meta.json"),
            serde_json::json!({"entries": {}}),
        );
        assert!(last_check_summary(&data).is_none());
    }

    #[test]
    fn onepassword_runner_passes_only_the_server_env_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("env_op");
        write_script(
            &script,
            "#!/bin/sh\nprintf '%s|%s' \"$AW_SNAPSHOT_MARK\" \"$HOME\"\n",
        );
        let env = std::collections::BTreeMap::from([(
            "AW_SNAPSHOT_MARK".to_string(),
            "from-snapshot".to_string(),
        )]);
        let mut client =
            OnePasswordClient::new(vec![script.to_string_lossy().into_owned()], 2.0, None)
                .unwrap()
                .with_env(env);
        assert_eq!(
            client.read("op://MadeUpVault/MadeUpItem/field").unwrap(),
            "from-snapshot|"
        );
    }

    #[test]
    fn onepassword_runner_reads_fails_times_out_and_uses_injected_path_env() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_script = tmp.path().join("ok_op");
        write_script(
            &ok_script,
            "#!/bin/sh\n[ \"$1\" = read ] || exit 9\n[ \"$2\" = --no-newline ] || exit 9\nprintf 'made-up-read-value'\n",
        );
        let mut client = OnePasswordClient::new(
            vec![ok_script.to_string_lossy().into_owned()],
            30.0,
            Some(vec!["made-up-write".to_string()]),
        )
        .unwrap();
        assert_eq!(
            client.read("op://MadeUpVault/MadeUpItem/field").unwrap(),
            "made-up-read-value"
        );
        assert_eq!(client.request_count(), 1);

        let fail_script = tmp.path().join("fail_op");
        write_script(
            &fail_script,
            "#!/bin/sh\necho 'made-up first failure line' >&2\necho 'made-up second line' >&2\nexit 3\n",
        );
        let mut failing =
            OnePasswordClient::new(vec![fail_script.to_string_lossy().into_owned()], 30.0, None)
                .unwrap();
        let error = failing
            .read("op://MadeUpVault/MadeUpItem/field")
            .unwrap_err();
        assert!(error.0.contains("made-up first failure line"));
        assert!(!error.0.contains("made-up second line"));
        assert_eq!(failing.request_count(), 1);

        let slow_script = tmp.path().join("slow_op");
        write_script(&slow_script, "#!/bin/sh\nexec /bin/sleep 5\n");
        let mut slow =
            OnePasswordClient::new(vec![slow_script.to_string_lossy().into_owned()], 0.05, None)
                .unwrap();
        let error = slow.read("op://MadeUpVault/MadeUpItem/field").unwrap_err();
        assert!(error.0.contains("timed out"), "unexpected: {}", error.0);
        assert_eq!(slow.request_count(), 1);

        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake_op = bin.join("op");
        write_script(&fake_op, "#!/bin/sh\nprintf 'made-up-path-op'\n");
        let path_client = OnePasswordClient::new(vec!["op".to_string()], 2.0, None).unwrap();
        assert!(path_client.available(Some(bin.to_str().unwrap())));
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(!path_client.available(Some(empty.to_str().unwrap())));
    }

    #[test]
    fn check_plan_apply_are_value_free_and_preview_writes_only_its_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, vault) = make_data(tmp.path());
        vault
            .store(SHARED_VAULT_SECTION, "ALPHA_API_KEY", "made-up-alpha")
            .unwrap();
        vault
            .store(SHARED_VAULT_SECTION, "BETA_TOKEN", "made-up-old-beta")
            .unwrap();
        vault
            .store(SHARED_VAULT_SECTION, "EMPTY_KEY", "made-up-local-empty")
            .unwrap();

        let script = tmp.path().join("fake_op");
        write_script(
            &script,
            "#!/bin/sh\ncase \"$3\" in\n  op://MadeUpVault/Alpha/field) printf 'made-up-alpha' ;;\n  op://MadeUpVault/Beta/field) printf 'made-up-beta' ;;\n  op://MadeUpVault/New/field) printf 'made-up-new' ;;\n  op://MadeUpVault/Empty/field) printf '' ;;\n  op://MadeUpVault/Broken/field) echo 'made-up failure' >&2; exit 1 ;;\n  *) exit 4 ;;\nesac\n",
        );
        write_json(
            &data.join(SOURCES_FILENAME),
            serde_json::json!({
                "version": 1,
                "onepassword": {
                    "command": [script.to_string_lossy()],
                    "timeout_s": 30.0
                },
                "entries": {
                    "ALPHA_API_KEY": {"ref": "op://MadeUpVault/Alpha/field", "added_at": "2026-01-01T00:00:00+00:00"},
                    "BETA_TOKEN": {"ref": "op://MadeUpVault/Beta/field", "added_at": "2026-01-01T00:00:00+00:00"},
                    "BROKEN_KEY": {"ref": "op://MadeUpVault/Broken/field", "added_at": "2026-01-01T00:00:00+00:00"},
                    "EMPTY_KEY": {"ref": "op://MadeUpVault/Empty/field", "added_at": "2026-01-01T00:00:00+00:00"},
                    "NEW_KEY": {"ref": "op://MadeUpVault/New/field", "added_at": "2026-01-01T00:00:00+00:00"}
                }
            }),
        );
        write_json(
            &data.join(META_FILENAME),
            serde_json::json!({
                "entries": {"shared/ALPHA_API_KEY": {"updated_by": "owner"}},
                "last_check": {"at": "2026-01-01T00:00:00+00:00", "results": {"ALPHA_API_KEY": "differs"}}
            }),
        );

        let mut client =
            OnePasswordClient::new(vec![script.to_string_lossy().into_owned()], 30.0, None)
                .unwrap();
        let results = check(&data, &mut client, None).unwrap();
        let ordered: Vec<(&str, &str)> = results
            .iter()
            .map(|(key, status)| (key.as_str(), status.as_str()))
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("ALPHA_API_KEY", "same"),
                ("BETA_TOKEN", "differs"),
                ("BROKEN_KEY", "error"),
                ("EMPTY_KEY", "missing_remote"),
                ("NEW_KEY", "missing_local"),
            ]
        );
        assert_eq!(client.request_count(), 5);
        let meta = read_meta(&data);
        assert_eq!(meta["last_check"]["results"]["ALPHA_API_KEY"], "same");
        assert_eq!(meta["last_check"]["results"]["BROKEN_KEY"], "error");
        assert_eq!(
            meta["entries"]["shared/ALPHA_API_KEY"]["updated_by"],
            "owner"
        );

        let vault_before = fs::read_to_string(data.join("vault.json")).unwrap();
        let meta_before = fs::read_to_string(data.join(META_FILENAME)).unwrap();
        let plan = plan_sync(&data, &mut client, None).unwrap();
        let statuses: Vec<(&str, &str)> = plan
            .iter()
            .map(|item| (item.key.as_str(), item.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("ALPHA_API_KEY", STATUS_UNCHANGED),
                ("BETA_TOKEN", STATUS_CHANGED),
                ("BROKEN_KEY", STATUS_ERROR),
                ("EMPTY_KEY", STATUS_EMPTY_REMOTE),
                ("NEW_KEY", STATUS_NEW),
            ]
        );
        assert_eq!(client.request_count(), 10);
        assert_eq!(
            fs::read_to_string(data.join("vault.json")).unwrap(),
            vault_before
        );
        assert_eq!(
            fs::read_to_string(data.join(META_FILENAME)).unwrap(),
            meta_before
        );

        let applied = apply_sync(&data, &plan, "sync").unwrap();
        assert_eq!(
            applied,
            vec!["BETA_TOKEN".to_string(), "NEW_KEY".to_string()]
        );
        assert_eq!(
            vault.get(SHARED_VAULT_SECTION, "BETA_TOKEN").as_deref(),
            Some("made-up-beta")
        );
        assert_eq!(
            vault.get(SHARED_VAULT_SECTION, "NEW_KEY").as_deref(),
            Some("made-up-new")
        );
        let previous = read_previous(&data);
        assert_eq!(
            vault.decrypt(previous["shared"]["BETA_TOKEN"]["value"].as_str().unwrap()),
            "made-up-old-beta"
        );
        assert!(previous["shared"].get("NEW_KEY").is_none());
        let meta = read_meta(&data);
        assert_eq!(meta["entries"]["shared/BETA_TOKEN"]["updated_by"], "sync");
        assert!(meta["entries"]["shared/BETA_TOKEN"]["last_synced_at"].is_string());
        assert_eq!(meta["entries"]["shared/NEW_KEY"]["updated_by"], "sync");
        assert_eq!(meta["last_check"]["results"]["BETA_TOKEN"], "same");
        assert_eq!(meta["last_check"]["results"]["NEW_KEY"], "same");
        assert_eq!(meta["last_check"]["results"]["EMPTY_KEY"], "missing_remote");
        assert_eq!(meta["last_check"]["results"]["BROKEN_KEY"], "error");

        // A legacy VaultManager write records metadata as unknown and clears the
        // shared key's last_check result without touching the other results.
        fs::write(
            data.join(META_FILENAME),
            serde_json::to_string_pretty(&serde_json::json!({
                "entries": meta["entries"],
                "last_check": {
                    "at": "2026-01-02T00:00:00+00:00",
                    "results": {"ALPHA_API_KEY": "same", "DIRECT_KEY": "same"}
                }
            }))
            .unwrap()
                + "\n",
        )
        .unwrap();
        record_direct_write(&data, SHARED_VAULT_SECTION, "DIRECT_KEY");
        let meta = read_meta(&data);
        assert_eq!(
            meta["entries"]["shared/DIRECT_KEY"]["updated_by"],
            "unknown"
        );
        assert!(meta["entries"]["shared/DIRECT_KEY"]["updated_at"].is_string());
        assert_eq!(meta["last_check"]["results"]["ALPHA_API_KEY"], "same");
        assert!(meta["last_check"]["results"].get("DIRECT_KEY").is_none());
    }

    #[test]
    fn write_ops_keep_previous_generations_and_managed_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, vault) = make_data(tmp.path());
        write_json(
            &data.join(SOURCES_FILENAME),
            serde_json::json!({
                "version": 1,
                "onepassword": {"command": ["made-up-unused-op"]},
                "entries": {
                    "ALPHA_API_KEY": {
                        "ref": "op://MadeUpVault/Alpha/field",
                        "added_at": "2026-01-01T00:00:00+00:00"
                    }
                }
            }),
        );
        write_json(
            &data.join(META_FILENAME),
            serde_json::json!({
                "entries": {},
                "last_check": {
                    "at": "2026-01-01T00:00:00+00:00",
                    "results": {"LOCAL_KEY": "same", "ALPHA_API_KEY": "same"}
                }
            }),
        );

        assert!(set_value(&data, SHARED_VAULT_SECTION, "BAD/KEY", "x", "owner").is_err());
        assert!(matches!(
            set_value(&data, SHARED_VAULT_SECTION, "LOCAL_KEY", "", "owner"),
            Err(VaultWriteError::Ops(_))
        ));
        set_value(
            &data,
            SHARED_VAULT_SECTION,
            "LOCAL_KEY",
            "made-up-first",
            "owner",
        )
        .unwrap();
        assert!(read_previous(&data)["shared"].get("LOCAL_KEY").is_none());
        set_value(
            &data,
            SHARED_VAULT_SECTION,
            "LOCAL_KEY",
            "made-up-second",
            "owner",
        )
        .unwrap();
        let previous = read_previous(&data);
        assert_eq!(
            vault.decrypt(previous["shared"]["LOCAL_KEY"]["value"].as_str().unwrap()),
            "made-up-first"
        );
        assert_eq!(previous["shared"]["LOCAL_KEY"]["replaced_by"], "owner");
        let meta = read_meta(&data);
        assert_eq!(meta["entries"]["shared/LOCAL_KEY"]["updated_by"], "owner");
        assert!(meta["last_check"]["results"].get("LOCAL_KEY").is_none());
        assert_eq!(meta["last_check"]["results"]["ALPHA_API_KEY"], "same");

        assert!(!delete_value(&data, SHARED_VAULT_SECTION, "MISSING_KEY", "owner").unwrap());
        assert!(delete_value(&data, SHARED_VAULT_SECTION, "LOCAL_KEY", "owner").unwrap());
        assert!(vault.get(SHARED_VAULT_SECTION, "LOCAL_KEY").is_none());
        let previous = read_previous(&data);
        assert_eq!(
            vault.decrypt(previous["shared"]["LOCAL_KEY"]["value"].as_str().unwrap()),
            "made-up-second"
        );

        assert!(rollback(&data, "LOCAL_KEY", "owner").unwrap());
        assert_eq!(
            vault.get(SHARED_VAULT_SECTION, "LOCAL_KEY").as_deref(),
            Some("made-up-second")
        );
        assert!(read_previous(&data)["shared"].get("LOCAL_KEY").is_none());
        assert!(!rollback(&data, "LOCAL_KEY", "owner").unwrap());

        vault
            .store(SHARED_VAULT_SECTION, "ALPHA_API_KEY", "made-up-managed-old")
            .unwrap();
        set_value(
            &data,
            SHARED_VAULT_SECTION,
            "ALPHA_API_KEY",
            "made-up-human",
            "owner",
        )
        .unwrap_err();
        set_value(
            &data,
            SHARED_VAULT_SECTION,
            "ALPHA_API_KEY",
            "made-up-synced",
            "sync",
        )
        .unwrap();
        assert_eq!(
            vault.get(SHARED_VAULT_SECTION, "ALPHA_API_KEY").as_deref(),
            Some("made-up-synced")
        );
        assert!(delete_value(&data, SHARED_VAULT_SECTION, "ALPHA_API_KEY", "sync").is_err());
        assert!(rollback(&data, "ALPHA_API_KEY", "owner").unwrap());
        assert_eq!(
            vault.get(SHARED_VAULT_SECTION, "ALPHA_API_KEY").as_deref(),
            Some("made-up-managed-old")
        );
        let previous = read_previous(&data);
        assert_eq!(
            vault.decrypt(
                previous["shared"]["ALPHA_API_KEY"]["value"]
                    .as_str()
                    .unwrap()
            ),
            "made-up-synced"
        );

        // Non-shared writes keep metadata but do not use previous history or clear
        // shared last_check results.
        write_json(
            &data.join(META_FILENAME),
            serde_json::json!({
                "entries": {},
                "last_check": {"at": "2026-01-01T00:00:00+00:00", "results": {"LOCAL_KEY": "same"}}
            }),
        );
        set_value(&data, "alice", "ALICE_KEY", "made-up-alice", "owner").unwrap();
        assert!(read_previous(&data)["shared"].get("ALICE_KEY").is_none());
        let meta = read_meta(&data);
        assert_eq!(meta["entries"]["alice/ALICE_KEY"]["updated_by"], "owner");
        assert_eq!(meta["last_check"]["results"]["LOCAL_KEY"], "same");
    }
}
