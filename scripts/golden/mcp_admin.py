#!/usr/bin/env python3
"""Generate golden MCP admin-tool results with frozen time and a fake host.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/madmin/scripts/golden/mcp_admin.py \
    /Users/user/dev/animaworks-v2-feat/madmin/tests/fixtures/rt/mcp_admin/admin_golden
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from datetime import datetime, timezone, timedelta
from pathlib import Path
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.time_utils as time_utils
from core.execution.session.session_context import RuntimeSessionContext
from core.config.schemas import AnimaWorksConfig
from core.memory import MemoryManager
from core.messaging.messenger import Messenger
from core.tooling.handler import ToolHandler

BASE = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
PLACEHOLDER_DATA = "<DATA>"
PLACEHOLDER_WORKSPACE = "<WORKSPACE>"

CONFIG = AnimaWorksConfig.model_validate(
    {
        "locale": "ja",
        "animas": {
            "alice": {"aliases": ["アリス"]},
            "bob": {"supervisor": "alice", "aliases": ["ボブ", "BobAlias"]},
            "carol": {"supervisor": "bob", "aliases": []},
            "dave": {"aliases": ["DaveAlias"]},
            "ghost": {"supervisor": "alice", "aliases": []},
        },
        "workspaces": {
            "legacy": f"{PLACEHOLDER_WORKSPACE}/legacy",
        },
    }
).model_dump(mode="json")

ALICE_STATUS = {"role": "manager"}
ALICE_PERMISSIONS = {
    "version": 1,
    "file_roots": ["/"],
    "file_roots_readonly": ["/opt/readonly"],
    "file_roots_denied": [f"{PLACEHOLDER_WORKSPACE}/denied"],
    "commands": {"allow_all": False, "allow": ["git status"], "deny": ["rm -rf"]},
    "external_tools": {"allow_all": True, "allow": ["browser"], "deny": ["legacy"]},
    "tool_creation": {"personal": True, "shared": True},
}
BOB_STATUS = {"default_workspace": "old#12345678", "role": "engineer"}
BOB_PERMISSIONS = {
    "version": 1,
    "file_roots": [f"{PLACEHOLDER_WORKSPACE}/existing"],
    "file_roots_readonly": ["/opt/ro"],
    "file_roots_denied": [f"{PLACEHOLDER_WORKSPACE}/existing/secret"],
    "commands": {"allow_all": False, "allow": ["git status", "python -V"], "deny": ["rm -rf"]},
    "external_tools": {"allow_all": False, "allow": ["browser"], "deny": ["shell"]},
    "tool_creation": {"personal": False, "shared": True},
}
CAROL_STATUS = {"role": "researcher"}
CAROL_PERMISSIONS = {
    "version": 1,
    "file_roots": [f"{PLACEHOLDER_WORKSPACE}/existing"],
    "file_roots_readonly": [],
    "file_roots_denied": [],
    "commands": {"allow_all": True, "allow": [], "deny": []},
    "external_tools": {"allow_all": True, "allow": [], "deny": []},
    "tool_creation": {"personal": True, "shared": False},
}
DAVE_STATUS = {"role": "designer"}
SHEET_TEXT = "---\nname: alice\n---\n\n# Alice character sheet\n"
ABS_SHEET_TEXT = "Absolute sheet content\n"

REQUESTS: list[dict] = []
DATA_ACTUAL = ""
WORK_ACTUAL = ""
WORKSPACE_HASHES: list[str] = []


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def write_seed(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    alice = base / "animas" / "alice"
    write_json(alice / "status.json", ALICE_STATUS)
    write_json(alice / "permissions.json", ALICE_PERMISSIONS)
    write_text(alice / "character_sheet.md", SHEET_TEXT)

    bob = base / "animas" / "bob"
    write_json(bob / "status.json", BOB_STATUS)
    write_json(bob / "permissions.json", BOB_PERMISSIONS)
    write_text(bob / "character.md", "# Bob\n")

    carol = base / "animas" / "carol"
    write_json(carol / "status.json", CAROL_STATUS)
    write_json(carol / "permissions.json", CAROL_PERMISSIONS)

    dave = base / "animas" / "dave"
    write_json(dave / "status.json", DAVE_STATUS)
    write_json(dave / "permissions.json", CAROL_PERMISSIONS)


def materialize_tree(src: Path, dst: Path, data_actual: str, work_actual: str) -> None:
    dst.mkdir(parents=True, exist_ok=True)
    for path in sorted(src.rglob("*")):
        rel = path.relative_to(src)
        target = dst / rel
        if path.is_dir():
            target.mkdir(parents=True, exist_ok=True)
        else:
            text = path.read_text(encoding="utf-8")
            text = text.replace(PLACEHOLDER_DATA, data_actual).replace(
                PLACEHOLDER_WORKSPACE, work_actual
            )
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")


def write_work(work: Path) -> None:
    (work / "existing").mkdir(parents=True, exist_ok=True)
    write_text(work / "sheet.txt", ABS_SHEET_TEXT)


def hash8(path: Path) -> str:
    return hashlib.sha256(str(path).encode("utf-8")).hexdigest()[:8]


def normalize_text(value: str) -> str:
    value = value.replace(DATA_ACTUAL, PLACEHOLDER_DATA).replace(
        WORK_ACTUAL, PLACEHOLDER_WORKSPACE
    )
    for digest in WORKSPACE_HASHES:
        value = value.replace(f"#{digest}", "#<HASH>")
    return re.sub(r'"result_bytes": \d+', '"result_bytes": 0', value)


def normalize_value(value):
    if isinstance(value, str):
        return normalize_text(value)
    if isinstance(value, dict):
        return {key: normalize_value(val) for key, val in value.items()}
    if isinstance(value, list):
        return [normalize_value(val) for val in value]
    return value


def set_clock(dt: datetime) -> None:
    CLOCK["now"] = dt


def install_clock_patches() -> None:
    time_utils.now_local = lambda: CLOCK["now"]
    activity_logger.now_iso = lambda: CLOCK["now"].isoformat()
    activity_logger.now_local = lambda: CLOCK["now"]


class FakeResponse:
    def __init__(self, payload, status_code=200):
        self._payload = payload
        self.status_code = status_code
        self.text = json.dumps(payload, ensure_ascii=False)

    def json(self):
        return self._payload


def fake_host_post(path: str, **kwargs):
    body = kwargs.get("json")
    REQUESTS.append(
        {
            "method": "POST",
            "path": path,
            "body": body,
            "auth_header": "X-AnimaWorks-Internal-Auth",
        }
    )
    if path == "/api/internal/anima/create":
        name = body.get("name")
        if name == "taken":
            return FakeResponse({"detail": {"name": "taken"}}, 409)
        if name == "invalid":
            return FakeResponse(
                {"detail": {"section": "基本情報", "reason": "missing"}}, 422
            )
        if name == "boom":
            return FakeResponse({"detail": "root API exploded"}, 500)
        target = name or "from_sheet"
        return FakeResponse(
            {"status": "ok", "anima_dir": f"{DATA_ACTUAL}/animas/{target}"}
        )
    if path == "/api/internal/workspace/grant":
        alias = body.get("alias")
        if alias == "badreq":
            return FakeResponse({"detail": {"field": "alias", "message": "bad"}}, 400)
        if alias == "forbidden":
            return FakeResponse({"detail": "forbidden by host"}, 403)
        if alias == "missing":
            return FakeResponse({"error": "missing target"}, 404)
        if alias == "busy":
            return FakeResponse({"detail": "alias busy"}, 409)
        if alias == "boom":
            return FakeResponse({"detail": "host exploded"}, 500)
        return FakeResponse(
            {
                "status": "ok",
                "qualified_alias": f"{alias}#{hash8(Path(body['path']))}",
                "alias": alias,
                "path": body["path"],
                "target_anima": body["target_anima"],
                "default_workspace_changed": bool(body.get("make_default")),
            }
        )
    raise AssertionError(f"unexpected host path: {path}")


def make_handler(
    data: Path,
    *,
    anima: str = "alice",
    role: str = "cli",
    trigger: str = "chat",
    origin: str = "",
    origin_chain: tuple[str, ...] = (),
) -> ToolHandler:
    os.environ["ANIMAWORKS_PROCESS_ROLE"] = role
    memory = MagicMock(spec=MemoryManager)
    memory.read_permissions.return_value = ""
    shared = data / "shared"
    shared.mkdir(parents=True, exist_ok=True)
    handler = ToolHandler(
        anima_dir=data / "animas" / anima,
        memory=memory,
        messenger=Messenger(shared, anima),
        tool_registry=[],
    )
    ctx = RuntimeSessionContext(
        request_id="req-mcp-admin",
        session_type="chat",
        thread_id="default",
        trigger=trigger,
        tool_session_id="toolsess1",
        origin=origin,
        origin_chain=origin_chain,
    )
    handler.bind_runtime_session(ctx)
    handler.set_active_session_type("chat")
    return handler


def call_tool(handler: ToolHandler, name: str, args: dict) -> str:
    return normalize_text(handler.handle(name, args))


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    config = data / "config.json"
    if config.is_file():
        out["config.json"] = normalize_text(config.read_text(encoding="utf-8"))
    animas = data / "animas"
    if animas.is_dir():
        for anima_dir in sorted(animas.iterdir()):
            if not anima_dir.is_dir():
                continue
            for rel in ("status.json", "permissions.json"):
                path = anima_dir / rel
                if path.is_file():
                    out[str(path.relative_to(data))] = normalize_text(
                        path.read_text(encoding="utf-8")
                    )
            activity = anima_dir / "activity_log"
            if activity.is_dir():
                for path in sorted(activity.glob("*.jsonl")):
                    out[str(path.relative_to(data))] = normalize_text(
                        path.read_text(encoding="utf-8")
                    )
    return dict(sorted(out.items()))


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_admin.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed/data"
    if seed.exists():
        shutil.rmtree(seed)
    seed.mkdir(parents=True)

    tmp_path = Path(tempfile.mkdtemp(prefix="mcp_admin_golden_")).resolve()
    try:
        data = tmp_path / "data"
        work = tmp_path / "work"
        global DATA_ACTUAL, WORK_ACTUAL, WORKSPACE_HASHES
        DATA_ACTUAL = str(data)
        WORK_ACTUAL = str(work)
        WORKSPACE_HASHES = [hash8(work), hash8(work / "existing")]

        write_seed(seed)
        materialize_tree(seed, data, DATA_ACTUAL, WORK_ACTUAL)
        write_work(work)

        os.environ["ANIMAWORKS_DATA_DIR"] = DATA_ACTUAL
        os.environ["ANIMAWORKS_TOOL_SESSION_ID"] = "toolsess1"
        os.environ["ANIMAWORKS_PROCESS_ROLE"] = "cli"

        install_clock_patches()
        import core.host_api as host_api_mod

        host_api_mod.host_api.post = fake_host_post
        set_clock(BASE)

        results: dict = {"create_anima": {}, "grant_workspace_access": {}}

        # create_anima: success, validation, and host-error paths.
        alice = make_handler(data)
        results["create_anima"]["content"] = call_tool(
            alice,
            "create_anima",
            {
                "character_sheet_content": "---\nname: newbie\n---\n\n# Newbie\n",
                "name": "newbie",
                "supervisor": "alice",
            },
        )
        results["create_anima"]["relative_sheet"] = call_tool(
            alice,
            "create_anima",
            {"character_sheet_path": "character_sheet.md"},
        )
        results["create_anima"]["absolute_sheet"] = call_tool(
            alice,
            "create_anima",
            {
                "character_sheet_path": str(work / "sheet.txt"),
                "name": "sheetanima",
            },
        )
        results["create_anima"]["missing_parameter"] = call_tool(alice, "create_anima", {})
        results["create_anima"]["missing_file"] = call_tool(
            alice, "create_anima", {"character_sheet_path": "missing.md"}
        )
        results["create_anima"]["outside_path"] = call_tool(
            alice,
            "create_anima",
            {"character_sheet_path": "../bob/character.md"},
        )
        results["create_anima"]["exists"] = call_tool(
            alice,
            "create_anima",
            {"character_sheet_content": "x", "name": "taken"},
        )
        results["create_anima"]["invalid_sheet"] = call_tool(
            alice,
            "create_anima",
            {"character_sheet_content": "x", "name": "invalid"},
        )
        results["create_anima"]["host_error"] = call_tool(
            alice,
            "create_anima",
            {"character_sheet_content": "x", "name": "boom"},
        )

        # grant_workspace_access: argument / origin / caller / target / path refusals.
        results["grant_workspace_access"]["invalid_alias"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "bad alias", "path": str(work)},
        )
        results["grant_workspace_access"]["missing_path"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": "   "},
        )
        no_origin = make_handler(data, trigger="")
        results["grant_workspace_access"]["no_human_origin"] = call_tool(
            no_origin,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work)},
        )
        bob_caller = make_handler(data, anima="bob", trigger="chat")
        results["grant_workspace_access"]["not_top_level"] = call_tool(
            bob_caller,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work)},
        )
        results["grant_workspace_access"]["target_not_found"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work), "target_anima": "nobody"},
        )
        results["grant_workspace_access"]["target_not_descendant"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work), "target_anima": "dave"},
        )
        results["grant_workspace_access"]["target_dir_missing"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work), "target_anima": "ghost"},
        )
        results["grant_workspace_access"]["path_not_dir"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work / "sheet.txt")},
        )
        results["grant_workspace_access"]["path_animas"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": f"{DATA_ACTUAL}/animas"},
        )

        # Offline success: unrestricted self grant registers config + default workspace.
        results["grant_workspace_access"]["offline_self_unrestricted"] = call_tool(
            alice,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work)},
        )
        # Offline success: descendant via alias, permissions rewrite, default update.
        results["grant_workspace_access"]["offline_descendant_permissions"] = call_tool(
            alice,
            "grant_workspace_access",
            {
                "alias": "share",
                "path": str(work),
                "target_anima": "ボブ",
                "make_default": True,
            },
        )
        # Offline success: deeper descendant, already-allowed path, string false bool.
        manual = make_handler(data, trigger="manual")
        results["grant_workspace_access"]["offline_deep_already_allowed"] = call_tool(
            manual,
            "grant_workspace_access",
            {
                "alias": "deep",
                "path": str(work / "existing"),
                "target_anima": "carol",
                "make_default": "false",
            },
        )
        # Offline success: repeat self grant with same default (status unchanged).
        greet = make_handler(data, trigger="greet:user")
        results["grant_workspace_access"]["offline_default_unchanged"] = call_tool(
            greet,
            "grant_workspace_access",
            {"alias": "proj", "path": str(work), "make_default": True},
        )
        # Offline success: root role, explicit human origin, trigger empty.
        root_handler = make_handler(data, role="root", trigger="", origin="human")
        results["grant_workspace_access"]["root_offline"] = call_tool(
            root_handler,
            "grant_workspace_access",
            {
                "alias": "rootspace",
                "path": str(work / "existing"),
                "make_default": False,
            },
        )

        # Host branch (role=mcp): success and HTTP status mappings.
        host = make_handler(data, role="mcp", trigger="chat", origin="human")
        results["grant_workspace_access"]["host_success"] = call_tool(
            host,
            "grant_workspace_access",
            {
                "alias": "hostproj",
                "path": str(work),
                "target_anima": "carol",
                "make_default": True,
            },
        )
        for alias, label in (
            ("badreq", "host_400"),
            ("forbidden", "host_403"),
            ("missing", "host_404"),
            ("busy", "host_409"),
            ("boom", "host_500"),
        ):
            results["grant_workspace_access"][label] = call_tool(
                host,
                "grant_workspace_access",
                {"alias": alias, "path": str(work)},
            )
        results["grant_workspace_access"]["host_null_bool"] = call_tool(
            host,
            "grant_workspace_access",
            {"alias": "nullbool", "path": str(work), "make_default": None},
        )

        REQUESTS.sort(
            key=lambda item: (
                item["path"],
                json.dumps(
                    item["body"],
                    sort_keys=True,
                    ensure_ascii=False,
                    separators=(",", ":"),
                    default=str,
                ),
            )
        )
        write_json(root / "expected.json", results)
        write_json(root / "requests.json", normalize_value(REQUESTS))
        write_json(root / "snapshot.json", snapshot(data))
    finally:
        shutil.rmtree(tmp_path)


if __name__ == "__main__":
    main()
