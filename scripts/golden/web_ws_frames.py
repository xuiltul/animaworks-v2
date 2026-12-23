#!/usr/bin/env python3
"""Generate the v1 WebSocket text-frame golden for the Rust EventHub (W3b part 2).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_ws_frames.py tests/fixtures/rt/web_ws/web_ws_frames

The output directory must be named ``web_ws_frames``.  v1's
``server.websocket.WebSocketManager`` is driven directly (no TestClient) with
fake sockets that record the exact strings passed to ``send_text``.  A synthetic
ANIMAWORKS_DATA_DIR and HOME live in a temporary directory removed in
``finally``.  The clock is frozen for the heartbeat ping, and nothing from the
environment is written into expected.json.
"""
from __future__ import annotations

import asyncio
import atexit
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_ws_frames.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_ws_frames":
    raise SystemExit(f"output directory must be named 'web_ws_frames': {OUT}")

FIXED_TIME = 1_797_735_600.0  # 2026-12-20T12:00:00+09:00
JST = timezone(timedelta(hours=9))


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


class FakeSocket:
    def __init__(self) -> None:
        self.frames: list[str] = []
        self.accepted = False

    async def accept(self) -> None:
        self.accepted = True

    async def send_text(self, text: str) -> None:
        self.frames.append(text)


class FrozenTime:
    @staticmethod
    def time() -> float:
        return FIXED_TIME


def event_payloads() -> list[tuple[str, dict]]:
    return [
        (
            "anima.status",
            {"name": "アリス", "status": "thinking", "thread_id": "t-1"},
        ),
        (
            "anima.bootstrap",
            {
                "name": "alice",
                "status": "completed",
                "bootstrap_state": {
                    "step": "done",
                    "nested": {"ok": True},
                    "items": [1, 2, 3],
                },
                "errors": None,
            },
        ),
        (
            "anima.assets_updated",
            {
                "name": "alice",
                "assets": [{"id": "a1", "meta": {"k": "v"}}],
                "errors": None,
            },
        ),
        (
            "anima.remake_preview_ready",
            {
                "name": "alice",
                "preview_url": "/preview/x.png",
                "preview_file": "x.png",
            },
        ),
        (
            "anima.proactive_message",
            {
                "title": "通知",
                "body": 'こんにちは "world"',
                "data": {"x": 1, "y": None},
            },
        ),
        (
            "anima.notification",
            {"title": "通知", "body": "通知本文", "tags": ["a", "b"]},
        ),
        (
            "anima.interaction",
            {
                "from_person": "owner",
                "to_person": "alice",
                "type": "message",
                "summary": "こんにちは",
            },
        ),
        (
            "anima.tool_activity",
            {
                "name": "alice",
                "event": "tool_detail",
                "tool_name": "Bash",
                "tool_id": "call-1",
                "thread_id": "t-1",
                "detail": "listing",
            },
        ),
        (
            "anima.heartbeat",
            {
                "name": "alice",
                "result": {"status": "ok", "tokens": 42, "ratio": 0.5},
            },
        ),
        (
            "anima.cron",
            {
                "name": "alice",
                "task": "daily",
                "task_type": "cron",
                "result": {"ok": True, "count": 2},
                "ran_at": datetime(2026, 12, 20, 12, 0, 0, tzinfo=JST),
            },
        ),
        (
            "board.post",
            {
                "channel": "general",
                "from": "アリス",
                "text": "hello",
                "source": "board",
                "ts": "2026-12-20T12:00:00+09:00",
                "id": "post-1",
                "kind": "message",
                "reply_to": None,
                "notified": ["bob"],
                "not_notified": [],
            },
        ),
        (
            "board.read",
            {
                "channel": "general",
                "reader": "human:owner",
                "upto_id": "post-1",
                "upto_ts": "2026-12-20T12:00:00+09:00",
                "picked_id": "post-1",
            },
        ),
        (
            "timeline.item",
            {
                "id": "tl_1",
                "ts": "2026-12-20T12:00:00+09:00",
                "from": "owner",
                "to": "alice",
                "kind": "human",
                "text": "こんにちは",
                "meta": {"nested": [1, 2, None]},
            },
        ),
    ]


