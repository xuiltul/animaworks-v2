use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_animaworks-v2");

struct McpServer {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl McpServer {
    fn spawn(root: &Path, anima: &str, trigger: &str, mcp_tools: Option<&str>) -> Self {
        Self::spawn_with_extra_env(root, anima, trigger, mcp_tools, &[])
    }

    fn spawn_with_extra_env(
        root: &Path,
        anima: &str,
        trigger: &str,
        mcp_tools: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let mut command = Command::new(BIN);
        command.arg("mcp-aw").env_clear();
        command.env("ANIMAWORKS_DATA_DIR", root.join("data"));
        command.env("ANIMAWORKS_ANIMA_DIR", root.join("data/animas").join(anima));
        command.env("ANIMAWORKS_TRIGGER", trigger);
        if let Some(filter) = mcp_tools {
            command.env("ANIMAWORKS_MCP_TOOLS", filter);
        }
        for (key, value) in extra_env {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn mcp-aw");
        let input = BufWriter::new(child.stdin.take().expect("stdin"));
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            input,
            output,
        }
    }

    fn send(&mut self, request: &Value) -> String {
        writeln!(self.input, "{}", request).expect("write request");
        self.input.flush().expect("flush request");
        let mut line = String::new();
        let read = self.output.read_line(&mut line).expect("read response");
        assert!(read > 0, "server closed stdout unexpectedly");
        line.trim_end_matches(['\n', '\r']).to_string()
    }

    fn finish(self) {
        let McpServer {
            mut child,
            input,
            output,
        } = self;
        drop(input);
        drop(output);
        let status = child.wait().expect("wait mcp-aw");
        assert!(status.success(), "mcp-aw exited with {status}");
    }
}

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rt/mcp/surface")
}

fn read_golden_line(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .trim_end_matches(['\n', '\r'])
        .to_string()
}

fn fixture_temp_dir() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    copy_dir_tree(&fixture_root().join("data"), &temp.path().join("data"));
    temp
}

fn init_params(protocol: &str) -> Value {
    json!({
        "protocolVersion": protocol,
        "capabilities": {},
        "clientInfo": {"name": "golden", "version": "0.0.0"},
    })
}

#[test]
fn mcp_surface_matches_v1_golden() {
    let root = fixture_root();
    let expected = root.join("expected");
    let cases: Value =
        serde_json::from_str(&fs::read_to_string(expected.join("cases.json")).unwrap()).unwrap();
    let errors: Value =
        serde_json::from_str(&fs::read_to_string(expected.join("errors.json")).unwrap()).unwrap();
    let init_expected = read_golden_line(&expected.join("initialize.json"));
    let ping_expected = read_golden_line(&expected.join("ping.json"));

    for case in cases.as_array().expect("cases array") {
        let case_name = case["name"].as_str().unwrap();
        let anima = case["anima"].as_str().unwrap();
        let trigger = case["trigger"].as_str().unwrap();
        let mcp_tools = case["mcp_tools"].as_str();
        let case_dir = expected.join(case_name);
        let temp = fixture_temp_dir();

        let mut server = McpServer::spawn(temp.path(), anima, trigger, mcp_tools);

        let init_response = server.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": init_params("2025-06-18"),
        }));
        assert_eq!(init_response, init_expected, "{case_name}: initialize");

        let ping_response = server.send(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "ping",
        }));
        assert_eq!(ping_response, ping_expected, "{case_name}: ping");

        let tools_response = server.send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
        }));
        let expected_tools = read_golden_line(&case_dir.join("tools_list.json"));
        assert_eq!(tools_response, expected_tools, "{case_name}: tools/list");

        let names: Vec<String> =
            serde_json::from_str(&fs::read_to_string(case_dir.join("names.json")).unwrap())
                .unwrap();
        let parsed_tools: Value = serde_json::from_str(&tools_response).unwrap();
        let wire_names: Vec<&str> = parsed_tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let mut wire_sorted = wire_names.clone();
        wire_sorted.sort_unstable();
        let mut names_sorted: Vec<&str> = names.iter().map(String::as_str).collect();
        names_sorted.sort_unstable();
        assert_eq!(wire_sorted, names_sorted, "{case_name}: visible tool set");

        if let Some(case_errors) = errors.get(case_name).and_then(Value::as_object) {
            for (tool_name, golden) in case_errors {
                let golden_line = golden.as_str().expect("golden error line");
                let golden_id = serde_json::from_str::<Value>(golden_line).unwrap()["id"].clone();
                let response = server.send(&json!({
                    "jsonrpc": "2.0",
                    "id": golden_id,
                    "method": "tools/call",
                    "params": {"name": tool_name, "arguments": {}},
                }));
                assert_eq!(response, golden_line, "{case_name}: tools/call {tool_name}");
            }
        }

        if case_name == "boss_chat" {
            // M2 registers review_initiative: a visible tool now runs its handler.
            let response = server.send(&json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {"name": "review_initiative", "arguments": {}},
            }));
            let parsed: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(parsed["id"], 99);
            assert_eq!(parsed["result"]["isError"], false);
            let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("<tool_result tool=\"review_initiative\""));
            let inner: Value = serde_json::from_str(strip_tool_result(text)).unwrap();
            assert_eq!(
                inner,
                json!({
                    "status": "error",
                    "error_type": "InvalidArguments",
                    "message": "anima and initiative_id are required"
                })
            );
        }

        server.finish();
    }
}

