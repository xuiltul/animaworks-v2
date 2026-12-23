#!/usr/bin/env python3
"""Generate the v1 golden for the vault HTTP routes.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_vault.py tests/fixtures/rt/web_vault

The output directory must resolve to ``tests/fixtures/rt/web_vault``.  Each
case gets its own temporary DATA tree copied from ``seed/data`` inside one
top-level temporary directory removed in ``finally``.  ``ANIMAWORKS_DATA_DIR``
points at the case DATA before importing v1; HOME is left untouched so an
empty-HOME run stays empty.  The 1Password CLI is a made-up script referenced
by absolute path and is never the real ``op``.
"""
from __future__ import annotations

import copy
import json
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_vault"
SEED = FIXTURE / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_vault.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.resolve() != FIXTURE.resolve():
    raise SystemExit(f"refusing to write outside {FIXTURE}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-vault-golden-")).resolve()
HOST = "127.0.0.1:18500"
CLIENT_PORT = 50002
OWNER_SESSION = "synthetic-owner-session-token"
PASSWORD = "member-password"

ISO_RE = re.compile(
    r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})"
)
ENC_RE = re.compile(r'"[A-Za-z0-9+/]{60,}={0,2}"')


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def normalize(text: str, work: Path) -> str:
    text = text.replace(str(work), "<WORK>")
    text = ISO_RE.sub("<TS>", text)
    text = ENC_RE.sub('"<ENC>"', text)
    return text


def snapshot_files(data: Path, work: Path) -> dict[str, str]:
    files: dict[str, str] = {}
    for path in sorted(p for p in data.iterdir() if p.is_file()):
        rel = path.relative_to(data).as_posix()
        if rel == "server.pid":
            files[rel] = "<PID>"
            continue
        files[rel] = normalize(path.read_text(encoding="utf-8"), work)
    return files


def make_case(
    cid: str,
    method: str,
    path: str,
    *,
    auth_mode: str = "password",
    trust_localhost: bool = True,
    client_ip: str = "127.0.0.1",
    session_token: str | None = OWNER_SESSION,
    op: str = "available",
    json_body=None,
    raw_body: str | None = None,
    request_content_type: str | None = None,
    corrupt_config: bool = False,
    server_pid: bool = False,
) -> dict:
    case = {
        "id": cid,
        "method": method,
        "path": path,
        "auth_mode": auth_mode,
        "trust_localhost": trust_localhost,
        "client": [client_ip, CLIENT_PORT],
        "host": HOST,
        "session_token": session_token,
        "op": op,
    }
    if json_body is not None:
        case["json_body"] = json_body
    if raw_body is not None:
        case["raw_body"] = raw_body
    if request_content_type is not None:
        case["request_content_type"] = request_content_type
    if corrupt_config:
        case["corrupt_config"] = True
    if server_pid:
        case["server_pid"] = True
    return case


