#!/usr/bin/env python3
"""Generate golden cases for the seven v1 /api/internal routes.

Builds v1's FastAPI internal router in-process with deterministic auth, frozen
time, and recorded runtime hooks. Run from the internal checkout:

  PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/internal_api_w2a.py tests/fixtures/rt/internal_api_w2a/golden
"""
from __future__ import annotations

import datetime as _dt
import json
import os
import shutil
import sqlite3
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

# v1 imports happen after the datetime patch so module-level `from datetime import datetime` sees it.
from fastapi import FastAPI  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402
import core.config.io as config_io  # noqa: E402
import core.platform.atomic_io as atomic_io  # noqa: E402
import core.schemas as schemas  # noqa: E402
import core.tasks.board.notices as notices  # noqa: E402
import core.tasks.board.tasks as board_tasks  # noqa: E402
import core.tasks.dispatch as dispatch  # noqa: E402
import core.time_utils as time_utils  # noqa: E402
import server.routes.internal as internal_routes  # noqa: E402
from server.internal_auth import InternalAuth  # noqa: E402

SECRET = bytes(range(32))
AUTH = InternalAuth(SECRET)
AUTH_HEADER = "X-AnimaWorks-Internal-Auth"
PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)
CONFIG_BASE = {
    "locale": "ja",
    "server": {"internal_api_auth": "enforce"},
    "animas": {
        "boss": {},
        "alice": {"supervisor": "boss"},
        "bob": {"supervisor": "alice"},
        "carol": {"supervisor": "boss"},
    },
}
WAKE: list[list[str]] | None = None


def write_json(path: Path, value, indent=2) -> None:
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_base(base: Path) -> None:
    write_json(base / "config.json", CONFIG_BASE)
    for name in CONFIG_BASE["animas"]:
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
        "submitted_at": BASE.isoformat(),
        "reply_to": "alice",
        "source": "anima",
        "working_directory": "",
        "model": "",
        "subject": "",
        "version": "",
        **extra,
    }


def install_clock() -> None:
    time_utils.now_local = lambda: CLOCK["now"]
    time_utils.now_iso = lambda: CLOCK["now"].isoformat()
    schemas.now_local = lambda: CLOCK["now"]


def install_hooks() -> None:
    install_clock()
    board_tasks.now_iso = lambda: CLOCK["now"].isoformat()

    orig_atomic = atomic_io.atomic_write_text

    def atomic_write_text(path, text, *args, **kwargs):
        existed = Path(path).exists()
        result = orig_atomic(path, text, *args, **kwargs)
        if WAKE is not None and not existed:
            p = Path(path)
            if len(p.parts) >= 2 and p.parent.parent.name == "inbox":
                WAKE.append([p.parent.name, "inbox"])
        return result

    atomic_io.atomic_write_text = atomic_write_text

    orig_publish_tasks = dispatch.publish_tasks

    def publish_tasks(anima_dir, payloads, *args, **kwargs):
        result = orig_publish_tasks(anima_dir, payloads, *args, **kwargs)
        if WAKE is not None and any(not task.get("waiting_for") for task in payloads):
            WAKE.append([Path(anima_dir).name, "tasks_submitted"])
        return result

    dispatch.publish_tasks = publish_tasks

    orig_publish_delegation = dispatch.publish_delegation

    def publish_delegation(target_dir, payload, *args, **kwargs):
        result = orig_publish_delegation(target_dir, payload, *args, **kwargs)
        if WAKE is not None:
            WAKE.append([Path(target_dir).name, "delegate_task"])
        return result

    dispatch.publish_delegation = publish_delegation

    orig_emit = internal_routes.emit

    async def emit(request, event_type, data):
        await orig_emit(request, event_type, data)
        if WAKE is not None and event_type == "anima.interaction":
            WAKE.append([data["to_person"], "message"])

    internal_routes.emit = emit


def sqlite_rows(data: Path) -> list[dict]:
    db = data / "shared" / "taskboard.sqlite3"
    if not db.exists():
        return []
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    tables = [
        r[0]
        for r in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
        )
    ]
    rows = []
    for table in tables:
        for row in conn.execute(f'SELECT * FROM "{table}"'):
            value = {key: row[key] for key in row.keys()}
            rows.append({"table": table, "row": value})
    conn.close()
    rows.sort(key=lambda item: (item["table"], json.dumps(item["row"], sort_keys=True)))
    return rows


