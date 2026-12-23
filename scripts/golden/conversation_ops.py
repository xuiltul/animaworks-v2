#!/usr/bin/env python3
"""Generate the v1 clear/compress conversation golden (M2 conversation ops).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/conversation_ops.py tests/fixtures/rt/conversation_ops

The output directory must be named ``conversation_ops``.  v1's FastAPI app runs
through HTTP TestClient with a synthetic DATA tree copied into a temporary
directory removed in ``finally``.  ``ANIMAWORKS_DATA_DIR`` points at that DATA
before importing v1 modules; HOME is left untouched so the empty-HOME run stays
empty.  The supervisor is ``None`` (offline routes), and conversation compression
is faked at ``core.memory.conversation.compression._call_compression_llm`` (via a
patched ``_call_llm`` that records the exact helper call and returns a fixed
summary).
"""
from __future__ import annotations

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
SEED = ROOT / "tests" / "fixtures" / "rt" / "conversation_ops" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: conversation_ops.py <out-dir>")
OUT = Path(sys.argv[1])
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "conversation_ops"
if OUT.resolve() != FIXTURE.resolve():
    raise SystemExit(f"refusing to write outside {FIXTURE}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-conversation-ops-")).resolve()
HOST = "127.0.0.1:18500"
CLIENT_PORT = 50001
SUMMARY = "Compressed summary from golden helper."


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def replace_paths(value, data: Path):
    prefixes = sorted({str(WORK), str(data)}, key=len, reverse=True)

    def walk(v):
        if isinstance(v, str):
            for prefix in prefixes:
                if prefix == str(data):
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


def anima_files(data: Path, name: str) -> dict[str, str]:
    base = data / "animas" / name
    out: dict[str, str] = {}
    if not base.exists():
        return out
    for path in sorted(base.rglob("*")):
        if path.is_file():
            out[path.relative_to(data).as_posix()] = path.read_text(encoding="utf-8")
    return out


def run() -> None:
    data = WORK / "data"
    shutil.copytree(SEED / "data", data)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    import core.config.model_catalog as model_catalog
    import core.config.model_discovery as model_discovery
    import core.memory.conversation.compression as compression
    from core.config.models import load_config as v1_load_config
    from core.infra import startup_progress
    from fastapi.testclient import TestClient
    from server.app import create_app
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
    app.state.supervisor = None
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    helper_calls: list[dict] = []

    async def fake_call_llm(
        system: str,
        user_content: str,
        max_tokens: int = 1000,
        *,
        helper_role: str = "episode_summary",
        anima_dir=None,
    ) -> str:
        helper_calls.append(
            {
                "role": helper_role,
                "anima_dir": str(anima_dir) if anima_dir is not None else None,
                "system": system,
                "user": user_content,
                "max_tokens": max_tokens,
            }
        )
        return SUMMARY

    original_compression_llm = compression._call_compression_llm

    async def fake_compression_llm(old_summary, new_turns, *, anima_dir=None):
        return await original_compression_llm(
            old_summary, new_turns, anima_dir=anima_dir
        )

    compression._call_llm = fake_call_llm
    compression._call_compression_llm = fake_compression_llm

    cases = [
        {
            "id": "clear-with-conversation",
            "method": "DELETE",
            "path": "/api/animas/alice/conversation",
            "anima": "alice",
        },
        {
            "id": "clear-with-none",
            "method": "DELETE",
            "path": "/api/animas/bob/conversation",
            "anima": "bob",
        },
        {
            "id": "compress-below-threshold",
            "method": "POST",
            "path": "/api/animas/carol/conversation/compress",
            "anima": "carol",
        },
        {
            "id": "compress-above-threshold",
            "method": "POST",
            "path": "/api/animas/dave/conversation/compress",
            "anima": "dave",
        },
        {
            "id": "unknown-anima-clear",
            "method": "DELETE",
            "path": "/api/animas/ghost/conversation",
            "anima": "ghost",
        },
        {
            "id": "unknown-anima-compress",
            "method": "POST",
            "path": "/api/animas/ghost/conversation/compress",
            "anima": "ghost",
        },
    ]

    cases_out: list[dict] = []
    for case in cases:
        helper_calls.clear()
        headers = {"Host": HOST, "Origin": f"http://{HOST}"}
        client = TestClient(asgi, client=("127.0.0.1", CLIENT_PORT))
        resp = client.request(case["method"], case["path"], headers=headers)
        entry = {
            "id": case["id"],
            "method": case["method"],
            "path": case["path"],
            "anima": case["anima"],
            "status": resp.status_code,
            "content_type": resp.headers.get("content-type", ""),
            "body_text": resp.content.decode("utf-8"),
            "anima_files": anima_files(data, case["anima"]),
            "helper_calls": copy.deepcopy(helper_calls),
        }
        cases_out.append(replace_paths(entry, data))

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(OUT / "expected.json", {"cases": cases_out})
    print(f"wrote {len(cases_out)} cases to {OUT / 'expected.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
