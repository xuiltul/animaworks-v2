//! Minimal MCP stdio client (JSON-RPC 2.0, newline-delimited) for Mode A's
//! AnimaWorks MCP server.
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Duration;

#[derive(Debug, Clone)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone)]
pub struct McpCallResult {
    pub text: String,
    pub is_error: bool,
}

pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    pub async fn start(
        command: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
    ) -> Result<Self> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("spawn MCP server '{command}': {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("MCP server stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("MCP server stdout unavailable"))?;
        let mut client = Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };
        client.initialize().await?;
        Ok(client)
    }

    async fn initialize(&mut self) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "animaworks", "version": "0.1.0"}
            }
        });
        self.send(&request).await?;
        let _ = self.wait_response(id, Duration::from_secs(60)).await?;
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        self.send(&notification).await?;
        Ok(())
    }

    async fn send(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn wait_response(&mut self, id: u64, wait: Duration) -> Result<Value> {
        tokio::time::timeout(wait, async {
            loop {
                let mut line = String::new();
                let n = self.stdout.read_line(&mut line).await?;
                if n == 0 {
                    bail!("MCP server closed stdout before responding to id {id}");
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let message: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if message.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(error) = message.get("error") {
                    let msg = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP error");
                    bail!("MCP JSON-RPC error: {msg}");
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
        })
        .await
        .map_err(|_| anyhow!("MCP request id {id} timed out"))?
    }

    pub async fn list_tools(&mut self) -> Result<Vec<McpTool>> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/list",
            "params": {}
        });
        self.send(&request).await?;
        let result = self.wait_response(id, Duration::from_secs(60)).await?;
        let mut tools = Vec::new();
        if let Some(array) = result.get("tools").and_then(Value::as_array) {
            for item in array {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let schema = item
                    .get("inputSchema")
                    .or_else(|| item.get("input_schema"))
                    .or_else(|| item.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                tools.push(McpTool {
                    name: name.to_string(),
                    description,
                    input_schema: schema,
                });
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(&mut self, name: &str, arguments: &Value) -> Result<McpCallResult> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        });
        self.send(&request).await?;
        let result = self.wait_response(id, Duration::from_secs(300)).await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut text = String::new();
        if let Some(content) = result.get("content").and_then(Value::as_array) {
            for item in content {
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = item.get("text").and_then(Value::as_str)
                {
                    text.push_str(t);
                }
            }
        } else if let Some(s) = result.get("text").and_then(Value::as_str) {
            text.push_str(s);
        }
        Ok(McpCallResult { text, is_error })
    }

    pub fn child_id(&self) -> Option<u32> {
        self.child.id()
    }
}

pub async fn shutdown_client(mut client: McpClient) -> Result<()> {
    let _ = client.child.kill().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn fake_mcp_initialize_list_and_call() {
        let tmp = tempdir().unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rt/rt-engine-litellm/fake_mcp.py");
        if !script.exists() {
            // Fixture is checked in as part of the WP tests.
            panic!("missing fake MCP fixture: {}", script.display());
        }
        let args = vec![script.display().to_string()];
        let mut client = McpClient::start("python3", &args, &[], tmp.path())
            .await
            .expect("start fake MCP");
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools[0].name, "send_message");
        assert!(tools[0].input_schema.get("type").is_some());
        let result = client
            .call_tool("send_message", &json!({"text": "hi"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.text, "sent: {\"text\": \"hi\"}");
        let err = client.call_tool("send_message", &json!({})).await.unwrap();
        assert!(err.is_error);
        shutdown_client(client).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(1), async {}).await;
    }
}
