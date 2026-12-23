#!/usr/bin/env python3
"""Generate the v1 Antigravity (`agy`) command/agent/stdin golden fixture.

Usage (from the Rust worktree):
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/agy_cmd.py

The generator mirrors ``tests/unit/test_agy_cli_executor.py``: it builds a
synthetic anima, runs v1 ``AgyCLIExecutor.execute_streaming`` against a fake
subprocess that yields the scripted NDJSON success stream, and captures the
argv passed to ``create_subprocess_exec``, the generated agent definition and
the stdin payload.  Temp roots, v1 source roots, agent UUIDs and the prompt
timestamp are tokenized so the Rust golden test can compare the normalized
output byte-for-byte.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks")).resolve()
OUT_DIR = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt" / "rt-engine-agy"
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
    "GEMINI_API_KEY",
)
SYSTEM_PROMPT = "You are Agy."
USER_PROMPT = "hello"


def _normalize(text: str, root: Path) -> str:
    roots = {str(root), str(root.resolve())}
    for value in sorted(roots, key=len, reverse=True):
        text = text.replace(value, "{{ROOT}}")
    v1_roots = {str(V1_ROOT), str(V1_ROOT.resolve())}
    for value in sorted(v1_roots, key=len, reverse=True):
        text = text.replace(value, "{{V1_ROOT}}")
    text = re.sub(r"aw-[0-9a-f]{8}", "aw-{{UUID}}", text)
    text = re.sub(r"\[\d{4}-\d{2}-\d{2} \d{2}:\d{2} [^\]]+\]", "[{{TIMESTAMP}}]", text)
    return text


def build(root: Path) -> tuple[dict[str, object], str, str]:
    root = root.resolve()
    data = root / "data"
    home = root / "home"
    anima = data / "animas" / "test-agy"
    for directory in (anima, home, root / "bin"):
        directory.mkdir(parents=True, exist_ok=True)
    fake_agy = root / "bin" / "agy"
    fake_agy.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_agy.chmod(0o755)

    for key in ("ANIMAWORKS_SCRATCH_DIR", "ANIMAWORKS_BOARD_REPLY_CHANNELS", "ANIMAWORKS_RUN_TRIGGERS"):
        os.environ.pop(key, None)
    for key in ("GEMINI_API_KEY", "GOOGLE_API_KEY", "ANTHROPIC_API_KEY", "GH_TOKEN"):
        os.environ[key] = ""
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    os.environ["HOME"] = str(home)
    os.environ["PATH"] = "/usr/bin:/bin"
    os.environ["ANIMAWORKS_SERVER_URL"] = "http://localhost:18500"

    if str(V1_ROOT) not in sys.path:
        sys.path.insert(0, str(V1_ROOT))
    from core.schemas import ModelConfig
    from core.execution.engines.agy.executor import AgyCLIExecutor

    tests_unit = V1_ROOT / "tests" / "unit"
    if str(tests_unit) not in sys.path:
        sys.path.insert(1, str(tests_unit))
    import test_agy_cli_executor as tm

    executor = AgyCLIExecutor(
        ModelConfig(
            model="agy/gemini-4-argon",
            max_tokens=4096,
            credential="gemini",
            context_threshold=0.5,
        ),
        anima,
        tool_registry=["web_search"],
    )
    commands: list[list[str]] = []
    agent_bodies: list[str] = []
    agent_paths: list[Path] = []
    cwds: list[str] = []
    procs: list[object] = []
    proc_iter = iter([tm._FakeProc(tm._success_events())])

    def _start(*args: str, **kwargs: object) -> object:
        command = list(args)
        commands.append(command)
        agent_name = command[command.index("--agent") + 1]
        agent_path = executor._agents_dir / f"{agent_name}.md"
        agent_paths.append(agent_path)
        agent_bodies.append(agent_path.read_text(encoding="utf-8"))
        cwds.append(str(kwargs.get("cwd", "")))
        proc = next(proc_iter)
        procs.append(proc)
        return proc

    async def _run() -> list[dict]:
        with (
            patch("core.execution.engines.agy.executor._find_agy_binary", return_value=str(fake_agy)),
            patch("asyncio.create_subprocess_exec", side_effect=_start),
            patch("core.execution.process_runner.os.getpgid", side_effect=ProcessLookupError),
        ):
            return [
                event
                async for event in executor.execute_streaming(
                    SYSTEM_PROMPT,
                    USER_PROMPT,
                    tm.ContextTracker(model="agy/gemini-4-argon"),
                    trigger="heartbeat",
                    thread_id="default",
                )
            ]

    events = asyncio.run(_run())
    if not any(event.get("type") == "done" and not event.get("error") for event in events):
        raise RuntimeError(f"v1 agy success fixture did not finish cleanly: {events!r}")
    if len(commands) != 1 or len(agent_bodies) != 1:
        raise RuntimeError("expected exactly one v1 agy spawn")
    proc = procs[0]
    stdin_payload = proc.stdin.written.decode("utf-8")
    env = executor._build_env()
    selected_env = {
        key: _normalize(env[key], root)
        for key in SELECTED_ENV_KEYS
        if key in env and (key == "ANIMAWORKS_BOARD_REPLY_CHANNELS" or env[key] != "")
    }
    expected = {
        "argv": [_normalize(arg, root) for arg in commands[0]],
        "cwd": _normalize(cwds[0], root),
        "agent_path": _normalize(str(agent_paths[0]), root),
        "env": selected_env,
    }
    return expected, _normalize(agent_bodies[0], root), _normalize(stdin_payload, root)


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="aw-agy-golden-") as tmp:
        expected, agent_file, stdin_payload = build(Path(tmp))
        OUT_DIR.mkdir(parents=True, exist_ok=True)
        (OUT_DIR / "command.json").write_text(
            json.dumps(expected, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        (OUT_DIR / "agent.md").write_text(agent_file, encoding="utf-8")
        (OUT_DIR / "stdin.txt").write_text(stdin_payload, encoding="utf-8")
    print(f"wrote fixture files to {OUT_DIR}")


if __name__ == "__main__":
    main()
