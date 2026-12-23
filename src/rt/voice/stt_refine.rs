//! One-shot v1 Python worker for STT text refinement (`stt_refine_enabled`).
//!
//! v1 `core/voice/session.py` calls `core.integrations.transcribe.refine_with_llm`
//! in a thread when streaming STT was not used. The worker mirrors the child-process
//! discipline of `src/rt/assets_worker.rs`: explicit env allowlist, `env_clear`,
//! process group, kill on drop and timeout, and no pipe joins after a timeout kill.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Built-in worker source so a deployed binary needs no source checkout.
const WORKER_SOURCE: &str = include_str!("../../../scripts/voice/stt_refine_worker.py");

/// v1 has no timeout on its refinement thread; Rust bounds the child at 120 s.
pub const DEFAULT_WORKER_TIMEOUT_SECONDS: u64 = 120;

/// v1 `refine_with_llm` as the voice session uses it.
pub trait SttRefiner: Send + Sync {
    fn refine<'a>(
        &'a self,
        text: &'a str,
        language: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<String>>;
}

#[derive(Debug, Clone)]
pub struct SttRefineConfig {
    pub python: PathBuf,
    /// `None` runs the built-in worker (`python -c`); tests pass a fake script.
    pub script: Option<PathBuf>,
    pub v1_dir: Option<PathBuf>,
    pub timeout: Duration,
    /// Server env copy; only the allowlist in `worker_env` reaches the child.
    pub env: BTreeMap<String, String>,
}

impl SttRefineConfig {
    pub fn for_v1(v1_dir: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self {
            python: crate::rt::paths::v1_python_for(
                &v1_dir,
                env.get(crate::rt::paths::V1_PYTHON_ENV).map(String::as_str),
            ),
            script: None,
            v1_dir: Some(v1_dir),
            timeout: Duration::from_secs(DEFAULT_WORKER_TIMEOUT_SECONDS),
            env,
        }
    }
}

/// Environment for the child: what v1's transcribe/local_llm path reads, plus
/// `ANIMAWORKS_*` and the interpreter hygiene flags. Everything else (including
/// API keys) stays out of the process.
fn worker_env(v1_dir: Option<&Path>, source: &BTreeMap<String, String>) -> Vec<(String, String)> {
    const PASS_THROUGH: &[&str] = &[
        "PATH",
        "HOME",
        "LANG",
        "LLM_MODEL",
        "DEFAULT_LANGUAGE",
        "TRANSCRIBE_PROMPTS_DIR",
        "OLLAMA_SERVERS",
        "OLLAMA_HOST",
    ];
    let mut env = Vec::new();
    for (key, value) in source {
        let allowed = PASS_THROUGH.contains(&key.as_str())
            || key.starts_with("LC_")
            || key.starts_with("ANIMAWORKS_");
        let overridden_v1_dir = v1_dir.is_some() && key == "ANIMAWORKS_V1_DIR";
        if allowed && !overridden_v1_dir {
            env.push((key.clone(), value.clone()));
        }
    }
    if let Some(dir) = v1_dir {
        env.push((
            "ANIMAWORKS_V1_DIR".to_string(),
            dir.to_string_lossy().into_owned(),
        ));
    }
    env.push(("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string()));
    env.push(("PYTHONIOENCODING".to_string(), "utf-8".to_string()));
    env
}

#[derive(Debug, Clone)]
pub struct V1PythonRefiner {
    config: SttRefineConfig,
}

impl V1PythonRefiner {
    pub fn new(config: SttRefineConfig) -> Self {
        Self { config }
    }

    pub fn for_v1(v1_dir: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self::new(SttRefineConfig::for_v1(v1_dir, env))
    }

    pub fn config(&self) -> &SttRefineConfig {
        &self.config
    }

    /// Run one refinement request in a fresh child and return `refined_text`.
    pub async fn request(&self, text: &str, language: &str) -> Result<String> {
        let mut command = Command::new(&self.config.python);
        match &self.config.script {
            Some(script) => {
                command.arg(script);
            }
            None => {
                command.arg("-c").arg(WORKER_SOURCE);
            }
        }
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .env_clear();
        for (key, value) in worker_env(self.config.v1_dir.as_deref(), &self.config.env) {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to start STT refine worker: {} {}",
                self.config.python.display(),
                self.config.script.as_deref().map_or_else(
                    || "-c <built-in worker>".to_string(),
                    |p| p.display().to_string()
                )
            )
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("STT refine worker stdin unavailable"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("STT refine worker stdout unavailable"))?;
        let mut line = serde_json::to_vec(&json!({"text": text, "language": language}))?;
        line.push(b'\n');
        if let Err(err) = async {
            stdin.write_all(&line).await?;
            stdin.flush().await
        }
        .await
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
            bail!("STT refine worker stdin write failed: {err}");
        }
        // The worker reads stdin to EOF, so close the pipe before waiting.
        drop(stdin);

        let status = match tokio::time::timeout(self.config.timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                bail!("STT refine worker wait failed: {err}");
            }
            Err(_) => {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    // Kill the whole process group; never join the pipes after a kill.
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                }
                let _ = child.start_kill();
                let _ = child.wait().await;
                bail!(
                    "STT refine worker timed out after {:?}",
                    self.config.timeout
                );
            }
        };

        let mut output = Vec::new();
        stdout
            .read_to_end(&mut output)
            .await
            .context("STT refine worker stdout read failed")?;
        let text = String::from_utf8_lossy(&output);
        let trimmed = text.trim();
        let reply: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(err) => {
                if !status.success() {
                    bail!("STT refine worker exited with {status}: {trimmed}");
                }
                bail!("invalid STT refine worker reply: {err}: {trimmed}");
            }
        };
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return reply
                .get("refined_text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    anyhow!("invalid STT refine worker reply: missing refined_text: {trimmed}")
                });
        }
        let message = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown STT refine worker error");
        Err(anyhow!("{message}"))
    }
}

