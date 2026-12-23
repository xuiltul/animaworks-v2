use super::Config;
use crate::rt::paths;
use crate::rt::state::{JsonWriteOptions, UpdateJsonOptions, atomic_write_json_opts, update_json};
use crate::rt::vault::{VaultManager, base_vault_key, resolve_vault_references};
use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

pub fn config_path(data_dir: Option<&Path>) -> PathBuf {
    data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::data_dir)
        .join("config.json")
}

// ── mtime cache and load_config ─────────────────────────────────────────────

struct ConfigCache {
    path: Option<PathBuf>,
    mtime: Option<SystemTime>,
    config: Option<Config>,
    vault_values: Map<String, Value>,
}

fn cache() -> &'static Mutex<ConfigCache> {
    static CACHE: OnceLock<Mutex<ConfigCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(ConfigCache {
            path: None,
            mtime: None,
            config: None,
            vault_values: Map::new(),
        })
    })
}

pub fn invalidate_cache() {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    c.path = None;
    c.mtime = None;
    c.config = None;
    c.vault_values = Map::new();
}

pub trait ConfigPathArg {
    fn resolve_config_path(self) -> PathBuf;
}
impl ConfigPathArg for &Path {
    fn resolve_config_path(self) -> PathBuf {
        self.to_path_buf()
    }
}
impl ConfigPathArg for &PathBuf {
    fn resolve_config_path(self) -> PathBuf {
        self.clone()
    }
}
impl ConfigPathArg for PathBuf {
    fn resolve_config_path(self) -> PathBuf {
        self
    }
}
impl ConfigPathArg for Option<&Path> {
    fn resolve_config_path(self) -> PathBuf {
        config_path(self)
    }
}
impl ConfigPathArg for () {
    fn resolve_config_path(self) -> PathBuf {
        config_path(None)
    }
}

/// Load `config.json` with v1 mtime caching and vault reference resolution.
pub fn load_config<P: ConfigPathArg>(path: P) -> Result<Config> {
    let path = path.resolve_config_path();
    {
        let c = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached_config) = c.config.as_ref()
            && c.path.as_ref() == Some(&path)
        {
            let disk_mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
            if disk_mtime == c.mtime {
                return Ok(cached_config.clone());
            }
        }
        // Release lock while doing I/O, while keeping cache update serialized.
        drop(c);
    }
    let (config, vault_values, mtime) = if path.is_file() {
        let raw_text = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read config from {}", path.display()))?;
        let raw_value: Value = serde_json::from_str(&raw_text).map_err(|e| {
            anyhow!(
                "Invalid JSON in {}: {}",
                path.display(),
                crate::rt::state::python_json_error(&e, &raw_text)
            )
        })?;
        if !raw_value.is_object() {
            bail!(
                "Failed to load config from {}: expected a JSON object",
                path.display()
            );
        }
        let resolved =
            resolve_vault_references(&raw_value, path.parent().unwrap_or(Path::new(".")))
                .map_err(|e| anyhow!("Failed to load config from {}: {e}", path.display()))?;
        let vault_values = collect_vault_reference_values(&raw_value, &resolved, "");
        let config = Config::from_value(resolved)
            .map_err(|e| anyhow!("Failed to load config from {}: {e}", path.display()))?;
        let mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        (config, vault_values, mtime)
    } else {
        (Config::default(), Map::new(), None)
    };
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    c.path = Some(path);
    c.mtime = mtime;
    c.config = Some(config.clone());
    c.vault_values = vault_values;
    Ok(config)
}

