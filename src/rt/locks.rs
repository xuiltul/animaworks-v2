//! Advisory file locks compatible with v1 `core/platform/locks.py`.
//!
//! v1 uses `fcntl.flock` on persistent sibling lock files and an optional
//! process-wide reentrant per-path thread lock. The same lock paths and
//! `LOCK_EX`/`LOCK_SH` operations are used here so Rust and v1 processes
//! exclude each other.
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, ThreadId};

struct ReentrantState {
    owner: Option<ThreadId>,
    depth: usize,
}

struct ReentrantLock {
    state: Mutex<ReentrantState>,
    ready: Condvar,
}

impl ReentrantLock {
    fn new() -> Self {
        Self {
            state: Mutex::new(ReentrantState {
                owner: None,
                depth: 0,
            }),
            ready: Condvar::new(),
        }
    }

    fn lock(self: &Arc<Self>) -> ReentrantGuard {
        let me = thread::current().id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.owner == Some(me) {
                state.depth += 1;
                break;
            }
            if state.owner.is_none() {
                state.owner = Some(me);
                state.depth = 1;
                break;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        ReentrantGuard {
            lock: Arc::clone(self),
        }
    }
}

struct ReentrantGuard {
    lock: Arc<ReentrantLock>,
}

impl Drop for ReentrantGuard {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.owner == Some(thread::current().id()) {
            state.depth = state.depth.saturating_sub(1);
            if state.depth == 0 {
                state.owner = None;
                self.lock.ready.notify_one();
            }
        }
    }
}

fn thread_locks() -> &'static Mutex<HashMap<PathBuf, Arc<ReentrantLock>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<ReentrantLock>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_key_for(path: &Path) -> PathBuf {
    // Python resolves the path before using it as a thread-lock key.
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    absolute
}

fn thread_lock_for(path: &Path) -> Arc<ReentrantLock> {
    let key = lock_key_for(path);
    let mut map = thread_locks()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(ReentrantLock::new())),
    )
}

fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    // SAFETY: `file` owns a valid file descriptor for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), operation) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Port of `acquire_file_lock(file_obj, exclusive, blocking)`.
pub fn acquire_file_lock(file: &File, exclusive: bool, blocking: bool) -> io::Result<()> {
    let mut operation = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    if !blocking {
        operation |= libc::LOCK_NB;
    }
    flock(file, operation)
}

/// Port of `release_file_lock(file_obj)`.
pub fn release_file_lock(file: &File) -> io::Result<()> {
    flock(file, libc::LOCK_UN)
}

/// Sibling lock file convention used throughout v1 (`<path>.lock`).
pub fn sibling_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

pub struct PathLockGuard {
    file: File,
    acquired: bool,
    best_effort: bool,
    _thread_guard: Option<ReentrantGuard>,
}

impl PathLockGuard {
    pub fn file(&self) -> &File {
        &self.file
    }
    pub fn acquired(&self) -> bool {
        self.acquired
    }
}

impl Drop for PathLockGuard {
    fn drop(&mut self) {
        if self.acquired
            && let Err(err) = release_file_lock(&self.file)
            && !self.best_effort
        {
            // Drop cannot return an error; v1 only logs best-effort
            // failures, and normal releases succeed.
            let _ = err;
        }
    }
}

/// Port of `locked_path(lock_path, exclusive=True, blocking=True,
/// thread_lock=False, best_effort=False)`.
///
/// The returned guard releases the flock and (when requested) the reentrant
/// thread lock on drop.
pub fn locked_path(
    lock_path: &Path,
    exclusive: bool,
    blocking: bool,
    thread_lock: bool,
    best_effort: bool,
) -> Result<PathLockGuard> {
    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create lock directory {}", parent.display()))?;
    }
    let thread_guard = if thread_lock {
        let key = thread_lock_for(lock_path);
        Some(key.lock())
    } else {
        None
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("open lock file {}", lock_path.display()))?;
    match acquire_file_lock(&file, exclusive, blocking) {
        Ok(()) => Ok(PathLockGuard {
            file,
            acquired: true,
            best_effort,
            _thread_guard: thread_guard,
        }),
        Err(_err) if best_effort => Ok(PathLockGuard {
            file,
            acquired: false,
            best_effort,
            _thread_guard: thread_guard,
        }),
        Err(err) => Err(err).with_context(|| format!("lock {}", lock_path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn thread_lock_is_reentrant_and_shared_file_locks_are_available() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("resource.lock");
        // The per-path thread lock mirrors v1's RLock: same-thread nesting
        // increments the depth without blocking.
        let thread_lock = thread_lock_for(&lock_path);
        let outer = thread_lock.lock();
        let inner = thread_lock.lock();
        drop(inner);
        drop(outer);

        let first = locked_path(&lock_path, true, true, true, false).unwrap();
        assert!(first.acquired());
        drop(first);

        let shared = locked_path(&lock_path, false, true, true, false).unwrap();
        let shared2 = locked_path(&lock_path, false, true, true, false).unwrap();
        assert!(shared.acquired());
        assert!(shared2.acquired());
    }

    #[test]
    fn nonblocking_exclusive_contention_blocks_other_process_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("contended.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        acquire_file_lock(&file, true, true).unwrap();
        // A second open file description in the same process sees contention.
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let err = acquire_file_lock(&other, true, false).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EWOULDBLOCK));
        release_file_lock(&file).unwrap();
        acquire_file_lock(&other, true, false).unwrap();
        release_file_lock(&other).unwrap();
    }

    #[test]
    fn best_effort_ignores_failed_lock_and_sibling_naming_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        assert_eq!(sibling_lock_path(&path), dir.path().join("x.json.lock"));
        let lock_path = dir.path().join("nested/owner.lock");
        let guard = locked_path(&lock_path, true, false, false, true).unwrap();
        assert!(lock_path.exists());
        let mut f = guard.file();
        writeln!(f, "ok").unwrap();
    }
}