impl SttRefiner for V1PythonRefiner {
    fn refine<'a>(
        &'a self,
        text: &'a str,
        language: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(async move { self.request(text, language).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn fixture_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/stt_refine/fake_worker.py")
    }

    fn config(timeout: Duration) -> SttRefineConfig {
        SttRefineConfig {
            python: PathBuf::from("/usr/bin/python3"),
            script: Some(fixture_script()),
            v1_dir: None,
            timeout,
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn for_v1_takes_the_v1_python_from_the_env_copy() {
        let plain = SttRefineConfig::for_v1(PathBuf::from("/opt/v1"), BTreeMap::new());
        assert_eq!(plain.python, PathBuf::from("/opt/v1/.venv/bin/python"));
        assert_eq!(plain.timeout, Duration::from_secs(120));
        let env = BTreeMap::from([(
            crate::rt::paths::V1_PYTHON_ENV.to_string(),
            "/home/u/dev/animaworks/.venv/bin/python".to_string(),
        )]);
        let split = SttRefineConfig::for_v1(PathBuf::from("/opt/release"), env);
        assert_eq!(
            split.python,
            PathBuf::from("/home/u/dev/animaworks/.venv/bin/python")
        );
        assert_eq!(split.v1_dir, Some(PathBuf::from("/opt/release")));
        assert!(WORKER_SOURCE.contains("refine_with_llm"));
    }

    #[test]
    fn worker_env_passes_only_the_v1_refine_allowlist() {
        let env = BTreeMap::from([
            ("PATH".to_string(), "/bin".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
            ("LANG".to_string(), "ja_JP.UTF-8".to_string()),
            ("LC_ALL".to_string(), "ja_JP.UTF-8".to_string()),
            ("LC_CTYPE".to_string(), "UTF-8".to_string()),
            ("LLM_MODEL".to_string(), "gpt-oss:20b".to_string()),
            ("DEFAULT_LANGUAGE".to_string(), "ja".to_string()),
            ("TRANSCRIBE_PROMPTS_DIR".to_string(), "/prompts".to_string()),
            (
                "OLLAMA_SERVERS".to_string(),
                "local=http://localhost:11434".to_string(),
            ),
            (
                "OLLAMA_HOST".to_string(),
                "http://localhost:11434".to_string(),
            ),
            ("ANIMAWORKS_DATA_DIR".to_string(), "/data".to_string()),
            ("ANIMAWORKS_CUSTOM".to_string(), "yes".to_string()),
            ("ANIMAWORKS_V1_DIR".to_string(), "/stale/v1".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "leak".to_string()),
            ("OPENAI_API_KEY".to_string(), "leak".to_string()),
            ("TMPDIR".to_string(), "/tmp".to_string()),
            ("PYTHONPATH".to_string(), "/somewhere".to_string()),
        ]);
        let values = worker_env(Some(Path::new("/v1")), &env);
        let map: BTreeMap<_, _> = values.into_iter().collect();
        assert_eq!(map["PATH"], "/bin");
        assert_eq!(map["HOME"], "/home/x");
        assert_eq!(map["LANG"], "ja_JP.UTF-8");
        assert_eq!(map["LC_ALL"], "ja_JP.UTF-8");
        assert_eq!(map["LC_CTYPE"], "UTF-8");
        assert_eq!(map["LLM_MODEL"], "gpt-oss:20b");
        assert_eq!(map["DEFAULT_LANGUAGE"], "ja");
        assert_eq!(map["TRANSCRIBE_PROMPTS_DIR"], "/prompts");
        assert_eq!(map["OLLAMA_SERVERS"], "local=http://localhost:11434");
        assert_eq!(map["OLLAMA_HOST"], "http://localhost:11434");
        assert_eq!(map["ANIMAWORKS_DATA_DIR"], "/data");
        assert_eq!(map["ANIMAWORKS_CUSTOM"], "yes");
        assert_eq!(map["ANIMAWORKS_V1_DIR"], "/v1");
        assert_eq!(map["PYTHONDONTWRITEBYTECODE"], "1");
        assert_eq!(map["PYTHONIOENCODING"], "utf-8");
        assert!(!map.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!map.contains_key("OPENAI_API_KEY"));
        assert!(!map.contains_key("TMPDIR"));
        assert!(!map.contains_key("PYTHONPATH"));
    }

    #[tokio::test]
    async fn refine_sends_text_and_language_and_returns_refined_text() {
        let refiner = V1PythonRefiner::new(config(Duration::from_secs(10)));
        let refined = refiner.refine("hello world", "ja").await.unwrap();
        assert_eq!(refined, "refined:hello world|ja");
    }

    #[tokio::test]
    async fn refine_surfaces_worker_error_reply() {
        let refiner = V1PythonRefiner::new(config(Duration::from_secs(10)));
        let err = refiner.refine("error", "ja").await.unwrap_err();
        assert!(err.to_string().contains("refine failed: boom"));
    }

    #[tokio::test]
    async fn refine_rejects_malformed_worker_output() {
        let refiner = V1PythonRefiner::new(config(Duration::from_secs(10)));
        let err = refiner.refine("malformed", "ja").await.unwrap_err();
        assert!(err.to_string().contains("invalid STT refine worker reply"));

        let err = refiner.refine("missing_text", "ja").await.unwrap_err();
        assert!(err.to_string().contains("missing refined_text"));
    }

    #[tokio::test]
    async fn refine_times_out_and_kills_the_child() {
        let refiner = V1PythonRefiner::new(config(Duration::from_secs(1)));
        let started = Instant::now();
        let err = refiner.refine("timeout", "ja").await.unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn refine_reports_nonzero_exit() {
        let refiner = V1PythonRefiner::new(config(Duration::from_secs(10)));
        let err = refiner.refine("nonzero", "ja").await.unwrap_err();
        let message = err.to_string();
        assert!(message.contains("exited with"));
        assert!(message.contains("7"));
    }
}