def snapshot_files(data: Path) -> dict[str, str]:
    out = {}
    for relative in [
        "shared/inbox",
        "shared/task_notices",
        "animas/alice/activity_log",
        "animas/bob/activity_log",
        "animas/carol/activity_log",
        "animas/boss/activity_log",
    ]:
        root = data / relative
        if not root.exists():
            continue
        for path in sorted(root.rglob("*")):
            if path.is_file():
                rel = path.relative_to(data).as_posix()
                out[rel] = path.read_text(encoding="utf-8")
    return out


def board_sql(data: Path) -> str:
    db = data / "shared" / "taskboard.sqlite3"
    conn = sqlite3.connect(db)
    text = "\n".join(conn.iterdump()) + "\n"
    conn.close()
    return text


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


def main() -> None:
    global WAKE
    if len(sys.argv) != 2:
        raise SystemExit("usage: internal_api_w2a.py <fixture-dir>")
    root = Path(sys.argv[1])
    if root.resolve().name != "golden" or root.resolve().parent.name != "internal_api_w2a":
        raise SystemExit("refusing: <fixture-dir> must be .../internal_api_w2a/golden")
    temp_root = Path(tempfile.mkdtemp(prefix="anima-golden-w2a-")).resolve()
    try:
        seed_temp = temp_root / "seed"
        seed_temp.mkdir(parents=True)
        write_base(seed_temp)
        install_hooks()
        os.environ["ANIMAWORKS_DATA_DIR"] = str(seed_temp)
        config_io.invalidate_cache()
        CLOCK["now"] = BASE
        animas = seed_temp / "animas"
        dispatch.publish_tasks(
            animas / "alice",
            [
                task_desc("t-own", "Owned task", "Owned task body"),
                task_desc("t-other", "Other task", "Other task body"),
            ],
            source="anima",
            meta={},
            host_fallback=False,
        )
        delegated = task_desc(
            "bobs-task",
            "Delegated work",
            "Delegated body",
            source="delegation",
            reply_to="alice",
            relay_chain=["alice"],
            subject="seed-subject",
            version="v1",
        )
        dispatch.publish_delegation(
            animas / "bob",
            delegated,
            delegator="alice",
            tracking_task_id="d00000000001",
            host_fallback=False,
        )
        from core.tasks.queue import TaskQueueManager

        TaskQueueManager(animas / "bob").store.alias("bob", "foreign-1", "alice", "t-own")

        seed_out = root / "seed" / "data"
        if seed_out.exists():
            shutil.rmtree(seed_out)
        seed_out.mkdir(parents=True)
        shutil.copytree(seed_temp / "animas", seed_out / "animas")
        shutil.copytree(seed_temp / "shared", seed_out / "shared")
        write_json(seed_out / "config.json", CONFIG_BASE)
        (seed_out / "shared" / "taskboard.sql").write_text(board_sql(seed_temp), encoding="utf-8")
        (seed_out / "shared" / "taskboard.sqlite3").unlink()

        app = FastAPI()
        app.state.internal_auth = AUTH
        app.state.ws_manager = None

        app.include_router(internal_routes.create_internal_router(), prefix="/api")
        client = TestClient(app)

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
            setup_files: dict[str, str] | None = None,
            setup_config: dict | None = None,
        ) -> None:
            global WAKE
            data = fresh_data(name)
            config = json.loads(json.dumps(CONFIG_BASE))
            config["server"]["internal_api_auth"] = mode
            if setup_config:
                setup_config(config)
            write_json(data / "config.json", config)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
            config_io.invalidate_cache()
            for rel, content in (setup_files or {}).items():
                target = data / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
            CLOCK["now"] = BASE
            WAKE = []
            headers = header_for(caller, raw_header)
            full_path = request_path(path, query)
            if method == "GET":
                response = client.get(full_path, headers=headers)
            else:
                response = client.post(full_path, headers=headers, json=body)
            recorded = WAKE
            WAKE = None
            try:
                response_json = response.json()
            except Exception:
                response_json = response.text
            cases.append(
                {
                    "name": name,
                    "method": method,
                    "path": full_path,
                    "headers": headers,
                    "auth_mode": mode,
                    "prelude_files": setup_files or {},
                    "body": body,
                    "status": response.status_code,
                    "json": response_json,
                    "wake": recorded,
                    "rows": sqlite_rows(data),
                    "files": snapshot_files(data),
                }
            )

        # ---- message-sent ----
        ok_body = {"from_person": "alice", "to_person": "bob", "content": "hello", "message_id": "m1"}
        case("message_sent_ok", "POST", "/api/internal/message-sent", caller="alice", body=ok_body)
        case("message_sent_operator", "POST", "/api/internal/message-sent", caller="operator", body=ok_body)
        case("message_sent_auth_missing", "POST", "/api/internal/message-sent", body=ok_body)
        case("message_sent_log_missing", "POST", "/api/internal/message-sent", mode="log", body=ok_body)
        case("message_sent_off_missing", "POST", "/api/internal/message-sent", mode="off", body=ok_body)
        case(
            "message_sent_self_mismatch",
            "POST",
            "/api/internal/message-sent",
            caller="alice",
            body={"from_person": "bob", "to_person": "carol"},
        )
        case(
            "message_sent_log_mismatch",
            "POST",
            "/api/internal/message-sent",
            caller="alice",
            mode="log",
            body={"from_person": "bob", "to_person": "carol"},
        )
        case(
            "message_sent_invalid_model",
            "POST",
            "/api/internal/message-sent",
            caller="alice",
            body={"to_person": "bob"},
        )

        # ---- send-message ----
        def message(**extra):
            value = {
                "id": "msg-1",
                "from_person": "alice",
                "to_person": "bob",
                "type": "message",
                "content": "hello bob",
                "attachments": [],
                "intent": "",
                "timestamp": "2026-01-02T03:04:05.123456+09:00",
                "source": "anima",
                "source_message_id": "",
                "external_user_id": "",
                "external_channel_id": "",
                "external_thread_ts": "",
                "origin_chain": [],
                "meta": {},
            }
            value.update(extra)
            return value

        case("send_message_ok", "POST", "/api/internal/send-message", caller="alice", body={"message": message()})
        case(
            "send_message_minimal_fields",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": {"id": "msg-min", "from_person": "alice", "to_person": "bob", "content": "minimal"}},
        )
        case(
            "send_message_reordered_with_unknown_field",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": dict(reversed(list(message(id="msg-rev", unknown_field=1).items())))},
        )
        case(
            "send_message_processed_skip",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": message(id="msg-2")},
            setup_files={"shared/inbox/bob/processed/msg-2.json": "{}\n"},
        )
        case(
            "send_message_invalid_message",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": message(content=123)},
        )
        case(
            "send_message_invalid_sender",
            "POST",
            "/api/internal/send-message",
            caller="operator",
            body={"message": message(from_person="../bad")},
        )
        case(
            "send_message_invalid_recipient",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": message(to_person="bad.name")},
        )
        case(
            "send_message_invalid_id",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": message(id="../escape")},
        )
        case(
            "send_message_self_mismatch",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={"message": message(from_person="bob")},
        )
        case(
            "send_message_auth_missing",
            "POST",
            "/api/internal/send-message",
            body={"message": message()},
        )
        case(
            "send_message_invalid_model",
            "POST",
            "/api/internal/send-message",
            caller="alice",
            body={},
        )
        case(
            "send_message_log_missing",
            "POST",
            "/api/internal/send-message",
            mode="log",
            body={"message": message(id="msg-log")},
        )

        # ---- GET tasks ----
        case("tasks_ok", "GET", "/api/internal/tasks", caller="alice", query=[("anima_name", "alice")])
        case(
            "tasks_self_mismatch",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[("anima_name", "carol")],
        )
        case(
            "tasks_descendant",
            "GET",
            "/api/internal/tasks",
            caller="boss",
            query=[("anima_name", "bob")],
        )
        case(
            "tasks_log_mismatch",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            mode="log",
            query=[("anima_name", "carol")],
        )
        case(
            "tasks_invalid_anima",
            "GET",
            "/api/internal/tasks",
            caller="operator",
            query=[("anima_name", "../bad")],
        )
        case(
            "tasks_missing_dir",
            "GET",
            "/api/internal/tasks",
            caller="operator",
            query=[("anima_name", "ghost")],
        )
        case(
            "tasks_task_id",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[("anima_name", "alice"), ("task_id", "t-own")],
        )
        case(
            "tasks_task_ids",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[("anima_name", "alice"), ("task_ids", "t-own"), ("task_ids", "t-other")],
        )
        case(
            "tasks_missing_query",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[],
        )
        case(
            "tasks_bad_bool",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[("anima_name", "alice"), ("include_archived", "maybe")],
        )
        case(
            "tasks_too_many_ids",
            "GET",
            "/api/internal/tasks",
            caller="alice",
            query=[("anima_name", "alice")] + [("task_ids", f"t-{i}") for i in range(51)],
        )
        case("tasks_auth_missing", "GET", "/api/internal/tasks", query=[("anima_name", "alice")])

        # ---- submit-tasks ----
        submit_task = task_desc("s-1", "Submitted", "Submitted body")
        submit_body = {
            "anima_name": "alice",
            "tasks": [submit_task],
            "source": "anima",
            "meta": {"batch_id": "batch-1"},
        }
        case("submit_ok", "POST", "/api/internal/submit-tasks", caller="alice", body=submit_body)
        waiting_task = task_desc(
            "s-wait",
            "Waiting",
            "Waiting body",
            waiting_for={"kind": "time", "until": "2030-01-01T00:00:00+09:00"},
        )
        case(
            "submit_waiting_no_wake",
            "POST",
            "/api/internal/submit-tasks",
            caller="alice",
            body={"anima_name": "alice", "tasks": [waiting_task]},
        )
        case(
            "submit_self_mismatch",
            "POST",
            "/api/internal/submit-tasks",
            caller="alice",
            body={"anima_name": "bob", "tasks": [submit_task]},
        )
        case(
            "submit_invalid_anima",
            "POST",
            "/api/internal/submit-tasks",
            caller="operator",
            body={"anima_name": "../bad", "tasks": [submit_task]},
        )
        case(
            "submit_missing_dir",
            "POST",
            "/api/internal/submit-tasks",
            caller="operator",
            body={"anima_name": "ghost", "tasks": [submit_task]},
        )
        bad_dep = task_desc("s-bad", "Bad dep", "Depends on missing", depends_on=["ghost"])
        case(
            "submit_missing_dependency",
            "POST",
            "/api/internal/submit-tasks",
            caller="alice",
            body={"anima_name": "alice", "tasks": [bad_dep]},
        )
        case(
            "submit_invalid_source",
            "POST",
            "/api/internal/submit-tasks",
            caller="alice",
            body={"anima_name": "alice", "tasks": [submit_task], "source": "robot"},
        )
        case(
            "submit_invalid_model",
            "POST",
            "/api/internal/submit-tasks",
            caller="alice",
            body={"anima_name": "alice"},
        )
        case(
            "submit_log_missing",
            "POST",
            "/api/internal/submit-tasks",
            mode="log",
            body=submit_body,
        )
        case("submit_auth_missing", "POST", "/api/internal/submit-tasks", body=submit_body)

        # ---- delegate-task ----
        delegate_body = {
            "delegator": "alice",
            "target": "bob",
            "instruction": "Do the thing",
            "summary": "Delegate thing",
            "sub_task_id": "sub-1",
            "tracking_task_id": "track-1",
            "workspace": "",
            "acceptance_criteria": [],
            "model": "",
            "subject": "",
            "version": "",
            "execution_input": None,
        }
        case("delegate_ok", "POST", "/api/internal/delegate-task", caller="alice", body=delegate_body)
        non_sub = dict(delegate_body, target="carol", sub_task_id="sub-2", tracking_task_id="track-2")
        case(
            "delegate_not_subordinate",
            "POST",
            "/api/internal/delegate-task",
            caller="alice",
            body=non_sub,
        )
        case(
            "delegate_self_mismatch",
            "POST",
            "/api/internal/delegate-task",
            caller="alice",
            body=dict(delegate_body, delegator="bob", target="carol"),
        )
        case(
            "delegate_invalid_name",
            "POST",
            "/api/internal/delegate-task",
            caller="operator",
            body=dict(delegate_body, delegator="../bad"),
        )
        case(
            "delegate_missing_dir",
            "POST",
            "/api/internal/delegate-task",
            caller="operator",
            body=dict(delegate_body, target="ghost"),
        )
        bad_input = task_desc("sub-x", "Input", "Input body")
        case(
            "delegate_execution_input_mismatch",
            "POST",
            "/api/internal/delegate-task",
            caller="alice",
            body=dict(delegate_body, sub_task_id="sub-3", tracking_task_id="track-3", execution_input=bad_input),
        )
        case(
            "delegate_invalid_model",
            "POST",
            "/api/internal/delegate-task",
            caller="alice",
            body={"delegator": "alice", "target": "bob"},
        )
        case("delegate_auth_missing", "POST", "/api/internal/delegate-task", body=delegate_body)
        case(
            "delegate_log_not_subordinate",
            "POST",
            "/api/internal/delegate-task",
            caller="alice",
            mode="log",
            body=non_sub,
        )

        # ---- task-board-action ----
        case(
            "board_note_ok",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "alice", "action": "note", "task_id": "t-own", "text": "hello note"},
        )
        case(
            "board_self_mismatch",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "bob", "action": "note", "task_id": "t-own", "text": "x"},
        )
        case(
            "board_human_from_anima",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "human", "action": "claim", "task_id": "t-own", "ttl_seconds": 60},
        )
        case(
            "board_human_ok",
            "POST",
            "/api/internal/task-board-action",
            caller="operator",
            body={"actor": "human", "action": "claim", "task_id": "t-own", "ttl_seconds": 60},
        )
        case(
            "board_invalid_actor",
            "POST",
            "/api/internal/task-board-action",
            caller="operator",
            body={"actor": "../bad", "action": "note", "task_id": "t-own", "text": "x"},
        )
        case(
            "board_unknown_task",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "alice", "action": "note", "task_id": "ghost", "text": "x"},
        )
        case(
            "board_ttl_zero",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "alice", "action": "claim", "task_id": "t-own", "ttl_seconds": 0},
        )
        case(
            "board_invalid_action",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            body={"actor": "alice", "action": "unknown", "task_id": "t-own"},
        )
        case(
            "board_log_mismatch",
            "POST",
            "/api/internal/task-board-action",
            caller="alice",
            mode="log",
            body={"actor": "bob", "action": "note", "task_id": "t-own", "text": "x"},
        )
        case(
            "board_auth_missing",
            "POST",
            "/api/internal/task-board-action",
            body={"actor": "alice", "action": "note", "task_id": "t-own", "text": "x"},
        )

        # ---- update-task ----
        case(
            "update_done_ok",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            body={
                "anima_name": "alice",
                "task_id": "t-own",
                "status": "done",
                "summary": "Finished",
                "meta": {"completed_by": "agent_declaration", "result_note": "Finished"},
            },
        )
        case(
            "update_missing_task",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            body={"anima_name": "alice", "task_id": "ghost", "status": "done"},
        )
        case(
            "update_invalid_args",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            body={"anima_name": "alice", "task_id": "t-own", "status": None, "meta": {}},
        )
        case(
            "update_owned_by_other",
            "POST",
            "/api/internal/update-task",
            caller="bob",
            body={
                "anima_name": "bob",
                "task_id": "foreign-1",
                "status": None,
                "scope_note": "check scope",
            },
        )
        case(
            "update_self_mismatch",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            body={"anima_name": "bob", "task_id": "t-own", "status": "done"},
        )
        case(
            "update_invalid_anima",
            "POST",
            "/api/internal/update-task",
            caller="operator",
            body={"anima_name": "../bad", "task_id": "t-own", "status": "done"},
        )
        case(
            "update_missing_dir",
            "POST",
            "/api/internal/update-task",
            caller="operator",
            body={"anima_name": "ghost", "task_id": "t-own", "status": "done"},
        )
        case(
            "update_invalid_status",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            body={"anima_name": "alice", "task_id": "t-own", "status": "blocked"},
        )
        case(
            "update_log_mismatch",
            "POST",
            "/api/internal/update-task",
            caller="alice",
            mode="log",
            body={"anima_name": "bob", "task_id": "bobs-task", "status": "done"},
        )
        case(
            "update_auth_missing",
            "POST",
            "/api/internal/update-task",
            body={"anima_name": "alice", "task_id": "t-own", "status": "done"},
        )

        client.close()
        write_json(root / "expected.json", {"seed_auth_secret_hex": SECRET.hex(), "cases": cases})
    finally:
        shutil.rmtree(temp_root)


if __name__ == "__main__":
    main()
