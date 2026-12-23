#!/usr/bin/env python3
"""Generate normalized v1 golden responses for the browser pages/static/pixel surface.

Usage:
    ANIMAWORKS_V1_ROOT=/Users/user/dev/animaworks \
      /Users/user/dev/animaworks/.venv/bin/python scripts/golden/web_pages.py <out-dir>

The script copies ``tests/fixtures/rt/web_pages`` into a temporary directory, builds the v1
FastAPI app in-process for two ``server.base_path`` values without starting lifespan/network,
issues deterministic raw ASGI requests, and writes ``<out-dir>/golden.json``. It never writes
HOME: the caller can run it with a real or an empty HOME and compare the outputs.
"""
from __future__ import annotations

import asyncio
import base64
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from urllib.parse import unquote

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_pages"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_pages.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.resolve() != FIXTURE.resolve():
    raise SystemExit(f"refusing to write outside {FIXTURE}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-pages-golden-")).resolve()
import atexit

atexit.register(shutil.rmtree, WORK, True)
STATIC = WORK / "static"
DATA = WORK / "data"
shutil.copytree(FIXTURE / "static", STATIC)
shutil.copytree(FIXTURE / "data", DATA)
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)

import server.app as server_app  # noqa: E402
from core.config.io import invalidate_cache  # noqa: E402
from core.infra import startup_progress  # noqa: E402

# Point v1's request-time static lookup (`Path(__file__).parent / "static"`) at the temp tree.
server_app.__file__ = str(WORK / "app.py")

VERSION = "1700000000"
import time as _time  # noqa: E402

_orig_time = _time.time


def build_app(base_path: str, setup_complete: bool = True):
    (DATA / "config.json").write_text(
        json.dumps(
            {
                "locale": "ja",
                "setup_complete": setup_complete,
                "server": {"base_path": base_path},
            },
            ensure_ascii=False,
        ),
        encoding="utf-8",
    )
    invalidate_cache()
    _time.time = lambda: float(VERSION)
    try:
        return server_app.create_app(DATA / "animas", DATA / "shared")
    finally:
        _time.time = _orig_time


def call_asgi(app, target: str, method: str = "GET"):
    path_part, sep, query = target.partition("?")
    query_string = query if sep else ""
    decoded_path = unquote(path_part)
    raw_path = path_part.encode("utf-8")
    messages = []
    body_sent = False

    async def receive():
        nonlocal body_sent
        if not body_sent:
            body_sent = True
            return {"type": "http.request", "body": b"", "more_body": False}
        await asyncio.Event().wait()

    async def send(message):
        messages.append(message)

    scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": method,
        "scheme": "http",
        "path": decoded_path,
        "raw_path": raw_path,
        "root_path": "",
        "query_string": query_string.encode("utf-8"),
        "headers": [
            (b"host", b"testserver"),
            (b"user-agent", b"testclient"),
            (b"accept", b"*/*"),
        ],
        "server": ("testserver", 80),
        "client": ("testclient", 50000),
        "state": {},
    }

    async def run():
        await app(scope, receive, send)

    asyncio.run(run())
    start = next(m for m in messages if m["type"] == "http.response.start")
    headers = {}
    for key, value in start.get("headers", []):
        headers[key.decode("latin-1").lower()] = value.decode("latin-1")
    body = b"".join(m.get("body", b"") for m in messages if m["type"] == "http.response.body")
    return start["status"], headers, body


def norm_json(value):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in ("started_at", "ready_at", "elapsed_seconds") and item is not None:
                out[key] = "<TIME>"
            else:
                out[key] = norm_json(item)
        return out
    if isinstance(value, list):
        return [norm_json(item) for item in value]
    return value


def write_scene(text: str | None):
    scene = DATA / "workspace_pixel" / "scene.json"
    if text is None:
        if scene.exists():
            scene.unlink()
    else:
        scene.write_text(text, encoding="utf-8")


# Simulate a completed startup transition sequence before polling /startup-status.
startup_progress.begin_startup("起動準備中")
startup_progress.set_phase(
    "preflight", detail="実行エンジンの事前確認を実行中", reset_counts=True
)
startup_progress.set_phase(
    "spawning_animas",
    detail="Anima プロセスを起動中",
    done_count=0,
    total_count=2,
)
startup_progress.set_phase("ready", detail="起動完了", reset_counts=True)

