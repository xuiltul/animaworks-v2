//! Local faster-whisper / Silero STT and VAD over a persistent Python worker.
//!
//! The worker (`scripts/voice/local_models_worker.py`) runs inside the v1 venv
//! and calls v1 `VoiceSTT` / the same Silero VAD model API that v1
//! `TurnDetector` uses. Rust keeps one worker per server process, serialises
//! requests, enforces a per-request timeout and retries once after a crash.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use crate::rt::config::VoiceConfig;

use super::stream::{Decoder, Transcript};
use super::turn::Vad;

pub const DEFAULT_WORKER_TIMEOUT_SECONDS: u64 = 300;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalWhisperConfig {
    pub model: String,
    pub device: String,
    pub compute_type: String,
    pub language: Option<String>,
}

impl Default for LocalWhisperConfig {
    fn default() -> Self {
        Self {
            model: "large-v3-turbo".to_string(),
            device: "auto".to_string(),
            compute_type: "default".to_string(),
            language: None,
        }
    }
}

impl LocalWhisperConfig {
    /// Build from `VoiceConfig` (the Rust equivalent of the v1 server
    /// singleton key `(stt_model, stt_device, stt_compute_type, stt_language)`).
    pub fn from_voice_config(voice: &VoiceConfig) -> Self {
        Self {
            model: voice.stt_model.clone(),
            device: voice.stt_device.clone(),
            compute_type: voice.stt_compute_type.clone(),
            language: voice.stt_language.clone(),
        }
    }
}

/// The worker source, built into the binary so a deployed release needs no source tree.
const WORKER_SOURCE: &str = include_str!("../../../../scripts/voice/local_models_worker.py");

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub python: PathBuf,
    /// `None` runs the built-in worker source (`python -c`); tests pass a fake script.
    pub script: Option<PathBuf>,
    pub v1_dir: Option<PathBuf>,
    pub timeout: Duration,
    /// The server's env copy; only the allowlist in `worker_env` reaches the child.
    pub env: BTreeMap<String, String>,
}

