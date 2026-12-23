#!/usr/bin/env python3
"""Generate golden cases for the four v1 root-owned settings routes.

Run from the internal checkout:

  PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/internal_api_w2c1.py tests/fixtures/rt/internal_api_w2c1/golden
"""
from __future__ import annotations

import copy
import datetime as _dt
import json
import os
import shutil
import sys
import tempfile
from datetime import timedelta, timezone
from pathlib import Path

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

BASE = _dt.datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
_real_datetime = _dt.datetime


class FrozenDateTime(_real_datetime):
    @classmethod
    def now(cls, tz=None):
        now = CLOCK["now"]
        return now.astimezone(tz) if tz is not None else now.replace(tzinfo=None)

    @classmethod
    def utcnow(cls):
        return CLOCK["now"].astimezone(timezone.utc).replace(tzinfo=None)


_dt.datetime = FrozenDateTime

from fastapi import FastAPI  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402
import core.config.io as config_io  # noqa: E402
import core.time_utils as time_utils  # noqa: E402
import server.routes.internal as internal_routes  # noqa: E402
from core.config.schemas import AnimaWorksConfig  # noqa: E402
from server.internal_auth import InternalAuth  # noqa: E402

SECRET = bytes(range(32))
AUTH = InternalAuth(SECRET)
AUTH_HEADER = "X-AnimaWorks-Internal-Auth"
PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)
SUPERVISOR_RUNNING = ["bob"]
RELOAD: list[dict] | None = None

