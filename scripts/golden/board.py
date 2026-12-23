#!/usr/bin/env python3
"""Generate differential golden fixtures from v1 TaskStore.

The script runs the v1 Python implementation against a fresh synthetic data
directory, with patched clock/token generators and a scripted scenario covering
the v1 TaskStore surface.  It writes one normalized snapshot per step to
``tests/fixtures/rt/board/golden/``.  The Rust test in
``src/rt/board/tests_golden.rs`` replays the same actions through ``Board`` and
compares each snapshot.

Run from the v2 repo with the v1 repo present (override with
``ANIMAWORKS_V1_ROOT``):

    ANIMAWORKS_V1_ROOT=/Users/user/dev/animaworks \
      /Users/user/dev/animaworks/.venv/bin/python scripts/golden/board.py
"""
from __future__ import annotations

import json
import os
import sys
import tempfile
import types
from contextlib import nullcontext
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve()
OUT = HERE.parents[2] / "tests" / "fixtures" / "rt" / "board" / "golden"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

TABLES = [
    "tasks",
    "task_attempts",
    "task_aliases",
    "task_imports",
    "task_wakeups",
    "task_waits",
    "task_claim_control",
    "task_leases",
    "task_delegation_keys",
]
JSON_COLUMNS = {
    "tasks": ["entry_json", "input_json"],
    "task_attempts": ["identity_json"],
    "task_imports": ["report_json"],
}

DATA = Path(tempfile.mkdtemp(prefix="animaworks-board-golden-"))
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)
(DATA / "shared").mkdir(parents=True, exist_ok=True)
(DATA / "animas" / "alpha").mkdir(parents=True, exist_ok=True)
(DATA / "animas" / "beta").mkdir(parents=True, exist_ok=True)
(DATA / "jobs").mkdir(parents=True, exist_ok=True)

from core.activity import logger as activity_logger  # noqa: E402
from core.schemas import TaskEntry  # noqa: E402
from core.tasks.board import tasks as tasks_mod  # noqa: E402
from core.tasks.board.tasks import TaskStore, attempt_scope  # noqa: E402
from core.tasks.board import view as view_mod  # noqa: E402

RealDateTime = datetime


class FakeDateTime(RealDateTime):
    current = RealDateTime(2026, 12, 19, 9, 0, tzinfo=timezone.utc)

    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return cls.current.replace(tzinfo=None)
        return cls.current.astimezone(tz)

    @classmethod
    def fromisoformat(cls, value):
        return RealDateTime.fromisoformat(value)


class FakeUUID:
    def __init__(self, n: int):
        self.hex = f"{n:032x}"


def fake_now_iso() -> str:
    return FakeDateTime.current.isoformat()


TOKEN_COUNTER = [0]


def fake_uuid4() -> FakeUUID:
    n = TOKEN_COUNTER[0]
    TOKEN_COUNTER[0] += 1
    return FakeUUID(n)


tasks_mod.datetime = FakeDateTime
tasks_mod.now_iso = fake_now_iso
tasks_mod.uuid = types.SimpleNamespace(uuid4=fake_uuid4)
activity_logger.now_iso = fake_now_iso

OUT.mkdir(parents=True, exist_ok=True)
for stale in OUT.glob("step_*.json"):
    stale.unlink()

STORE = TaskStore(DATA / "shared" / "taskboard.sqlite3")


def set_clock(clock: str) -> None:
    FakeDateTime.current = RealDateTime.fromisoformat(clock)


def normalize_json_value(value):
    if isinstance(value, dict):
        return {str(k): normalize_json_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set)):
        return [normalize_json_value(v) for v in value]
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, FakeUUID):
        return value.hex
    if isinstance(value, RealDateTime):
        return value.isoformat()
    return value


def normalize_rows(rows):
    return [normalize_json_value(dict(row)) for row in rows]


def normalize_data_path(value):
    data_text = str(DATA)
    if isinstance(value, str):
        return value.replace(data_text, "<DATA>")
    if isinstance(value, dict):
        return {k: normalize_data_path(v) for k, v in value.items()}
    if isinstance(value, list):
        return [normalize_data_path(v) for v in value]
    return value


