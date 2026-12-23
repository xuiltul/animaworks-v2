#!/usr/bin/env python3
"""Generate the v1 system-log golden (list, reads and SSE stream).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_logs.py tests/fixtures/rt/web_logs

The output directory must be exactly ``tests/fixtures/rt/web_logs``.  A temp
HOME and log root are built under a temp work dir removed in ``finally``; HOME
is set only in this generator's own environment before v1 imports
``server/routes/logs_routes.py``.  The deterministic tree is copied to
``seed/`` so the Rust test replays the cases on the same tree and applies the
recorded mtimes.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import threading
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_logs"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_logs.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.resolve() != FIXTURE.resolve():
    raise SystemExit(f"refusing to write outside {FIXTURE}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

BASE = 1767225600  # 2026-01-01T00:00:00+00:00 (exact seconds, no fractions)
LARGE_LINES = 5005
APPENDED = ["こんにちは \"world\"\n", "second\tline   \n"]


def write_tree(log_root: Path, outside: Path) -> dict[str, int]:
    mtimes: dict[str, int] = {}

    def put(rel: str, text: str, offset: int) -> None:
        path = log_root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        stamp = BASE + offset
        os.utime(path, (stamp, stamp))
        mtimes[f"home/.animaworks/logs/{rel}"] = stamp

    put("animaworks.log", "alpha line 1\nbeta line 2\n\n  indented line 3  \nlast line no newline", 100)
    put(".hidden.log", "hidden\n", 200)
    put("dup.log", "top dup\n", 300)
    put("nested/dup.log", "nested dup\n", 400)
    put("nested/deep/inner.log", "inner 1\ninner 2\n", 500)
    put("nested/deep/notes.txt", "not a log\n", 550)
    put("large.log", "".join(f"large line {i:05d}\n" for i in range(LARGE_LINES)), 600)
    put("stream.log", "old stream line\n", 700)

    outside.write_text("outside content\n", encoding="utf-8")
    stamp = BASE + 800
    os.utime(outside, (stamp, stamp))
    mtimes["outside.log"] = stamp
    os.symlink("../../../outside.log", log_root / "escape.log")
    return mtimes


def main() -> None:
    WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-logs-")).resolve()
    try:
        home = WORK / "home"
        log_root = home / ".animaworks" / "logs"
        log_root.mkdir(parents=True)
        outside = WORK / "outside.log"
        mtimes = write_tree(log_root, outside)

        os.environ["HOME"] = str(home)

        from fastapi import FastAPI
        from fastapi.testclient import TestClient
        from server.routes import create_router

        app = FastAPI()
        app.include_router(create_router())
        client = TestClient(app)

        cases = [
            ("list", "/api/system/logs"),
            ("read-top-level-default", "/api/system/logs/animaworks.log"),
            ("read-large-offset-limit", "/api/system/logs/large.log?offset=2&limit=3"),
            ("read-large-offset-end", "/api/system/logs/large.log?offset=5005&limit=5000"),
            ("read-large-offset-beyond", "/api/system/logs/large.log?offset=999999&limit=1"),
            ("read-large-limit-one", "/api/system/logs/large.log?offset=0&limit=1"),
            ("read-offset-invalid", "/api/system/logs/animaworks.log?offset=-1"),
            ("read-limit-zero", "/api/system/logs/animaworks.log?limit=0"),
            ("read-limit-too-large", "/api/system/logs/animaworks.log?limit=5001"),
            ("read-offset-not-int", "/api/system/logs/animaworks.log?offset=abc"),
            ("read-both-invalid", "/api/system/logs/animaworks.log?offset=-1&limit=0"),
            ("read-missing-invalid-offset", "/api/system/logs/missing.log?offset=-1"),
            ("read-ambiguous-newest", "/api/system/logs/dup.log"),
            ("read-dotfile", "/api/system/logs/.hidden.log"),
            ("read-dotdot", "/api/system/logs/%2E%2E"),
            ("read-missing", "/api/system/logs/missing.log"),
            ("read-escaping-symlink", "/api/system/logs/escape.log"),
            ("read-file-nested", "/api/system/logs/file/read?file=nested/deep/inner.log"),
            ("read-file-top", "/api/system/logs/file/read?file=animaworks.log&offset=1&limit=2"),
            ("read-file-ambiguous", "/api/system/logs/file/read?file=dup.log"),
            ("read-file-absolute", "/api/system/logs/file/read?file=%2Fetc%2Fpasswd"),
            ("read-file-dotdot", "/api/system/logs/file/read?file=.."),
            ("read-file-dotfile", "/api/system/logs/file/read?file=.hidden.log"),
            ("read-file-missing", "/api/system/logs/file/read?file=missing.log"),
            ("read-file-escaping-symlink", "/api/system/logs/file/read?file=escape.log"),
            ("read-file-blank", "/api/system/logs/file/read?file=%20%20"),
            ("read-file-empty", "/api/system/logs/file/read?file="),
            ("read-file-required", "/api/system/logs/file/read"),
            ("read-file-offset-invalid", "/api/system/logs/file/read?file=animaworks.log&offset=-1"),
            ("read-file-limit-too-large", "/api/system/logs/file/read?file=animaworks.log&limit=5001"),
            ("read-file-all-invalid", "/api/system/logs/file/read?file=&offset=abc&limit=0"),
            ("stream-invalid-name", "/api/system/logs/stream?file=.."),
            ("stream-missing-file", "/api/system/logs/stream?file=missing.log"),
        ]

        recorded = []
        for case_id, target in cases:
            response = client.get(target)
            recorded.append(
                {
                    "id": case_id,
                    "path": target,
                    "status": response.status_code,
                    "content_type": response.headers.get("content-type", ""),
                    "body_text": response.content.decode("utf-8"),
                }
            )

        # Copy the untouched tree before the SSE case appends to stream.log.
        OUT.mkdir(parents=True, exist_ok=True)
        seed = OUT / "seed"
        if seed.exists():
            shutil.rmtree(seed)
        shutil.copytree(WORK, seed, symlinks=True)

        # SSE: TestClient buffers until the app coroutine returns, and v1's
        # stream generator loops forever.  Wrap the module's asyncio.to_thread
        # so the writer appends two lines right after v1's seek-to-end and the
        # read after the second line raises: v1 catches that as its error
        # event and ends the stream.  The first two events are the golden.
        import asyncio
        import types

        from server.routes import logs_routes

        stream_path = log_root / "stream.log"
        original_asyncio = logs_routes.asyncio
        original_to_thread = original_asyncio.to_thread
        seeked = threading.Event()
        state = {"lines": 0, "stop": False}

        async def fake_to_thread(func, *args, **kwargs):
            name = getattr(func, "__name__", "")
            if name == "seek":
                result = await original_to_thread(func, *args, **kwargs)
                seeked.set()
                return result
            if name == "readline":
                if state["stop"]:
                    raise OSError("stream closed by golden")
                line = await original_to_thread(func, *args, **kwargs)
                if line:
                    state["lines"] += 1
                    if state["lines"] >= 2:
                        state["stop"] = True
                return line
            return await original_to_thread(func, *args, **kwargs)

        def append_lines() -> None:
            if not seeked.wait(timeout=5):
                raise RuntimeError("v1 stream never seeked")
            with stream_path.open("a", encoding="utf-8") as handle:
                handle.write("".join(APPENDED))

        logs_routes.asyncio = types.SimpleNamespace(
            to_thread=fake_to_thread, sleep=original_asyncio.sleep
        )
        writer = threading.Thread(target=append_lines, daemon=True)
        writer.start()
        try:
            response = client.get("/api/system/logs/stream?file=stream.log")
            writer.join(timeout=5)
            if writer.is_alive():
                raise RuntimeError("stream writer did not finish")
        finally:
            logs_routes.asyncio = original_asyncio
        stream_status = response.status_code
        stream_content_type = response.headers.get("content-type", "")
        events = []
        for frame in response.content.decode("utf-8").split("\n\n"):
            if not frame:
                continue
            events.append(frame + "\n\n")
            if len(events) == 2:
                break

        expected = {
            "seed": "tests/fixtures/rt/web_logs/seed",
            "mtimes": mtimes,
            "cases": recorded,
            "stream": {
                "id": "stream-two-lines",
                "path": "/api/system/logs/stream?file=stream.log",
                "file": "stream.log",
                "append_text": "".join(APPENDED),
                "status": stream_status,
                "content_type": stream_content_type,
                "events": events,
            },
        }

        (OUT / "expected.json").write_text(
            json.dumps(expected, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
    finally:
        shutil.rmtree(WORK, ignore_errors=True)


if __name__ == "__main__":
    main()
