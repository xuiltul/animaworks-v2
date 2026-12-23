//! One-shot Python worker that runs v1's `ImageGenPipeline` for the browser
//! asset-generation routes. Mirrors the child-process discipline of the local
//! STT worker (`src/rt/voice/stt/local.rs`): explicit env allowlist,
//! `env_clear`, process group, kill on drop and timeout, and no pipe joins
//! after a timeout kill.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Built-in worker source so a deployed binary needs no source checkout.
const WORKER_SOURCE: &str = include_str!("../../scripts/assets/image_pipeline_worker.py");

pub const DEFAULT_WORKER_TIMEOUT_SECONDS: u64 = 3600;

#[derive(Debug, Clone)]
pub struct AssetsWorkerConfig {
    pub python: PathBuf,
    /// `None` runs the built-in worker (`python -c`); tests pass a fake script.
    pub script: Option<PathBuf>,
    pub v1_dir: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub timeout: Duration,
    /// Server env copy; only the allowlist in `worker_env` reaches the child.
    pub env: BTreeMap<String, String>,
}

impl AssetsWorkerConfig {
    pub fn for_v1(v1_dir: PathBuf, data_dir: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self {
            // The Python that runs v1 (`ANIMAWORKS_V1_PYTHON` in the server's env copy, else v1's
            // venv Python): the Linux host keeps v1's code and its Python in different places.
            python: crate::rt::paths::v1_python_for(
                &v1_dir,
                env.get(crate::rt::paths::V1_PYTHON_ENV).map(String::as_str),
            ),
            script: None,
            v1_dir: Some(v1_dir),
            data_dir,
            timeout: Duration::from_secs(DEFAULT_WORKER_TIMEOUT_SECONDS),
            env,
        }
    }
}

/// Production worker when v1's project dir is configured; otherwise a
/// placeholder that fails on first use rather than spawning the wrong venv.
pub fn production(data_dir: PathBuf, env: BTreeMap<String, String>) -> AssetsWorker {
    if let Some(v1_dir) = crate::rt::paths::v1_project_dir() {
        AssetsWorker::new(AssetsWorkerConfig::for_v1(v1_dir, data_dir, env))
    } else {
        AssetsWorker::new(AssetsWorkerConfig {
            python: PathBuf::from("python3"),
            script: None,
            v1_dir: None,
            data_dir,
            timeout: Duration::from_secs(DEFAULT_WORKER_TIMEOUT_SECONDS),
            env,
        })
    }
}

/// Non-secret environment allowlist plus the three image-provider credential
/// names v1 reads through `get_credential`.
fn worker_env(
    v1_dir: Option<&Path>,
    data_dir: &Path,
    source: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    const PASS_THROUGH: &[&str] = &[
        "PATH",
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TMPDIR",
        "TMP",
        "TEMP",
        "HF_HOME",
        "HUGGINGFACE_HUB_CACHE",
        "TRANSFORMERS_CACHE",
        "XDG_CACHE_HOME",
        "CUDA_VISIBLE_DEVICES",
        "CUDA_HOME",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "FAL_KEY",
        "NOVELAI_TOKEN",
        "MESHY_API_KEY",
    ];
    let mut env = Vec::new();
    for key in PASS_THROUGH {
        if let Some(value) = source.get(*key) {
            env.push(((*key).to_string(), value.clone()));
        }
    }
    env.push((
        "ANIMAWORKS_DATA_DIR".to_string(),
        data_dir.to_string_lossy().into_owned(),
    ));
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
pub struct AssetsWorker {
    config: AssetsWorkerConfig,
}

impl Default for AssetsWorker {
    fn default() -> Self {
        Self::new(AssetsWorkerConfig {
            python: PathBuf::new(),
            script: None,
            v1_dir: None,
            data_dir: PathBuf::new(),
            timeout: Duration::from_secs(DEFAULT_WORKER_TIMEOUT_SECONDS),
            env: BTreeMap::new(),
        })
    }
}

impl AssetsWorker {
    pub fn new(config: AssetsWorkerConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AssetsWorkerConfig {
        &self.config
    }

    /// Run one request in a fresh child and return its `result` field.
    pub async fn request(&self, request: Value) -> Result<Value> {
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
        for (key, value) in worker_env(
            self.config.v1_dir.as_deref(),
            &self.config.data_dir,
            &self.config.env,
        ) {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to start asset worker: {} {}",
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
            .ok_or_else(|| anyhow!("asset worker stdin unavailable"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("asset worker stdout unavailable"))?;
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        if let Err(err) = async {
            stdin.write_all(&line).await?;
            stdin.flush().await
        }
        .await
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
            bail!("asset worker stdin write failed: {err}");
        }
        // The worker reads stdin to EOF, so close the pipe before waiting.
        drop(stdin);

        let status = match tokio::time::timeout(self.config.timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                bail!("asset worker wait failed: {err}");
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
                bail!("asset worker timed out after {:?}", self.config.timeout);
            }
        };

        let mut output = Vec::new();
        stdout
            .read_to_end(&mut output)
            .await
            .context("asset worker stdout read failed")?;
        let text = String::from_utf8_lossy(&output);
        let trimmed = text.trim();
        let reply: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(err) => {
                if !status.success() {
                    bail!("asset worker exited with {status}: {trimmed}");
                }
                bail!("invalid asset worker reply: {err}: {trimmed}");
            }
        };
        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
        let message = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown asset worker error");
        Err(anyhow!("{message}"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn for_v1_takes_the_v1_python_from_the_env_copy() {
        use std::collections::BTreeMap;
        use std::path::PathBuf;
        let plain = super::AssetsWorkerConfig::for_v1(
            PathBuf::from("/opt/v1"),
            PathBuf::from("/data"),
            BTreeMap::new(),
        );
        assert_eq!(plain.python, PathBuf::from("/opt/v1/.venv/bin/python"));
        // Linux host: v1 code in a release copy, Python from the dev tree's venv.
        let env = BTreeMap::from([(
            crate::rt::paths::V1_PYTHON_ENV.to_string(),
            "/home/u/dev/animaworks/.venv/bin/python".to_string(),
        )]);
        let split = super::AssetsWorkerConfig::for_v1(
            PathBuf::from("/opt/release"),
            PathBuf::from("/data"),
            env,
        );
        assert_eq!(
            split.python,
            PathBuf::from("/home/u/dev/animaworks/.venv/bin/python")
        );
        assert_eq!(split.v1_dir, Some(PathBuf::from("/opt/release")));
    }

    use super::*;

    #[test]
    fn worker_env_only_passes_allowlisted_and_credentials() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "/bin".to_string());
        env.insert("FAL_KEY".to_string(), "fal".to_string());
        env.insert("NOVELAI_TOKEN".to_string(), "nov".to_string());
        env.insert("MESHY_API_KEY".to_string(), "meshy".to_string());
        env.insert("AWS_SECRET_ACCESS_KEY".to_string(), "leak".to_string());
        let values = worker_env(Some(Path::new("/v1")), Path::new("/data"), &env);
        let map: BTreeMap<_, _> = values.into_iter().collect();
        assert_eq!(map["PATH"], "/bin");
        assert_eq!(map["FAL_KEY"], "fal");
        assert_eq!(map["NOVELAI_TOKEN"], "nov");
        assert_eq!(map["MESHY_API_KEY"], "meshy");
        assert!(!map.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert_eq!(map["ANIMAWORKS_V1_DIR"], "/v1");
        assert_eq!(map["ANIMAWORKS_DATA_DIR"], "/data");
    }
}