def dump_tables() -> dict:
    import sqlite3

    conn = sqlite3.connect(STORE.db_path)
    conn.row_factory = sqlite3.Row
    try:
        out = {}
        for table in TABLES:
            rows = []
            for row in conn.execute(f"SELECT * FROM {table}"):
                item = dict(row)
                for column in JSON_COLUMNS.get(table, []):
                    if item.get(column):
                        item[column] = json.loads(item[column])
                rows.append(normalize_json_value(item))
            rows.sort(key=lambda r: json.dumps(r, sort_keys=True, ensure_ascii=False))
            out[table] = rows
        return normalize_data_path(out)
    finally:
        conn.close()


def dump_activity() -> dict:
    out = {}
    animas = DATA / "animas"
    if animas.exists():
        for path in sorted(animas.glob("*/activity_log/*.jsonl")):
            rel = path.relative_to(DATA).as_posix()
            out[rel] = path.read_text(encoding="utf-8")
    return out


def dump_files() -> dict:
    out = {}
    anima_dir = DATA / "animas" / "alpha"
    paths = []
    queue = anima_dir / "state" / "task_queue.jsonl"
    if queue.exists():
        paths.append(queue)
    pending = anima_dir / "state" / "pending"
    if pending.exists():
        paths.extend(sorted(pending.glob("*.json")))
    export_inputs = anima_dir / "state" / "task_inputs_export.json"
    if export_inputs.exists():
        paths.append(export_inputs)
    for path in paths:
        out[path.relative_to(DATA).as_posix()] = path.read_text(encoding="utf-8")
    return out


def entry_obj(task_id: str, *, source: str = "human", status: str = "pending",
              instruction: str = "", summary: str = "", meta: dict | None = None,
              assignee: str = "alpha", ts: str = "2026-12-19T09:00:00+00:00",
              updated_at: str = "2026-12-19T09:00:00+00:00") -> dict:
    return {
        "task_id": task_id,
        "ts": ts,
        "source": source,
        "original_instruction": instruction or f"do {task_id}",
        "assignee": assignee,
        "status": status,
        "summary": summary or f"summary {task_id}",
        "relay_chain": [],
        "updated_at": updated_at,
        "meta": meta or {},
    }


def action(method: str, *, expect_error: bool = False, **args) -> dict:
    if method == "submit":
        payload = args.get("payload", {})
        args["payload"] = {"task_id": args["entry"]["task_id"], **payload}
    if method == "claim":
        args.setdefault("identity", {"anima": args["anima"], "task_id": args["task_id"]})
    if method == "finish":
        args.setdefault("stop_kind", "normal")
    desc = {"method": method, **args}
    if expect_error:
        desc["expect_error"] = True
    return desc


