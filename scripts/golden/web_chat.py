#!/usr/bin/env python3
"""Generate deterministic v1 SSE golden cases for browser chat (W3a).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_chat.py tests/fixtures/rt/web_chat

The output directory must be named ``web_chat``.  A synthetic DATA copy is
created in a temporary directory and removed in ``finally``.  The v1 FastAPI
app runs in-process behind uvicorn's ProxyHeadersMiddleware, with the
supervisor stream hook replaced by scripted IPC responses.  Registry ids and
clocks, attachment timestamps, and model discovery/auth probes are frozen so
the recorded raw SSE, status, ipc_params, and saved file contents are stable.
"""
from __future__ import annotations

import atexit
import base64
import copy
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
SEED = ROOT / "tests" / "fixtures" / "rt" / "web_chat" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_chat.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_chat":
    raise SystemExit(f"output directory must be named 'web_chat': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-chat-golden-")).resolve()
atexit.register(lambda: shutil.rmtree(WORK, ignore_errors=True))

HOST = "127.0.0.1:18500"
CLIENT_PORT = 50001
FIXED_LOCAL = datetime(2026, 12, 20, 12, 0, 0, tzinfo=timezone(timedelta(hours=9)))
FIXED_EPOCH = FIXED_LOCAL.timestamp()


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def expand_repeat(value):
    if isinstance(value, dict) and set(value) == {"__repeat__"}:
        text, count = value["__repeat__"]
        return text * int(count)
    if isinstance(value, dict):
        return {k: expand_repeat(v) for k, v in value.items()}
    if isinstance(value, list):
        return [expand_repeat(v) for v in value]
    return value


class FakeSecrets:
    counter = 0

    @staticmethod
    def token_urlsafe(_n: int) -> str:
        FakeSecrets.counter += 1
        return f"stream{FakeSecrets.counter:018d}"


class FakeTime:
    @staticmethod
    def time() -> float:
        return FIXED_EPOCH


class FakeIPCResponse:
    def __init__(self, *, chunk=None, done=False, result=None, error=None):
        self.chunk = chunk
        self.done = done
        self.result = result
        self.error = error


def replace_paths(value):
    # Longest-first replacement so a nested prefix never shadows its parent.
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


def chunk(obj):
    return {"kind": "chunk", "value": obj}


def chunk_str(text):
    return {"kind": "chunk_str", "text": text}


def done(result):
    return {"kind": "done", "result": result}


def result(result_value):
    return {"kind": "result", "result": result_value}


def error_item(message):
    return {"kind": "error", "message": message}


