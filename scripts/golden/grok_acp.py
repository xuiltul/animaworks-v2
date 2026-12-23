#!/usr/bin/env python3
"""Generate the v1 Grok (ACP over stdio) golden fixture.

Usage (from the Rust worktree):
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/grok_acp.py

Builds a synthetic anima and permissions policy that enables the Grok sandbox
profile, runs v1 ``GrokCLIExecutor.execute_streaming`` against a real fake
``grok`` executable that speaks scripted ACP JSON-RPC over stdio, and records
the command/environment, generated sandbox.toml, and normalized JSON-RPC
requests (including the client's permission answer).
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
from pathlib import Path

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks")).resolve()
OUT_DIR = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt" / "rt-engine-grok"
SELECTED_ENV_KEYS = (
    "ANIMAWORKS_SCRATCH_DIR",
    "ANIMAWORKS_BOARD_REPLY_CHANNELS",
    "ANIMAWORKS_RUN_TRIGGERS",
    "UV_CACHE_DIR",
    "PIP_CACHE_DIR",
    "npm_config_cache",
    "npm_config_store_dir",
    "GRADLE_USER_HOME",
    "NUGET_PACKAGES",
    "COMPOSER_CACHE_DIR",
    "GROK_SANDBOX",
    "GROK_CLAUDE_SKILLS_ENABLED",
)
SYSTEM_PROMPT = "You are Grok."
USER_PROMPT = "hello"
SESSION_ID = "golden-session"

FAKE_GROK = r"""#!/bin/sh
LOG='__LOG__'
: > "$LOG"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method"'*'"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
      ;;
    *'"method"'*'"session/new"'*|*'"method"'*'"session/load"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"golden-session"}}'
      ;;
    *'"method"'*'"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"golden-session","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"mcp__aw__bash","rawInput":{"command":"ls"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"golden-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello golden"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":100,"method":"session/request_permission","params":{"sessionId":"golden-session","options":[{"optionId":"allow","kind":"allow","name":"Allow"},{"optionId":"deny","kind":"reject","name":"Deny"}]}}'
      IFS= read -r answer || true
      printf '%s\n' "$answer" >> "$LOG"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"golden-session","update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed","rawOutput":{"output":"ok"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"_meta":{"sessionId":"golden-session","usage":{"inputTokens":12,"outputTokens":3}}}}'
      exit 0
      ;;
  esac
done
"""


def _normalize_value(value: object, root: Path) -> object:
    if isinstance(value, str):
        return _normalize(value, root)
    if isinstance(value, list):
        return [_normalize_value(item, root) for item in value]
    if isinstance(value, dict):
        return {key: _normalize_value(item, root) for key, item in value.items()}
    return value


def _normalize(text: str, root: Path) -> str:
    roots = {str(root), str(root.resolve())}
    for value in sorted(roots, key=len, reverse=True):
        text = text.replace(value, "{{ROOT}}")
    v1_roots = {str(V1_ROOT), str(V1_ROOT.resolve())}
    for value in sorted(v1_roots, key=len, reverse=True):
        text = text.replace(value, "{{V1_ROOT}}")
    return text


def build(root: Path) -> tuple[dict[str, object], list[object], str]:
    root = root.resolve()
    data = root / "data"
    home = root / "home"
    anima = data / "animas" / "test-grok"
    bin_dir = root / "bin"
    for directory in (anima, home, bin_dir):
        directory.mkdir(parents=True, exist_ok=True)
    (anima / "permissions.json").write_text(
        json.dumps(
            {"file_roots": ["/"], "file_roots_denied": ["/var/animaworks-denied"]},
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )

    request_log = root / "requests.jsonl"
    fake_grok = bin_dir / "grok"
    fake_grok.write_text(
        FAKE_GROK.replace("__LOG__", str(request_log)), encoding="utf-8"
    )
    fake_grok.chmod(0o755)

    for key in (
        "ANIMAWORKS_SCRATCH_DIR",
        "ANIMAWORKS_BOARD_REPLY_CHANNELS",
        "ANIMAWORKS_RUN_TRIGGERS",
        "GROK_SANDBOX",
        "GROK_CLAUDE_SKILLS_ENABLED",
    ):
        os.environ.pop(key, None)
    for key in (
        "UV_CACHE_DIR",
        "PIP_CACHE_DIR",
        "npm_config_cache",
        "npm_config_store_dir",
        "GRADLE_USER_HOME",
        "NUGET_PACKAGES",
        "COMPOSER_CACHE_DIR",
        "GH_TOKEN",
    ):
        os.environ[key] = ""
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    os.environ["HOME"] = str(home)
    os.environ["PATH"] = f"{bin_dir}:/usr/bin:/bin"
    os.environ["ANIMAWORKS_SERVER_URL"] = "http://localhost:18500"

    if str(V1_ROOT) not in sys.path:
        sys.path.insert(0, str(V1_ROOT))
    from core.execution.engines.grok.executor import GrokCLIExecutor
    from core.prompt.context import ContextTracker
    from core.schemas import ModelConfig

    executor = GrokCLIExecutor(
        ModelConfig(
            model="grok/grok-4.5",
            max_tokens=4096,
            credential="grok",
            context_threshold=0.5,
        ),
        anima,
        tool_registry=["web_search"],
    )

    async def _run() -> list[dict]:
        return [
            event
            async for event in executor.execute_streaming(
                SYSTEM_PROMPT,
                USER_PROMPT,
                ContextTracker(model="grok/grok-4.5"),
                trigger="chat",
                thread_id="default",
            )
        ]

    events = asyncio.run(_run())
    if not any(event.get("type") == "done" and not event.get("error") for event in events):
        raise RuntimeError(f"v1 grok success fixture did not finish cleanly: {events!r}")
    done = [event for event in events if event.get("type") == "done"][-1]
    if done.get("result_message").session_id != SESSION_ID:
        raise RuntimeError(f"unexpected v1 session id: {done!r}")

    workspace = anima / ".grok-workspace"
    sandbox_path = workspace / ".grok" / "sandbox.toml"
    env = executor._cli_env()
    env["GROK_SANDBOX"] = "animaworks"
    env["GROK_CLAUDE_SKILLS_ENABLED"] = "false"
    selected_env = {
        key: _normalize_value(env[key], root)
        for key in SELECTED_ENV_KEYS
        if key in env
    }
    command = {
        "argv": [_normalize(arg, root) for arg in executor._build_command()],
        "cwd": _normalize(str(workspace), root),
        "env": selected_env,
    }
    requests = []
    for line in request_log.read_text(encoding="utf-8").splitlines():
        if line.strip():
            requests.append(_normalize_value(json.loads(line), root))
    if len(requests) != 4:
        raise RuntimeError(f"unexpected request log: {requests!r}")
    return command, requests, _normalize(sandbox_path.read_text(encoding="utf-8"), root)


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="aw-grok-golden-") as tmp:
        command, requests, sandbox = build(Path(tmp))
        OUT_DIR.mkdir(parents=True, exist_ok=True)
        (OUT_DIR / "command.json").write_text(
            json.dumps(command, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        (OUT_DIR / "requests.json").write_text(
            json.dumps(requests, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        (OUT_DIR / "sandbox.toml").write_text(sandbox, encoding="utf-8")
    print(f"wrote fixture files to {OUT_DIR}")


if __name__ == "__main__":
    main()
