#!/usr/bin/env python3
"""Generate the v1 blocking chat/greet/compact golden (W3b part 2).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_chat_blocking.py tests/fixtures/rt/web_chat/web_chat_blocking

The output directory must be named ``web_chat_blocking``.  v1's FastAPI app
runs through HTTP TestClient (no WebSocket TestClient), with a synthetic DATA
tree and HOME in a temporary directory removed in ``finally``.  The supervisor
is replaced by a scripted fake that records calls, and the WebSocketManager has
one fake socket that records frames.
"""
from __future__ import annotations

import asyncio
import atexit
import copy
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
SEED = ROOT / "tests" / "fixtures" / "rt" / "web_chat" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_chat_blocking.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_chat_blocking":
    raise SystemExit(f"output directory must be named 'web_chat_blocking': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-chat-blocking-")).resolve()
atexit.register(lambda: shutil.rmtree(WORK, ignore_errors=True))

HOST = "127.0.0.1:18500"
CLIENT_PORT = 50001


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


class FakeSupervisor:
    def __init__(self) -> None:
        self.processes = {"alice": object(), "bob": object()}
        self.calls: list[dict] = []
        self.action: dict = {"kind": "done", "result": {}}
        self.error_types: dict[str, type[Exception]] = {}

    def is_bootstrapping(self, _name: str) -> bool:
        return False

    async def send_request(self, anima_name, method, params, timeout=None):
        self.calls.append(
            {
                "anima_name": anima_name,
                "method": method,
                "params": copy.deepcopy(params),
            }
        )
        action = self.action
        kind = action.get("kind", "done")
        if kind == "done":
            return copy.deepcopy(action.get("result", {}))
        if kind == "raise_ipc":
            raise self.error_types["ipc"](action.get("message", ""))
        if kind == "raise_runtime":
            raise self.error_types["runtime"](action.get("message", ""))
        if kind == "raise_anima":
            raise self.error_types["anima"](
                action.get("message", f"Anima not found: {anima_name}")
            )
        raise AssertionError(f"unknown script kind: {kind}")


def replace_paths(value):
    prefixes = sorted(
        {str(WORK), str(WORK / "data")},
        key=len,
        reverse=True,
    )

    def walk(v):
        if isinstance(v, str):
            for prefix in prefixes:
                if prefix == str(WORK / "data"):
                    v = v.replace(prefix, "<DATA>")
                else:
                    v = v.replace(prefix, "<WORK>")
            return v
        if isinstance(v, list):
            return [walk(x) for x in v]
        if isinstance(v, dict):
            return {k: walk(x) for k, x in v.items()}
        return v

    return walk(value)