impl WorkerConfig {
    /// The production worker: the Python that runs v1 (`ANIMAWORKS_V1_PYTHON` in the server's
    /// env copy, else v1's venv Python) with v1 on `sys.path`.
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

/// Non-secret environment allowlist for the child. `env_clear()` on the
/// Command ensures no API keys/tokens from the server process leak in.
fn worker_env(v1_dir: Option<&Path>, source: &BTreeMap<String, String>) -> Vec<(String, String)> {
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
    ];
    let mut env = Vec::new();
    for key in PASS_THROUGH {
        if let Some(value) = source.get(*key) {
            env.push(((*key).to_string(), value.clone()));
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

struct WorkerState {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
}

pub struct LocalModelWorker {
    config: WorkerConfig,
    inner: Mutex<WorkerState>,
    next_id: AtomicU64,
}

impl LocalModelWorker {
    pub fn new(config: WorkerConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(WorkerState {
                child: None,
                stdin: None,
                stdout: None,
            }),
            next_id: AtomicU64::new(0),
        }
    }

    async fn ensure_started(&self, state: &mut WorkerState) -> Result<()> {
        if state.child.is_some() {
            return Ok(());
        }
        let mut command = Command::new(&self.config.python);
        match &self.config.script {
            Some(script) => command.arg(script),
            None => command.arg("-c").arg(WORKER_SOURCE),
        };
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
                "failed to start local model worker: {} {}",
                self.config.python.display(),
                self.config.script.as_deref().map_or_else(
                    || "-c <built-in worker>".to_string(),
                    |p| p.display().to_string()
                )
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("local model worker stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("local model worker stdout unavailable"))?;
        state.child = Some(child);
        state.stdin = Some(stdin);
        state.stdout = Some(BufReader::new(stdout));
        Ok(())
    }

    async fn stop_worker(&self, state: &mut WorkerState) {
        state.stdin = None;
        state.stdout = None;
        if let Some(mut child) = state.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }

    /// Send one JSON request to the worker and await its matching reply.
    ///
    /// The request payload must be a JSON object; `id` is injected by the
    /// worker client and replies with a mismatched id are rejected.
    pub async fn request(&self, payload: Value) -> Result<Value> {
        let mut guard = self.inner.lock().await;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut object = match payload {
            Value::Object(map) => map,
            _ => return Err(anyhow!("local model worker request must be a JSON object")),
        };
        object.insert("id".to_string(), json!(id));
        let line = serde_json::to_string(&Value::Object(object))?;

        let mut last_crash: Option<String> = None;
        for attempt in 0..2 {
            self.ensure_started(&mut guard).await?;
            let write_result = match guard.stdin.as_mut() {
                Some(stdin) => {
                    let mut bytes = line.as_bytes().to_vec();
                    bytes.push(b'\n');
                    async {
                        stdin.write_all(&bytes).await?;
                        stdin.flush().await
                    }
                    .await
                }
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "worker stdin missing",
                )),
            };
            if let Err(err) = write_result {
                last_crash = Some(format!("worker stdin write failed: {err}"));
                self.stop_worker(&mut guard).await;
                if attempt == 0 {
                    continue;
                }
                return Err(anyhow!(last_crash.unwrap_or_default()));
            }

            let mut reply_line = String::new();
            let read_result = match guard.stdout.as_mut() {
                Some(stdout) => {
                    tokio::time::timeout(self.config.timeout, stdout.read_line(&mut reply_line))
                        .await
                }
                None => Ok(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "worker stdout missing",
                ))),
            };
            match read_result {
                Err(_elapsed) => {
                    self.stop_worker(&mut guard).await;
                    return Err(anyhow!(
                        "local model worker timed out after {:?}",
                        self.config.timeout
                    ));
                }
                Ok(Err(err)) => {
                    last_crash = Some(format!("worker stdout read failed: {err}"));
                    self.stop_worker(&mut guard).await;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(anyhow!(last_crash.unwrap_or_default()));
                }
                Ok(Ok(0)) => {
                    last_crash = Some("worker exited unexpectedly".to_string());
                    self.stop_worker(&mut guard).await;
                    if attempt == 0 {
                        continue;
                    }
                    return Err(anyhow!(last_crash.unwrap_or_default()));
                }
                Ok(Ok(_)) => {
                    let reply: Value = serde_json::from_str(reply_line.trim_end())
                        .map_err(|err| anyhow!("invalid local model worker reply: {err}"))?;
                    let reply_id = reply.get("id").and_then(Value::as_u64);
                    if reply_id != Some(id) {
                        return Err(anyhow!(
                            "local model worker reply id mismatch: expected {id}, got {reply_id:?}"
                        ));
                    }
                    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                        return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
                    }
                    let message = reply
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown worker error");
                    return Err(anyhow!("{message}"));
                }
            }
        }
        Err(anyhow!(
            last_crash.unwrap_or_else(|| "local model worker failed".to_string())
        ))
    }
}

pub struct LocalWhisper {
    config: LocalWhisperConfig,
    worker: Arc<LocalModelWorker>,
}

/// The worker is shared state the server owns (one per server, like v1's module singleton),
/// built with `WorkerConfig::for_v1` from the server's v1 dir and env copy.
impl LocalWhisper {
    pub fn with_worker(config: LocalWhisperConfig, worker: Arc<LocalModelWorker>) -> Self {
        Self { config, worker }
    }
}

impl Decoder for LocalWhisper {
    async fn decode(
        &self,
        pcm16: &[u8],
        sample_rate: u32,
        language: Option<&str>,
    ) -> Result<Transcript> {
        self.decode_with_prompt(pcm16, sample_rate, language, "")
            .await
    }