def perform(desc: dict):
    method = desc["method"]
    store = STORE
    if method == "submit":
        payload = desc.get("payload", {})
        if desc.get("attempt_identity") is not None:
            ctx = attempt_scope(desc["attempt_identity"])
        else:
            ctx = nullcontext()
        with ctx:
            return store.submit(
                desc["anima"],
                TaskEntry(**desc["entry"]),
                payload,
                resume=desc.get("resume", False),
            )
    if method == "apply":
        identity = desc.get("attempt_identity")
        with attempt_scope(identity) if identity is not None else nullcontext():
            entry = store.apply(desc["anima"], desc["event"])
        return entry.model_dump() if entry else None
    if method == "resume":
        identity = desc.get("attempt_identity")
        with attempt_scope(identity) if identity is not None else nullcontext():
            return store.resume(desc["anima"], desc["task_id"]).model_dump()
    if method == "get":
        entry = store.get(desc["anima"], desc["task_id"])
        return entry.model_dump() if entry else None
    if method == "read":
        entries = store.read(desc["anima"], archived=desc.get("archived", False))
        return {k: v.model_dump() for k, v in entries.items()}
    if method == "claim":
        identity = desc.get("attempt_identity")
        with attempt_scope(identity) if identity is not None else nullcontext():
            return store.claim(
                desc["anima"],
                desc["task_id"],
                desc["identity"],
                max_active=desc.get("max_active", 1),
            )
    if method == "finish":
        return store.finish(
            desc["token"],
            status=desc.get("status"),
            stop_kind=desc.get("stop_kind", "normal"),
            summary=desc.get("summary"),
            result_ref=desc.get("result_ref", ""),
            wakeup=desc.get("wakeup", True),
        )
    if method == "pending":
        return normalize_rows(store.pending(desc["anima"]))
    if method == "get_input":
        return store.get_input(desc["anima"], desc["task_id"])
    if method == "set_identity":
        return store.set_identity(desc["token"], desc["identity"])
    if method == "update_attempt_meta":
        return store.update_attempt_meta(desc["token"], desc["patch"])
    if method == "active_attempts":
        return normalize_rows(store.active_attempts(desc["anima"]))
    if method == "wakeups":
        return normalize_rows(store.wakeups(desc["anima"]))
    if method == "acknowledge_wakeup":
        store.acknowledge_wakeup(desc["anima"], desc["token"])
        return None
    if method == "pause_claims":
        store.pause_claims(desc["anima"], paused=desc["paused"])
        return None
    if method == "set_waiting_for":
        store.set_waiting_for(desc["anima"], desc["task_id"], desc["waiting_for"])
        return None
    if method == "clear_waiting_for":
        return store.clear_waiting_for(desc["anima"], desc["task_id"])
    if method == "waiting_rows":
        return normalize_rows(store.waiting_rows(desc["anima"]))
    if method == "satisfy_due_time_waits":
        return store.satisfy_due_time_waits(
            desc["anima"], jobs=DATA / "jobs" if desc.get("jobs") else None
        )
    if method == "wait_candidates":
        return normalize_rows(store.wait_candidates(desc["kind"], set(desc["refs"]), anima=desc.get("anima")))
    if method == "matching_waits":
        return store.matching_waits(desc["kind"], set(desc["refs"]), anima=desc.get("anima"))
    if method == "alias":
        store.alias(desc["viewer"], desc["alias"], desc["anima"], desc["task_id"])
        return None
    if method == "alias_target":
        result = store.alias_target(desc["viewer"], desc["alias"])
        return list(result) if result else None
    if method == "active_delegation_key":
        result = store.active_delegation_key(
            desc["delegator"], desc["recipient"], desc["subject"], desc["version"]
        )
        return list(result) if result else None
    if method == "remember_delegation_key":
        store.remember_delegation_key(
            desc["delegator"], desc["recipient"], desc["subject"],
            desc["version"], desc["anima"], desc["task_id"],
        )
        return None
    if method == "acquire_lease":
        return store.acquire_lease(
            desc["anima"], desc["task_id"], desc["holder"], desc["ttl_seconds"]
        )
    if method == "release_lease":
        return store.release_lease(desc["anima"], desc["task_id"], desc["holder"])
    if method == "get_lease":
        return store.get_lease(desc["anima"], desc["task_id"])
    if method == "compact":
        return store.compact(desc["anima"])
    if method == "reference_records":
        return store.reference_records(desc["anima"])
    if method == "maintenance_status":
        return store.maintenance_status(desc["anima"])
    if method == "list_board":
        rows = view_mod.list_board(
            store,
            owner=desc.get("owner"),
            viewer=desc.get("viewer"),
            all_viewers=desc.get("all_viewers", False),
            history_limit=desc.get("history_limit", 0),
            q=desc.get("q"),
        )
        return [row.model_dump(mode="json") for row in rows]
    if method == "summarize_board":
        return view_mod.summarize_board(store, desc["anima_names"])
    if method == "transfer":
        spec = desc["transform"]
        old_text, new_text = spec["from"], spec["to"]

        def replace_value(value):
            if isinstance(value, str):
                return value.replace(old_text, new_text)
            if isinstance(value, dict):
                return {k: replace_value(v) for k, v in value.items()}
            if isinstance(value, list):
                return [replace_value(v) for v in value]
            return value

        return store.transfer_anima_tasks(
            desc["source"], desc["target"], desc["mapping"],
            lambda _owner, value: replace_value(value),
        )
    if method == "legacy_seed":
        for rel, content in desc["files"].items():
            path = DATA / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        return None
    if method == "import_legacy":
        return store.import_legacy(DATA / "animas" / desc["anima"])
    if method == "export":
        return store.export(
            DATA / "animas" / desc["anima"],
            descriptors=desc.get("descriptors", False),
        )
    if method == "job_exit":
        key = desc["key"]
        path = DATA / "jobs" / key / "exit"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("0\n", encoding="utf-8")
        return None
    raise KeyError(method)


