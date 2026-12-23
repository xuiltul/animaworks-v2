//! Child-process plumbing shared by the CLI engines: spawn in its own process group with an
//! explicit environment, feed stdin, stream stdout lines with an idle timeout, and kill the
//! whole group on timeout or drop (v1 `core/execution/process_runner.py`, `watchdog.py`).
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

pub struct Spawned {
    child: Child,
    stdout: BufReader<tokio::process::ChildStdout>,
    line_buf: Vec<u8>,
    stderr: Option<tokio::task::JoinHandle<String>>,
    stdin: Option<tokio::process::ChildStdin>,
    idle: Duration,
    /// Process group id (`process_group(0)` makes this the child pid).
    pid: u32,
}

/// Result of waiting for one stdout line while optionally watching an interrupt flag.
pub enum LineWait {
    Line(String),
    Eof,
    Timeout,
    Interrupted,
    Error(std::io::Error),
}

async fn spawn_inner(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    stdin: Option<&str>,
    keep_stdin_open: bool,
    idle: Duration,
) -> Result<Spawned> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(if stdin.is_some() || keep_stdin_open {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn {}", program.display()))?;
    let mut stdin_pipe = None;
    if let Some(text) = stdin {
        let mut pipe = child.stdin.take().context("stdin")?;
        pipe.write_all(text.as_bytes()).await?;
        if keep_stdin_open {
            stdin_pipe = Some(pipe);
        } else {
            pipe.shutdown().await?;
        }
    } else if keep_stdin_open {
        stdin_pipe = Some(child.stdin.take().context("stdin")?);
    }
    let stdout = child.stdout.take().context("stdout")?;
    let mut err = child.stderr.take().context("stderr")?;
    let pid = child.id().unwrap_or(0);
    let stderr = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = (&mut err).take(1 << 20).read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    Ok(Spawned {
        child,
        stdout: BufReader::new(stdout),
        line_buf: Vec::new(),
        stderr: Some(stderr),
        stdin: stdin_pipe,
        idle,
        pid,
    })
}

/// Start `program args` in `cwd` with exactly `env` (the parent environment is cleared),
/// write `stdin` (if any) and close it.
pub async fn spawn(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    stdin: Option<&str>,
    idle: Duration,
) -> Result<Spawned> {
    spawn_inner(program, args, cwd, env, stdin, false, idle).await
}

/// Like [`spawn`], but leave stdin piped and open for later [`Spawned::take_stdin`]
/// writes (Mode S steering).
pub async fn spawn_open(
    program: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    idle: Duration,
) -> Result<Spawned> {
    spawn_inner(program, args, cwd, env, None, true, idle).await
}

impl Spawned {
    /// Next stdout line; `Ok(None)` at EOF. Errors (and kills the group) after `idle`
    /// without output.
    pub async fn next_line(&mut self) -> Result<Option<String>> {
        self.next_line_with_timeout(self.idle).await
    }

    /// Next stdout line with an explicit timeout. Kept separate from `next_line`
    /// so the Codex engine can enforce its shorter first-event deadline while
    /// using `req.idle_timeout` after activity begins.
    pub async fn next_line_with_timeout(&mut self, timeout: Duration) -> Result<Option<String>> {
        match self.next_line_wait(timeout, None).await {
            LineWait::Line(line) => Ok(Some(line)),
            LineWait::Eof => Ok(None),
            LineWait::Timeout => {
                self.kill();
                bail!("idle timeout after {}s", timeout.as_secs())
            }
            LineWait::Interrupted => {
                self.kill();
                bail!("interrupted")
            }
            LineWait::Error(err) => Err(err.into()),
        }
    }

    /// Wait for one stdout line, polling `interrupt` roughly every 25 ms. A timeout or
    /// interrupt leaves the process alive so callers can send a protocol interrupt or SIGINT.
    pub async fn next_line_wait(
        &mut self,
        timeout: Duration,
        interrupt: Option<&std::sync::atomic::AtomicBool>,
    ) -> LineWait {
        use std::sync::atomic::Ordering;
        let deadline = tokio::time::Instant::now() + timeout;
        let outcome: std::io::Result<usize> = {
            let mut read = std::pin::pin!(self.stdout.read_until(b'\n', &mut self.line_buf));
            loop {
                if interrupt.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    return LineWait::Interrupted;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return LineWait::Timeout;
                }
                let step = remaining.min(Duration::from_millis(25));
                match tokio::time::timeout(step, &mut read).await {
                    Ok(Ok(n)) => break Ok(n),
                    Ok(Err(err)) => return LineWait::Error(err),
                    Err(_) => {}
                }
            }
        };
        match outcome {
            Ok(n) => {
                if n == 0 && self.line_buf.is_empty() {
                    LineWait::Eof
                } else {
                    let bytes = std::mem::take(&mut self.line_buf);
                    match String::from_utf8(bytes) {
                        Ok(line) => {
                            LineWait::Line(line.trim_end_matches(['\r', '\n']).to_string())
                        }
                        Err(err) => LineWait::Error(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            err,
                        )),
                    }
                }
            }
            Err(err) => LineWait::Error(err),
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Take the open stdin pipe of a process started with [`spawn_open`].
    pub fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.stdin.take()
    }

    /// SIGKILL the whole process group.
    pub fn kill(&mut self) {
        self.signal(libc::SIGKILL);
    }

    /// Send SIGINT to the whole process group.
    pub fn interrupt(&mut self) {
        self.signal(libc::SIGINT);
    }

    fn signal(&self, signal: i32) {
        if self.pid > 0 {
            unsafe {
                libc::killpg(self.pid as i32, signal);
            }
        }
    }

    /// Wait for exit; returns (exit code or -1, captured stderr up to 1 MiB).
    pub async fn finish(mut self) -> Result<(i32, String)> {
        let status = self.child.wait().await?;
        self.pid = 0;
        let stderr = match self.stderr.take() {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };
        Ok((status.code().unwrap_or(-1), stderr))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // `kill_on_drop` only kills the direct child; aborting a lane future must also kill
        // the process group (tool shells, `sleep`, engine workers) so nothing outlives the turn.
        if self.pid > 0 {
            unsafe {
                libc::killpg(self.pid as i32, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streams_lines_and_enforces_idle_timeout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let mut p = spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "cat; echo done; echo oops >&2".into()],
            dir.path(),
            &env,
            Some("hello\n"),
            Duration::from_secs(5),
        )
        .await?;
        assert_eq!(p.next_line().await?.as_deref(), Some("hello"));
        assert_eq!(p.next_line().await?.as_deref(), Some("done"));
        assert_eq!(p.next_line().await?, None);
        let (code, err) = p.finish().await?;
        assert_eq!((code, err.trim()), (0, "oops"));

        let mut slow = spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 30".into()],
            dir.path(),
            &env,
            None,
            Duration::from_millis(200),
        )
        .await?;
        assert!(slow.next_line().await.is_err());
        Ok(())
    }

    async fn wait_process_gone(pid: i32) {
        for _ in 0..100 {
            // SAFETY: signal 0 only probes existence of the recorded child pid.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("process {pid} still alive after drop/abort");
    }

    #[tokio::test]
    async fn drop_kills_the_whole_process_group() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let mut p = spawn(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 30 & echo $!; wait".into()],
            dir.path(),
            &env,
            None,
            Duration::from_secs(30),
        )
        .await?;
        let line = p.next_line().await?.expect("grandchild pid line");
        let grandchild: i32 = line.trim().parse()?;
        assert_eq!(unsafe { libc::kill(grandchild, 0) }, 0);
        drop(p);
        wait_process_gone(grandchild).await;
        Ok(())
    }

    #[tokio::test]
    async fn aborting_a_waiting_future_drops_the_process_group() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let cwd = dir.path().to_path_buf();
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut p = spawn(
                Path::new("/bin/sh"),
                &["-c".into(), "sleep 30 & echo $!; wait".into()],
                &cwd,
                &env,
                None,
                Duration::from_secs(30),
            )
            .await
            .expect("spawn");
            let line = p.next_line().await.expect("pid line").expect("pid");
            let grandchild: i32 = line.trim().parse().expect("parse pid");
            pid_tx.send(grandchild).expect("send pid");
            let _ = p.next_line().await;
        });
        let grandchild = pid_rx.await?;
        assert_eq!(unsafe { libc::kill(grandchild, 0) }, 0);
        task.abort();
        let _ = task.await;
        wait_process_gone(grandchild).await;
        Ok(())
    }

    #[test]
    fn mode_letters_round_trip() {
        for l in ["s", "c", "a", "x", "y"] {
            assert_eq!(super::super::Mode::parse(l).map(|m| m.letter()), Some(l));
        }
        assert_eq!(super::super::Mode::parse("B"), Some(super::super::Mode::A));
    }
}
