#!/usr/bin/env python3
"""Generate normalized v1 golden responses for the first-run setup routes/gate.

Usage:
    ANIMAWORKS_V1_ROOT=/Users/user/dev/animaworks \
      /Users/user/dev/animaworks/.venv/bin/python scripts/golden/web_setup.py \
      tests/fixtures/rt/web_setup

All provider/CLI environment is synthetic under a temp WORK dir. HOME/PATH are overwritten
inside this process so real/empty caller HOME runs produce identical output and never write
to the caller HOME. Written config/auth/profile files are recorded as raw normalized text.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import stat
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlparse

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_setup"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_setup.py <fixture-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_setup":
    raise SystemExit(f"fixture directory must be named 'web_setup': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-setup-golden-")).resolve()
_SERVER = None


def cleanup() -> None:
    if _SERVER is not None:
        _SERVER.shutdown()
        _SERVER.server_close()
    shutil.rmtree(WORK, True)



def write_exec(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


def make_profile(name: str, scripts: dict[str, str], files: dict[str, str]) -> tuple[Path, Path]:
    path_bin = WORK / "bin" / name
    home = WORK / "home" / name
    path_bin.mkdir(parents=True, exist_ok=True)
    home.mkdir(parents=True, exist_ok=True)
    for binary, body in scripts.items():
        write_exec(path_bin / binary, body)
    for rel, body in files.items():
        p = home / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(body, encoding="utf-8")
    return path_bin, home


CLAUDE_READY = """#!/bin/sh
if [ "$1" = "--version" ]; then echo "claude 1.0"; exit 0; fi
if [ "$1" = "auth" ]; then
  printf '{"loggedIn":true,"subscriptionType":"max","authMethod":"oauth"}\n'
  exit 0
fi
exit 1
"""
CLAUDE_LOGGED_OUT = """#!/bin/sh
if [ "$1" = "--version" ]; then echo "claude 1.0"; exit 0; fi
if [ "$1" = "auth" ]; then
  printf '{"loggedIn":false,"subscriptionType":null,"authMethod":null}\n'
  exit 0
fi
exit 1
"""
CODEX_READY = """#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Logged in using ChatGPT"; exit 0; fi
exit 1
"""
CODEX_NOLOGIN = """#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
exit 1
"""
CODEX_DEVICE_OK = """#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
if [ "$1" = "login" ] && [ "$2" = "--device-auth" ]; then
  printf 'Open https://auth.openai.com/codex/device in browser\nEnter code: ABCD-EFGHI\n'
  exit 0
fi
exit 1
"""
CODEX_DEVICE_FAIL = """#!/bin/sh
if [ "$1" = "--help" ]; then echo "codex help"; exit 0; fi
if [ "$1" = "login" ] && [ "$2" = "status" ]; then echo "Not logged in"; exit 1; fi
if [ "$1" = "login" ] && [ "$2" = "--device-auth" ]; then
  echo "Device login failed"
  exit 1