def run_step(clock: str, desc: dict) -> dict:
    set_clock(clock)
    try:
        result = perform(desc)
    except Exception as exc:
        if not desc.get("expect_error"):
            raise
        result = {"error": str(exc)}
    return {
        "clock": clock,
        "action": desc,
        "result": normalize_json_value(result),
        "tables": dump_tables(),
        "activity": dump_activity(),
        "files": dump_files(),
    }


STEPS: list[tuple[str, dict]] = []


def step(clock: str, desc: dict) -> None:
    idx = len(STEPS)
    fixture = run_step(clock, desc)
    target = OUT / f"step_{idx:03d}.json"
    target.write_text(json.dumps(fixture, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    STEPS.append((clock, desc))


JOB_KEY = "0123456789abcdef0123456789abcdef"
JOB_REF = f"job:{JOB_KEY}"

step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-1", instruction="root", meta={"custom": {"nested": 1}}),
    payload={"instruction": "root input", "reply_to": "task-1"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-2", source="anima", instruction="follow up", meta={"tag": "second"}),
    payload={"instruction": "follow up input", "depends_on": ["task-1"], "reply_to": "task-1"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("batch-a", instruction="batch serial a"),
    payload={"instruction": "batch serial a", "batch_id": "batch-1"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("batch-b", instruction="batch serial b"),
    payload={"instruction": "batch serial b", "batch_id": "batch-1"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("par-a", instruction="parallel a"),
    payload={"instruction": "parallel a", "batch_id": "batch-2", "parallel": True},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("par-b", instruction="parallel b"),
    payload={"instruction": "parallel b", "batch_id": "batch-2", "parallel": True},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-resume", instruction="resumable"),
    payload={"instruction": "resume payload"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-fail", instruction="update to failed"),
    payload={"instruction": "fail payload"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-pending-export", instruction="export pending"),
    payload={"instruction": "export payload", "extra": [1, 2]},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-wait-task", instruction="wait task",
                    meta={"waiting_for": {"kind": "task", "ref": "task-1"}}),
    payload={"instruction": "wait task input"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-wait-time", instruction="wait time",
                    meta={"waiting_for": {"kind": "time", "until": "2026-12-19T09:10:00+00:00"}}),
    payload={"instruction": "wait time input"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-wait-message", instruction="wait message",
                    meta={"waiting_for": {"kind": "message", "ref": "thread-1"}}),
    payload={"instruction": "wait message input"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="alpha",
    entry=entry_obj("task-wait-external", instruction="wait external",
                    meta={"waiting_for": {"kind": "external", "ref": JOB_REF}}),
    payload={"instruction": "wait external input"},
))
step("2026-12-19T09:00:00+00:00", action(
    "submit", anima="beta",
    entry=entry_obj("task-del", source="anima", assignee="beta", instruction="delegated"),
    payload={"instruction": "delegated payload"},
))
step("2026-12-19T09:00:00+00:00", action(
    "set_waiting_for", anima="alpha", task_id="task-fail",
    waiting_for={"kind": "message", "ref": "manual-thread"},
))
step("2026-12-19T09:00:00+00:00", action(
    "clear_waiting_for", anima="alpha", task_id="task-fail",
))
step("2026-12-19T09:00:00+00:00", action(
    "waiting_rows", anima="alpha",
))

step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-1", max_active=2,
))
step("2026-12-19T09:00:00+00:00", action(
    "get_input", anima="alpha", task_id="task-1",
))
step("2026-12-19T09:00:00+00:00", action(
    "set_identity", token="00000000000000000000000000000000",
    identity={"anima": "alpha", "task_id": "task-1", "token": "00000000000000000000000000000000",
              "extra": "kept"},
))
step("2026-12-19T09:00:00+00:00", action(
    "update_attempt_meta", token="00000000000000000000000000000000",
    patch={"note": "attempt meta", "flag": False},
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="batch-a", max_active=2,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="batch-b", max_active=2,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="par-a", max_active=3,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="par-b", max_active=3,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="par-b", max_active=4,
))
step("2026-12-19T09:00:00+00:00", action(
    "active_attempts", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "pause_claims", anima="alpha", paused=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-resume", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "pause_claims", anima="alpha", paused=False,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-2", max_active=5,
))

# 3. Finish and wakeups. batch-a done; batch-b pending, stale resume, resume,
# attempt number increments; task-resume done.
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000001",
    status="done", summary="batch done", result_ref="state/task_results/batch-a/out.md",
    stop_kind="normal", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="batch-b", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000004",
    status="pending", summary="paused mid-way", stop_kind="interrupted", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "wakeups", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "resume", anima="alpha", task_id="batch-b",
    attempt_identity={"anima": "alpha", "task_id": "batch-b", "token": "00000000000000000000000000000009"},
    expect_error=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "resume", anima="alpha", task_id="batch-b",
))
step("2026-12-19T09:00:00+00:00", action(
    "wakeups", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="batch-b", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000005",
    status="done", summary="resumed done", stop_kind="normal", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-resume", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000006",
    status="done", summary="resumable done", stop_kind="normal", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000000",
    status="failed", summary="invalid outcome", expect_error=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "apply", anima="alpha",
    event={"_event": "update", "task_id": "task-fail", "status": "failed", "summary": "boom"},
))

# 4. Wait satisfaction: task wait wakes on task-1 done, time/job waits.
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000000",
    status="done", summary="root done", result_ref="state/task_results/task-1/out.md",
    stop_kind="normal", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "wakeups", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "acknowledge_wakeup", anima="alpha", token="00000000000000000000000000000000",
))
step("2026-12-19T09:00:00+00:00", action(
    "wakeups", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "get", anima="alpha", task_id="task-wait-task",
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-wait-task", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000007",
    status="done", summary="wait task done", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-2", max_active=5,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000008",
    status="done", summary="followup done", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "wakeups", anima="alpha",
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000002",
    status="cancelled", summary="cancelled attempt", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "finish", token="00000000000000000000000000000003",
    status="done", summary="parallel b done", wakeup=True,
))
step("2026-12-19T09:00:00+00:00", action(
    "claim", anima="alpha", task_id="task-fail", max_active=5,
))
step("2026-12-19T09:05:00+00:00", action(
    "satisfy_due_time_waits", anima="alpha", jobs=True,
))
step("2026-12-19T09:05:00+00:00", action(
    "waiting_rows", anima="alpha",
))
step("2026-12-19T09:05:00+00:00", action(
    "job_exit", key=JOB_KEY,
))
step("2026-12-19T09:05:00+00:00", action(
    "satisfy_due_time_waits", anima="alpha", jobs=True,
))
step("2026-12-19T09:10:01+00:00", action(
    "satisfy_due_time_waits", anima="alpha", jobs=True,
))
step("2026-12-19T09:10:01+00:00", action(
    "get", anima="alpha", task_id="task-wait-time",
))
step("2026-12-19T09:10:01+00:00", action(
    "get", anima="alpha", task_id="task-wait-external",
))
step("2026-12-19T09:10:01+00:00", action(
    "get", anima="alpha", task_id="task-wait-message",
))
step("2026-12-19T09:10:01+00:00", action(
    "wait_candidates", kind="message", refs=["thread-1"],
))
step("2026-12-19T09:10:01+00:00", action(
    "matching_waits", kind="message", refs=["thread-1"],
))
step("2026-12-19T09:10:01+00:00", action(
    "claim", anima="alpha", task_id="task-wait-time", max_active=5,
))
step("2026-12-19T09:10:01+00:00", action(
    "finish", token="00000000000000000000000000000009",
    status="done", summary="time wait done", wakeup=True,
))
step("2026-12-19T09:10:01+00:00", action(
    "claim", anima="alpha", task_id="task-wait-external", max_active=5,
))
step("2026-12-19T09:10:01+00:00", action(
    "finish", token="0000000000000000000000000000000a",
    status="done", summary="external wait done", wakeup=True,
))

