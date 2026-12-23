#!/usr/bin/env python3
"""Generate golden T2 task tool / host route results with frozen time.

Run from the v1 checkout with ANIMAWORKS_DATA_DIR pointing at a throwaway path:

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=/tmp/anima-golden-task-run \
    .venv/bin/python /Users/user/dev/animaworks-v2-feat/mtasks/scripts/golden/mcp_tasks.py \
    /Users/user/dev/animaworks-v2-feat/mtasks/tests/fixtures/rt/mcp_tasks/golden
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sqlite3
import sys
import types
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.messaging.messenger as messenger_mod
import core.schemas as schemas
import core.time_utils as time_utils
import core.tasks.board.tasks as board_tasks_mod
import core.tooling.handler_delegation as handler_delegation
from core.execution.session.session_context import RuntimeSessionContext
from core.memory import MemoryManager
from core.messaging.messenger import Messenger
from core.tasks.dispatch import publish_tasks
from core.tooling.handler import ToolHandler

BASE = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}

CONFIG = {
    "locale": "ja",
    "animas": {
        "alice": {"supervisor": "boss", "aliases": ["アリス"]},
        "bob": {"supervisor": "alice", "aliases": ["ボブ"]},
        "carol": {"supervisor": "boss", "aliases": ["キャロル"]},
        "boss": {},
    },
}

PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)


def write_json(path: Path, value, indent=2) -> None:
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_base(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    for name in ("alice", "bob", "carol"):
        anima_dir = base / "animas" / name
        anima_dir.mkdir(parents=True, exist_ok=True)
        (anima_dir / "status.json").write_text("{}", encoding="utf-8")
        (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")
    (base / "shared").mkdir(parents=True, exist_ok=True)


def task_desc(task_id: str, title: str, description: str, **extra):
    return {
        "task_type": "llm",
        "task_id": task_id,
        "title": title,
        "description": description,
        "context": "",
        "acceptance_criteria": [],
        "constraints": [],
        "file_paths": [],
        "submitted_by": "alice",
        "submitted_at": CLOCK["now"].isoformat(),
        "reply_to": "alice",
        "source": "anima",
        "working_directory": "",
        "model": "",
        "subject": "",
        "version": "",
        **extra,
    }


def seed_tasks(data: Path) -> None:
    # Seed timestamps are pinned at BASE; subsequent calls advance CLOCK.
    set_clock(BASE)
    publish_tasks(
        data / "animas" / "alice",
        [
            task_desc("t-own", "Own pending task", "Do the owned task"),
            task_desc("t-other", "Second pending task", "Another owned task", depends_on=["t-own"]),
        ],
        source="anima",
        meta={"batch_id": "seedbatch"},
        host_fallback=False,
    )
    publish_tasks(
        data / "animas" / "bob",
        [task_desc("t-bob", "Bob pending task", "Bob does this")],
        source="anima",
        host_fallback=False,
    )


def normalize(text: str, data: Path) -> str:
    return text.replace(str(data), "<DATA>").replace(str(data.resolve()), "<DATA>")


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for rel_dir in ("shared/inbox", "animas/alice/activity_log", "animas/bob/activity_log"):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[str(path.relative_to(data))] = normalize(path.read_text(encoding="utf-8"), data)
    return out


def board_dump(data: Path) -> str:
    db_path = data / "shared" / "taskboard.sqlite3"
    if not db_path.exists():
        return ""
    conn = sqlite3.connect(db_path)
    try:
        text = "\n".join(conn.iterdump())
    finally:
        conn.close()
    return normalize(text, data)


def set_clock(dt: datetime) -> None:
    CLOCK["now"] = dt


def install_clock_patches() -> None:
    messenger_mod.now_local = lambda: CLOCK["now"]
    schemas.now_local = lambda: CLOCK["now"]
    schemas.Message.model_fields["id"].default_factory = (
        lambda: CLOCK["now"].strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CLOCK["now"]
    schemas.Message.model_rebuild(force=True)
    activity_logger.now_iso = lambda: CLOCK["now"].isoformat()
    activity_logger.now_local = lambda: CLOCK["now"]
    time_utils.now_local = lambda: CLOCK["now"]
    board_tasks_mod.now_iso = lambda: CLOCK["now"].isoformat()

    class FakeDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return CLOCK["now"].astimezone(tz) if tz is not None else CLOCK["now"]

    handler_delegation.datetime = FakeDateTime
    fake_uuid = types.SimpleNamespace()
    fake_uuid.uuid4 = lambda: types.SimpleNamespace(hex="d00000000001")
    handler_delegation.uuid = fake_uuid


def make_handler(data: Path) -> ToolHandler:
    memory = MagicMock(spec=MemoryManager)
    memory.read_permissions.return_value = ""
    shared = data / "shared"
    handler = ToolHandler(
        anima_dir=data / "animas" / "alice",
        memory=memory,
        messenger=Messenger(shared, "alice"),
        tool_registry=[],
    )
    ctx = RuntimeSessionContext(
        request_id="req-1",
        session_type="inbox",
        thread_id="default",
        trigger="",
        tool_session_id="toolsess1",
        origin="",
        origin_chain=(),
    )
    handler.bind_runtime_session(ctx)
    handler.set_active_session_type("inbox")
    handler._log_tool_activity = lambda *args, **kwargs: None
    handler._log_tool_result_activity = lambda *args, **kwargs: None
    return handler


def call(name: str, data: Path, when: datetime, args: dict):
    set_clock(when)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    handler = make_handler(data)
    return handler.handle(name, args)


def route_endpoints():
    from server.routes.internal import create_internal_router

    router = create_internal_router()

    def walk(routes):
        for route in routes:
            if hasattr(route, "path"):
                yield route
            elif hasattr(route, "original_router"):
                yield from walk(route.original_router.routes)
            elif hasattr(route, "router"):
                yield from walk(route.router.routes)

    return {route.path: route.endpoint for route in walk(router.routes)}


def fake_request(path: str):
    from starlette.requests import Request

    request = Request(
        {
            "type": "http",
            "method": "GET",
            "path": path,
            "headers": [],
            "query_string": b"",
            "server": ("test", 80),
            "client": ("test", 1),
            "scheme": "http",
            "app": None,
            "root_path": "",
        }
    )
    request.state.internal_caller = None
    return request


def normalize_host_times(value):
    if isinstance(value, dict):
        return {
            key: "<NOW>" if key in ("ts", "updated_at") else normalize_host_times(item)
            for key, item in value.items()
        }
    if isinstance(value, list):
        return [normalize_host_times(item) for item in value]
    return value


def norm_response(value) -> dict:
    if hasattr(value, "status_code") and hasattr(value, "body"):
        body = json.loads(bytes(value.body).decode("utf-8"))
        return {"status": value.status_code, "body": normalize_host_times(body)}
    return {"status": 200, "body": normalize_host_times(value)}


def host_cases(root: Path, seed: Path) -> dict:
    from server.routes.internal import (
        DelegateTaskPersistRequest,
        SubmitTasksPersistRequest,
        UpdateTaskPersistRequest,
    )

    endpoints = route_endpoints()
    expected: dict = {}

    def fresh(name: str) -> Path:
        dest = root / f"_host_{name}"
        if dest.exists():
            shutil.rmtree(dest)
        shutil.copytree(seed, dest)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(dest)
        return dest

    # GET /internal/tasks success + invalid anima error.
    data = fresh("tasks")
    expected["internal_tasks_ok"] = norm_response(
        asyncio.run(
            endpoints["/internal/tasks"](
                anima_name="alice",
                request=fake_request("/internal/tasks"),
                include_archived=False,
                task_id=None,
                task_ids=None,
            )
        )
    )
    expected["internal_tasks_error"] = norm_response(
        asyncio.run(
            endpoints["/internal/tasks"](
                anima_name="../bad",
                request=fake_request("/internal/tasks"),
                include_archived=False,
                task_id=None,
                task_ids=None,
            )
        )
    )
    shutil.rmtree(data)

    # POST /internal/submit-tasks success + missing dependency 422.
    data = fresh("submit")
    payload = {
        "anima_name": "alice",
        "tasks": [
            {
                "task_id": "host-s-1",
                "title": "Host submitted",
                "description": "Host submit body",
                "submitted_at": BASE.isoformat(),
            }
        ],
        "source": "anima",
        "meta": {"batch_id": "hostbatch"},
    }
    expected["internal_submit_ok"] = norm_response(
        asyncio.run(
            endpoints["/internal/submit-tasks"](
                SubmitTasksPersistRequest(**payload), fake_request("/internal/submit-tasks")
            )
        )
    )
    bad = {
        "anima_name": "alice",
        "tasks": [
            {
                "task_id": "host-bad-1",
                "title": "Depends missing",
                "description": "Missing dependency",
                "depends_on": ["ghost"],
                "submitted_at": BASE.isoformat(),
            }
        ],
        "source": "anima",
        "meta": {},
    }
    expected["internal_submit_error"] = norm_response(
        asyncio.run(
            endpoints["/internal/submit-tasks"](
                SubmitTasksPersistRequest(**bad), fake_request("/internal/submit-tasks")
            )
        )
    )
    shutil.rmtree(data)

    # POST /internal/delegate-task success (fixed execution_input timestamp) + missing target 404.
    data = fresh("delegate")
    execution = task_desc(
        "host-d-1",
        "Host delegate",
        "Delegate body",
        submitted_by="alice",
        reply_to="alice",
        source="delegation",
    )
    body = {
        "delegator": "alice",
        "target": "bob",
        "instruction": "Delegate body",
        "summary": "Host delegate",
        "sub_task_id": "host-d-1",
        "tracking_task_id": "host-d-1",
        "workspace": "",
        "acceptance_criteria": [],
        "model": "",
        "subject": "",
        "version": "",
        "execution_input": execution,
    }
    expected["internal_delegate_ok"] = norm_response(
        asyncio.run(
            endpoints["/internal/delegate-task"](
                DelegateTaskPersistRequest(**body), fake_request("/internal/delegate-task")
            )
        )
    )
    missing = dict(body)
    missing["target"] = "ghost"
    missing["execution_input"] = None
    expected["internal_delegate_error"] = norm_response(
        asyncio.run(
            endpoints["/internal/delegate-task"](
                DelegateTaskPersistRequest(**missing), fake_request("/internal/delegate-task")
            )
        )
    )
    shutil.rmtree(data)

    # POST /internal/update-task success + invalid (missing status) 400.
    data = fresh("update")
    done_meta = {
        "completed_by": "agent_declaration",
        "declared_at": BASE.isoformat(),
        "result_note": "Host finished",
    }
    update = {
        "anima_name": "alice",
        "task_id": "t-own",
        "status": "done",
        "summary": "Host finished",
        "meta": done_meta,
    }
    expected["internal_update_ok"] = norm_response(
        asyncio.run(
            endpoints["/internal/update-task"](
                UpdateTaskPersistRequest(**update), fake_request("/internal/update-task")
            )
        )
    )
    bad_update = {
        "anima_name": "alice",
        "task_id": "t-own",
        "status": None,
        "meta": {},
    }
    expected["internal_update_error"] = norm_response(
        asyncio.run(
            endpoints["/internal/update-task"](
                UpdateTaskPersistRequest(**bad_update), fake_request("/internal/update-task")
            )
        )
    )
    shutil.rmtree(data)

    return expected


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_tasks.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed/data"
    data = root / "data"
    for path in (seed, data):
        if path.exists():
            shutil.rmtree(path)
    seed.mkdir(parents=True)
    data.mkdir(parents=True)
    write_base(seed)
    write_base(data)
    install_clock_patches()
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    seed_tasks(seed)
    # Runtime suite starts from a fresh copy of the seeded database.
    shutil.copytree(seed, data, dirs_exist_ok=True)

    results: dict = {}

    # 1. list_tasks active success.
    results["list_active"] = call("list_tasks", data, BASE + timedelta(minutes=1), {})
    # 2. list_tasks invalid ids error.
    results["list_invalid_ids"] = call(
        "list_tasks", data, BASE + timedelta(minutes=1, seconds=10), {"task_ids": []}
    )
    # 3. update_task success: mark owned task done.
    results["update_done"] = call(
        "update_task",
        data,
        BASE + timedelta(minutes=2),
        {"task_id": "t-own", "status": "done", "summary": "Finished owned"},
    )
    # 4. update_task unknown task.
    results["update_unknown"] = call(
        "update_task",
        data,
        BASE + timedelta(minutes=2, seconds=10),
        {"task_id": "ghost", "status": "done"},
    )
    # 5. update_task invalid status.
    results["update_invalid_status"] = call(
        "update_task",
        data,
        BASE + timedelta(minutes=2, seconds=20),
        {"task_id": "t-other", "status": "blocked"},
    )
    # 6. submit_tasks success.
    results["submit_ok"] = call(
        "submit_tasks",
        data,
        BASE + timedelta(minutes=3),
        {
            "batch_id": "batch-1",
            "tasks": [
                {
                    "task_id": "s-1",
                    "title": "Submitted one",
                    "description": "Submitted body",
                }
            ],
        },
    )
    # 7. submit_tasks missing dependency.
    results["submit_missing_dep"] = call(
        "submit_tasks",
        data,
        BASE + timedelta(minutes=3, seconds=10),
        {
            "batch_id": "batch-bad",
            "tasks": [
                {
                    "task_id": "s-2",
                    "title": "Missing dep",
                    "description": "Depends on ghost",
                    "depends_on": ["ghost"],
                }
            ],
        },
    )
    # 8. delegate_task success (alice -> direct subordinate bob).
    results["delegate_ok"] = call(
        "delegate_task",
        data,
        BASE + timedelta(minutes=4),
        {
            "name": "bob",
            "instruction": "Please inspect the report",
            "summary": "Inspect report",
            "acceptance_criteria": ["note findings"],
        },
    )
    # 9. delegate_task non-subordinate error (carol reports to boss).
    results["delegate_non_subordinate"] = call(
        "delegate_task",
        data,
        BASE + timedelta(minutes=4, seconds=10),
        {"name": "carol", "instruction": "Not my subordinate"},
    )
    # 10. update_task wrong owner via delegated alias with scope note.
    results["update_wrong_owner"] = call(
        "update_task",
        data,
        BASE + timedelta(minutes=5),
        {"task_id": "d00000000001", "status": "done", "scope_note": "check scope"},
    )
    # 11. list_tasks detail after mutations.
    results["list_detail"] = call(
        "list_tasks",
        data,
        BASE + timedelta(minutes=5, seconds=10),
        {"task_id": "s-1", "detail": True},
    )
    # 12. task_tracker active delegates.
    results["task_tracker_active"] = call(
        "task_tracker", data, BASE + timedelta(minutes=6), {}
    )
    # 13. task_tracker no matches on completed filter.
    results["task_tracker_empty"] = call(
        "task_tracker", data, BASE + timedelta(minutes=6, seconds=10), {"status": "completed"}
    )

    write_json(root / "expected.json", results)
    write_json(
        root / "host_expected.json",
        host_cases(root, seed),
    )
    write_json(
        root / "snapshot.json",
        {
            "board_dump": board_dump(data),
            "files": snapshot(data),
        },
    )
    if data.exists():
        shutil.rmtree(data)
    # *.sqlite3 is gitignored: keep the seeded board as an SQL dump the tests restore.
    seed_db = seed / "shared" / "taskboard.sqlite3"
    conn = sqlite3.connect(seed_db)
    try:
        dump = "\n".join(conn.iterdump()) + "\n"
    finally:
        conn.close()
    (seed / "shared" / "taskboard.sql").write_text(dump, encoding="utf-8")
    seed_db.unlink()


if __name__ == "__main__":
    main()
