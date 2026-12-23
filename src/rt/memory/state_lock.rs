//! Process-safe locking for `state/current_state.md` (v1 `core/memory/state_lock.py`).
use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::rt::locks::{PathLockGuard, locked_path};
use crate::rt::memory::paths::resolve_path;

/// Thread-reentrant, process-wide exclusive lock for an Anima's state file.
#[derive(Debug, Clone)]
pub(crate) struct StateFileLock {
    anima_dir: PathBuf,
}

impl StateFileLock {
    pub(crate) fn new(anima_dir: &Path) -> Self {
        Self {
            anima_dir: anima_dir.to_path_buf(),
        }
    }

    pub(crate) fn lock_path(&self) -> PathBuf {
        self.anima_dir.join("state").join(".current_state.lock")
    }

    /// True only when *path* resolves to `<anima>/state/current_state.md`.
    pub(crate) fn is_state_file(&self, path: &Path) -> bool {
        let anima_root = resolve_path(&self.anima_dir);
        let resolved = resolve_path(path);
        resolved
            .strip_prefix(&anima_root)
            .is_ok_and(|rel| rel == Path::new("state/current_state.md"))
    }

    pub(crate) fn acquire(&self) -> Result<PathLockGuard> {
        locked_path(&self.lock_path(), true, true, true, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn locks_only_the_canonical_current_state_path() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        let lock = StateFileLock::new(&anima);
        assert_eq!(
            lock.lock_path(),
            anima.join("state").join(".current_state.lock")
        );
        assert!(lock.is_state_file(&anima.join("state").join("current_state.md")));
        assert!(!lock.is_state_file(&anima.join("state").join("current_task.md")));
        assert!(!lock.is_state_file(&dir.path().join("other").join("current_state.md")));
    }

    #[test]
    fn acquire_creates_and_releases_the_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let anima = dir.path().join("animas").join("alice");
        fs::create_dir_all(&anima).unwrap();
        let lock = StateFileLock::new(&anima);
        let guard = lock.acquire().unwrap();
        assert!(guard.acquired());
        assert!(lock.lock_path().is_file());
        drop(guard);
        let guard = lock.acquire().unwrap();
        assert!(guard.acquired());
    }
}