def run() -> None:
    data = WORK / "data"
    shutil.copytree(SEED / "data", data)
    (data / "animas").mkdir(parents=True, exist_ok=True)
    (data / "shared").mkdir(parents=True, exist_ok=True)
    home = WORK / "home"
    home.mkdir()

    os.environ["HOME"] = str(home)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    import core.config.model_catalog as model_catalog
    import core.config.model_discovery as model_discovery
    from core.config.models import load_config as v1_load_config
    from core.exceptions import AnimaNotFoundError, IPCConnectionError
    from core.infra import startup_progress
    from fastapi.testclient import TestClient
    from server.app import create_app
    from server.websocket import WebSocketManager
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

    v1_load_config()
    model_catalog.is_codex_login_available = lambda: False
    model_catalog.is_grok_authenticated = lambda: False
    model_catalog.is_agy_cli_available = lambda: False
    model_discovery._discover_uncached = lambda cfg=None: model_discovery._static_fallback(
        cfg or v1_load_config()
    )
    model_discovery.invalidate_cache()

    app = create_app(data / "animas", data / "shared")
    startup_progress.set_phase("ready", detail="test")
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    supervisor = FakeSupervisor()
    supervisor.error_types = {
        "ipc": IPCConnectionError,
        "runtime": RuntimeError,
        "anima": AnimaNotFoundError,
    }
    app.state.supervisor = supervisor

    ws_manager = WebSocketManager()
    socket = FakeSocket()
    asyncio.run(ws_manager.connect(socket))
    app.state.ws_manager = ws_manager

    cases: list[dict] = [
        {
            "id": "chat-ok",
            "method": "POST",
            "path": "/api/animas/alice/chat",
            "body": {
                "message": "  hello there  ",
                "intent": "test-intent",
                "thread_id": "t1",
            },
            "script": [
                {
                    "kind": "done",
                    "result": {
                        "response": 'Hello<!-- emotion: {"emotion": "smile"} -->',
                        "notifications": [{"title": "notice", "body": "done"}],
                        "images": [{"url": "/img/a.png"}],
                        "cycle_result": {
                            "files": [
                                {
                                    "name": "report.txt",
                                    "path": "attachments/report.txt",
                                }
                            ]
                        },
                    },
                }
            ],
        },
        {
            "id": "chat-not-running",
            "method": "POST",
            "path": "/api/animas/alice/chat",
            "body": {"message": "hi"},
            "script": [
                {"kind": "raise_anima", "message": "Anima not found: alice"}
            ],
            "processes": ["bob"],
        },
        {
            "id": "chat-backend-error",
            "method": "POST",
            "path": "/api/animas/alice/chat",
            "body": {"message": "boom"},
            "script": [{"kind": "raise_ipc", "message": "ipc boom"}],
        },
        {
            "id": "greet-ok",
            "method": "POST",
            "path": "/api/animas/alice/greet",
            "body": {"mode": "first_meeting"},
            "script": [
                {
                    "kind": "done",
                    "result": {"response": "Welcome", "emotion": "happy"},
                }
            ],
        },
        {
            "id": "greet-error",
            "method": "POST",
            "path": "/api/animas/alice/greet",
            "body": None,
            "script": [{"kind": "raise_runtime", "message": "greet boom"}],
        },
        {
            "id": "compact-ok",
            "method": "POST",
            "path": "/api/animas/alice/chat/compact",
            "body": {"thread_id": "t2"},
            "script": [
                {
                    "kind": "done",
                    "result": {"compacted": True, "before": 10, "after": 2},
                }
            ],
        },
        {
            "id": "compact-error",
            "method": "POST",
            "path": "/api/animas/alice/chat/compact",
            "body": {"thread_id": "error"},
            "script": [{"kind": "raise_runtime", "message": "compact boom"}],
        },
        {
            "id": "chat-bad-body",
            "method": "POST",
            "path": "/api/animas/alice/chat",
            "body": {},
            "script": [],
        },
    ]

    cases_out: list[dict] = []
    for case in cases:
        supervisor.calls.clear()
        supervisor.processes = {
            name: object() for name in case.get("processes", ["alice", "bob"])
        }
        script = copy.deepcopy(case.get("script") or [])
        supervisor.action = script[0] if script else {"kind": "done", "result": {}}
        socket.frames.clear()

        method = case["method"]
        path = case["path"]
        body_spec = case.get("body")
        headers = {"Host": HOST}
        if method != "GET":
            headers["Origin"] = f"http://{HOST}"
        content = None
        if body_spec is not None:
            headers["Content-Type"] = "application/json"
            content = json.dumps(body_spec, ensure_ascii=False).encode("utf-8")
        client = TestClient(asgi, client=("127.0.0.1", CLIENT_PORT))
        resp = client.request(method, path, content=content, headers=headers)
        entry = {
            "id": case["id"],
            "method": method,
            "path": path,
            "body": body_spec,
            "script": script,
        }
        if "processes" in case:
            entry["processes"] = case["processes"]
        entry["status"] = resp.status_code
        entry["content_type"] = resp.headers.get("content-type", "")
        entry["body_text"] = resp.content.decode("utf-8")
        entry["supervisor_calls"] = copy.deepcopy(supervisor.calls)
        entry["frames"] = list(socket.frames)
        cases_out.append(replace_paths(entry))

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(OUT / "expected.json", {"cases": cases_out})
    print(f"wrote {len(cases_out)} cases to {OUT / 'expected.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
