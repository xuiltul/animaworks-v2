#!/usr/bin/env python3
"""Generate v1 MCP surface/tools-list/error golden outputs.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture-root>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/mtasks/scripts/golden/mcp_surface.py <fixture-root>

The fixture root is normally `tests/fixtures/rt/mcp/surface`. The script uses
v1 `resolve_tool_surface` / `_current_mcp_tool_names` for the ordered tool
name lists, and captures raw JSON-RPC lines from the real v1 MCP stdio server
for full `tools/list`, `initialize`, and gated `tools/call` error responses.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

V1_ROOT = Path("/Users/user/dev/animaworks")

CONFIG = {
    "animas": {
        "boss": {"supervisor": None},
        "alice": {"supervisor": "boss"},
        "bob": {"supervisor": "alice"},
    }
}

# name, anima, trigger, optional ANIMAWORKS_MCP_TOOLS filter, error tools to call
CASES = [
    ("boss_chat", "boss", "chat", None, ["submit_tasks", "attach_file", "heartbeat_done", "unknown_tool"]),
    ("boss_heartbeat", "boss", "heartbeat", None, []),
    ("boss_message_kaito", "boss", "message:kaito", None, []),
    ("boss_task_t1", "boss", "task:t1", None, []),
    ("boss_cron_daily", "boss", "cron:daily", None, []),
    ("boss_inbox_boss", "boss", "inbox:boss", None, []),
    ("boss_full", "boss", "", None, []),
    ("alice_chat", "alice", "chat", None, []),
    ("alice_full", "alice", "", None, []),
    ("bob_chat", "bob", "chat", None, ["create_anima", "call_human", "delegate_task", "submit_tasks", "attach_file"]),
    ("bob_message_kaito", "bob", "message:kaito", None, []),
    ("boss_chat_filtered", "boss", "chat", "list_tasks,call_human,delegate_task,not_a_tool", []),
]

INIT_PARAMS = {
    "protocolVersion": "2025-06-18",
    "capabilities": {},
    "clientInfo": {"name": "golden", "version": "0.0.0"},
}


def wire_env(root: Path, anima: str, trigger: str, mcp_tools: str | None) -> dict[str, str]:
    env = os.environ.copy()
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    env["PYTHONPATH"] = str(V1_ROOT)
    env["ANIMAWORKS_DATA_DIR"] = str(root / "data")
    env["ANIMAWORKS_ANIMA_DIR"] = str(root / "data/animas" / anima)
    env["ANIMAWORKS_TRIGGER"] = trigger
    env.pop("ANIMAWORKS_ENABLE_SUBMIT_TASKS", None)
    if mcp_tools is None:
        env.pop("ANIMAWORKS_MCP_TOOLS", None)
    else:
        env["ANIMAWORKS_MCP_TOOLS"] = mcp_tools
    return env


def run_v1_server(env: dict[str, str], requests: list[dict]) -> list[str]:
    proc = subprocess.Popen(
        [str(V1_ROOT / ".venv/bin/python"), "-m", "core.mcp.server"],
        cwd=str(V1_ROOT),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )
    assert proc.stdin is not None and proc.stdout is not None
    outputs: list[str] = []
    try:
        for request in requests:
            proc.stdin.write(json.dumps(request, ensure_ascii=False, separators=(",", ":")) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            if not line:
                break
            outputs.append(line.rstrip("\n"))
        proc.stdin.close()
        proc.wait(timeout=20)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
    if len(outputs) != len(requests):
        stderr = proc.stderr.read() if proc.stderr is not None else ""
        raise RuntimeError(f"v1 MCP server returned {len(outputs)}/{len(requests)} lines: {stderr[-2000:]}")
    return outputs


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def prepare_fixture(root: Path) -> None:
    data = root / "data"
    (data / "animas/boss").mkdir(parents=True, exist_ok=True)
    (data / "animas/alice/skills/newstaff").mkdir(parents=True, exist_ok=True)
    (data / "animas/bob").mkdir(parents=True, exist_ok=True)
    write_json(data / "config.json", CONFIG)
    (data / "animas/alice/skills/newstaff/SKILL.md").write_text("# newstaff\n", encoding="utf-8")
    write_json(data / "animas/bob/status.json", {"supervisor": "alice"})


def compute_names(root: Path, anima: str, trigger: str, mcp_tools: str | None) -> list[str]:
    env = wire_env(root, anima, trigger, mcp_tools)
    old = {key: os.environ.get(key) for key in env if key.startswith("ANIMAWORKS_")}
    os.environ.update(env)
    try:
        import core.mcp.server as srv
        from core.tooling.policy.surface import MCP_TOOL_NAMES

        # These two gates are cached globals in v1; reset them per case.
        srv._is_supervisor = None
        srv._has_newstaff = None
        _tools, exposed = srv._build_mcp_tools()
        srv._EXPOSED_NAMES = exposed
        context = srv._mcp_surface_context()
        visible = srv._current_mcp_tool_names(context=context, trigger=trigger)
        return [name for name in MCP_TOOL_NAMES if name in visible]
    finally:
        for key, value in old.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_surface.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    prepare_fixture(root)
    expected = root / "expected"
    expected.mkdir(parents=True, exist_ok=True)

    # One initialize fixture for a supported and an unsupported protocol.
    supported_env = wire_env(root, "boss", "chat", None)
    init_req = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": INIT_PARAMS}
    init_line = run_v1_server(supported_env, [init_req])[0]
    (expected / "initialize.json").write_text(init_line + "\n", encoding="utf-8")

    unsupported_params = dict(INIT_PARAMS)
    unsupported_params["protocolVersion"] = "1999-01-01"
    unsupported_req = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": unsupported_params}
    unsupported_line = run_v1_server(supported_env, [unsupported_req])[0]
    (expected / "initialize_unsupported.json").write_text(unsupported_line + "\n", encoding="utf-8")

    ping_req = {"jsonrpc": "2.0", "id": 3, "method": "ping"}
    ping_line = run_v1_server(supported_env, [init_req, ping_req])[1]
    (expected / "ping.json").write_text(ping_line + "\n", encoding="utf-8")

    write_json(
        expected / "cases.json",
        [
            {
                "name": case_name,
                "anima": anima,
                "trigger": trigger,
                "mcp_tools": mcp_tools,
            }
            for case_name, anima, trigger, mcp_tools, _error_tools in CASES
        ],
    )

    errors: dict[str, dict[str, str]] = {}
    for case_name, anima, trigger, mcp_tools, error_tools in CASES:
        case_dir = expected / case_name
        case_dir.mkdir(parents=True, exist_ok=True)
        names = compute_names(root, anima, trigger, mcp_tools)
        write_json(case_dir / "names.json", names)

        env = wire_env(root, anima, trigger, mcp_tools)
        requests = [
            init_req,
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        ]
        for idx, tool_name in enumerate(error_tools, start=10):
            requests.append(
                {
                    "jsonrpc": "2.0",
                    "id": idx,
                    "method": "tools/call",
                    "params": {"name": tool_name, "arguments": {}},
                }
            )
        outputs = run_v1_server(env, requests)
        tools_line = outputs[1]
        (case_dir / "tools_list.json").write_text(tools_line + "\n", encoding="utf-8")
        parsed = json.loads(tools_line)
        wire_names = [tool["name"] for tool in parsed["result"]["tools"]]
        if set(wire_names) != set(names):
            raise RuntimeError(f"{case_name}: v1 wire names {wire_names} != policy names {names}")
        if error_tools:
            errors[case_name] = {}
            for offset, tool_name in enumerate(error_tools):
                response_line = outputs[2 + offset]
                errors[case_name][tool_name] = response_line
    write_json(expected / "errors.json", errors)


if __name__ == "__main__":
    main()