/// Collect resolved values at paths where raw config used `{"$vault": key}`.
fn collect_vault_reference_values(
    references: &Value,
    resolved: &Value,
    path: &str,
) -> Map<String, Value> {
    let mut found = Map::new();
    if let Some(obj) = references.as_object() {
        if obj.len() == 1 && obj.contains_key("$vault") {
            found.insert(path.to_string(), resolved.clone());
            return found;
        }
        if let Some(resolved_obj) = resolved.as_object() {
            for (key, item) in obj {
                if let Some(resolved_item) = resolved_obj.get(key) {
                    let child_path = format!("{path}/{key}");
                    for (k, v) in collect_vault_reference_values(item, resolved_item, &child_path) {
                        found.insert(k, v);
                    }
                }
            }
        }
    } else if let Some(arr) = references.as_array()
        && let Some(resolved_arr) = resolved.as_array()
    {
        for (index, item) in arr.iter().enumerate() {
            if let Some(resolved_item) = resolved_arr.get(index) {
                let child_path = format!("{path}/{index}");
                for (k, v) in collect_vault_reference_values(item, resolved_item, &child_path) {
                    found.insert(k, v);
                }
            }
        }
    }
    found
}

// ── Vault reference preservation & plaintext credential promotion ───────────

fn preserve_vault_references(
    value: &Value,
    existing: Option<&Value>,
    loaded_values: &Map<String, Value>,
    path: &str,
    updates: &mut IndexMap<String, String>,
) -> Result<Value> {
    if let Some(existing_obj) = existing.and_then(Value::as_object)
        && existing_obj.len() == 1
        && existing_obj.contains_key("$vault")
        && let Some(Value::String(key)) = existing_obj.get("$vault")
        && !key.is_empty()
    {
        if let Some(loaded) = loaded_values.get(path)
            && value != loaded
        {
            let Some(string_value) = value.as_str() else {
                bail!("Value for vault key {key} must be a string");
            };
            record_vault_update(updates, key, string_value)?;
        }
        return Ok(existing.expect("object checked above").clone());
    }
    match value {
        Value::Object(obj) => {
            let mut result = Map::new();
            for (key, item) in obj {
                let child_path = format!("{path}/{key}");
                let existing_child = existing
                    .and_then(|e| e.as_object())
                    .and_then(|m| m.get(key));
                let child = preserve_vault_references(
                    item,
                    existing_child,
                    loaded_values,
                    &child_path,
                    updates,
                )?;
                result.insert(key.clone(), child);
            }
            Ok(Value::Object(result))
        }
        Value::Array(items) => {
            let mut result = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let child_path = format!("{path}/{index}");
                let existing_child = existing
                    .and_then(Value::as_array)
                    .and_then(|a| a.get(index));
                let child = preserve_vault_references(
                    item,
                    existing_child,
                    loaded_values,
                    &child_path,
                    updates,
                )?;
                result.push(child);
            }
            Ok(Value::Array(result))
        }
        other => Ok(other.clone()),
    }
}

fn record_vault_update(
    updates: &mut IndexMap<String, String>,
    key: &str,
    value: &str,
) -> Result<()> {
    if let Some(existing) = updates.get(key)
        && existing != value
    {
        bail!("Conflicting updates for vault key: {key}");
    }
    updates.insert(key.to_string(), value.to_string());
    Ok(())
}

fn is_sensitive_key_name(name: &str) -> bool {
    let lowered = name.to_lowercase();
    ["key", "secret", "token", "password"]
        .iter()
        .any(|part| lowered.contains(part))
}

pub(crate) fn existing_vault_value(
    key: &str,
    shared: &Map<String, Value>,
    pending: &IndexMap<String, String>,
    vault: &VaultManager,
) -> Option<String> {
    if let Some(value) = pending.get(key) {
        return Some(value.clone());
    }
    match shared.get(key) {
        Some(Value::String(stored)) => Some(vault.decrypt(stored)),
        _ => None,
    }
}

pub(crate) fn choose_vault_key(
    name: &str,
    leaf: &str,
    value: &str,
    shared: &Map<String, Value>,
    pending: &IndexMap<String, String>,
    vault: &VaultManager,
) -> String {
    let base = base_vault_key(name, leaf);
    match existing_vault_value(&base, shared, pending, vault) {
        Some(existing) if existing != value => format!("CONFIG_{base}"),
        _ => base,
    }
}