RAW_CONFIG = {
    "locale": "ja",
    "credentials": {
        "anthropic": {"type": "api_key", "api_key": "seed-anthropic"},
        "openai": {"type": "api_key", "api_key": "seed-openai"},
        "claude-login": {"type": "claude_code_login"},
    },
    "server": {"internal_api_auth": "enforce"},
    "image_gen": {"image_style": "realistic"},
    "human_notification": {
        "enabled": True,
        "channels": [
            {"type": "slack", "enabled": True, "config": {}},
            {
                "type": "slack",
                "enabled": True,
                "config": {"icon_url_template": "https://cdn.example/{name}.png"},
            },
            {
                "type": "slack",
                "enabled": False,
                "config": {"icon_path_template": "/api/custom/{name}.png"},
            },
            {"type": "line", "enabled": True, "config": {"icon_path_template": "/old/{name}.png"}},
            {
                "type": "slack",
                "enabled": True,
                "config": {"icon_url_template": "/legacy/{name}.png"},
            },
        ],
    },
    "animas": {
        "alice": {"company": "alpha"},
        "boss": {"company": "alpha"},
        "bob": {"company": "alpha", "supervisor": "alice"},
        "carol": {"company": "beta"},
        "dave": {},
        "bootstrapui": {"company": "alpha", "supervisor": "alice"},
        "repairui": {"company": "alpha", "supervisor": "alice"},
        "nostatus": {"company": "alpha", "supervisor": "alice"},
        "noidentity": {"company": "alpha", "supervisor": "alice"},
        "badstatus": {"company": "alpha", "supervisor": "alice"},
        "badobject": {"company": "alpha", "supervisor": "alice"},
        "nonstringmodel": {"company": "alpha", "supervisor": "alice"},
        "dirstatus": {"company": "alpha", "supervisor": "alice"},
        "lockui": {"company": "alpha", "supervisor": "alice"},
        "unsafecomp": {"company": "alpha", "supervisor": "alice"},
    },
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def build_config_text(mode: str, mutate=None) -> str:
    raw = copy.deepcopy(RAW_CONFIG)
    raw["server"]["internal_api_auth"] = mode
    if mutate is not None:
        mutate(raw)
    model = AnimaWorksConfig.model_validate(raw)
    return json.dumps(model.model_dump(mode="json"), indent=2, ensure_ascii=False) + "\n"


def write_anima(
    data: Path,
    name: str,
    *,
    status: dict | None = None,
    status_text: str | None = None,
    status_dir: bool = False,
    identity: str | None = None,
    soul: str | None = None,
    agents: str | None = None,
    bootstrap: str | None = None,
    lock_dir: bool = False,
    no_identity: bool = False,
) -> None:
    anima_dir = data / "animas" / name
    anima_dir.mkdir(parents=True, exist_ok=True)
    (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")
    if status_dir:
        (anima_dir / "status.json").mkdir()
    elif status_text is not None:
        (anima_dir / "status.json").write_text(status_text, encoding="utf-8")
    elif status is not None:
        write_json(anima_dir / "status.json", status)
    if not no_identity:
        (anima_dir / "IDENTITY.md").write_text(
            identity if identity is not None else f"# {name.title()}\n", encoding="utf-8"
        )
    (anima_dir / "SOUL.md").write_text(
        soul if soul is not None else f"{name} soul\n", encoding="utf-8"
    )
    (anima_dir / "AGENTS.md").write_text(
        agents if agents is not None else f"{name} agents\n", encoding="utf-8"
    )
    if bootstrap is not None:
        (anima_dir / "BOOTSTRAP.md").write_text(bootstrap, encoding="utf-8")
    if lock_dir:
        (anima_dir / "SOUL.md.lock").mkdir()


def write_seed(data: Path) -> None:
    write_json(data / "config.json", json.loads(build_config_text("enforce")))
    write_json(
        data / "auth.json",
        {
            "auth_mode": "password",
            "trust_localhost": True,
            "owner": {
                "username": "owner",
                "display_name": "Owner",
                "bio": "",
                "password_hash": "$2b$12$seed-password-hash",
                "role": "owner",
                "created_at": "2026-01-02T03:04:05",
            },
            "users": [],
            "token_version": 1,
            "sessions": {},
            "secret_key": "seed-auth-secret",
        },
    )
    companies = data / "companies"
    companies.mkdir(parents=True, exist_ok=True)
    write_json(companies / "alpha" / "company.json", {"display_name": "  Alpha Works  "})
    write_json(companies / "beta" / "company.json", {"display_name": "Beta Works"})

    write_anima(
        data,
        "alice",
        status={
            "company": "alpha",
            "model": "claude-sonnet-5-5",
            "credential": "anthropic",
            "execution_mode": "A",
            "thinking": True,
            "max_tokens": 2048,
        },
    )
    write_anima(data, "boss", status={"company": "alpha"})
    write_anima(
        data,
        "bob",
        status={
            "company": "alpha",
            "model": "ollama/qwen3:14b",
            "credential": "ollama",
            "execution_mode": "A",
            "thinking": True,
            "max_tokens": 4096,
            "enabled": True,
        },
    )
    write_anima(
        data,
        "carol",
        status={
            "company": "beta",
            "model": "claude-opus-4",
            "credential": "anthropic",
            "execution_mode": "S",
            "mode_s_auth": "api",
            "thinking": True,
            "max_tokens": 8192,
            "restart_requested": True,
        },
    )
    write_anima(
        data,
        "dave",
        status={
            "enabled": False,
            "background_model": "old-bg",
            "background_credential": "openai",
        },
    )
    write_anima(
        data,
        "bootstrapui",
        status={"company": "alpha"},
        identity="未定義\n",
        bootstrap="bootstrap prompt\n",
    )
    write_anima(
        data,
        "repairui",
        status={"company": "alpha"},
        identity="# Repair\n",
        agents="# Repair agents\n",
        bootstrap="repair prompt\n",
    )
    write_anima(data, "nostatus", status=None)
    write_anima(data, "noidentity", status={"company": "alpha", "enabled": True}, no_identity=True)
    write_anima(data, "badstatus", status_text="{broken\n")
    write_anima(data, "badobject", status_text="[]\n")
    write_anima(
        data,
        "nonstringmodel",
        status={"company": "alpha", "model": 123, "credential": "anthropic"},
    )
    write_anima(data, "dirstatus", status_dir=True)
    write_anima(data, "lockui", status={"company": "alpha"}, lock_dir=True)
    write_anima(data, "unsafecomp", status={"company": "../alpha"})


def request_path(path: str, query: list[tuple[str, str]] | None) -> str:
    if not query:
        return path
    from urllib.parse import urlencode

    return f"{path}?{urlencode(query, doseq=True)}"


def header_for(caller: str | None, raw: str | None = None) -> dict[str, str]:
    if raw is not None:
        return {AUTH_HEADER: raw} if raw else {}
    if caller is None:
        return {}
    token = AUTH.operator_token() if caller == "operator" else AUTH.token_for_anima(caller)
    return {AUTH_HEADER: token}


def normalize_paths(value, data: Path):
    prefix = str(data)
    if isinstance(value, str):
        return value.replace(prefix, "<DATA>")
    if isinstance(value, list):
        return [normalize_paths(item, data) for item in value]
    if isinstance(value, dict):
        return {key: normalize_paths(item, data) for key, item in value.items()}
    return value


def fill_data(value, data: Path):
    """Request bodies may name paths in the case's DATA as "<DATA>/..."; the replay does the same."""
    if isinstance(value, str):
        return value.replace("<DATA>", str(data))
    if isinstance(value, list):
        return [fill_data(item, data) for item in value]
    if isinstance(value, dict):
        return {key: fill_data(item, data) for key, item in value.items()}
    return value


def snapshot_all_files(data: Path) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for path in sorted(data.rglob("*")):
        if path.is_file():
            rel = path.relative_to(data).as_posix()
            files[rel] = path.read_bytes()
    return files


def changed_files(before: dict[str, bytes], after: dict[str, bytes]) -> dict[str, str | None]:
    changed: dict[str, str | None] = {}
    for rel in sorted(after):
        if before.get(rel) != after[rel]:
            changed[rel] = after[rel].decode("utf-8")
    for rel in sorted(before):
        if rel not in after:
            changed[rel] = None
    return changed


class FakeSupervisor:
    def __init__(self, running: list[str]) -> None:
        self.processes = {name: object() for name in running}

    async def send_request(self, anima: str, method: str, payload: dict, timeout: float = 10.0):
        if RELOAD is not None:
            RELOAD.append(
                {
                    "target": anima,
                    "method": method,
                    "payload": payload,
                    "timeout": timeout,
                }
            )


def install_clock() -> None:
    time_utils.now_local = lambda: CLOCK["now"]
    time_utils.now_iso = lambda: CLOCK["now"].isoformat()


def main() -> None:
    global RELOAD
    if len(sys.argv) != 2:
        raise SystemExit("usage: internal_api_w2c1.py <fixture-dir>")
    root = Path(sys.argv[1]).resolve()
    if root.name != "golden" or root.parent.name != "internal_api_w2c1":
        raise SystemExit("refusing: <fixture-dir> must be .../internal_api_w2c1/golden")
    temp_root = Path(tempfile.mkdtemp(prefix="anima-golden-w2c1-")).resolve()
    try:
        seed_temp = temp_root / "seed"
        seed_temp.mkdir(parents=True)
        write_seed(seed_temp)
        install_clock()
        os.environ.pop("ANIMAWORKS_PROCESS_ROLE", None)
        os.environ.pop("ICON_URL_TEMPLATE", None)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(seed_temp)
        config_io.invalidate_cache()

        # Save the deterministic seed tree under the fixture directory.
        fixture_seed = root / "seed"
        if fixture_seed.exists():
            shutil.rmtree(fixture_seed)
        shutil.copytree(seed_temp, fixture_seed / "data")
        # Git keeps no empty directories, so the seed's empty directories (a status.json or a
        # lock that is a directory) are recorded in expected.json and recreated by the replay.
        seed_empty_dirs = sorted(
            str(path.relative_to(seed_temp))
            for path in seed_temp.rglob("*")
            if path.is_dir() and not any(path.iterdir())
        )
        for rel in reversed(seed_empty_dirs):
            (fixture_seed / "data" / rel).rmdir()

        app = FastAPI()
        app.state.internal_auth = AUTH
        app.state.supervisor = FakeSupervisor(SUPERVISOR_RUNNING)
        app.include_router(internal_routes.create_internal_router(), prefix="/api")
        client = TestClient(app, raise_server_exceptions=False)

        def fresh_data(name: str) -> Path:
            data = temp_root / f"case-{name}"
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(seed_temp, data)
            return data

        cases = []

        def case(
            name: str,
            method: str,
            path: str,
            *,
            caller: str | None = None,
            mode: str = "enforce",
            body=None,
            query: list[tuple[str, str]] | None = None,
            raw_header: str | None = None,
            mutate_config=None,
            config_override: str | None = None,
            prelude_files: dict[str, str] | None = None,
            prelude_bytes: dict[str, str] | None = None,
            supervisor_running: list[str] | None = None,
        ) -> None:
            global RELOAD
            data = fresh_data(name)
            config_text = config_override if config_override is not None else build_config_text(mode, mutate_config)
            (data / "config.json").write_text(config_text, encoding="utf-8")
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
            config_io.invalidate_cache()
            for rel, content in (prelude_files or {}).items():
                target = data / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
            for rel, content_hex in (prelude_bytes or {}).items():
                target = data / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(bytes.fromhex(content_hex))
            app.state.supervisor = FakeSupervisor(
                SUPERVISOR_RUNNING if supervisor_running is None else supervisor_running
            )
            CLOCK["now"] = BASE
            RELOAD = []
            headers = header_for(caller, raw_header)
            full_path = request_path(path, query)
            before = snapshot_all_files(data)
            if method == "GET":
                response = client.get(full_path, headers=headers)
            elif body is None:
                response = client.post(full_path, headers=headers)
            else:
                response = client.post(full_path, headers=headers, json=fill_data(body, data))
            after = snapshot_all_files(data)
            recorded = RELOAD
            RELOAD = None
            if response.headers.get("content-type", "").startswith("application/json"):
                response_json = response.json()
            else:
                response_json = response.text
            cases.append(
                {
                    "name": name,
                    "method": method,
                    "path": full_path,
                    "headers": headers,
                    "auth_mode": mode,
                    "config_text": config_text,
                    "prelude_files": prelude_files or {},
                    "prelude_bytes": prelude_bytes or {},
                    "body": body,
                    "status": response.status_code,
                    "json": normalize_paths(response_json, data),
                    "reload": normalize_paths(recorded, data),
                    "files": normalize_paths(changed_files(before, after), data),
                }
            )

        # ---- company boundary ----
        boundary = "/api/internal/company/boundary"
        case("boundary_same_company", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_cross_company", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "carol")])
        case("boundary_operator", "GET", boundary, caller="operator",
             query=[("from_anima", "bob"), ("to_anima", "carol")])
        case("boundary_self_to_self", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "alice")])
        case("boundary_unassigned", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "dave")])
        case("boundary_unsafe_company", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "unsafecomp")])
        case("boundary_both_unreadable", "GET", boundary, caller="operator",
             query=[("from_anima", "ghost"), ("to_anima", "phantom")])
        case("boundary_to_unreadable", "GET", boundary, caller="alice",
             query=[("from_anima", "alice"), ("to_anima", "badstatus")])
        case("boundary_from_unreadable", "GET", boundary, caller="operator",
             query=[("from_anima", "badstatus"), ("to_anima", "alice")])
        case("boundary_invalid_from", "GET", boundary, caller="operator",
             query=[("from_anima", "Bad"), ("to_anima", "alice")])
        case("boundary_invalid_to", "GET", boundary, caller="operator",
             query=[("from_anima", "alice"), ("to_anima", "Bad")])
        case("boundary_caller_mismatch", "GET", boundary, caller="alice",
             query=[("from_anima", "bob"), ("to_anima", "carol")])
        case("boundary_log_mismatch", "GET", boundary, caller="alice", mode="log",
             query=[("from_anima", "bob"), ("to_anima", "carol")])
        case("boundary_auth_missing", "GET", boundary,
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_auth_invalid", "GET", boundary, raw_header="bogus",
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_auth_log_missing", "GET", boundary, mode="log",
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_auth_off_missing", "GET", boundary, mode="off",
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_auth_off_valid", "GET", boundary, caller="alice", mode="off",
             query=[("from_anima", "alice"), ("to_anima", "bob")])
        case("boundary_missing_both", "GET", boundary, caller="alice")
        case("boundary_missing_from", "GET", boundary, caller="alice",
             query=[("to_anima", "bob")])
        case("boundary_missing_to", "GET", boundary, caller="alice",
             query=[("from_anima", "alice")])

        # ---- anima control ----
        def ctrl_path(name: str) -> str:
            return f"/api/internal/animas/{name}/control"

        case("control_enable_already", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "enable"})
        case("control_disable_bob", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "disable"})
        case("control_enable_dave", "POST", ctrl_path("dave"), caller="operator",
             body={"action": "enable"})
        case("control_enable_missing_status", "POST", ctrl_path("nostatus"), caller="alice",
             body={"action": "enable"})
        case("control_request_restart_bob", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "request_restart"})
        case("control_request_restart_carol", "POST", ctrl_path("carol"), caller="operator",
             body={"action": "request_restart"})
        case("control_set_model_same_family", "POST", ctrl_path("alice"), caller="operator",
             body={"action": "set_model", "model": "  claude-sonnet-5-5  ", "credential": " "})
        case("control_set_model_family_change", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "set_model", "model": "claude-opus-4-1", "credential": ""})
        case("control_set_model_explicit_credential", "POST", ctrl_path("carol"),
             caller="operator",
             body={"action": "set_model", "model": "claude-sonnet-5-5",
                   "credential": "  claude-login  "})
        case("control_set_model_required", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "set_model", "model": "   "})
        case("control_set_model_nonstring_old", "POST", ctrl_path("nonstringmodel"),
             caller="alice", body={"action": "set_model", "model": "claude-sonnet-5-5"})
        case("control_set_model_missing_status", "POST", ctrl_path("nostatus"),
             caller="alice", body={"action": "set_model", "model": "claude-sonnet-5-5"})
        case("control_set_background_clear", "POST", ctrl_path("dave"), caller="operator",
             body={"action": "set_background_model", "background_model": "   ",
                   "background_credential": "  "})
        case("control_set_background_set", "POST", ctrl_path("bob"), caller="alice",
             body={"action": "set_background_model",
                   "background_model": "  openai/gpt-5  ",
                   "background_credential": "  openai  "})
        case("control_set_background_missing_status", "POST", ctrl_path("nostatus"),
             caller="alice",
             body={"action": "set_background_model", "background_model": "x",
                   "background_credential": "y"})
        case("control_self_denied", "POST", ctrl_path("alice"), caller="alice",
             body={"action": "enable"})
        case("control_non_descendant", "POST", ctrl_path("carol"), caller="alice",
             body={"action": "disable"})
        case("control_non_descendant_log", "POST", ctrl_path("carol"), caller="alice",
             mode="log", body={"action": "disable"})
        case("control_operator_any", "POST", ctrl_path("carol"), caller="operator",
             body={"action": "disable"})
        case("control_target_missing", "POST", ctrl_path("ghost"), caller="operator",
             body={"action": "enable"})
        case("control_target_no_identity", "POST", ctrl_path("noidentity"), caller="alice",
             body={"action": "enable"})
        case("control_invalid_target", "POST", ctrl_path("Bad"), caller="operator",
             body={"action": "enable"})
        case("control_bad_status_json", "POST", ctrl_path("badstatus"), caller="alice",
             body={"action": "enable"})
        case("control_bad_status_object", "POST", ctrl_path("badobject"), caller="alice",
             body={"action": "enable"})
        case("control_status_directory", "POST", ctrl_path("dirstatus"), caller="alice",
             body={"action": "disable"})
        case("control_corrupt_config", "POST", ctrl_path("bob"), caller="operator",
             config_override="{broken\n", body={"action": "enable"})
        case("control_auth_missing", "POST", ctrl_path("bob"), body={"action": "enable"})
        case("control_auth_log_missing", "POST", ctrl_path("bob"), mode="log",
             body={"action": "enable"})
        case("control_auth_off_valid", "POST", ctrl_path("bob"), caller="alice", mode="off",
             body={"action": "enable"})
        case("control_bad_action", "POST", ctrl_path("bob"), caller="operator",
             body={"action": "bogus"})

        # ---- prompt settings ----
        def prompt_path(name: str) -> str:
            return f"/api/internal/animas/{name}/prompt-settings"

        case("prompt_self_injection", "POST", prompt_path("bob"), caller="bob",
             body={"setting": "injection", "content": "# Rules\n", "mode": "overwrite"})
        case("prompt_self_agents_append", "POST", prompt_path("bob"), caller="bob",
             body={"setting": "agents", "content": "追加ルール\n", "mode": "append"})
        case("prompt_self_soul_unicode", "POST", prompt_path("alice"), caller="alice",
             body={"setting": "soul", "content": "魂🔥\n", "mode": "overwrite"})
        case("prompt_self_identity_bootstrap_input", "POST", prompt_path("bootstrapui"),
             caller="bootstrapui",
             body={"setting": "identity", "content": "# Boot\n", "mode": "overwrite"})
        case("prompt_self_identity_bootstrap_repair", "POST", prompt_path("repairui"),
             caller="repairui",
             body={"setting": "identity", "content": "# Repair new\n", "mode": "overwrite"})
        case("prompt_self_identity_root_owned", "POST", prompt_path("alice"), caller="alice",
             body={"setting": "identity", "content": "x", "mode": "overwrite"})
        case("prompt_descendant_injection", "POST", prompt_path("bob"), caller="alice",
             body={"setting": "injection", "content": "# Desc\n", "mode": "overwrite"})
        case("prompt_descendant_agents_append", "POST", prompt_path("bob"), caller="alice",
             body={"setting": "agents", "content": "append\n", "mode": "append"})
        case("prompt_descendant_identity_denied", "POST", prompt_path("bob"), caller="alice",
             body={"setting": "identity", "content": "x", "mode": "overwrite"})
        case("prompt_descendant_soul_denied", "POST", prompt_path("bob"), caller="alice",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_not_descendant", "POST", prompt_path("carol"), caller="alice",
             body={"setting": "injection", "content": "x", "mode": "overwrite"})
        case("prompt_descendant_corrupt_config", "POST", prompt_path("bob"), caller="alice",
             config_override="{broken\n",
             body={"setting": "injection", "content": "x", "mode": "overwrite"})
        case("prompt_operator_identity", "POST", prompt_path("alice"), caller="operator",
             body={"setting": "identity", "content": "# Owner\n", "mode": "overwrite"})
        case("prompt_missing_target", "POST", prompt_path("ghost"), caller="alice",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_no_identity_target", "POST", prompt_path("noidentity"), caller="alice",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_invalid_target", "POST", prompt_path("Bad"), caller="operator",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_lock_directory", "POST", prompt_path("lockui"), caller="lockui",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_append_invalid_utf8", "POST", prompt_path("badutf8"), caller="badutf8",
             prelude_files={"animas/badutf8/IDENTITY.md": "# BadUtf8\n"},
             prelude_bytes={"animas/badutf8/AGENTS.md": "ff0a"},
             body={"setting": "agents", "content": "x", "mode": "append"})
        case("prompt_auth_missing", "POST", prompt_path("bob"),
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_auth_log_missing", "POST", prompt_path("bob"), mode="log",
             body={"setting": "soul", "content": "x", "mode": "overwrite"})
        case("prompt_bad_setting", "POST", prompt_path("alice"), caller="operator",
             body={"setting": "other", "content": "x", "mode": "overwrite"})
        case("prompt_bad_mode", "POST", prompt_path("alice"), caller="operator",
             body={"setting": "soul", "content": "x", "mode": "bad"})
        case("prompt_missing_content", "POST", prompt_path("alice"), caller="operator",
             body={"setting": "soul", "mode": "overwrite"})

        # ---- icon template ----
        def icon_mutate_anime(raw: dict) -> None:
            raw["image_gen"] = {"image_style": "anime"}

        def icon_mutate_top_url(raw: dict) -> None:
            raw["icon_url_template"] = "https://global.example/{name}.png"

        def icon_mutate_no_channels(raw: dict) -> None:
            raw["human_notification"]["channels"] = []

        icon_path = "/api/internal/settings/anima-icon-template"
        case("icon_anime_operator", "POST", icon_path, caller="operator",
             mutate_config=icon_mutate_anime)
        case("icon_realistic_anima", "POST", icon_path, caller="alice",
             mutate_config=lambda raw: raw["image_gen"].__setitem__("image_style", "realistic"))
        case("icon_top_level_url_skip", "POST", icon_path, caller="operator",
             mutate_config=icon_mutate_top_url)
        case("icon_no_channels_skip", "POST", icon_path, caller="operator",
             mutate_config=icon_mutate_no_channels)
        case("icon_corrupt_config", "POST", icon_path, caller="operator",
             config_override="{broken\n")
        case("icon_auth_missing", "POST", icon_path)
        case("icon_auth_log_missing", "POST", icon_path, mode="log")
        case("icon_auth_off_valid", "POST", icon_path, caller="alice", mode="off")

        # ---- workspace grant (v1 internal.py 840-958) ----
        from core.org.workspace import qualified_alias

        grant = "/api/internal/workspace/grant"
        restricted = PERMISSIONS.replace('"file_roots":["/"]', '"file_roots":[]')
        under_usr = PERMISSIONS.replace('"file_roots":["/"]', '"file_roots":["/usr"]')

        def gbody(**over):
            body = {
                "alias": "proj",
                "path": "/usr/bin",
                "target_anima": "alice",
                "caller_anima": "alice",
                "human_origin": True,
            }
            body.update(over)
            return body

        case("grant_operator_self", "POST", grant, caller="operator", body=gbody(),
             prelude_files={"animas/alice/permissions.json": restricted})
        case("grant_anima_descendant_no_default", "POST", grant, caller="alice",
             body=gbody(target_anima="bob", caller_anima="", make_default=False),
             prelude_files={"animas/bob/permissions.json": restricted})
        case("grant_make_default_string_no", "POST", grant, caller="alice",
             body=gbody(make_default="no"),
             prelude_files={"animas/alice/permissions.json": restricted})
        case("grant_already_writable", "POST", grant, caller="alice", body=gbody(),
             prelude_files={"animas/alice/permissions.json": under_usr})
        case("grant_unrestricted", "POST", grant, caller="alice", body=gbody())
        case("grant_default_unchanged", "POST", grant, caller="alice", body=gbody(),
             prelude_files={"animas/alice/status.json": json.dumps(
                 {"company": "alpha", "default_workspace": qualified_alias("proj", "/usr/bin")}
             ) + "\n"})
        case("grant_not_human", "POST", grant, caller="alice", body=gbody(human_origin=False))
        case("grant_human_missing", "POST", grant, caller="alice",
             body={k: v for k, v in gbody().items() if k != "human_origin"})
        case("grant_bad_alias", "POST", grant, caller="alice", body=gbody(alias="-bad"))
        case("grant_alias_too_long", "POST", grant, caller="alice", body=gbody(alias="a" * 65))
        case("grant_operator_no_caller", "POST", grant, caller="operator",
             body=gbody(caller_anima=""))
        case("grant_not_top_level", "POST", grant, caller="bob",
             body=gbody(target_anima="bob", caller_anima=""))
        case("grant_operator_unknown_caller", "POST", grant, caller="operator",
             body=gbody(caller_anima="ghost"))
        case("grant_target_missing", "POST", grant, caller="alice",
             body=gbody(target_anima="ghost"))
        case("grant_target_not_descendant", "POST", grant, caller="alice",
             body=gbody(target_anima="carol"))
        case("grant_target_noidentity", "POST", grant, caller="alice",
             body=gbody(target_anima="noidentity"))
        case("grant_path_missing", "POST", grant, caller="alice",
             body=gbody(path="/nonexistent-aw-golden-grant"))
        case("grant_path_root", "POST", grant, caller="alice", body=gbody(path="/"))
        case("grant_path_home", "POST", grant, caller="alice", body=gbody(path="~"))
        case("grant_path_protected", "POST", grant, caller="alice", body=gbody(path="/dev"))
        case("grant_path_animas", "POST", grant, caller="alice",
             body=gbody(path="<DATA>/animas/alice"))
        case("grant_path_inside_data", "POST", grant, caller="alice",
             body=gbody(path="<DATA>/ws/proj"),
             prelude_files={"ws/proj/README.md": "workspace\n",
                            "animas/alice/permissions.json": restricted})
        case("grant_path_empty", "POST", grant, caller="alice", body=gbody(path=""))
        case("grant_missing_fields", "POST", grant, caller="alice", body={})
        case("grant_bad_types", "POST", grant, caller="alice",
             body=gbody(alias=3, make_default="maybe"))
        case("grant_corrupt_config", "POST", grant, caller="alice", body=gbody(),
             config_override="{broken\n")
        case("grant_auth_missing", "POST", grant, body=gbody())

        client.close()
        write_json(root / "expected.json", {
            "seed_auth_secret_hex": SECRET.hex(),
            "running_animas": SUPERVISOR_RUNNING,
            "seed_empty_dirs": seed_empty_dirs,
            "cases": cases,
        })
    finally:
        shutil.rmtree(temp_root)


if __name__ == "__main__":
    main()
