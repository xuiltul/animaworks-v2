#!/usr/bin/env python3
"""Generate the v1 ToolEvidence activity-log golden fixture with frozen time.

Usage (from the Rust worktree):
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/tool_evidence.py tests/fixtures/rt/tool_evidence

Calls v1 ``core.execution.tool_evidence.ToolEvidence`` on fixed inputs against
throwaway anima directories and writes the raw
``activity_log/2026-01-02.jsonl`` file.  The scenario is generated twice in
independent temp dirs and must match byte-for-byte before anything is written.
"""
from __future__ import annotations

import os
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks")).resolve()
FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
FIXED_ISO = FIXED.isoformat()


def run_once() -> bytes:
    with tempfile.TemporaryDirectory(prefix="rt_tool_evidence_") as tmp:
        root = Path(tmp).resolve()
        anima = root / "animas" / "alice"
        anima.mkdir(parents=True, exist_ok=True)
        # v1 ActivityLogger also writes event files under get_data_dir()/run/events/<anima>;
        # without this it would create them in the real ~/.animaworks.
        os.environ["ANIMAWORKS_DATA_DIR"] = str(root)

        import core.activity.logger as activity_logger
        from core.execution.tool_evidence import ToolEvidence

        activity_logger.now_iso = lambda: FIXED_ISO
        activity_logger.now_local = lambda: FIXED

        evidence = ToolEvidence(anima)
        evidence.record_tool_use("Bash", {"command": "ls -la"}, tool_use_id="u-bash")
        evidence.record_tool_use("Read", {"file_path": "/etc/hosts"}, tool_use_id="u-read")
        evidence.record_tool_use(
            "Write",
            {"file_path": "out.txt", "content": "hello world"},
            tool_use_id="u-write",
        )
        evidence.record_tool_use(
            "Edit",
            {"file_path": "out.txt", "old_string": "a" * 250, "new_string": "b" * 250},
            tool_use_id="u-edit",
        )
        evidence.record_tool_use(
            "Grep",
            {"pattern": "TODO", "path": "src"},
            tool_use_id="u-grep",
        )
        evidence.record_tool_use(
            "weird_tool",
            {"z": 1, "a": [True, None]},
            tool_use_id="u-unknown",
        )
        evidence.record_tool_use(
            "Bash",
            {"command": "rm -rf /"},
            tool_use_id="u-blocked",
            blocked=True,
            block_reason="policy",
        )
        evidence.record_tool_result("Read", "u-read", "x" * 20_005, is_error=False)
        evidence.record_tool_result(
            "Bash",
            "u-bash",
            "error text",
            is_error=True,
            extra_meta={"is_error": False, "exit_code": 7},
        )
        evidence.record_tool_call("Bash", {"command": "pwd"}, "u-call", "/tmp", is_error=False)
        evidence.record_tool_call("Bash", {"command": "pwd"}, "u-call", "/tmp", is_error=False)
        evidence.record_tool_call("NoIdTool", {"a": 1}, "", "no id", is_error=False)

        log_file = anima / "activity_log" / "2026-01-02.jsonl"
        return log_file.read_bytes()


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: tool_evidence.py <fixture-root>")
    root = Path(sys.argv[1])
    if root.name != "tool_evidence" or ".." in root.parts:
        raise SystemExit(f"fixture path must end with tool_evidence: {root}")

    sys.dont_write_bytecode = True
    sys.path.insert(0, str(V1_ROOT))

    first = run_once()
    second = run_once()
    if first != second:
        raise SystemExit("non-deterministic ToolEvidence output")

    out_dir = root / "activity_log"
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "2026-01-02.jsonl").write_bytes(first)


if __name__ == "__main__":
    main()