fn set_json_path(value: &mut Value, path: &[&str], replacement: Value) {
    let mut cursor = value;
    for part in &path[..path.len().saturating_sub(1)] {
        cursor = match cursor {
            Value::Object(map) => match map.get_mut(*part) {
                Some(child) => child,
                None => return,
            },
            _ => return,
        };
    }
    if let Some(last) = path.last()
        && let Value::Object(map) = cursor
    {
        map.insert((*last).to_string(), replacement);
    }
}

pub(crate) fn plaintext_credential_leaves(
    payload: &Value,
) -> Vec<(Vec<String>, String, String, String)> {
    let mut leaves = Vec::new();
    let Some(credentials) = payload.get("credentials").and_then(Value::as_object) else {
        return leaves;
    };
    for (name, entry) in credentials {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if let Some(Value::String(api_key)) = entry_obj.get("api_key")
            && !api_key.is_empty()
        {
            leaves.push((
                vec![
                    "credentials".to_string(),
                    name.clone(),
                    "api_key".to_string(),
                ],
                name.clone(),
                "api_key".to_string(),
                api_key.clone(),
            ));
        }
        if let Some(Value::Object(keys)) = entry_obj.get("keys") {
            for (key_name, value) in keys {
                if !is_sensitive_key_name(key_name) {
                    continue;
                }
                if let Value::String(string_value) = value
                    && !string_value.is_empty()
                {
                    leaves.push((
                        vec![
                            "credentials".to_string(),
                            name.clone(),
                            "keys".to_string(),
                            key_name.clone(),
                        ],
                        name.clone(),
                        key_name.clone(),
                        string_value.clone(),
                    ));
                }
            }
        }
    }
    leaves
}

fn reference_plaintext_credentials(
    payload: &mut Value,
    data_dir: &Path,
    updates: &mut IndexMap<String, String>,
) -> Result<()> {
    let leaves = plaintext_credential_leaves(payload);
    if leaves.is_empty() {
        return Ok(());
    }
    let vault = VaultManager::new(data_dir);
    if !vault.has_key() {
        return Ok(());
    }
    let mut shared = vault.load_vault();
    let shared_section = match shared.get("shared").cloned() {
        Some(Value::Object(map)) => map,
        Some(_) => bail!("vault.json shared section must be an object"),
        None => Map::new(),
    };
    for (path, name, leaf, value) in leaves {
        let vault_key = choose_vault_key(&name, &leaf, &value, &shared_section, updates, &vault);
        let current = existing_vault_value(&vault_key, &shared_section, updates, &vault);
        if current.as_deref() != Some(value.as_str()) {
            record_vault_update(updates, &vault_key, &value)?;
        }
        let borrowed: Vec<&str> = path.iter().map(String::as_str).collect();
        set_json_path(payload, &borrowed, json!({"$vault": vault_key}));
    }
    // Keep `shared` alive only for reading; actual stores happen after.
    let _ = &mut shared;
    Ok(())
}

fn apply_vault_updates(data_dir: &Path, updates: &IndexMap<String, String>) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let vault = VaultManager::new(data_dir);
    let data = vault.load_vault();
    if let Some(shared) = data.get("shared")
        && !shared.is_object()
    {
        bail!("vault.json shared section must be an object");
    }
    for (key, value) in updates {
        vault.store("shared", key, value)?;
        crate::rt::vault_ops::record_direct_write(data_dir, "shared", key);
    }
    Ok(())
}

fn prepare_disk_payload(
    payload: &Value,
    existing: &Value,
    loaded_values: &Map<String, Value>,
    data_dir: &Path,
) -> Result<(Value, IndexMap<String, String>)> {
    let mut updates = IndexMap::new();
    let mut disk_payload =
        preserve_vault_references(payload, Some(existing), loaded_values, "", &mut updates)?;
    reference_plaintext_credentials(&mut disk_payload, data_dir, &mut updates)?;
    Ok((disk_payload, updates))
}

fn refresh_cache(config: Config, path: &Path, vault_values: Map<String, Value>) {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    c.path = Some(path.to_path_buf());
    c.mtime = mtime;
    c.config = Some(config);
    c.vault_values = vault_values;
}

// ── save_config / update_config ─────────────────────────────────────────────

