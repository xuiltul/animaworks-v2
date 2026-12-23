#!/usr/bin/env python3
"""Deterministic fake Rust cron-v2 bridge used by the command_cron golden and Rust tests.

Invocation matches v1 `RustCron`: argv is
  <bridge> bridge claim  <root> <owner>
  <bridge> bridge exec   <root> <owner> <claim>
  <bridge> bridge finish <root> <claim> <status>

Behavior comes from `<root>/fake-bridge-config.json`; every call is appended to
`<root>/fake-bridge-calls.jsonl` with the exact argv and stdin text.
"""
from __future__ import annotations

import json
import sys
import time
from pathlib import Path


def main() -> int:
    argv = sys.argv
    root = Path(argv[3]) if len(argv) > 3 else Path.cwd()
    verb = argv[2] if len(argv) > 2 else ""
    stdin_text = "" if verb == "exec" else sys.stdin.read()
    calls_path = root / "fake-bridge-calls.jsonl"
    calls_path.parent.mkdir(parents=True, exist_ok=True)
    with calls_path.open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"argv": argv, "stdin": stdin_text}, ensure_ascii=False) + "\n")

    config_path = root / "fake-bridge-config.json"
    config = json.loads(config_path.read_text(encoding="utf-8")) if config_path.exists() else {}

    if verb == "claim":
        mode = config.get("claim", "claim")
        if mode == "fail":
            sys.stderr.write(config.get("claim_stderr", "claim failed\n"))
            return int(config.get("claim_exit", 7))
        if mode == "duplicate":
            print("duplicate")
            return 0
        print(config.get("claim_id", "0123456789abcdef0123456789abcdef"))
        return 0

    if verb == "exec":
        exec_cfg = config.get("exec", {})
        marker = exec_cfg.get("marker")
        if marker:
            (root / marker).write_text("started\n", encoding="utf-8")
        sleep_seconds = float(exec_cfg.get("sleep", 0))
        if sleep_seconds > 0:
            time.sleep(sleep_seconds)
        sys.stdout.write(exec_cfg.get("stdout", ""))
        sys.stdout.flush()
        sys.stderr.write(exec_cfg.get("stderr", ""))
        sys.stderr.flush()
        return int(exec_cfg.get("exit_code", 0))

    if verb == "finish":
        return int(config.get("finish_exit", 0))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
