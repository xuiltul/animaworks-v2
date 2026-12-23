//! The per-anima runner lock (v1 `AnimaRunner._acquire_process_lock`,
//! `core/runtime/runner.py:180-208`, released at shutdown 1058-1068).
//!
//! `DATA/run/animas/<name>.lock` is flocked exclusively and without blocking for as long as the
//! anima's services run, and `<name>.pid` beside it names the holder. v1 takes the same `flock`
//! (`core/platform/locks.py`), so a v1 runner and this supervisor can never run one anima at
//! once, and neither can two supervisors. On release the pid file is removed and the lock
//! dropped, in v1's order.

use crate::rt::internal_auth::valid_anima_name;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum ProcessLockError {
    /// Another process (v1 runner or a Rust supervisor) holds the anima's lock.
    Held {
        anima: String,
        existing_pid: String,
    },
    InvalidName(String),
    Io(std::io::Error),
}

impl std::fmt::Display for ProcessLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held {
                anima,
                existing_pid,
            } => write!(f, "{anima} is already running (pid={existing_pid})"),
            Self::InvalidName(name) => write!(f, "invalid anima name: {name:?}"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ProcessLockError {}

impl From<std::io::Error> for ProcessLockError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Held for the life of one anima's services; dropping it releases the lock.
#[derive(Debug)]
pub struct AnimaProcessLock {
    anima: String,
    pid_path: PathBuf,
    file: Option<File>,
}

impl AnimaProcessLock {
    pub fn lock_dir(data_dir: &Path) -> PathBuf {
        data_dir.join("run").join("animas")
    }

    /// Take the lock and write this process's pid, or report who holds it.
    pub fn acquire(data_dir: &Path, anima: &str) -> Result<Self, ProcessLockError> {
        if !valid_anima_name(anima) {
            return Err(ProcessLockError::InvalidName(anima.to_string()));
        }
        let lock_dir = Self::lock_dir(data_dir);
        fs::create_dir_all(&lock_dir)?;
        let lock_path = lock_dir.join(format!("{anima}.lock"));
        let pid_path = lock_dir.join(format!("{anima}.pid"));
        // v1 opens the lock file "a+".
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&lock_path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let existing_pid = if pid_path.exists() {
                    fs::read_to_string(&pid_path)?.trim().to_string()
                } else {
                    "unknown".to_string()
                };
                return Err(ProcessLockError::Held {
                    anima: anima.to_string(),
                    existing_pid,
                });
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
        fs::write(&pid_path, std::process::id().to_string())?;
        Ok(Self {
            anima: anima.to_string(),
            pid_path,
            file: Some(file),
        })
    }

    pub fn anima(&self) -> &str {
        &self.anima
    }

    /// Remove the pid file and drop the lock (also done on drop).
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = fs::remove_file(&self.pid_path);
            let _ = file.unlock();
        }
    }
}

impl Drop for AnimaProcessLock {
    fn drop(&mut self) {
        self.release_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_pid_and_refuses_a_second_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = AnimaProcessLock::acquire(tmp.path(), "hina").unwrap();
        let dir = AnimaProcessLock::lock_dir(tmp.path());
        assert_eq!(
            fs::read_to_string(dir.join("hina.pid")).unwrap(),
            std::process::id().to_string()
        );
        // flock is per open file: a second open in this same process is refused too.
        match AnimaProcessLock::acquire(tmp.path(), "hina") {
            Err(ProcessLockError::Held {
                anima,
                existing_pid,
            }) => {
                assert_eq!(anima, "hina");
                assert_eq!(existing_pid, std::process::id().to_string());
            }
            other => panic!("expected Held, got {other:?}"),
        }
        // Another anima is independent.
        let other = AnimaProcessLock::acquire(tmp.path(), "sora").unwrap();
        lock.release();
        assert!(!dir.join("hina.pid").exists());
        assert!(dir.join("hina.lock").exists());
        let again = AnimaProcessLock::acquire(tmp.path(), "hina").unwrap();
        drop(again);
        drop(other);
        assert!(!dir.join("hina.pid").exists());
        assert!(!dir.join("sora.pid").exists());
    }

    #[test]
    fn a_v1_runner_holding_the_lock_blocks_the_supervisor() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = AnimaProcessLock::lock_dir(tmp.path());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hina.pid"), "4242").unwrap();
        // What v1 does: open "a+" and fcntl.flock(LOCK_EX | LOCK_NB), from another process.
        let script = format!(
            "import fcntl,sys,time\nf=open({:?},'a+')\nfcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\nprint('locked',flush=True)\nsys.stdin.read()\n",
            dir.join("hina.lock").display().to_string()
        );
        let Ok(mut child) = std::process::Command::new("python3")
            .args(["-c", &script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            return;
        };
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "locked");
        let refused = AnimaProcessLock::acquire(tmp.path(), "hina");
        drop(child.stdin.take());
        child.wait().unwrap();
        match refused {
            Err(ProcessLockError::Held { existing_pid, .. }) => assert_eq!(existing_pid, "4242"),
            other => panic!("expected Held, got {other:?}"),
        }
        // The v1 process exited, so the lock is free again.
        AnimaProcessLock::acquire(tmp.path(), "hina").unwrap();
    }

    #[test]
    fn rejects_names_that_are_not_anima_names() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            AnimaProcessLock::acquire(tmp.path(), "../x"),
            Err(ProcessLockError::InvalidName(_))
        ));
        assert!(!AnimaProcessLock::lock_dir(tmp.path()).exists());
    }
}