pub fn save_config(config: &Config, data_dir: Option<&Path>) -> Result<()> {
    let path = config_path(data_dir);
    save_config_at(config, &path)
}

pub fn save_config_at(config: &Config, path: &Path) -> Result<()> {
    let payload = config.to_value();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let cached_values = {
        let c = cache().lock().unwrap_or_else(|e| e.into_inner());
        if c.path.as_deref() == Some(path) {
            c.vault_values.clone()
        } else {
            Map::new()
        }
    };
    let mut vault_values_to_store = Map::new();
    update_json(
        path,
        &UpdateJsonOptions::new(Some(0o600), true, true),
        |current| {
            let existing = current.clone();
            let loaded_values = if cached_values.is_empty() {
                // Derive loaded values from existing references where possible.
                let resolved = resolve_vault_references(&existing, parent)
                    .unwrap_or_else(|_| existing.clone());
                let values = collect_vault_reference_values(&existing, &resolved, "");
                if values.is_empty() {
                    Map::new()
                } else {
                    values
                }
            } else {
                cached_values.clone()
            };
            let (disk_payload, updates) =
                prepare_disk_payload(&payload, &existing, &loaded_values, parent)?;
            apply_vault_updates(parent, &updates)?;
            vault_values_to_store = collect_vault_reference_values(&disk_payload, &payload, "");
            *current = disk_payload;
            Ok(())
        },
    )?;
    refresh_cache(config.clone(), path, vault_values_to_store);
    Ok(())
}

/// Update config under the v1 sibling lock using the default DATA path.
pub fn update_config<F>(f: F) -> Result<Config>
where
    F: FnOnce(&mut Config) -> Result<()>,
{
    update_config_at(&config_path(None), f)
}

/// Update config at an explicit path, mirroring v1 `update_config` semantics.
pub fn update_config_at<F>(path: &Path, f: F) -> Result<Config>
where
    F: FnOnce(&mut Config) -> Result<()>,
{
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut updated_config: Option<Config> = None;
    let mut new_vault_values = Map::new();
    update_json(
        path,
        &UpdateJsonOptions::new(Some(0o600), false, false),
        |current| {
            let existing_raw = current.clone();
            let existing_is_empty = existing_raw
                .as_object()
                .map(|m| m.is_empty())
                .unwrap_or(true);
            let raw_data = if existing_is_empty {
                Config::default().to_value()
            } else {
                existing_raw.clone()
            };
            let resolved_raw = resolve_vault_references(&raw_data, parent)?;
            let loaded_values = collect_vault_reference_values(&raw_data, &resolved_raw, "");
            let mut config = Config::from_value(resolved_raw)?;
            f(&mut config)?;
            let payload = config.to_value();
            let (disk_payload, vault_updates) =
                prepare_disk_payload(&payload, &existing_raw, &loaded_values, parent)?;
            apply_vault_updates(parent, &vault_updates)?;
            if existing_is_empty
                && vault_updates.is_empty()
                && payload == Config::default().to_value()
            {
                // v1 returns existing empty object and does not create a file.
                updated_config = Some(config);
                return Ok(());
            }
            new_vault_values = collect_vault_reference_values(&disk_payload, &payload, "");
            *current = disk_payload;
            updated_config = Some(config);
            Ok(())
        },
    )?;
    let config = updated_config.ok_or_else(|| anyhow!("config update did not run"))?;
    // Even a no-write update refreshes the in-process cache in v1.
    if path.is_file() {
        refresh_cache(config.clone(), path, new_vault_values);
    } else {
        let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
        c.path = Some(path.to_path_buf());
        c.mtime = None;
        c.config = Some(config.clone());
        c.vault_values = Map::new();
    }
    Ok(config)
}

// ── Model config resolution ─────────────────────────────────────────────────

// Helper to keep `JsonWriteOptions` import available for future save helpers.
pub fn write_config_value(path: &Path, value: &Value) -> Result<()> {
    atomic_write_json_opts(
        path,
        value,
        &JsonWriteOptions {
            mode: Some(0o600),
            ..JsonWriteOptions::default()
        },
    )
}