fi
exit 1
"""
AGENT_READY = """#!/bin/sh
echo "agent 1.0"; exit 0
"""
GEMINI_READY = """#!/bin/sh
echo "gemini 1.0"; exit 0
"""
CURSOR_AUTH = '{"token":"cursor-test"}'
GEMINI_AUTH = '{"access_token":"gemini-test"}'

PROFILES = {
    "all": make_profile(
        "all",
        {"claude": CLAUDE_READY, "codex": CODEX_READY, "agent": AGENT_READY, "gemini": GEMINI_READY},
        {".cursor-agent/auth.json": CURSOR_AUTH, ".gemini/oauth_creds.json": GEMINI_AUTH},
    ),
    "none": make_profile("none", {}, {}),
    "claude_logged_out": make_profile("claude_logged_out", {"claude": CLAUDE_LOGGED_OUT}, {}),
    "codex_nologin": make_profile("codex_nologin", {"codex": CODEX_NOLOGIN}, {}),
    "cursor_unauth": make_profile("cursor_unauth", {"agent": AGENT_READY}, {}),
    "gemini_unauth": make_profile("gemini_unauth", {"gemini": GEMINI_READY}, {}),
    "device_ok": make_profile("device_ok", {"codex": CODEX_DEVICE_OK}, {}),
    "device_fail": make_profile("device_fail", {"codex": CODEX_DEVICE_FAIL}, {}),
}


def clear_platform_caches() -> None:
    try:
        from core.platform.codex import get_codex_executable

        get_codex_executable.cache_clear()
    except Exception:
        pass


def set_profile(profile: str) -> None:
    path_bin, home = PROFILES[profile]
    os.environ["PATH"] = str(path_bin)
    os.environ["HOME"] = str(home)
    os.environ.pop("USERPROFILE", None)
    for key in (
        "ANIMAWORKS_CLAUDE_CLI",
        "ANIMAWORKS_CODEX_PATH",
        "CODEX_PATH",
        "GEMINI_API_KEY",
    ):
        os.environ.pop(key, None)
    clear_platform_caches()


class ProviderHandler(BaseHTTPRequestHandler):
    def log_message(self, *args) -> None:
        pass

    def _key(self) -> str:
        path = urlparse(self.path).path
        if path == "/anthropic":
            return self.headers.get("x-api-key", "")
        if path == "/openai":
            auth = self.headers.get("Authorization", "")
            return auth[7:] if auth.startswith("Bearer ") else ""
        if path == "/google":
            query = urlparse(self.path).query
            for part in query.split("&"):
                if part.startswith("key="):
                    return unquote(part[4:])
            return ""
        return ""

    def _status(self) -> int:
        path = urlparse(self.path).path
        key = self._key()
        if key == "slow":
            time.sleep(0.4)
            return 200
        if key == "err":
            return 500
        if key == "bad":
            return 400 if path == "/google" else 401
        return 200 if key == "good" else 404

    def _reply(self) -> None:
        status = self._status()
        body = b'{"ok":true}'
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        self._reply()

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0") or 0)
        if length:
            self.rfile.read(length)
        self._reply()


try:
    STATIC = WORK / "static"
    BASE_DATA = WORK / "base-data"
    shutil.copytree(FIXTURE / "static", STATIC)
    shutil.copytree(FIXTURE / "data", BASE_DATA)

    SERVER = ThreadingHTTPServer(("127.0.0.1", 0), ProviderHandler)
    _SERVER = SERVER
    PROVIDER_BASE = f"http://127.0.0.1:{SERVER.server_address[1]}"
    threading.Thread(target=SERVER.serve_forever, daemon=True).start()

    CLIENT_TIMEOUT = 0.15
    import httpx  # noqa: E402

    _orig_async_client = httpx.AsyncClient


    class LocalProviderClient(_orig_async_client):
        def __init__(self, *args, **kwargs):
            kwargs["timeout"] = CLIENT_TIMEOUT
            super().__init__(*args, **kwargs)

        @staticmethod
        def _rewrite(url: str) -> str:
            if url == "https://api.anthropic.com/v1/messages":
                return PROVIDER_BASE + "/anthropic"
            if url == "https://api.openai.com/v1/models":
                return PROVIDER_BASE + "/openai"
            if url.startswith("https://generativelanguage.googleapis.com/v1beta/models"):
                return PROVIDER_BASE + "/google"
            return url

        async def get(self, url, *args, **kwargs):
            return await super().get(self._rewrite(str(url)), *args, **kwargs)

        async def post(self, url, *args, **kwargs):
            return await super().post(self._rewrite(str(url)), *args, **kwargs)


    httpx.AsyncClient = LocalProviderClient

    # v1 imports must happen after ANIMAWORKS_DATA_DIR and synthetic HOME/PATH are set up.
    set_profile("none")
    ACTIVE_DATA = WORK / "active-data"
    shutil.copytree(BASE_DATA, ACTIVE_DATA)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(ACTIVE_DATA)

    import core.platform.claude_code as claude_platform  # noqa: E402

    # Isolate CLI discovery to the fake PATH/HOME: otherwise a real SDK-bundled claude binary
    # in the caller's Python env would be probed even with an empty PATH/HOME.
    claude_platform._find_sdk_bundled_cli = lambda: None

    import server.app as server_app  # noqa: E402
    from core.config.io import invalidate_cache  # noqa: E402

    server_app.__file__ = str(WORK / "app.py")

    VERSION = "1700000000"
    _orig_time = time.time
    time.time = lambda: float(VERSION)


    def reset_data(data: Path) -> None:
        if data.exists():
            shutil.rmtree(data)
        shutil.copytree(BASE_DATA, data)


    def prepare_app(data: Path, profile: str):
        assert data == ACTIVE_DATA, "v1 config/auth paths follow ANIMAWORKS_DATA_DIR"
        set_profile(profile)
        invalidate_cache()
        return server_app.create_app(data / "animas", data / "shared")


    def call_asgi(app, target: str, method: str = "GET", body: bytes = b"", headers: dict[str, str] | None = None):
        path_part, sep, query = target.partition("?")
        query_string = query if sep else ""
        decoded_path = unquote(path_part)
        raw_path = path_part.encode("utf-8")
        messages = []
        body_sent = False

        req_headers = [(b"host", b"testserver"), (b"user-agent", b"testclient"), (b"accept", b"*/*")]
        if body:
            req_headers.append((b"content-type", b"application/json"))
        for k, v in (headers or {}).items():
            req_headers.append((k.lower().encode("latin-1"), v.encode("latin-1")))

        async def receive():
            nonlocal body_sent
            if not body_sent:
                body_sent = True
                return {"type": "http.request", "body": body, "more_body": False}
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
            "headers": req_headers,
            "server": ("testserver", 80),
            "client": ("testclient", 50000),
            "state": {},
        }
        asyncio.run(app(scope, receive, send))
        start = next(m for m in messages if m["type"] == "http.response.start")
        resp_headers = {}
        for key, value in start.get("headers", []):
            resp_headers[key.decode("latin-1").lower()] = value.decode("latin-1")
        resp_body = b"".join(m.get("body", b"") for m in messages if m["type"] == "http.response.body")
        return start["status"], resp_headers, resp_body


    def norm_json(value):
        if isinstance(value, dict):
            return {k: norm_json(v) for k, v in value.items()}
        if isinstance(value, list):
            return [norm_json(v) for v in value]
        if isinstance(value, str):
            return value.replace(str(WORK), "<WORK>")
        return value


    def norm_file_text(path: Path, text: str) -> str:
        text = text.replace(str(WORK), "<WORK>")
        return re.sub(r'"created_at": "[^"]*"', '"created_at": "<CREATED_AT>"', text)


    def read_files(data: Path) -> dict[str, str]:
        out = {}
        for rel in ("config.json", "auth.json", "shared/users/owner/index.md"):
            p = data / rel
            if p.is_file():
                out[rel] = norm_file_text(p, p.read_text(encoding="utf-8"))
        return out


    def entry_base(cid: str, method: str, target: str, profile: str) -> dict:
        return {
            "id": cid,
            "method": method,
            "target": target,
            "env_profile": profile,
        }


    def apply_response(entry: dict, status: int, headers: dict[str, str], body: bytes) -> None:
        content_type = headers.get("content-type", "")
        entry["status"] = status
        entry["content_type"] = content_type
        entry["cache_control"] = headers.get("cache-control", "")
        entry["location"] = headers.get("location", "")
        if content_type.startswith("application/json"):
            entry["json"] = norm_json(json.loads(body.decode("utf-8")))
        else:
            import base64

            entry["body_b64"] = base64.b64encode(body).decode("ascii")


    cases: list[dict] = []


    def add_case(entry: dict, app, data: Path | None, method="GET", body: dict | None = None, headers: dict[str, str] | None = None):
        if body is not None:
            entry["request_json"] = body
        raw = b"" if body is None else json.dumps(body, ensure_ascii=False).encode("utf-8")
        status, resp_headers, resp_body = call_asgi(app, entry["target"], method, raw, headers)
        apply_response(entry, status, resp_headers, resp_body)
        if data is not None:
            entry["files"] = read_files(data)
        cases.append(entry)


    # ── Environment/detect-locale ──────────────────────────────
    for profile, cid in (("all", "environment-all"), ("none", "environment-none")):
        reset_data(ACTIVE_DATA)
        app = prepare_app(ACTIVE_DATA, profile)
        add_case(entry_base(cid, "GET", "/api/setup/environment", profile), app, ACTIVE_DATA)

    detect_cases = [
        ("detect-locale-ja", "ja", "ja"),
        ("detect-locale-en", "en-US,en;q=0.9", "en"),
        ("detect-locale-unknown", "xx-YY;q=0.8,ja;q=0.1", "ja"),
    ]
    for cid, accept, expected in detect_cases:
        reset_data(ACTIVE_DATA)
        app = prepare_app(ACTIVE_DATA, "none")
        entry = entry_base(cid, "GET", "/api/setup/detect-locale", "none")
        entry["headers"] = {"Accept-Language": accept}
        add_case(entry, app, ACTIVE_DATA, headers={"Accept-Language": accept})

    # ── Validate-key ───────────────────────────────────────────
    VALIDATE_CASES = [
        ("validate-claude-ready", "all", {"provider": "claude_code"}),
        ("validate-claude-not-installed", "none", {"provider": "claude_code"}),
        ("validate-claude-not-logged-in", "claude_logged_out", {"provider": "claude_code"}),
        ("validate-anthropic-claude-login", "all", {"provider": "anthropic", "auth_mode": "claude_code_login"}),
        ("validate-codex-ready", "all", {"provider": "codex"}),
        ("validate-codex-not-installed", "none", {"provider": "codex"}),
        ("validate-codex-not-logged-in", "codex_nologin", {"provider": "codex"}),
        ("validate-openai-codex-login", "all", {"provider": "openai", "auth_mode": "codex_login"}),
        ("validate-anthropic-ok", "none", {"provider": "anthropic", "api_key": "good"}),
        ("validate-anthropic-401", "none", {"provider": "anthropic", "api_key": "bad"}),
        ("validate-anthropic-500", "none", {"provider": "anthropic", "api_key": "err"}),
        ("validate-anthropic-timeout", "none", {"provider": "anthropic", "api_key": "slow"}),
        ("validate-openai-ok", "none", {"provider": "openai", "api_key": "good"}),
        ("validate-openai-401", "none", {"provider": "openai", "api_key": "bad"}),
        ("validate-openai-500", "none", {"provider": "openai", "api_key": "err"}),
        ("validate-openai-timeout", "none", {"provider": "openai", "api_key": "slow"}),
        ("validate-google-ok", "none", {"provider": "google", "api_key": "good"}),
        ("validate-google-400", "none", {"provider": "google", "api_key": "bad"}),
        ("validate-google-500", "none", {"provider": "google", "api_key": "err"}),
        ("validate-google-timeout", "none", {"provider": "google", "api_key": "slow"}),
        ("validate-ollama", "none", {"provider": "ollama", "ollama_url": "http://127.0.0.1:9999/v1"}),
        ("validate-cursor-ready", "all", {"provider": "cursor_agent"}),
        ("validate-cursor-not-installed", "none", {"provider": "cursor_agent"}),
        ("validate-cursor-not-logged-in", "cursor_unauth", {"provider": "cursor_agent"}),
        ("validate-gemini-ready", "all", {"provider": "gemini_cli"}),
        ("validate-gemini-not-installed", "none", {"provider": "gemini_cli"}),
        ("validate-gemini-not-logged-in", "gemini_unauth", {"provider": "gemini_cli"}),
        ("validate-unknown", "none", {"provider": "mystery"}),
        ("validate-missing-provider", "none", {}),
    ]
    for cid, profile, body in VALIDATE_CASES:
        reset_data(ACTIVE_DATA)
        app = prepare_app(ACTIVE_DATA, profile)
        add_case(entry_base(cid, "POST", "/api/setup/validate-key", profile), app, ACTIVE_DATA, "POST", body)

    # ── Device login ───────────────────────────────────────────
    for cid, profile in (("device-login-ok", "device_ok"), ("device-login-failure", "device_fail"), ("device-login-missing", "none")):
        reset_data(ACTIVE_DATA)
        app = prepare_app(ACTIVE_DATA, profile)
        add_case(entry_base(cid, "POST", "/api/setup/codex/device-login", profile), app, ACTIVE_DATA, "POST", {})

    # ── Complete (validation error, ok, twice) ─────────────────
    COMPLETE_BODY = {
        "locale": "en",
        "provider": "claude_code",
        "credentials": {
            "anthropic": {
                "type": "claude_code_login",
                "api_key": "ignored",
                "base_url": "https://example.test/anthropic",
            }
        },
        "anima": {"name": "newbie"},
        "user": {"username": "owner", "display_name": "Owner Name", "bio": "Line1"},
        "image_style": "anime",
        "ollama_url": "",
    }
    complete_data = ACTIVE_DATA
    reset_data(complete_data)
    complete_app = prepare_app(complete_data, "none")


    async def noop_runtime() -> None:
        return None


    complete_app.state.activate_runtime = noop_runtime

    add_case(
        entry_base("complete-validation-error", "POST", "/api/setup/complete", "none"),
        complete_app,
        complete_data,
        "POST",
        {"provider": "not-a-provider"},
    )
    add_case(
        entry_base("complete-ok", "POST", "/api/setup/complete", "none"),
        complete_app,
        complete_data,
        "POST",
        COMPLETE_BODY,
    )
    add_case(
        entry_base("complete-twice", "POST", "/api/setup/complete", "none"),
        complete_app,
        complete_data,
        "POST",
        COMPLETE_BODY,
    )

    # ── Setup gate ─────────────────────────────────────────────
    gate_data = ACTIVE_DATA
    reset_data(gate_data)
    gate_app = prepare_app(gate_data, "none")
    gate_cases = [
        ("gate-setup-environment", "GET", "/api/setup/environment"),
        ("gate-api-during-setup", "GET", "/api/animas"),
        ("gate-vault-write-during-setup", "PUT", "/api/vault/shared/x"),
        ("gate-root-redirect", "GET", "/"),
        ("gate-setup-static-file", "GET", "/setup/"),
        ("gate-setup-page-no-slash", "GET", "/setup"),
    ]
    for cid, method, target in gate_cases:
        profile = "none"
        if target == "/api/setup/environment":
            set_profile(profile)
            invalidate_cache()
        add_case(entry_base(cid, method, target, profile), gate_app, gate_data, method, {} if method == "PUT" else None)

    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "golden.json").write_text(
        json.dumps(
            {
                "fixture": "tests/fixtures/rt/web_setup",
                "version": VERSION,
                "cases": cases,
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    print(f"wrote {len(cases)} cases to {OUT / 'golden.json'}")
finally:
    cleanup()