step("2026-12-19T09:10:01+00:00", action(
    "acquire_lease", anima="alpha", task_id="task-wait-message", holder="holder-a", ttl_seconds=30,
))
step("2026-12-19T09:10:01+00:00", action(
    "get_lease", anima="alpha", task_id="task-wait-message",
))
step("2026-12-19T09:10:01+00:00", action(
    "acquire_lease", anima="alpha", task_id="task-wait-message", holder="holder-b", ttl_seconds=30,
))
step("2026-12-19T09:10:01+00:00", action(
    "acquire_lease", anima="alpha", task_id="task-wait-message", holder="holder-a", ttl_seconds=60,
))
step("2026-12-19T09:10:35+00:00", action(
    "get_lease", anima="alpha", task_id="task-wait-message",
))
step("2026-12-19T09:10:35+00:00", action(
    "acquire_lease", anima="alpha", task_id="task-wait-message", holder="holder-b", ttl_seconds=30,
))
step("2026-12-19T09:10:35+00:00", action(
    "release_lease", anima="alpha", task_id="task-wait-message", holder="holder-b",
))
step("2026-12-19T09:10:35+00:00", action(
    "release_lease", anima="alpha", task_id="task-wait-message", holder="holder-b",
))
step("2026-12-19T09:10:35+00:00", action(
    "acquire_lease", anima="alpha", task_id="task-wait-message", holder="holder-a", ttl_seconds=0,
    expect_error=True,
))

