#!/usr/bin/env python3
"""Generate normalized v1 HTTP golden responses for the W4a browser auth guard.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_auth.py tests/fixtures/rt/web_auth

Builds the v1 FastAPI app in-process from a temporary copy of
``tests/fixtures/rt/web_auth/seed``, writes synthetic sessions into the copied
seed ``auth.json``, and records status plus JSON body for each auth scenario.
The output directory must end in ``web_auth``. The temporary DATA/HOME trees
are removed on exit.
"""
from __future__ import annotations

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
SEED = ROOT / "tests" / "fixtures" / "rt" / "web_auth" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_auth.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_auth":
    raise SystemExit(f"output directory must be named 'web_auth': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-auth-golden-")).resolve()
atexit.register(lambda: shutil.rmtree(WORK, ignore_errors=True))


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


VALID_SESSION = "synthetic-valid-session-token"
ORPHAN_SESSION = "synthetic-orphan-session-token"
INVALID_SESSION = "synthetic-invalid-session-token"
CLIENT_PORT = 50000
HOST = "127.0.0.1:18500"


def run() -> None:
    data = WORK / "data"
    shutil.copytree(SEED / "data", data)
    (data / "animas").mkdir(parents=True, exist_ok=True)
    (data / "shared").mkdir(parents=True, exist_ok=True)

    home = WORK / "home"
    home.mkdir()
    os.environ["HOME"] = str(home)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    from core.infra import startup_progress  # noqa: E402
    from fastapi.testclient import TestClient  # noqa: E402
    from server.app import create_app  # noqa: E402

    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware  # noqa: E402

    app = create_app(data / "animas", data / "shared")
    startup_progress.set_phase("ready", detail="test")
    # Production runs v1 under uvicorn, whose default proxy_headers=True with
    # forwarded_allow_ips "127.0.0.1,::1" rewrites the client from X-Forwarded-For
    # before auth_guard sees it (cloudflared forwards from 127.0.0.1).
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    base_auth = json.loads((data / "auth.json").read_text(encoding="utf-8"))
    # Sessions are written into the temporary seed auth.json by the script; names
    # and tokens are synthetic and fixed for byte-identical golden output.
    base_auth["sessions"] = {
        VALID_SESSION: {
            "username": "member",
            "created_at": "2099-01-01T00:00:00+00:00",
        },
        ORPHAN_SESSION: {
            "username": "ghost",
            "created_at": "2099-01-01T00:00:00+00:00",
        },
    }
    write_json(data / "auth.json", base_auth)

    def scenario(
        cid: str,
        *,
        auth_mode: str,
        trust_localhost: bool,
        client_ip: str = "127.0.0.1",
        host: str = HOST,
        path: str = "/api/auth/me",
        method: str = "GET",
        origin: str | None = None,
        session_token: str | None = None,
        forwarded_for: str | None = None,
    ):
        return {
            "id": cid,
            "method": method,
            "path": path,
            "auth_mode": auth_mode,
            "trust_localhost": trust_localhost,
            "client": [client_ip, CLIENT_PORT],
            "host": host,
            "origin": origin,
            "session_token": session_token,
            "forwarded_for": forwarded_for,
        }

    cases = [
        scenario(
            "local-trust-auth-me",
            auth_mode="local_trust",
            trust_localhost=True,
        ),
        scenario(
            "local-trust-remote-auth-me",
            auth_mode="local_trust",
            trust_localhost=True,
            client_ip="192.168.1.20",
        ),
        scenario(
            "localhost-trust-host-127",
            auth_mode="password",
            trust_localhost=True,
            host="127.0.0.1:18500",
        ),
        scenario(
            "localhost-trust-host-localhost",
            auth_mode="password",
            trust_localhost=True,
            host="localhost:18500",
        ),
        scenario(
            "localhost-trust-host-private",
            auth_mode="password",
            trust_localhost=True,
            host="192.168.1.5:18500",
        ),
        scenario(
            "localhost-trust-host-ipv6",
            auth_mode="password",
            trust_localhost=True,
            host="[::1]:18500",
        ),
        scenario(
            "localhost-trust-host-evil",
            auth_mode="password",
            trust_localhost=True,
            host="evil.example",
        ),
        scenario(
            "localhost-trust-origin-absent",
            auth_mode="password",
            trust_localhost=True,
        ),
        scenario(
            "localhost-trust-origin-127",
            auth_mode="password",
            trust_localhost=True,
            origin="http://127.0.0.1:18500",
        ),
        scenario(
            "localhost-trust-origin-localhost",
            auth_mode="password",
            trust_localhost=True,
            origin="http://localhost:18500",
        ),
        scenario(
            "localhost-trust-origin-private",
            auth_mode="password",
            trust_localhost=True,
            origin="http://192.168.1.5:18500",
        ),
        scenario(
            "localhost-trust-origin-ipv6",
            auth_mode="password",
            trust_localhost=True,
            origin="http://[::1]:18500",
        ),
        scenario(
            "localhost-trust-origin-evil",
            auth_mode="password",
            trust_localhost=True,
            origin="http://evil.example",
        ),
        scenario(
            "localhost-trust-origin-null",
            auth_mode="password",
            trust_localhost=True,
            origin="null",
        ),
        scenario(
            "remote-auth-me-no-cookie",
            auth_mode="password",
            trust_localhost=True,
            client_ip="192.168.1.20",
        ),
        scenario(
            "remote-public-path",
            auth_mode="password",
            trust_localhost=True,
            client_ip="192.168.1.20",
            path="/",
        ),
        scenario(
            "remote-whitelist-health",
            auth_mode="password",
            trust_localhost=True,
            client_ip="192.168.1.20",
            path="/api/system/health",
        ),
        scenario(
            "session-valid",
            auth_mode="password",
            trust_localhost=False,
            session_token=VALID_SESSION,
        ),
        scenario(
            "session-invalid",
            auth_mode="password",
            trust_localhost=False,
            session_token=INVALID_SESSION,
        ),
        scenario(
            "session-orphan-user",
            auth_mode="password",
            trust_localhost=False,
            session_token=ORPHAN_SESSION,
        ),
        # A local proxy (cloudflared) forwarding an outside client: not localhost.
        scenario(
            "xff-outside-client-via-local-proxy",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="203.0.113.9",
        ),
        scenario(
            "xff-rightmost-untrusted-wins",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="127.0.0.1, 198.51.100.7",
        ),
        scenario(
            "xff-only-trusted-hosts",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="127.0.0.1, ::1",
        ),
        scenario(
            "xff-bracketed-ipv6-loopback",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="[::1]:4321",
        ),
        scenario(
            "xff-not-an-ip",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="unknown",
        ),
        scenario(
            "xff-ignored-from-untrusted-peer",
            auth_mode="password",
            trust_localhost=True,
            client_ip="192.168.1.20",
            forwarded_for="127.0.0.1",
        ),
        scenario(
            "xff-outside-client-with-session",
            auth_mode="password",
            trust_localhost=True,
            forwarded_for="203.0.113.9",
            session_token=VALID_SESSION,
        ),
        scenario(
            "xff-ipv6-peer-outside-client",
            auth_mode="password",
            trust_localhost=True,
            client_ip="::1",
            host="[::1]:18500",
            forwarded_for="203.0.113.9:5555",
        ),
    ]

    cases_out = []
    for case in cases:
        auth = copy.deepcopy(base_auth)
        auth["auth_mode"] = case["auth_mode"]
        auth["trust_localhost"] = case["trust_localhost"]
        write_json(data / "auth.json", auth)
        client_host, client_port = case["client"]
        headers = {"Host": case["host"]}
        if case["origin"] is not None:
            headers["Origin"] = case["origin"]
        if case["session_token"] is not None:
            headers["Cookie"] = f"session_token={case['session_token']}"
        if case["forwarded_for"] is not None:
            headers["X-Forwarded-For"] = case["forwarded_for"]
        client = TestClient(asgi, client=(client_host, client_port))
        resp = client.request(case["method"], case["path"], headers=headers)
        entry = dict(case)
        entry["status"] = resp.status_code
        content_type = resp.headers.get("content-type", "")
        if "json" in content_type:
            entry["json"] = resp.json()
        cases_out.append(entry)

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(
        OUT / "golden.json",
        {"seed": "tests/fixtures/rt/web_auth/seed", "cases": cases_out},
    )
    print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