    async fn decode_with_prompt(
        &self,
        pcm16: &[u8],
        sample_rate: u32,
        language: Option<&str>,
        initial_prompt: &str,
    ) -> Result<Transcript> {
        let selected_language = language
            .map(str::to_string)
            .or_else(|| self.config.language.clone());
        let mut payload = json!({
            "op": "transcribe",
            "pcm16_b64": STANDARD.encode(pcm16),
            "sample_rate": sample_rate,
            "language": selected_language,
            "vad_filter": true,
            "model": self.config.model,
            "device": self.config.device,
            "compute_type": self.config.compute_type,
        });
        if !initial_prompt.is_empty() {
            payload["initial_prompt"] = json!(initial_prompt);
        }
        let result = self
            .worker
            .request(payload)
            .await
            .map_err(|err| anyhow!("local STT decode failed: {err}"))?;
        serde_json::from_value::<Transcript>(result)
            .map_err(|err| anyhow!("invalid local STT worker result: {err}"))
    }
}

pub struct LocalVad {
    worker: Arc<LocalModelWorker>,
}

impl LocalVad {
    pub fn with_worker(worker: Arc<LocalModelWorker>) -> Self {
        Self { worker }
    }
}

impl Vad for LocalVad {
    async fn speech_probability(&self, frame: &[u8], sample_rate: u32) -> Result<f32> {
        let payload = json!({
            "op": "vad",
            "pcm16_b64": STANDARD.encode(frame),
            "sample_rate": sample_rate,
        });
        let result = self
            .worker
            .request(payload)
            .await
            .map_err(|err| anyhow!("local VAD failed: {err}"))?;
        let probability = result
            .get("probability")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("invalid local VAD worker result: missing probability"))?;
        Ok((probability as f32).clamp(0.0, 1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tempfile::TempDir;

    fn write_script(dir: &TempDir, source: &str) -> PathBuf {
        let path = dir.path().join("fake_worker.py");
        std::fs::write(&path, source).expect("write fake worker");
        path
    }

    /// The system Python by absolute path, never a PATH lookup.
    fn config_for(script: PathBuf, timeout: Duration) -> WorkerConfig {
        WorkerConfig {
            python: PathBuf::from("/usr/bin/python3"),
            script: Some(script),
            v1_dir: None,
            timeout,
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn whisper_config_defaults_and_from_voice_config() {
        let defaults = LocalWhisperConfig::default();
        assert_eq!(defaults.model, "large-v3-turbo");
        assert_eq!(defaults.device, "auto");
        assert_eq!(defaults.compute_type, "default");
        assert_eq!(defaults.language, None);

        let voice = VoiceConfig {
            stt_model: "small".into(),
            stt_device: "cpu".into(),
            stt_compute_type: "int8".into(),
            stt_language: Some("ja".into()),
            ..Default::default()
        };
        let config = LocalWhisperConfig::from_voice_config(&voice);
        assert_eq!(config.model, "small");
        assert_eq!(config.device, "cpu");
        assert_eq!(config.compute_type, "int8");
        assert_eq!(config.language.as_deref(), Some("ja"));

        let env = BTreeMap::from([
            ("HOME".to_string(), "/home/x".to_string()),
            ("OPENAI_API_KEY".to_string(), "secret".to_string()),
        ]);
        let worker_config = WorkerConfig::for_v1(PathBuf::from("/opt/v1"), env);
        assert_eq!(
            worker_config.python,
            PathBuf::from("/opt/v1/.venv/bin/python")
        );
        assert!(worker_config.script.is_none());
        assert_eq!(
            worker_config.timeout,
            Duration::from_secs(DEFAULT_WORKER_TIMEOUT_SECONDS)
        );
        let child_env = worker_env(worker_config.v1_dir.as_deref(), &worker_config.env);
        assert!(child_env.contains(&("HOME".to_string(), "/home/x".to_string())));
        assert!(child_env.contains(&("ANIMAWORKS_V1_DIR".to_string(), "/opt/v1".to_string())));
        // Linux host: v1 code in a release copy, Python from another venv.
        let env = BTreeMap::from([(
            crate::rt::paths::V1_PYTHON_ENV.to_string(),
            "/home/u/dev/animaworks/.venv/bin/python".to_string(),
        )]);
        let worker_config = WorkerConfig::for_v1(PathBuf::from("/opt/release"), env);
        assert_eq!(
            worker_config.python,
            PathBuf::from("/home/u/dev/animaworks/.venv/bin/python")
        );
        assert_eq!(worker_config.v1_dir, Some(PathBuf::from("/opt/release")));
        assert!(!child_env.iter().any(|(key, _)| key == "OPENAI_API_KEY"));
        assert!(WORKER_SOURCE.contains("def main"));
        // Constructing a worker must not spawn a process.
        let worker = Arc::new(LocalModelWorker::new(worker_config));
        let _whisper = LocalWhisper::with_worker(LocalWhisperConfig::default(), worker.clone());
        let _vad = LocalVad::with_worker(worker);
    }

    #[tokio::test]
    async fn local_whisper_and_vad_use_protocol_fields_and_decode_replies() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            &dir,
            r#"
import base64, json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    if op == "transcribe":
        raw = base64.b64decode(req["pcm16_b64"])
        prompt = req.get("initial_prompt", "<none>")
        result = {
            "raw_text": f"{req['model']}|{req['device']}|{req['compute_type']}|{req.get('language')}|{req['vad_filter']}|{prompt}|{len(raw)}|{req['sample_rate']}",
            "language": "ja",
            "duration": 0.1,
            "segments": [{"start": 0.0, "end": 0.1, "text": "ok"}],
        }
        print(json.dumps({"id": req["id"], "ok": True, "result": result}), flush=True)
    elif op == "vad":
        raw = base64.b64decode(req["pcm16_b64"])
        print(json.dumps({"id": req["id"], "ok": True, "result": {"probability": len(raw) / 1000.0}}), flush=True)
    else:
        print(json.dumps({"id": req["id"], "ok": False, "error": "bad op"}), flush=True)
"#,
        );
        let worker = Arc::new(LocalModelWorker::new(config_for(
            script,
            Duration::from_secs(30),
        )));
        let whisper = LocalWhisper::with_worker(
            LocalWhisperConfig {
                model: "large-v3-turbo".into(),
                device: "cpu".into(),
                compute_type: "int8".into(),
                language: Some("ja".into()),
            },
            worker.clone(),
        );
        let transcript = whisper.decode(&[1, 2, 3], 16_000, None).await.unwrap();
        assert_eq!(
            transcript.raw_text,
            "large-v3-turbo|cpu|int8|ja|True|<none>|3|16000"
        );
        assert_eq!(transcript.language.as_deref(), Some("ja"));
        assert_eq!(transcript.duration, Some(0.1));
        assert_eq!(transcript.segments.len(), 1);

        let transcript = whisper
            .decode_with_prompt(&[1, 2, 3, 4], 8_000, Some("en"), "tail")
            .await
            .unwrap();
        assert_eq!(
            transcript.raw_text,
            "large-v3-turbo|cpu|int8|en|True|tail|4|8000"
        );

        let vad = LocalVad::with_worker(worker);
        let probability = vad
            .speech_probability(&vec![0u8; 512], 16_000)
            .await
            .unwrap();
        assert!((probability - 0.512).abs() < 1e-6);
    }

    #[tokio::test]
    async fn worker_serialises_concurrent_requests_and_matches_reply_ids() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            &dir,
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req.get("op") == "fail":
        print(json.dumps({"id": req["id"], "ok": False, "error": "boom"}), flush=True)
    elif req.get("op") == "bad_id":
        print(json.dumps({"id": req["id"] + 1000, "ok": True, "result": {}}), flush=True)
    else:
        print(json.dumps({"id": req["id"], "ok": True, "result": {"tag": req.get("tag"), "id": req["id"]}}), flush=True)
"#,
        );
        let worker = Arc::new(LocalModelWorker::new(config_for(
            script,
            Duration::from_secs(30),
        )));
        let first = {
            let worker = worker.clone();
            tokio::spawn(async move { worker.request(json!({"op": "echo", "tag": 1})).await })
        };
        let second = {
            let worker = worker.clone();
            tokio::spawn(async move { worker.request(json!({"op": "echo", "tag": 2})).await })
        };
        let (r1, r2) = tokio::join!(first, second);
        let r1 = r1.unwrap().unwrap();
        let r2 = r2.unwrap().unwrap();
        assert_eq!(r1["tag"], json!(1));
        assert_eq!(r2["tag"], json!(2));
        assert_eq!(r1["id"], json!(1));
        assert_eq!(r2["id"], json!(2));

        let err = worker.request(json!({"op": "fail"})).await.unwrap_err();
        assert!(err.to_string().contains("boom"));
        let mismatch = worker.request(json!({"op": "bad_id"})).await.unwrap_err();
        assert!(mismatch.to_string().contains("reply id mismatch"));
        let non_object = worker.request(json!([1, 2])).await.unwrap_err();
        assert!(non_object.to_string().contains("JSON object"));
    }