step("2026-12-19T09:10:35+00:00", action(
    "remember_delegation_key", delegator="alpha", recipient="beta",
    subject="report", version="v1", anima="beta", task_id="task-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "active_delegation_key", delegator="alpha", recipient="beta",
    subject="report", version="v1",
))
step("2026-12-19T09:10:35+00:00", action(
    "alias", viewer="alpha", alias="alias-del", anima="beta", task_id="task-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "alias_target", viewer="alpha", alias="alias-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "get", anima="alpha", task_id="alias-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "alias", viewer="alpha", alias="alias-del", anima="alpha", task_id="task-resume",
    expect_error=True,
))
step("2026-12-19T09:10:35+00:00", action(
    "claim", anima="beta", task_id="task-del", max_active=1,
))
step("2026-12-19T09:10:35+00:00", action(
    "active_delegation_key", delegator="alpha", recipient="beta",
    subject="report", version="v1",
))
step("2026-12-19T09:10:35+00:00", action(
    "finish", token="0000000000000000000000000000000b",
    status="done", summary="delegated done", wakeup=True,
))
step("2026-12-19T09:10:35+00:00", action(
    "active_delegation_key", delegator="alpha", recipient="beta",
    subject="report", version="v1",
))
step("2026-12-19T09:10:35+00:00", action(
    "alias_target", viewer="alpha", alias="alias-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "list_board", viewer="alpha", all_viewers=True, history_limit=10,
))