# (id, relative path/target, scene action for the request, optional query suffix)
CASES = [
    ("root", "/", None, ""),
    ("setup", "/setup", None, ""),
    ("setup-slash", "/setup/", None, ""),
    ("workspace", "/workspace", None, ""),
    ("workspace-slash", "/workspace/", None, ""),
    ("workspace-pixel", "/workspace/pixel", None, ""),
    ("workspace-pixel-slash", "/workspace/pixel/", None, ""),
    ("workspace-pixel-demo", "/workspace/pixel", None, "?demo=1"),
    ("workspace-pixel-mock", "/workspace/pixel", None, "?mock=1"),
    ("workspace-pixel-mock-bare", "/workspace/pixel/", None, "?mock"),
    ("battle", "/battle", None, ""),
    ("battle-slash", "/battle/", None, ""),
    ("battle-demo", "/battle", None, "?demo=1"),
    ("battle-mock", "/battle/", None, "?mock"),
    ("versioned-js", "/_v/{v}/app.js", None, ""),
    ("versioned-css", "/_v/{v}/app.css", None, ""),
    ("versioned-svg", "/_v/{v}/icon.svg", None, ""),
    ("versioned-woff2", "/_v/{v}/font.woff2", None, ""),
    ("versioned-html", "/_v/{v}/workspace/index.html", None, ""),
    ("versioned-dir", "/_v/{v}/nested", None, ""),
    ("versioned-nested-file", "/_v/{v}/nested/file.txt", None, ""),
    ("versioned-traversal", "/_v/{v}/../x", None, ""),
    ("versioned-traversal-encoded", "/_v/{v}/%2e%2e/x", None, ""),
    ("versioned-missing-js", "/_v/{v}/missing.js", None, ""),
    ("versioned-missing", "/_v/{v}/missing", None, ""),
    ("fallback-js", "/app.js", None, ""),
    ("fallback-css", "/app.css", None, ""),
    ("fallback-svg", "/icon.svg", None, ""),
    ("fallback-woff2", "/font.woff2", None, ""),
    ("fallback-html", "/nested/index.html", None, ""),
    ("fallback-txt", "/nested/file.txt", None, ""),
    ("fallback-dir", "/nested", None, ""),
    ("fallback-missing", "/missing.svg", None, ""),
    (
        "pixel-scene-missing",
        "/api/workspace/pixel/scene",
        "missing",
        "",
    ),
    ("pixel-scene-invalid", "/api/workspace/pixel/scene", "{broken", ""),
    ("pixel-scene-non-object", "/api/workspace/pixel/scene", "[1, 2]", ""),
    (
        "pixel-scene-ok",
        "/api/workspace/pixel/scene",
        '{"width": 2, "height": 2, "layers": [{"name": "base"}]}',
        "",
    ),
    ("pixel-asset-ok", "/api/workspace/pixel/assets/asset.svg", "ok", ""),
    (
        "pixel-asset-traversal",
        "/api/workspace/pixel/assets/../scene.json",
        "ok",
        "",
    ),
    (
        "pixel-asset-traversal-encoded",
        "/api/workspace/pixel/assets/%2e%2e/scene.json",
        "ok",
        "",
    ),
    ("startup-status", "/startup-status", None, ""),
]

ORIGINAL_SCENE = (FIXTURE / "data" / "workspace_pixel" / "scene.json").read_text(
    encoding="utf-8"
)

cases_out = []
for base_path in ("", "/aw"):
    app = build_app(base_path)
    prefix = base_path
    for cid, rel, scene_action, suffix in CASES:
        if scene_action == "missing":
            write_scene(None)
        elif scene_action == "ok":
            write_scene(ORIGINAL_SCENE)
        elif scene_action is not None:
            write_scene(scene_action)
        else:
            write_scene(ORIGINAL_SCENE)
        target = prefix + rel.format(v=VERSION) + suffix
        status, headers, body = call_asgi(app, target)
        content_type = headers.get("content-type", "")
        entry = {
            "id": f"{cid}:{base_path or 'empty'}",
            "case": cid,
            "base_path": base_path,
            "method": "GET",
            "target": target,
            "status": status,
            "content_type": content_type,
            "cache_control": headers.get("cache-control", ""),
            "location": headers.get("location", ""),
        }
        if content_type.startswith("application/json"):
            entry["json"] = norm_json(json.loads(body.decode("utf-8")))
        else:
            entry["body_b64"] = base64.b64encode(body).decode("ascii")
        cases_out.append(entry)

# Setup guard before onboarding is complete (`server.base_path=/aw`).
SETUP_INCOMPLETE_CASES = [
    ("setup-incomplete-root", "/aw/", "GET"),
    ("setup-incomplete-setup", "/aw/setup", "GET"),
    ("setup-incomplete-api", "/aw/api/animas", "GET"),
    ("setup-incomplete-workspace", "/aw/workspace", "GET"),
    ("setup-incomplete-vault-put", "/aw/api/vault/shared/x", "PUT"),
    ("setup-incomplete-versioned", f"/aw/_v/{VERSION}/app.js", "GET"),
]
incomplete_app = build_app("/aw", setup_complete=False)
for cid, target, method in SETUP_INCOMPLETE_CASES:
    write_scene(ORIGINAL_SCENE)
    status, headers, body = call_asgi(incomplete_app, target, method)
    content_type = headers.get("content-type", "")
    entry = {
        "id": cid,
        "case": cid,
        "base_path": "/aw",
        "setup_complete": False,
        "method": method,
        "target": target,
        "status": status,
        "content_type": content_type,
        "cache_control": headers.get("cache-control", ""),
        "location": headers.get("location", ""),
    }
    if content_type.startswith("application/json"):
        entry["json"] = norm_json(json.loads(body.decode("utf-8")))
    else:
        entry["body_b64"] = base64.b64encode(body).decode("ascii")
    cases_out.append(entry)

(OUT / "golden.json").write_text(
    json.dumps(
        {
            "fixture": "tests/fixtures/rt/web_pages",
            "version": VERSION,
            "cases": cases_out,
        },
        ensure_ascii=False,
        indent=2,
    )
    + "\n",
    encoding="utf-8",
)
print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