    #[tokio::test]
    async fn worker_restarts_once_after_crash() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("crashed.marker");
        let script = write_script(
            &dir,
            &format!(
                r#"
import json, os, pathlib, sys
marker = pathlib.Path(r"{marker}")
for line in sys.stdin:
    req = json.loads(line)
    if req.get("op") == "crash_once" and not marker.exists():
        marker.write_text("1")
        os._exit(3)
    print(json.dumps({{"id": req["id"], "ok": True, "result": {{"tag": req.get("tag")}}}}), flush=True)
"#,
                marker = marker.display()
            ),
        );
        let worker = Arc::new(LocalModelWorker::new(config_for(
            script,
            Duration::from_secs(30),
        )));
        let result = worker
            .request(json!({"op": "crash_once", "tag": "retried"}))
            .await
            .unwrap();
        assert_eq!(result["tag"], json!("retried"));
        assert!(marker.exists());
        let result = worker
            .request(json!({"op": "echo", "tag": "after"}))
            .await
            .unwrap();
        assert_eq!(result["tag"], json!("after"));
    }

    #[tokio::test]
    async fn worker_restarts_only_once_for_permanent_crash() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("attempts.txt");
        let script = write_script(
            &dir,
            &format!(
                r#"
import pathlib, sys
counter = pathlib.Path(r"{counter}")
n = int(counter.read_text()) if counter.exists() else 0
counter.write_text(str(n + 1))
sys.stdin.readline()
sys.exit(7)
"#,
                counter = counter.display()
            ),
        );
        let worker = Arc::new(LocalModelWorker::new(config_for(
            script,
            Duration::from_secs(30),
        )));
        let err = worker.request(json!({"op": "any"})).await.unwrap_err();
        assert!(err.to_string().contains("exited unexpectedly"));
        assert_eq!(std::fs::read_to_string(&counter).unwrap(), "2");
    }

    #[tokio::test]
    async fn worker_times_out_and_recovers_on_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            &dir,
            r#"
import json, sys, time
for line in sys.stdin:
    req = json.loads(line)
    if req.get("op") == "slow":
        time.sleep(60)
    print(json.dumps({"id": req["id"], "ok": True, "result": {"op": req.get("op")}}), flush=True)
"#,
        );
        let worker = Arc::new(LocalModelWorker::new(config_for(
            script,
            Duration::from_secs(10),
        )));
        let started = Instant::now();
        let err = worker.request(json!({"op": "slow"})).await.unwrap_err();
        assert!(err.to_string().contains("timed out"));
        // The 60 s sleep is cut short by the kill, far below it.
        assert!(started.elapsed() < Duration::from_secs(40));
        let result = worker.request(json!({"op": "fast"})).await.unwrap();
        assert_eq!(result["op"], json!("fast"));
    }
}