def raise_item(kind, message):
    return {"kind": kind, "message": message}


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
    import server.routes.chat_files as chat_files
    import server.routes.chat_images as chat_images
    import server.stream_registry as stream_registry
    from core.config.models import load_config as v1_load_config
    from core.exceptions import AnimaNotFoundError, IPCConnectionError
    from core.infra import startup_progress
    from fastapi.testclient import TestClient
    from server.app import create_app
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

    # Freeze the registry's response ids and wall clock.  The dataclass uses
    # secrets.token_urlsafe(24) and time.time() for tool_history timestamps.
    stream_registry.secrets = FakeSecrets
    stream_registry.time = FakeTime
    chat_files.now_local = lambda: FIXED_LOCAL
    chat_images.now_local = lambda: FIXED_LOCAL

    # Deterministic model availability: no CLI auth probes or dynamic network /
    # Ollama discovery.  Static fallback still honors configured credentials.
    config = v1_load_config()
    model_catalog.is_codex_login_available = lambda: False
    model_catalog.is_grok_authenticated = lambda: False
    model_catalog.is_agy_cli_available = lambda: False
    model_discovery._discover_uncached = lambda cfg=None: model_discovery._static_fallback(cfg or v1_load_config())
    model_discovery.invalidate_cache()

    app = create_app(data / "animas", data / "shared")
    startup_progress.set_phase("ready", detail="test")
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    supervisor = app.state.supervisor
    supervisor.processes = {"alice": object(), "bob": object()}
    supervisor.is_bootstrapping = lambda _name: False

    current_script: list[dict] = []
    ipc_calls: list[dict] = []

    async def fake_send_request_stream(anima_name, method, params, timeout=None):
        ipc_calls.append({"anima_name": anima_name, "method": method, "params": params})
        for item in current_script:
            kind = item["kind"]
            if kind == "chunk":
                yield FakeIPCResponse(chunk=json.dumps(item["value"], ensure_ascii=False))
            elif kind == "chunk_str":
                yield FakeIPCResponse(chunk=item["text"])
            elif kind == "done":
                yield FakeIPCResponse(done=True, result=item["result"])
            elif kind == "result":
                yield FakeIPCResponse(result=item["result"])
            elif kind == "error":
                raise IPCConnectionError(f"Stream error: {item['message']}")
            elif kind == "raise_timeout":
                raise TimeoutError()
            elif kind == "raise_runtime":
                raise RuntimeError(item["message"])
            elif kind == "raise_ipc":
                raise IPCConnectionError(item["message"])
            elif kind == "raise_value":
                raise ValueError(item["message"])
            elif kind == "raise_anima":
                raise AnimaNotFoundError(item["message"])
            elif kind == "raise_key":
                raise KeyError(item["message"])
            elif kind == "raise_generic":
                raise Exception(item["message"])
            else:
                raise AssertionError(f"unknown script kind: {kind}")

    supervisor.send_request_stream = fake_send_request_stream

    open_tag = "<" + "think>"
    close_tag = "</" + "think>"
    tool_text = "tool run"
    plain_summary = "こんにちは \"world\""

    cases: list[dict] = [
        {"id": "validation-empty-body", "method": "POST", "path": "/api/animas/alice/chat/stream", "body": {}},
        {
            "id": "validation-multiple-types",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": 1,
                "from_person": None,
                "intent": 0,
                "images": "bad",
                "files": [],
                "resume": 1,
                "last_event_id": 2,
                "thread_id": 3,
                "model": 4,
            },
        },
        {
            "id": "validation-files-invalid-items",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "x", "images": [{"data": "aGk="}], "files": [{}]},
        },
        {
            "id": "unknown-anima",
            "method": "POST",
            "path": "/api/animas/nobody/chat/stream",
            "body": {"message": "hi"},
        },
        {
            "id": "message-too-large",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": {"__repeat__": ["x", 10 * 1024 * 1024 + 1]}},
        },
        {
            "id": "model-unknown",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "openai/unknown-model"},
        },
        {
            "id": "model-too-long",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "a" * 129},
        },
        {
            "id": "model-no-credential",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "mistral/missing"},
        },
        {
            "id": "model-valid-mode-prefix",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "A:openai/target-only"},
            "script": [done({"response": "ok", "cycle_result": {"summary": "target model ok", "emotion": "neutral"}})],
        },
        {
            "id": "model-valid-models-json",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "custom/chat-model"},
            "script": [done({"response": "ok", "cycle_result": {"summary": "catalog model ok", "emotion": "neutral"}})],
        },
        {
            "id": "model-valid-bob-fallback",
            "method": "POST",
            "path": "/api/animas/bob/chat/stream",
            "body": {"message": "hi", "model": "A:openai/bob-target"},
            "script": [done({"response": "ok", "cycle_result": {"summary": "bob fallback ok", "emotion": "neutral"}})],
        },
        {
            "id": "model-whitespace",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "hi", "model": "   "},
            "script": [done({"response": "ok", "cycle_result": {"summary": "blank model ok", "emotion": "neutral"}})],
        },
        {
            "id": "files-images",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "see attachments",
                "intent": "attach",
                "thread_id": "thread-files",
                "images": [
                    {"data": b64(b"png-bytes"), "media_type": "image/png"},
                    {"data": b64(b"jpeg-bytes"), "media_type": "image/jpeg"},
                ],
                "files": [
                    {
                        "name": "notes.txt",
                        "media_type": "text/plain",
                        "data": b64(b"small note body\n"),
                    },
                    {
                        "name": "..\\report?.txt",
                        "media_type": "text/plain",
                        "data": b64(b"R" * 2048),
                    },
                ],
            },
            "script": [done({"response": "saved", "cycle_result": {"summary": "attachments saved", "emotion": "neutral"}})],
        },
        {
            "id": "files-invalid-base64",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "bad",
                "files": [{"name": "bad.bin", "media_type": "application/octet-stream", "data": "!!!"}],
            },
        },
        {
            "id": "files-empty",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "empty",
                "files": [{"name": "empty.bin", "media_type": "application/octet-stream", "data": ""}],
            },
        },
        {
            "id": "files-too-many",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "many",
                "files": [
                    {"name": f"f{i}.txt", "media_type": "text/plain", "data": "aGk="}
                    for i in range(11)
                ],
            },
        },
        {
            "id": "images-unsupported",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "image",
                "images": [{"data": "aGk=", "media_type": "image/bmp"}],
            },
        },
        {
            "id": "plain-reply",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "こんにちは \"world\"", "intent": "chat"},
            "script": [
                chunk({"type": "text_delta", "text": "こんにちは"}),
                chunk({"type": "text_delta", "text": " \"world\""}),
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": plain_summary,
                            "thinking_text": "internal",
                            "tool_call_records": [{"tool_name": "Bash"}],
                            "tokens": 7,
                        },
                    }
                ),
            ],
        },
        {
            "id": "emotion-notification",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "emotion please"},
            "script": [
                chunk({"type": "notification_sent", "data": {"title": "notice"}}),
                chunk({"type": "thinking_start"}),
                chunk({"type": "thinking_delta", "text": "secret thinking"}),
                chunk({"type": "thinking_end"}),
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": "Hello smile<!-- emotion: {\"emotion\": \"smile\"} -->",
                            "thinking_text": "secret thinking",
                            "tool_call_records": [{"x": 1}],
                            "extra_key": "kept",
                        },
                    }
                ),
            ],
        },
        {
            "id": "emotion-fallback",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "fallback emotion"},
            "script": [
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": "Fallback<!-- emotion: {broken \"emotion\": \"laugh\"} -->",
                        },
                    }
                )
            ],
        },
        {
            "id": "emotion-invalid",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "invalid emotion"},
            "script": [
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": "Odd<!-- emotion: {\"emotion\": \"weird\"} -->",
                        },
                    }
                )
            ],
        },
        {
            "id": "tool-events",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "run tools"},
            "script": [
                chunk({"type": "text_delta", "text": tool_text}),
                chunk(
                    {
                        "type": "tool_start",
                        "tool_name": "Bash",
                        "tool_id": "call-1",
                        "input": {"command": "ls -la", "verbose": True, "count": 2},
                    }
                ),
                chunk(
                    {
                        "type": "tool_detail",
                        "tool_id": "call-1",
                        "tool_name": "Bash",
                        "detail": "listing",
                    }
                ),
                chunk(
                    {
                        "type": "tool_end",
                        "tool_id": "call-1",
                        "tool_name": "Bash",
                        "record": {
                            "result_summary": "ok",
                            "input_summary": "ls -la",
                            "is_error": False,
                        },
                    }
                ),
                chunk(
                    {
                        "type": "context_update",
                        "context_usage_ratio": 0.5,
                        "input_tokens": 100,
                        "context_window": 200,
                        "threshold": 0.8,
                    }
                ),
                chunk({"type": "heartbeat_relay_start", "message": "heartbeat start"}),
                chunk({"type": "heartbeat_relay", "text": "hb text"}),
                chunk({"type": "heartbeat_relay_done"}),
                chunk({"type": "compression_start"}),
                chunk({"type": "compression_end"}),
                chunk({"type": "chain_start", "chain": "main"}),
                chunk({"type": "bootstrap_start"}),
                chunk({"type": "bootstrap_busy", "message": "busy text"}),
                chunk({"type": "bootstrap_complete"}),
                chunk({"type": "mystery", "x": 1}),
                chunk({"type": "keepalive"}),
                chunk({"type": "error", "message": "soft error", "code": "SOFT"}),
                chunk_str("raw text"),
                chunk({"type": "text_delta", "text": " done"}),
                done(
                    {
                        "response": "fallback response",
                        "cycle_result": {
                            "summary": "Emotion done<!-- emotion: {\"emotion\": \"troubled\"} -->",
                            "emotion": "old",
                            "thinking_text": "persisted",
                            "tool_call_records": [{"keep": True}],
                            "final_key": "yes",
                        },
                    }
                ),
            ],
        },
        {
            "id": "leaked-thinking",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "think please"},
            "script": [
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": f"{open_tag}secret{close_tag}Final",
                            "tool_call_records": [],
                        },
                    }
                )
            ],
        },
        {
            "id": "orphan-close",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "orphan close"},
            "script": [
                chunk_str("visible "),
                chunk(
                    {
                        "type": "cycle_done",
                        "cycle_result": {
                            "summary": f"Visible{close_tag} tail",
                        },
                    }
                ),
            ],
        },
        {
            "id": "error-item",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "error item"},
            "script": [error_item("runner exploded")],
        },
        {
            "id": "ipc-raise",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "ipc raise"},
            "script": [raise_item("raise_ipc", "IPC client not connected")],
        },
        {
            "id": "value-raise",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "value raise"},
            "script": [raise_item("raise_value", "bad value")],
        },
        {
            "id": "timeout",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "timeout"},
            "script": [raise_item("raise_timeout", "")],
        },
        {
            "id": "anima-not-found",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "no anima"},
            "script": [raise_item("raise_anima", "Anima not found: alice")],
        },
        {
            "id": "runtime-restarting",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "restart"},
            "script": [raise_item("raise_runtime", "Process restarting: alice")],
        },
        {
            "id": "runtime-not-connected",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "not connected"},
            "script": [raise_item("raise_runtime", "Not connected")],
        },
        {
            "id": "runtime-connection-closed",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "closed"},
            "script": [raise_item("raise_runtime", "Connection closed during stream")],
        },
        {
            "id": "runtime-protocol",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "protocol"},
            "script": [raise_item("raise_runtime", "IPC protocol error: bad")],
        },
        {
            "id": "runtime-other",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "runtime other"},
            "script": [raise_item("raise_runtime", "boom")],
        },
        {
            "id": "generic-exception",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "generic"},
            "script": [raise_item("raise_generic", "boom2")],
        },
        {
            "id": "incomplete",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "partial"},
            "script": [chunk({"type": "text_delta", "text": "partial"})],
        },
    ]

    state = {"ids": {}}
    cases_out = []

    def clear_attachments():
        for anima in ("alice", "bob"):
            directory = data / "animas" / anima / "attachments"
            if directory.exists():
                for entry in directory.iterdir():
                    if entry.is_file():
                        entry.unlink()

    def collect_saved_files():
        found = []
        for anima in ("alice", "bob"):
            directory = data / "animas" / anima / "attachments"
            if not directory.exists():
                continue
            for entry in sorted(directory.iterdir()):
                if not entry.is_file():
                    continue
                rel = entry.relative_to(data).as_posix()
                found.append({"path": rel, "text": entry.read_text(encoding="utf-8", errors="replace")})
        return found

    def run_case(case, extra_headers=None):
        nonlocal current_script
        clear_attachments()
        ipc_calls.clear()
        body_spec = case.get("body")
        method = case["method"]
        path = case["path"](state) if callable(case["path"]) else case["path"]
        body_spec = body_spec(state) if callable(body_spec) else body_spec
        headers = {"Host": HOST}
        if method != "GET":
            headers["Origin"] = f"http://{HOST}"
        if extra_headers:
            headers.update(extra_headers)
        content = None
        if body_spec is not None:
            headers["Content-Type"] = "application/json"
            content = json.dumps(expand_repeat(body_spec), ensure_ascii=False).encode("utf-8")
        current_script = copy.deepcopy(case.get("script") or [])
        client = TestClient(asgi, client=("127.0.0.1", CLIENT_PORT))
        resp = client.request(method, path, content=content, headers=headers)
        response_text = resp.content.decode("utf-8")
        content_type = resp.headers.get("content-type", "")
        saved_files = collect_saved_files()
        entry = {
            "id": case["id"],
            "method": method,
            "path": path,
            "headers": {k: v for k, v in headers.items() if k not in {"Host", "Origin", "Content-Type"}},
            "body": body_spec,
            "script": copy.deepcopy(case.get("script") or []),
        }
        entry["status"] = resp.status_code
        entry["content_type"] = content_type
        entry["body_text"] = response_text
        if "text/event-stream" in content_type:
            entry["raw_sse"] = response_text
        entry["ipc_calls"] = list(ipc_calls)
        entry["saved_files"] = saved_files
        if resp.status_code == 200 and "text/event-stream" in content_type and case.get("capture_id"):
            for line in response_text.splitlines():
                if line.startswith("id: "):
                    state["ids"][case["capture_id"]] = line[4:].split(":")[0]
                    break
        return replace_paths(entry)

    # Mark streaming cases whose response id later resume/progress cases need.
    for case in cases:
        if case["id"] in {"plain-reply", "tool-events"}:
            case["capture_id"] = case["id"]
        cases_out.append(run_case(case))

    tool_id = state["ids"]["tool-events"]
    plain_id = state["ids"]["plain-reply"]
    followups = [
        {
            "id": "resume-from-event-id",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {
                "message": "resume please",
                "resume": tool_id,
                "last_event_id": f"{tool_id}:2",
            },
        },
        {
            "id": "resume-from-header",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "resume header", "resume": plain_id},
            "headers": {"Last-Event-ID": f"{plain_id}:0"},
        },
        {
            "id": "resume-missing-stream",
            "method": "POST",
            "path": "/api/animas/alice/chat/stream",
            "body": {"message": "resume missing", "resume": "synthetic-missing-stream"},
        },
        {
            "id": "resume-wrong-anima",
            "method": "POST",
            "path": "/api/animas/bob/chat/stream",
            "body": {"message": "resume wrong", "resume": plain_id},
        },
        {
            "id": "progress-completed-tool",
            "method": "GET",
            "path": f"/api/animas/alice/stream/{tool_id}/progress",
        },
        {
            "id": "progress-missing",
            "method": "GET",
            "path": "/api/animas/alice/stream/synthetic-missing/progress",
        },
        {
            "id": "active-none",
            "method": "GET",
            "path": "/api/animas/alice/stream/active",
        },
    ]
    for case in followups:
        cases_out.append(run_case(case, extra_headers=case.get("headers")))

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(
        OUT / "golden.json",
        {
            "seed": "tests/fixtures/rt/web_chat/seed",
            "cases": cases_out,
        },
    )
    print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
