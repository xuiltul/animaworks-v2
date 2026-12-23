#!/usr/bin/env python3
"""Generate the v1 rename/bootstrap-repair golden (rt-web A1b anima admin).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/anima_admin.py tests/fixtures/rt/anima_admin

The output directory must be named ``anima_admin``. Each case runs against a
fresh copy of the synthetic DATA tree in a temporary directory removed in
``finally``. ``ANIMAWORKS_DATA_DIR`` always points at the script's own temp DATA
before importing v1 modules; HOME is left untouched. A fake supervisor records
stop/start/restart calls and broadcast events, and bootstrap time is frozen so
the generated files and bodies are deterministic after normalization.
"""
from __future__ import annotations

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
SEED = ROOT / "tests" / "fixtures" / "rt" / "anima_admin" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: anima_admin.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "anima_admin":
    raise SystemExit(f"refusing output directory not named anima_admin: {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-anima-admin-")).resolve()
FROZEN = datetime(2026, 12, 22, 10, 20, 30, tzinfo=timezone(timedelta(hours=9)))
FIXED_ISO = FROZEN.isoformat()
FIXED_STAMP = FROZEN.strftime("%Y%m%d_%H%M%S")


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def normalize_string(value: str, data: Path) -> str:
    value = value.replace(FIXED_ISO, "<NOW>")
    value = value.replace(FIXED_STAMP, "<STAMP>")
    for prefix, placeholder in (
        (str(data), "<DATA>"),
        (str(WORK), "<WORK>"),
    ):
        value = value.replace(prefix, placeholder)
    return value


def normalize(value, data: Path):
    if isinstance(value, str):
        return normalize_string(value, data)
    if isinstance(value, list):
        return [normalize(item, data) for item in value]
    if isinstance(value, dict):
        return {
            normalize_string(str(key), data): normalize(item, data)
            for key, item in value.items()
        }
    return value


def tree_listing(data: Path) -> list[str]:
    entries = []
    for path in sorted(data.rglob("*")):
        rel = path.relative_to(data).as_posix()
        entries.append(rel + ("/" if path.is_dir() else ""))
    return entries


