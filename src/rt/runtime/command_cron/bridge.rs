//! Rust cron-v2 bridge invocation wrapper
//! (`core/runtime/lifecycle.py` `RustCron`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::CronTask;

pub const DEFAULT_BRIDGE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Clone)]
pub struct Bridge {
    binary: PathBuf,
    root: PathBuf,
    owner: String,
    timeout: Duration,
}

/// Whether the v2 dispatch marker exists for this anima.
pub fn bridge_enabled(anima_dir: &Path) -> bool {
    let root = anima_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(anima_dir);
    let owner = anima_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    root.join("run")
        .join("cron-v2")
        .join("enabled")
        .join(owner)
        .is_file()
}

impl Bridge {
    /// Build the bridge for `anima_dir` when its enabled marker exists.
    pub fn for_owner(anima_dir: &Path, binary: &Path, timeout: Duration) -> Option<Self> {
        if !bridge_enabled(anima_dir) {
            return None;
        }
        let root = anima_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(anima_dir)
            .to_path_buf();
        let owner = anima_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        Some(Self {
            binary: binary.to_path_buf(),
            root,
            owner,
            timeout,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    fn argv(&self, verb: &str, args: &[&str]) -> Vec<String> {
        let mut argv = vec![
            self.binary.to_string_lossy().into_owned(),
            "bridge".to_string(),
            verb.to_string(),
            self.root.to_string_lossy().into_owned(),
        ];
        argv.extend(args.iter().map(|s| s.to_string()));
        argv
    }

    async fn invoke(&self, argv: Vec<String>, stdin: Option<String>) -> Result<String> {
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn rust cron bridge: {}", argv[0]))?;
        if let Some(input) = stdin {
            let mut pipe = child.stdin.take().context("bridge stdin")?;
            pipe.write_all(input.as_bytes())
                .await
                .context("write bridge stdin")?;
            drop(pipe);
        }
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let wait_fut = async {
            let out_read = async {
                if let Some(pipe) = stdout_pipe.as_mut() {
                    let _ = pipe.read_to_end(&mut out_buf).await;
                }
            };
            let err_read = async {
                if let Some(pipe) = stderr_pipe.as_mut() {
                    let _ = pipe.read_to_end(&mut err_buf).await;
                }
            };
            let (_, _, wait_res) = tokio::join!(out_read, err_read, child.wait());
            wait_res
        };
        let status = match tokio::time::timeout(self.timeout, wait_fut).await {
            Ok(result) => result.context("wait rust cron bridge")?,
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                bail!(
                    "Rust cron {} timed out",
                    argv.get(2).map(String::as_str).unwrap_or("bridge")
                );
            }
        };
        if !status.success() {
            let code = status.code().unwrap_or(-1);
            let verb = argv.get(2).map(String::as_str).unwrap_or("bridge");
            bail!("Rust cron {verb} failed (exit {code})");
        }
        Ok(String::from_utf8_lossy(&out_buf).trim().to_string())
    }

    /// Reserve a dispatch occurrence. Returns the 32-char claim or `"duplicate"`.
    pub async fn reserve(&self, task: &CronTask) -> Result<String> {
        let mut payload = Map::new();
        payload.insert("name".into(), json!(task.name));
        payload.insert("type".into(), json!(task.r#type));
        payload.insert("schedule".into(), json!(task.schedule));
        payload.insert("command".into(), json!(task.command));
        let stdin = ensure_ascii_json(&Value::Object(payload));
        let stdout = self
            .invoke(self.argv("claim", &[self.owner.as_str()]), Some(stdin))
            .await?;
        if stdout == "duplicate" {
            return Ok(stdout);
        }
        if stdout.len() == 32 && stdout.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Ok(stdout);
        }
        Err(anyhow!("Invalid dispatch receipt"))
    }

    /// argv used to execute the command through the dispatch claim.
    pub fn exec_argv(&self, claim: &str) -> Vec<String> {
        self.argv("exec", &[self.owner.as_str(), claim])
    }

    /// Finish a dispatch occurrence with v1 status mapping.
    pub async fn finish(&self, claim: &str, success: bool, interrupted: bool) -> Result<()> {
        let status = if interrupted {
            "uncertain"
        } else if success {
            "done"
        } else {
            "failed"
        };
        self.invoke(self.argv("finish", &[claim, status]), None)
            .await?;
        Ok(())
    }
}

/// `json.dumps(..., ensure_ascii=True)` for the reserve payload.
pub fn ensure_ascii_json(value: &Value) -> String {
    fn escape_string(text: &str, out: &mut String) {
        out.push('"');
        for ch in text.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                c if u32::from(c) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", u32::from(c)));
                }
                c if (c as u32) <= 0x7f => out.push(c),
                c => {
                    let code = c as u32;
                    if code <= 0xffff {
                        out.push_str(&format!("\\u{code:04x}"));
                    } else {
                        let adjusted = code - 0x10000;
                        let high = 0xd800 + (adjusted >> 10);
                        let low = 0xdc00 + (adjusted & 0x3ff);
                        out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
                    }
                }
            }
        }
        out.push('"');
    }
    fn write_value(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => escape_string(s, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_value(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                for (i, (key, val)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    escape_string(key, out);
                    out.push_str(": ");
                    write_value(val, out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

/// Read the fake-bridge call log for tests (ignored in production).
pub fn read_bridge_calls(root: &Path) -> Vec<Value> {
    let path = root.join("fake-bridge-calls.jsonl");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}
