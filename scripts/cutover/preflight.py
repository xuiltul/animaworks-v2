#!/usr/bin/env python3
"""Cutover preflight: what would block or complicate starting the Rust runtime server.

Usage: preflight.py DATA [--port 18500] [--binary PATH] [--v1-dir DIR]

Reads only. It never takes a lock, writes a file or sends a signal. Prints one line per
finding, prefixed BLOCK (the Rust server would refuse to start, or would start wrong), WARN
(it starts, but check this first) or INFO, and exits 1 when there is any BLOCK.

Prints names and counts only, never file contents.
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import sqlite3
import subprocess
import sys
from pathlib import Path

findings: list[tuple[str, str]] = []


def say(level: str, text: str) -> None:
    findings.append((level, text))


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def command_of(pid: int) -> str:
    out = subprocess.run(
        ["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True, check=False
    )
    return out.stdout.strip()


def check_server_pid(data: Path) -> None:
    path = data / "server.pid"
    if not path.exists():
        say("INFO", "no server.pid")
        return
    try:
        pid = int(path.read_text().strip())
    except ValueError:
        say("WARN", "server.pid is not a number (the Rust server treats it as stale)")
        return
    if pid_alive(pid):
        cmd = command_of(pid)
        kind = "Rust" if "animaworks-v2" in cmd else "v1" if "animaworks" in cmd else "other"
        say("BLOCK", f"server.pid names a live {kind} process (pid {pid}); stop it first")
    else:
        say("INFO", f"server.pid names a dead pid {pid} (stale; the Rust server replaces it)")


def check_port(port: int) -> None:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.settimeout(0.5)
        if s.connect_ex(("127.0.0.1", port)) == 0:
            say("BLOCK", f"127.0.0.1:{port} is accepting connections; the port must be free")
        else:
            say("INFO", f"127.0.0.1:{port} is free")


def holders(path: Path) -> list[int]:
    out = subprocess.run(
        ["lsof", "-t", "--", str(path)], capture_output=True, text=True, check=False
    )
    return sorted({int(x) for x in out.stdout.split() if x.isdigit()})


def check_anima_locks(data: Path) -> None:
    locks = sorted((data / "run" / "animas").glob("*.lock"))
    held = []
    for lock in locks:
        pids = holders(lock)
        if pids:
            held.append(f"{lock.stem} (pid {','.join(map(str, pids))})")
    if held:
        say("BLOCK", f"anima lock files open by a live process: {', '.join(held)}")
    else:
        say("INFO", f"{len(locks)} anima lock files, none open")


def check_cron_occurrences(data: Path) -> None:
    running: dict[str, int] = {}
    unreadable = []
    for path in sorted((data / "animas").glob("*/state/cron_occurrences.json")):
        anima = path.parent.parent.name
        try:
            doc = json.loads(path.read_text())
        except (OSError, ValueError):
            unreadable.append(anima)
            continue
        occurrences = doc.get("occurrences") if isinstance(doc, dict) else None
        records = occurrences.values() if isinstance(occurrences, dict) else []
        count = sum(
            1 for rec in records if isinstance(rec, dict) and rec.get("status") == "running"
        )
        if count:
            running[anima] = count
    if running:
        listed = ", ".join(f"{k}={v}" for k, v in sorted(running.items()))
        say("WARN", f"cron occurrences still running: {listed} (the Rust server recovers them)")
    else:
        say("INFO", "no running cron occurrences")
    if unreadable:
        say("WARN", f"cron_occurrences.json unreadable for: {', '.join(unreadable)}")


def check_task_attempts(data: Path) -> None:
    db = data / "shared" / "taskboard.sqlite3"
    if not db.exists():
        say("INFO", "no task board database")
        return
    try:
        con = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=2)
        rows = con.execute(
            "SELECT anima, COUNT(*) FROM task_attempts WHERE ended_at IS NULL GROUP BY anima"
        ).fetchall()
        con.close()
    except sqlite3.Error as exc:
        say("WARN", f"task board unreadable: {type(exc).__name__}")
        return
    if rows:
        listed = ", ".join(f"{a}={n}" for a, n in sorted(rows))
        say("WARN", f"task attempts without an end: {listed} (board recovery handles dead runners)")
    else:
        say("INFO", "no open task attempts")


def check_inbox(data: Path) -> None:
    counts = {}
    for box in sorted((data / "shared" / "inbox").glob("*")):
        if box.is_dir():
            n = sum(1 for p in box.glob("*.json") if p.is_file())
            if n:
                counts[box.name] = n
    if counts:
        listed = ", ".join(f"{k}={v}" for k, v in counts.items())
        say("INFO", f"inbox backlog: {listed}")
    else:
        say("INFO", "inbox backlog: none")


def check_permissions(data: Path) -> None:
    path = data / "permissions.global.json"
    try:
        json.loads(path.read_text())
    except FileNotFoundError:
        say("BLOCK", "permissions.global.json is missing")
    except (OSError, ValueError):
        say("BLOCK", "permissions.global.json is not valid JSON")
    else:
        say("INFO", "permissions.global.json is valid JSON")


def check_v1(v1_dir: Path | None) -> None:
    if v1_dir is None:
        say("BLOCK", "ANIMAWORKS_V1_DIR is not set (pass --v1-dir or set it)")
        return
    for exe in ("animaworks", "animaworks-tool"):
        if not os.access(v1_dir / ".venv" / "bin" / exe, os.X_OK):
            say("BLOCK", f"{v1_dir}/.venv/bin/{exe} is missing or not executable")
    process_py = v1_dir / "core" / "platform" / "process.py"
    try:
        text = process_py.read_text()
    except OSError:
        say("BLOCK", f"cannot read {process_py}")
        return
    if "animaworks-v2" in text:
        say("INFO", "v1 recognises the Rust server pid (animaworks-v2 in core/platform/process.py)")
    else:
        say(
            "BLOCK",
            "v1 does not recognise the Rust server pid: deploy the v1 rt-compat change "
            "(animaworks-v2 in core/platform/process.py) first, or v1 CLIs act as if no server runs",
        )
    if not (v1_dir / "server" / "static" / "index.html").exists():
        say("WARN", f"{v1_dir}/server/static/index.html missing (AW_V2_STATIC points there)")


def check_binary(binary: Path | None) -> None:
    if binary is None:
        say("INFO", "no --binary given; binary checks skipped")
        return
    if binary.name != "animaworks-v2":
        say("BLOCK", f"binary must be named animaworks-v2 (v1 matches the name), got {binary.name}")
    if not os.access(binary, os.X_OK):
        say("BLOCK", f"{binary} is missing or not executable")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--port", type=int, default=18500)
    ap.add_argument("--binary")
    ap.add_argument("--v1-dir", default=os.environ.get("ANIMAWORKS_V1_DIR"))
    args = ap.parse_args()
    data = Path(args.data).expanduser()
    if not (data / "config.json").exists():
        print(f"BLOCK {data} has no config.json; is it the DATA dir?")
        return 1
    check_server_pid(data)
    check_port(args.port)
    check_anima_locks(data)
    check_permissions(data)
    check_cron_occurrences(data)
    check_task_attempts(data)
    check_inbox(data)
    check_v1(Path(args.v1_dir).expanduser() if args.v1_dir else None)
    check_binary(Path(args.binary).expanduser() if args.binary else None)
    order = {"BLOCK": 0, "WARN": 1, "INFO": 2}
    for level, text in sorted(findings, key=lambda f: order[f[0]]):
        print(f"{level:5} {text}")
    return 1 if any(level == "BLOCK" for level, _ in findings) else 0


if __name__ == "__main__":
    sys.exit(main())