def file_map(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for path in sorted(data.rglob("*")):
        if path.is_file():
            out[path.relative_to(data).as_posix()] = path.read_text(encoding="utf-8")
    return out


def seed_paths() -> set[Path]:
    seed_data = SEED / "data"
    return {path.relative_to(seed_data) for path in seed_data.rglob("*")}


def cleanup_app_extras(data: Path) -> None:
    seed_data = SEED / "data"
    seed_rel = seed_paths()
    extras = [p for p in data.rglob("*") if p.relative_to(data) not in seed_rel]
    for path in sorted(extras, key=lambda p: len(p.parts), reverse=True):
        if path.is_file() or path.is_symlink():
            path.unlink()
        elif path.is_dir():
            try:
                path.rmdir()
            except OSError:
                pass
    for path in sorted(seed_data.rglob("*")):
        if path.is_file():
            rel = path.relative_to(seed_data)
            target = data / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(path.read_bytes())


class FakeSupervisor:
    def __init__(self, data: Path) -> None:
        self._bootstrap_retries_file = data / "animas" / ".bootstrap_retries.json"
        self._bootstrap_retry_counts: dict[str, int] = {}
        if self._bootstrap_retries_file.exists():
            raw = json.loads(self._bootstrap_retries_file.read_text(encoding="utf-8"))
            if isinstance(raw, dict):
                self._bootstrap_retry_counts = {k: int(v) for k, v in raw.items()}
        self._restart_ctl = None
        self.calls: list[str] = []
        self.events: list[dict] = []

    async def stop_anima(self, name: str):
        self.calls.append(f"stop:{name}")
        return None

    async def start_anima(self, name: str):
        self.calls.append(f"start:{name}")
        return object()

    async def restart_anima(self, name: str):
        self.calls.append(f"restart:{name}")
        return object()

    async def _broadcast_event(self, event_type: str, data: dict) -> None:
        self.events.append({"type": event_type, "data": copy.deepcopy(data)})


def run() -> None:
    boot_data = WORK / "boot_data"
    shutil.copytree(SEED / "data", boot_data)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(boot_data)

    import core.anima.bootstrap_state as bootstrap_state
    import core.config.model_catalog as model_catalog
    import core.config.model_discovery as model_discovery
    import core.platform.state_writer as state_writer
    from core.config.models import load_config as v1_load_config
    from core.infra import startup_progress
    from fastapi.testclient import TestClient
    from server.app import create_app
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

    frozen_now_iso = lambda: FROZEN.isoformat()
    frozen_now_local = lambda: FROZEN
    bootstrap_state.now_iso = frozen_now_iso
    bootstrap_state.now_local = frozen_now_local
    state_writer.now_iso = frozen_now_iso
    state_writer.now_local = frozen_now_local

    model_catalog.is_codex_login_available = lambda: False
    model_catalog.is_grok_authenticated = lambda: False
    model_catalog.is_agy_cli_available = lambda: False
    model_discovery._discover_uncached = lambda cfg=None: model_discovery._static_fallback(
        cfg or v1_load_config()
    )
    model_discovery.invalidate_cache()

    cases = [
        {
            "id": "rename-ok",
            "method": "POST",
            "path": "/api/animas/alice/rename",
            "body": {"new_name": "alicia"},
        },
        {
            "id": "rename-existing",
            "method": "POST",
            "path": "/api/animas/alice/rename",
            "body": {"new_name": "bob"},
        },
        {
            "id": "rename-same",
            "method": "POST",
            "path": "/api/animas/alice/rename",
            "body": {"new_name": "alice"},
        },
        {
            "id": "rename-bad-name",
            "method": "POST",
            "path": "/api/animas/alice/rename",
            "body": {"new_name": "Bad-Name"},
        },
        {
            "id": "rename-trailing-newline",
            "method": "POST",
            "path": "/api/animas/alice/rename",
            "body": {"new_name": "alice\n"},
        },
        {
            "id": "rename-unknown",
            "method": "POST",
            "path": "/api/animas/ghost/rename",
            "body": {"new_name": "alicia"},
        },
        {
            "id": "repair-complete",
            "method": "POST",
            "path": "/api/animas/carol/bootstrap/repair",
            "body": {"action": "complete"},
        },
        {
            "id": "repair-retry",
            "method": "POST",
            "path": "/api/animas/dave/bootstrap/repair",
            "body": {"action": "retry"},
        },
        {
            "id": "repair-bad-action",
            "method": "POST",
            "path": "/api/animas/dave/bootstrap/repair",
            "body": {"action": "bogus"},
        },
        {
            "id": "repair-unknown",
            "method": "POST",
            "path": "/api/animas/ghost/bootstrap/repair",
            "body": {"action": "retry"},
        },
        {
            "id": "repair-complete-undefined",
            "method": "POST",
            "path": "/api/animas/bob/bootstrap/repair",
            "body": {"action": "complete"},
        },
    ]

    cases_out: list[dict] = []
    for case in cases:
        data = WORK / "cases" / case["id"] / "data"
        shutil.copytree(SEED / "data", data)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        app = create_app(data / "animas", data / "shared")
        startup_progress.set_phase("ready", detail="test")
        supervisor = FakeSupervisor(data)
        app.state.supervisor = supervisor
        cleanup_app_extras(data)
        before_files = file_map(data)
        headers = {"Host": "127.0.0.1:18500", "Origin": "http://127.0.0.1:18500"}
        client = TestClient(
            ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1"),
            client=("127.0.0.1", 50001),
        )
        resp = client.request(
            case["method"],
            case["path"],
            headers=headers,
            json=case["body"],
        )
        after_files = file_map(data)
        changed_files = {
            rel: text
            for rel, text in after_files.items()
            if before_files.get(rel) != text
        }
        removed_files = sorted(set(before_files) - set(after_files))
        entry = {
            "id": case["id"],
            "method": case["method"],
            "path": case["path"],
            "request_body": case["body"],
            "status": resp.status_code,
            "content_type": resp.headers.get("content-type", ""),
            "body_text": resp.content.decode("utf-8"),
            "supervisor_calls": copy.deepcopy(supervisor.calls),
            "events": copy.deepcopy(supervisor.events),
            "retry_counts": dict(sorted(supervisor._bootstrap_retry_counts.items())),
            "tree": tree_listing(data),
            "changed_files": changed_files,
            "removed_files": removed_files,
        }
        cases_out.append(normalize(entry, data))

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(OUT / "expected.json", {"cases": cases_out})
    print(f"wrote {len(cases_out)} cases to {OUT / 'expected.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