#[test]
fn unsupported_protocol_version_falls_back_to_latest() {
    let root = fixture_root();
    let expected = read_golden_line(&root.join("expected/initialize_unsupported.json"));
    let temp = fixture_temp_dir();
    let mut server = McpServer::spawn(temp.path(), "boss", "chat", None);
    let response = server.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": init_params("1999-01-01"),
    }));
    assert_eq!(response, expected);
    server.finish();
}

#[test]
fn force_submit_tasks_env_adds_submit_tasks_to_chat_surface() {
    let temp = fixture_temp_dir();
    let mut server = McpServer::spawn_with_extra_env(
        temp.path(),
        "boss",
        "chat",
        None,
        &[("ANIMAWORKS_ENABLE_SUBMIT_TASKS", "true")],
    );
    server.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": init_params("2025-06-18"),
    }));
    let response = server.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
    }));
    let parsed: Value = serde_json::from_str(&response).unwrap();
    let names: Vec<&str> = parsed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"submit_tasks"));
    server.finish();
}

fn copy_dir_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_tree(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

#[test]
fn mcp_stdio_list_and_submit_tasks_on_temp_data() {
    let temp = fixture_temp_dir();
    let mut server = McpServer::spawn(temp.path(), "boss", "inbox:boss", None);

    server.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": init_params("2025-06-18"),
    }));

    let list_response = server.send(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "tools/call",
        "params": {"name": "list_tasks", "arguments": {}},
    }));
    let list_envelope: Value = serde_json::from_str(&list_response).unwrap();
    assert_eq!(list_envelope["result"]["isError"], false);
    let list_text = list_envelope["result"]["content"][0]["text"]
        .as_str()
        .expect("list text");
    let list_inner = strip_tool_result(list_text);
    let listed: Value = serde_json::from_str(list_inner).unwrap();
    assert_eq!(listed, json!([]));

    let submit_response = server.send(&json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "tools/call",
        "params": {
            "name": "submit_tasks",
            "arguments": {
                "batch_id": "stdio-batch",
                "tasks": [{
                    "task_id": "stdio-t1",
                    "title": "Stdio task",
                    "description": "Submitted through stdio"
                }]
            }
        },
    }));
    let submit_envelope: Value = serde_json::from_str(&submit_response).unwrap();
    assert_eq!(submit_envelope["result"]["isError"], false);
    let submit_text = submit_envelope["result"]["content"][0]["text"]
        .as_str()
        .expect("submit text");
    let submitted: Value = serde_json::from_str(strip_tool_result(submit_text)).unwrap();
    assert_eq!(submitted["status"], "submitted");
    assert_eq!(submitted["batch_id"], "stdio-batch");
    assert_eq!(submitted["task_ids"], json!(["stdio-t1"]));

    let list_again = server.send(&json!({
        "jsonrpc": "2.0",
        "id": 22,
        "method": "tools/call",
        "params": {"name": "list_tasks", "arguments": {}},
    }));
    let list_again_envelope: Value = serde_json::from_str(&list_again).unwrap();
    let again_text = list_again_envelope["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let again: Value = serde_json::from_str(strip_tool_result(again_text)).unwrap();
    assert_eq!(again.as_array().unwrap().len(), 1);
    assert_eq!(again[0]["task_id"], "stdio-t1");

    server.finish();
}

fn strip_tool_result(text: &str) -> &str {
    if !text.starts_with("<tool_result") {
        return text;
    }
    let Some((_, rest)) = text.split_once(">\n") else {
        return text;
    };
    rest.strip_suffix("\n</tool_result>").unwrap_or(rest)
}