async def run_heartbeat_once(ws_mod, manager) -> None:
    """Run v1's heartbeat loop body once with the frozen clock."""
    orig_sleep = ws_mod.asyncio.sleep
    calls = 0

    async def fake_sleep(_seconds: float) -> None:
        nonlocal calls
        calls += 1
        if calls > 1:
            raise asyncio.CancelledError
        await orig_sleep(0)

    ws_mod.asyncio.sleep = fake_sleep
    try:
        task = asyncio.create_task(manager._heartbeat_loop())
        try:
            await task
        except asyncio.CancelledError:
            pass
    finally:
        ws_mod.asyncio.sleep = orig_sleep


async def generate(manager_cls, ws_mod) -> dict:
    cases: list[dict] = []

    def add(case_id: str, frames: list[str]) -> None:
        cases.append({"id": case_id, "frames": frames})

    for event_type, payload in event_payloads():
        manager = manager_cls()
        sock = FakeSocket()
        await manager.connect(sock)
        await manager.broadcast({"type": event_type, "data": payload})
        add(f"broadcast.{event_type}", sock.frames)

    manager = manager_cls()
    await manager.broadcast_notification(
        {
            "title": "通知",
            "body": "queued",
            "meta": {"n": 1, "list": ["a", None]},
        }
    )
    sock = FakeSocket()
    await manager.connect(sock)
    add("notification-queued-flush", sock.frames)

    manager = manager_cls()
    for i in range(55):
        await manager.broadcast_notification({"seq": i, "title": f"notice-{i}"})
    sock = FakeSocket()
    await manager.connect(sock)
    add("notification-queue-cap", sock.frames)

    manager = manager_cls()
    first = FakeSocket()
    second = FakeSocket()
    await manager.connect(first)
    await manager.connect(second)
    await manager.broadcast(
        {
            "type": "board.post",
            "data": {"id": "p1", "text": "こんにちは"},
        }
    )
    assert first.frames == second.frames
    add("broadcast-two-clients.client-1", first.frames)
    add("broadcast-two-clients.client-2", second.frames)

    manager = manager_cls()
    sock = FakeSocket()
    await manager.connect(sock)
    await run_heartbeat_once(ws_mod, manager)
    add("heartbeat-ping", sock.frames)

    manager = manager_cls()
    sock = FakeSocket()
    await manager.connect(sock)
    await manager.handle_client_message(sock, '{"type":"pong"}')
    await manager.handle_client_message(sock, "[]")
    await manager.handle_client_message(sock, "{not json")
    add("client-messages", sock.frames)

    return {"cases": cases}


def run() -> None:
    work = Path(tempfile.mkdtemp(prefix="animaworks-web-ws-frames-")).resolve()
    atexit.register(lambda: shutil.rmtree(work, ignore_errors=True))
    old_home = os.environ.get("HOME")
    old_data = os.environ.get("ANIMAWORKS_DATA_DIR")
    try:
        home = work / "home"
        data = work / "data"
        home.mkdir(parents=True)
        data.mkdir(parents=True)
        os.environ["HOME"] = str(home)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

        if str(V1_ROOT) not in sys.path:
            sys.path.insert(0, str(V1_ROOT))
        import server.websocket as ws_mod

        ws_mod.time = FrozenTime
        payload = asyncio.run(generate(ws_mod.WebSocketManager, ws_mod))
        OUT.mkdir(parents=True, exist_ok=True)
        write_json(OUT / "expected.json", payload)
        print(f"wrote {len(payload['cases'])} cases to {OUT / 'expected.json'}")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        if old_home is None:
            os.environ.pop("HOME", None)
        else:
            os.environ["HOME"] = old_home
        if old_data is None:
            os.environ.pop("ANIMAWORKS_DATA_DIR", None)
        else:
            os.environ["ANIMAWORKS_DATA_DIR"] = old_data


if __name__ == "__main__":
    run()
