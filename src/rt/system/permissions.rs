//! Global permissions integrity cache, ported from v1
//! `core/config/global_permissions.py` and `server/app.py:777-840`.
//!
//! The cache captures the exact file contents and SHA-256 once when the
//! scheduler starts, writes `DATA/run/permissions_global.sha256` like v1's
//! `GlobalPermissionsCache.load`, and restores the cached contents whenever
//! `check_integrity` sees a missing, edited, or undecodable file.
//!
//! Omitted from the integrity-only port: interactive hash-change confirmation
//! (the runtime has no terminal prompt; every startup accepts the current file)
//! and regex compilation/validation for the accessors (`injection_re`,
//! `blocked_patterns`), which the integrity check does not consult.

use crate::rt::paths;
use crate::rt::system::JobFn;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Singleton-equivalent cache for `permissions.global.json`.
#[derive(Debug, Clone)]
pub struct GlobalPermissionsCache {
    file_path: PathBuf,
    cached_content: String,
    cached_hash: String,
}

impl GlobalPermissionsCache {
    /// Port of `GlobalPermissionsCache.load(path, interactive=False)`.
    ///
    /// Raises an error when the file is missing, unreadable, or invalid JSON
    /// (v1's server treats startup load failure as fatal). Writes the startup
    /// hash file under `DATA/run/permissions_global.sha256`.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            bail!(
                "permissions.global.json not found at {}. Run 'animaworks init' to generate it.",
                path.display()
            );
        }
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let parsed: Value = serde_json::from_str(&content)
            .with_context(|| format!("Invalid JSON in {}", path.display()))?;
        if !parsed.is_object() {
            bail!(
                "Invalid permissions.global.json at {}: expected a JSON object",
                path.display()
            );
        }
        let hash = sha256_hex(&content);

        let parent = path.parent().unwrap_or(Path::new("."));
        let hash_path = parent.join("run").join("permissions_global.sha256");
        if let Some(hash_parent) = hash_path.parent() {
            fs::create_dir_all(hash_parent)
                .with_context(|| format!("create directory {}", hash_parent.display()))?;
        }
        fs::write(&hash_path, &hash).with_context(|| format!("write {}", hash_path.display()))?;

        Ok(Self {
            file_path: path.to_path_buf(),
            cached_content: content,
            cached_hash: hash,
        })
    }

    /// Load from `DATA/permissions.global.json`.
    pub fn load_from_data_dir(data_dir: &Path) -> Result<Self> {
        Self::load(&paths::global_permissions_path_in(data_dir))
    }

    /// Port of `GlobalPermissionsCache.check_integrity()`.
    ///
    /// Returns `true` when the on-disk file matches the cached startup hash,
    /// `false` when it was missing/modified and has been restored from cache.
    pub fn check_integrity(&self) -> bool {
        if self.cached_content.is_empty() {
            return true;
        }
        match fs::read_to_string(&self.file_path) {
            Ok(current) if sha256_hex(&current) == self.cached_hash => true,
            Ok(_) => {
                self.restore();
                false
            }
            Err(_) => {
                eprintln!("permissions.global.json missing — restoring from cache");
                self.restore();
                false
            }
        }
    }

    fn restore(&self) {
        if let Err(err) = fs::write(&self.file_path, &self.cached_content) {
            eprintln!("Failed to restore permissions.global.json: {err}");
        } else {
            eprintln!("permissions.global.json restored from cache");
        }
    }
}

/// Shared startup cache slot owned by the scheduler's `Jobs`.
pub type SharedPermissionsCache = Arc<Mutex<Option<GlobalPermissionsCache>>>;

/// Configured 5-minute integrity job. The scheduler loads the cache into
/// `shared` once at startup; if a caller invokes the job directly without the
/// scheduler initialization, it lazily loads the file on first invocation.
pub fn configured_job(data_dir: &Path, shared: SharedPermissionsCache) -> JobFn {
    let data_dir = data_dir.to_path_buf();
    Box::new(move || {
        let data_dir = data_dir.clone();
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.is_none() {
                    match GlobalPermissionsCache::load_from_data_dir(&data_dir) {
                        Ok(cache) => *guard = Some(cache),
                        Err(err) => {
                            eprintln!(
                                "Global permissions integrity check: cache unavailable: {err:#}"
                            );
                            return Ok(());
                        }
                    }
                }
                let intact = guard
                    .as_ref()
                    .map(GlobalPermissionsCache::check_integrity)
                    .unwrap_or(true);
                eprintln!(
                    "Global permissions integrity check: {}",
                    if intact {
                        "intact"
                    } else {
                        "restored from cache"
                    }
                );
                Ok(())
            })
            .await
            .context("permissions integrity task failed")?
        })
    })
}

fn sha256_hex(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}