def run() -> None:
    from core.config.io import invalidate_cache  # noqa: E402
    from core.infra import startup_progress  # noqa: E402
    from fastapi.testclient import TestClient  # noqa: E402
    from server.app import create_app  # noqa: E402
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware  # noqa: E402

    base_auth = json.loads((SEED / "data" / "auth.json").read_text(encoding="utf-8"))
    base_sources = json.loads(
        (SEED / "data" / "vault_sources.json").read_text(encoding="utf-8")
    )

    cases = [
        make_case("overview-owner", "GET", "/api/vault/overview"),
        make_case(
            "overview-local-trust",
            "GET",
            "/api/vault/overview",
            auth_mode="local_trust",
            session_token=None,
        ),
        make_case(
            "overview-no-session",
            "GET",
            "/api/vault/overview",
            client_ip="192.168.1.20",
            session_token=None,
        ),
        make_case("overview-op-unavailable", "GET", "/api/vault/overview", op="unavailable"),
        # Check ---------------------------------------------------------------
        make_case("check-default-owner", "POST", "/api/vault/check", json_body={}),
        make_case(
            "check-explicit-order-owner",
            "POST",
            "/api/vault/check",
            json_body={
                "keys": [
                    "BETA_TOKEN",
                    "UNREGISTERED",
                    "BETA_TOKEN",
                    "ALPHA_API_KEY",
                ]
            },
        ),
        make_case(
            "check-op-unavailable-owner",
            "POST",
            "/api/vault/check",
            json_body={},
            op="unavailable",
        ),
        make_case(
            "check-no-session-malformed",
            "POST",
            "/api/vault/check",
            client_ip="192.168.1.20",
            session_token=None,
            raw_body="{broken",
        ),
        make_case(
            "check-invalid-key-owner",
            "POST",
            "/api/vault/check",
            json_body={"keys": ["bad-key"]},
        ),
        make_case(
            "check-null-keys-owner",
            "POST",
            "/api/vault/check",
            json_body={"keys": None},
        ),
        # Plan (read-only) ----------------------------------------------------
        make_case("plan-default-owner", "POST", "/api/vault/sync/plan", json_body={}),
        make_case(
            "plan-explicit-order-owner",
            "POST",
            "/api/vault/sync/plan",
            json_body={"keys": ["UNREGISTERED", "GHOST_TOKEN", "SAME_TOKEN"]},
        ),
        make_case(
            "plan-op-unavailable-owner",
            "POST",
            "/api/vault/sync/plan",
            json_body={},
            op="unavailable",
        ),
        make_case(
            "plan-invalid-body-owner",
            "POST",
            "/api/vault/sync/plan",
            raw_body="null",
        ),
        # Apply ---------------------------------------------------------------
        make_case(
            "apply-owner",
            "POST",
            "/api/vault/sync/apply",
            json_body={
                "password": PASSWORD,
                "keys": [
                    "GHOST_TOKEN",
                    "BETA_TOKEN",
                    "SAME_TOKEN",
                    "EMPTY_KEY",
                    "BROKEN_TOKEN",
                ],
            },
        ),
        make_case(
            "apply-local-trust",
            "POST",
            "/api/vault/sync/apply",
            auth_mode="local_trust",
            session_token=None,
            json_body={"keys": ["GHOST_TOKEN"]},
        ),
        make_case(
            "apply-missing-keys-owner",
            "POST",
            "/api/vault/sync/apply",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "apply-bad-password-type-local-trust",
            "POST",
            "/api/vault/sync/apply",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": 12345, "keys": ["GHOST_TOKEN"]},
        ),
        make_case(
            "apply-forbidden-owner-no-password",
            "POST",
            "/api/vault/sync/apply",
            json_body={"keys": ["GHOST_TOKEN"]},
        ),
        make_case(
            "apply-op-unavailable-owner",
            "POST",
            "/api/vault/sync/apply",
            json_body={"password": PASSWORD, "keys": ["GHOST_TOKEN"]},
            op="unavailable",
        ),
        # Shared set ----------------------------------------------------------
        make_case(
            "set-owner",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            json_body={"password": PASSWORD, "value": "new-local-value"},
        ),
        make_case(
            "set-local-trust",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            auth_mode="local_trust",
            session_token=None,
            json_body={"value": "new-local-value"},
        ),
        make_case(
            "set-content-type-text-plain",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            auth_mode="local_trust",
            session_token=None,
            json_body={"value": "text-plain-value"},
            request_content_type="text/plain",
        ),
        make_case(
            "set-managed",
            "PUT",
            "/api/vault/shared/ALPHA_API_KEY",
            json_body={"password": PASSWORD, "value": "attempt-human-value"},
        ),
        make_case(
            "set-bad-key",
            "PUT",
            "/api/vault/shared/BAD-KEY",
            auth_mode="local_trust",
            session_token=None,
            raw_body="{broken",
        ),
        make_case(
            "set-empty-value",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            auth_mode="local_trust",
            session_token=None,
            json_body={"value": ""},
        ),
        make_case(
            "set-bad-password-type-local-trust",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": 1, "value": "x"},
        ),
        make_case(
            "set-forbidden-owner-no-password",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            json_body={"value": "x"},
        ),
        make_case(
            "set-wrong-password",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            json_body={"password": "wrong-password", "value": "x"},
        ),
        make_case(
            "set-invalid-body",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            auth_mode="local_trust",
            session_token=None,
            raw_body="[]",
        ),
        make_case(
            "set-no-session-write-route",
            "PUT",
            "/api/vault/shared/LOCAL_SET",
            client_ip="192.168.1.20",
            session_token=None,
            json_body={"value": "x"},
        ),
        # Shared delete -------------------------------------------------------
        make_case(
            "delete-owner",
            "POST",
            "/api/vault/shared/LOCAL_DELETE/delete",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "delete-managed",
            "POST",
            "/api/vault/shared/BETA_TOKEN/delete",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "delete-missing-local-trust",
            "POST",
            "/api/vault/shared/LOCAL_MISSING/delete",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
        ),
        make_case(
            "delete-bad-key",
            "POST",
            "/api/vault/shared/BAD-KEY/delete",
            auth_mode="local_trust",
            session_token=None,
            raw_body="{broken",
        ),
        make_case(
            "delete-bad-password-type-local-trust",
            "POST",
            "/api/vault/shared/LOCAL_DELETE/delete",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": True},
        ),
        # Shared rollback -----------------------------------------------------
        make_case(
            "rollback-owner",
            "POST",
            "/api/vault/shared/LOCAL_HISTORY/rollback",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "rollback-managed-local-trust",
            "POST",
            "/api/vault/shared/ALPHA_API_KEY/rollback",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
        ),
        make_case(
            "rollback-missing-local-trust",
            "POST",
            "/api/vault/shared/LOCAL_SET/rollback",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
        ),
        make_case(
            "rollback-bad-key",
            "POST",
            "/api/vault/shared/BAD-KEY/rollback",
            auth_mode="local_trust",
            session_token=None,
            raw_body="{broken",
        ),
        make_case(
            "rollback-bad-password-type-local-trust",
            "POST",
            "/api/vault/shared/LOCAL_HISTORY/rollback",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": []},
        ),
        # Hub member token ----------------------------------------------------
        make_case(
            "hub-reissue-disabled-owner",
            "POST",
            "/api/vault/hub-members/made-up-member/reissue-token",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "hub-reissue-disabled-local-trust",
            "POST",
            "/api/vault/hub-members/made-up-member/reissue-token",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
        ),
        make_case(
            "hub-reissue-bad-password-type-local-trust",
            "POST",
            "/api/vault/hub-members/made-up-member/reissue-token",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": 42},
        ),
        # Migrate config ------------------------------------------------------
        make_case(
            "migrate-owner",
            "POST",
            "/api/vault/migrate-config",
            json_body={"password": PASSWORD},
        ),
        make_case(
            "migrate-local-trust",
            "POST",
            "/api/vault/migrate-config",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
        ),
        make_case(
            "migrate-bad-password-type-local-trust",
            "POST",
            "/api/vault/migrate-config",
            auth_mode="local_trust",
            session_token=None,
            json_body={"password": 7},
        ),
        make_case(
            "migrate-forbidden-owner-no-password",
            "POST",
            "/api/vault/migrate-config",
            json_body={},
        ),
        make_case(
            "migrate-corrupt-config",
            "POST",
            "/api/vault/migrate-config",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
            corrupt_config=True,
        ),
        make_case(
            "migrate-server-running",
            "POST",
            "/api/vault/migrate-config",
            auth_mode="local_trust",
            session_token=None,
            json_body={},
            server_pid=True,
        ),
    ]

    cases_out = []
    for case in cases:
        case_work = WORK / case["id"]
        data = case_work / "data"
        shutil.copytree(SEED / "data", data)
        (data / "animas").mkdir(parents=True, exist_ok=True)
        (data / "shared").mkdir(parents=True, exist_ok=True)
        fake_op = case_work / "fake_op"
        shutil.copyfile(SEED / "fake_op.py", fake_op)
        fake_op.chmod(0o755)
        shutil.copyfile(SEED / "op_values.json", case_work / "op_values.json")

        auth = copy.deepcopy(base_auth)
        auth["auth_mode"] = case["auth_mode"]
        auth["trust_localhost"] = case["trust_localhost"]
        write_json(data / "auth.json", auth)

        sources = copy.deepcopy(base_sources)
        command = case_work / ("fake_op" if case["op"] == "available" else "missing_op")
        sources["onepassword"]["command"] = [str(command)]
        write_json(data / "vault_sources.json", sources)

        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        invalidate_cache()
        # Rebuild the app per case so config/auth state cannot leak across cases.
        app = create_app(data / "animas", data / "shared")
        startup_progress.set_phase("ready", detail="test")
        asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")
        if case.get("corrupt_config"):
            (data / "config.json").write_text("{broken", encoding="utf-8")
            invalidate_cache()
        if case.get("server_pid"):
            (data / "server.pid").write_text(f"{os.getpid()}\n", encoding="utf-8")

        client_host, client_port = case["client"]
        headers = {"Host": case["host"]}
        if case["session_token"] is not None:
            headers["Cookie"] = f"session_token={case['session_token']}"
        if case.get("request_content_type") is not None:
            headers["Content-Type"] = case["request_content_type"]
        kwargs: dict = {"headers": headers}
        if "json_body" in case:
            kwargs["json"] = case["json_body"]
        elif "raw_body" in case:
            kwargs["content"] = case["raw_body"].encode("utf-8")
        client = TestClient(asgi, client=(client_host, client_port))
        resp = client.request(case["method"], case["path"], **kwargs)

        entry = copy.deepcopy(case)
        entry["status"] = resp.status_code
        entry["content_type"] = resp.headers.get("content-type", "")
        entry["cache_control"] = resp.headers.get("cache-control", "")
        entry["body_text"] = normalize(resp.text, case_work)

        if case["method"] != "GET":
            rb_headers = {"Host": case["host"]}
            if case["session_token"] is not None:
                rb_headers["Cookie"] = f"session_token={case['session_token']}"
            readback = client.get("/api/vault/overview", headers=rb_headers)
            entry["readback_status"] = readback.status_code
            entry["readback_content_type"] = readback.headers.get("content-type", "")
            entry["readback_cache_control"] = readback.headers.get("cache-control", "")
            entry["readback_body_text"] = normalize(readback.text, case_work)

        entry["files"] = snapshot_files(data, case_work)
        cases_out.append(entry)

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(
        OUT / "golden.json",
        {"seed": "tests/fixtures/rt/web_vault/seed", "cases": cases_out},
    )
    print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