step("2026-12-19T09:10:35+00:00", action(
    "read", anima="alpha", archived=False,
))
step("2026-12-19T09:10:35+00:00", action(
    "compact", anima="alpha",
))
step("2026-12-19T09:10:35+00:00", action(
    "read", anima="alpha", archived=False,
))
step("2026-12-19T09:10:35+00:00", action(
    "read", anima="alpha", archived=True,
))
step("2026-12-19T09:10:35+00:00", action(
    "pending", anima="alpha",
))
step("2026-12-19T09:10:35+00:00", action(
    "reference_records", anima="alpha",
))
step("2026-12-19T09:10:35+00:00", action(
    "maintenance_status", anima="alpha",
))
step("2026-12-19T09:10:35+00:00", action(
    "summarize_board", anima_names=["alpha", "beta"],
))
step("2026-12-19T09:10:35+00:00", action(
    "export", anima="alpha", descriptors=True,
))
step("2026-12-19T09:10:35+00:00", action(
    "list_board", owner="alpha", history_limit=3, q="task",
))

step("2026-12-19T09:10:35+00:00", action(
    "transfer", source="beta", target="alpha",
    mapping={"task-del": "task-del-moved"},
    transform={"from": "task-del", "to": "task-del-moved"},
))
step("2026-12-19T09:10:35+00:00", action(
    "alias_target", viewer="alpha", alias="alias-del",
))
step("2026-12-19T09:10:35+00:00", action(
    "get", anima="alpha", task_id="task-del-moved",
))
step("2026-12-19T09:10:35+00:00", action(
    "legacy_seed", files={
        "animas/gamma/state/task_queue.jsonl": (
            json.dumps(entry_obj(
                "legacy-1", assignee="gamma", instruction="legacy old",
                summary="legacy one", meta={"origin": "legacy"},
            ), ensure_ascii=False) + "\n"
            + json.dumps({"_event": "update", "task_id": "legacy-1", "status": "completed"},
                         ensure_ascii=False) + "\n"
            + json.dumps({"type": "heartbeat", "status": "done", "id": "hb-1",
                          "created_at": "2026-12-18T00:00:00+00:00"},
                         ensure_ascii=False) + "\n"
            + "{not json\n"
        ),
        "animas/gamma/state/task_queue_archive.jsonl": (
            json.dumps(entry_obj(
                "legacy-arch", assignee="gamma", instruction="archived fail",
                summary="archived fail", status="failed", meta={},
            ), ensure_ascii=False) + "\n"
            + json.dumps(entry_obj(
                "legacy-done", assignee="gamma", instruction="archived done",
                summary="archived done", status="done", meta={},
            ), ensure_ascii=False) + "\n"
        ),
        "animas/gamma/state/pending/legacy-2.json": json.dumps({
            "task_id": "legacy-2", "task_type": "command",
            "title": "Legacy two", "description": "run legacy two",
            "command": "echo hi",
        }, ensure_ascii=False) + "\n",
        "animas/gamma/state/pending/legacy-arch.json": json.dumps({
            "task_id": "legacy-arch", "task_type": "llm",
            "title": "Stale", "description": "stale descriptor",
        }, ensure_ascii=False) + "\n",
        "animas/gamma/state/pending/suppressed/legacy-3.json": json.dumps({
            "task_id": "legacy-3", "task_type": "llm",
            "title": "Legacy three", "description": "suppressed descriptor",
        }, ensure_ascii=False) + "\n",
        "animas/gamma/state/pending/backup/old.json": "arbitrary backup\n",
    },
))
step("2026-12-19T09:10:35+00:00", action(
    "import_legacy", anima="gamma",
))
step("2026-12-19T09:10:35+00:00", action(
    "import_legacy", anima="gamma",
))
step("2026-12-19T09:10:35+00:00", action(
    "maintenance_status", anima="gamma",
))
step("2026-12-19T09:10:35+00:00", action(
    "read", anima="gamma", archived=True,
))

summary = {
    "steps": len(STEPS),
    "job_ref": JOB_REF,
    "final_tokens": TOKEN_COUNTER[0],
}
(OUT / "summary.json").write_text(
    json.dumps(summary, sort_keys=True, indent=2) + "\n", encoding="utf-8"
)
print(f"wrote {len(STEPS)} golden steps to {OUT} (data {DATA})")
