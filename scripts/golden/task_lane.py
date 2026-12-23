#!/usr/bin/env python3
"""Generate differential golden fixtures for the TaskLane Part 1 surface.

Runs the v1 PendingTaskExecutor against a fresh synthetic DATA directory with
frozen time, deterministic UUIDs and a fake agent, then writes one SQL seed
dump and one normalized JSON snapshot per case under the fixture directory:

    PYTHONDONTWRITEBYTECODE=1 ANIMAWORKS_DATA_DIR=<fixture>/data \
      /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/task_lane.py tests/fixtures/rt/task_lane

The Rust test in src/rt/runtime/lanes/tasks.rs rebuilds each board from the SQL
dump and replays the claims/execution through TaskLane.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import sqlite3
import sys
import tempfile
import types
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve()
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 12, 20, 10, 0, 0, tzinfo=timezone(timedelta(hours=9)))
FIXED_ISO = FIXED.isoformat()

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
OVERRIDE_KEYS = [
    "model",
    "fallback_models",
    "max_tokens",
    "credential",
    "credential_type",
    "api_key",
    "api_base_url",
    "execution_mode",
    "resolved_mode",
]

REAL_DATETIME = datetime


class FakeDateTime(REAL_DATETIME):
    current = FIXED

    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return cls.current.replace(tzinfo=None)
        return cls.current.astimezone(tz)

    @classmethod
    def fromisoformat(cls, value):
        return REAL_DATETIME.fromisoformat(value)

    @classmethod
    def utcnow(cls):
        return cls.current.astimezone(timezone.utc).replace(tzinfo=None)


class FakeUUID:
    def __init__(self, n: int):
        self.hex = f"{n:032x}"


TOKEN_COUNTER = [0]


def fake_uuid4() -> FakeUUID:
    n = TOKEN_COUNTER[0]
    TOKEN_COUNTER[0] += 1
    return FakeUUID(n)


def fake_now_iso() -> str:
    return FIXED_ISO


# DATA is created before importing v1 modules: some module-level paths resolve it.
DATA = Path(tempfile.mkdtemp(prefix="animaworks-task-lane-golden-")).resolve()
ORIGINAL_PATH = os.environ.get("PATH", "")
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)

import core.activity.logger as activity_logger  # noqa: E402
from core.activity.logger import ActivityLogger  # noqa: E402
import core.messaging.messenger as messenger_mod  # noqa: E402
from core.messaging.messenger import Messenger  # noqa: E402
import core.schemas as schemas  # noqa: E402
import core.tasks.board.tasks as tasks_mod  # noqa: E402
from core.tasks.background import BackgroundTaskManager  # noqa: E402
from core.tasks.board.tasks import TaskStore  # noqa: E402
from core.tasks.pending_executor import PendingTaskExecutor  # noqa: E402
import core.tasks.pending_executor as pending_mod  # noqa: E402
import core.tasks.queue as queue_mod  # noqa: E402
from core.tasks.queue import TaskQueueManager  # noqa: E402
import core.time_utils as time_utils  # noqa: E402
from core.config.model_config import load_model_config  # noqa: E402


def patch_time():
    time_utils.now_iso = fake_now_iso
    time_utils.now_local = lambda: FIXED
    activity_logger.now_iso = fake_now_iso
    activity_logger.now_local = lambda: FIXED
    tasks_mod.datetime = FakeDateTime
    tasks_mod.now_iso = fake_now_iso
    tasks_mod.uuid = types.SimpleNamespace(uuid4=fake_uuid4)
    pending_mod.datetime = FakeDateTime
    pending_mod.now_iso = fake_now_iso
    pending_mod.uuid = types.SimpleNamespace(uuid4=fake_uuid4)
    queue_mod.datetime = FakeDateTime
    queue_mod.now_iso = fake_now_iso
    queue_mod.now_local = lambda: FIXED
    queue_mod.uuid = types.SimpleNamespace(uuid4=fake_uuid4)
    messenger_mod.now_local = lambda: FIXED
    messenger_mod.now_iso = fake_now_iso
    messenger_mod.uuid = types.SimpleNamespace(uuid4=fake_uuid4)
    schemas.now_local = lambda: FIXED
    schemas.Message.model_fields["id"].default_factory = (
        lambda: FIXED.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: FIXED
    schemas.Message.model_rebuild(force=True)


CONFIG = {
    "locale": "ja",
    "credentials": {
        "proxy": {"type": "api_key", "api_key": "test-key", "base_url": "http://127.0.0.1:9"},
        "openai": {"type": "api_key", "api_key": "test-key", "base_url": "http://127.0.0.1:9"},
    },
    "animas": {"hina": {}},
    "anima_defaults": {
        "model": "openai/primary-model",
        "credential": "proxy",
        "max_tokens": 1024,
    },
    "heartbeat": {},
    "human_notification": {"enabled": False, "channels": [], "web_ui": False},
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


FAKE_TOOL_SCRIPT = """#!/bin/sh
mode="$2"
case "$mode" in
  ok)
    printf 'argv=%s data_dir=%s cwd=%s\n' "$*" "$ANIMAWORKS_DATA_DIR" "$PWD"
    ;;
  fail)
    printf 'boom from stderr\n' >&2
    exit 3
    ;;
  sleep)
    exec sleep 30
    ;;
  *)
    printf 'unknown mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac
"""


def write_base_data() -> None:
    (DATA / "animas" / "hina" / "work").mkdir(parents=True, exist_ok=True)
    write_json(DATA / "config.json", CONFIG)
    write_json(DATA / "animas" / "hina" / "status.json", {"enabled": True})
    (DATA / "animas" / "hina" / "IDENTITY.md").write_text("# hina\n", encoding="utf-8")
    (DATA / "shared").mkdir(parents=True, exist_ok=True)
    (DATA / "jobs").mkdir(parents=True, exist_ok=True)
    bin_dir = DATA / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    tool = bin_dir / "animaworks-tool"
    tool.write_text(FAKE_TOOL_SCRIPT, encoding="utf-8")
    tool.chmod(0o755)
    os.environ["PATH"] = f"{bin_dir}{os.pathsep}{ORIGINAL_PATH}"


def base_payload(task_id: str, title: str, description: str, **extra):
    payload = {
        "task_id": task_id,
        "title": title,
        "description": description,
        "task_type": "llm",
        "submitted_by": "human",
        "context": "Context body.",
        "acceptance_criteria": ["Acceptance criterion."],
        "constraints": ["Constraint."],
        "file_paths": ["notes.txt"],
        "working_directory": f"{DATA}/animas/hina/work",
        "reply_to": {"name": "hina"},
    }
    payload.update(extra)
    return payload


def command_payload(
    task_id: str,
    title: str,
    description: str,
    *,
    tool_name: str,
    subcommand: str = "",
    raw_args: list[str] | None = None,
):
    return {
        "task_id": task_id,
        "title": title,
        "description": description,
        "task_type": "command",
        "submitted_by": "human",
        "tool_name": tool_name,
        "subcommand": subcommand,
        "raw_args": raw_args or [],
        "anima_dir": f"{DATA}/animas/hina",
        "working_directory": f"{DATA}/animas/hina/work",
        "reply_to": {"name": "hina"},
    }


CASES = [
    {
        "name": "llm_done",
        "task_id": "llm-done",
        "payload": base_payload("llm-done", "Finish the lane", "Do the lane work."),
        "cycle": {"action": "responded", "summary": "Lane task completed.", "stop_kind": "normal"},
        "declare": ("llm-done", "done", "Lane task completed."),
    },
    {
        "name": "error",
        "task_id": "llm-error",
        "payload": base_payload("llm-error", "Error task", "Fail during the run."),
        "cycle": {"action": "error", "summary": "model exploded", "stop_kind": "stream_error"},
    },
    {
        "name": "empty",
        "task_id": "llm-empty",
        "payload": base_payload("llm-empty", "Empty task", "Finish without output."),
        "cycle": {"action": "responded", "summary": "", "stop_kind": "normal"},
    },
    {
        "name": "dependency",
        "task_id": "dep-task",
        "payload": base_payload(
            "dep-task",
            "Dependent task",
            "Use the prerequisite result.",
            depends_on=["dep-prereq"],
        ),
        "extra_seed": [
            {
                "payload": base_payload(
                    "dep-prereq",
                    "Prerequisite task",
                    "Already finished prerequisite.",
                ),
                "status": "done",
                "summary": "Prerequisite summary.",
                "meta": {"result_note": "Prerequisite result payload.", "completed_by": "agent_declaration"},
            },
            {
                "payload": base_payload(
                    "sibling-task",
                    "Sibling task",
                    "Another task is running.",
                ),
                "status": "in_progress",
                "summary": "Sibling busy summary.",
            },
        ],
        "cycle": {"action": "responded", "summary": "Dependent task completed.", "stop_kind": "normal"},
        "declare": ("dep-task", "done", "Dependent task completed."),
    },
    {
        "name": "model_override",
        "task_id": "override-task",
        "payload": base_payload(
            "override-task",
            "Override task",
            "Use the requested model.",
            model="openai/override-model",
        ),
        "cycle": {"action": "responded", "summary": "Override task done.", "stop_kind": "normal"},
        "declare": ("override-task", "done", "Override task done."),
    },
    {
        "name": "cancel",
        "task_id": "cancel-task",
        "payload": base_payload("cancel-task", "Cancel task", "Cancel while running."),
        "cycle": {"action": "responded", "summary": "ignored by cancellation", "stop_kind": "normal"},
        "declare": ("cancel-task", "cancelled", "ignored by cancellation"),
    },
    {
        "name": "command_ok",
        "task_id": "cmd-ok",
        "payload": command_payload(
            "cmd-ok",
            "Run the successful command",
            "Run a command task that succeeds.",
            tool_name="faketool",
            subcommand="ok",
            raw_args=["ok", "--label", "golden"],
        ),
    },
    {
        "name": "command_failing",
        "task_id": "cmd-fail",
        "payload": command_payload(
            "cmd-fail",
            "Run the failing command",
            "Run a command task that fails.",
            tool_name="faketool",
            subcommand="fail",
            raw_args=["fail", "--reason", "bad"],
        ),
    },
    {
        "name": "command_timed_out",
        "task_id": "cmd-timeout",
        "payload": command_payload(
            "cmd-timeout",
            "Run the timing out command",
            "Run a command task that times out.",
            tool_name="faketool",
            subcommand="sleep",
            raw_args=["sleep"],
        ),
        "command_timeout": 0.2,
    },
    {
        "name": "recover_interrupted",
        "task_id": "recover-pending",
        "payload": base_payload(
            "recover-pending",
            "Recover pending task",
            "Owner died while the task was in progress.",
        ),
        "dead_claims": [
            {"task_id": "recover-pending"},
            {
                "payload": base_payload(
                    "recover-done",
                    "Recover done task",
                    "Owner died after the task was marked done.",
                    reply_to={"name": "manager"},
                ),
                "task_id": "recover-done",
                "status": "done",
                "summary": "Recovered done summary.",
                "meta": {"result_note": "Recovered done result."},
            },
            {
                "payload": base_payload(
                    "recover-cancelled",
                    "Recover cancelled task",
                    "Owner died after the task was cancelled.",
                    reply_to={"name": "manager"},
                ),
                "task_id": "recover-cancelled",
                "status": "cancelled",
                "summary": "Recovered cancelled summary.",
            },
        ],
        "operation": "recover",
    },
    {
        "name": "wakeup_due",
        "task_id": "wake-completion",
        "payload": base_payload(
            "wake-completion",
            "Wakeup completion task",
            "Deliver a completion wakeup.",
            reply_to={"name": "manager"},
        ),
        "wake_claims": [
            {
                "task_id": "wake-completion",
                "status": "done",
                "stop_kind": "completed",
                "summary": "Completion summary.",
            },
            {
                "payload": base_payload(
                    "wake-self",
                    "Wakeup self completion task",
                    "Completion addressed back to the owner.",
                    reply_to={"name": "hina"},
                ),
                "task_id": "wake-self",
                "status": "done",
                "stop_kind": "completed",
                "summary": "Self completion summary.",
            },
            {
                "payload": base_payload(
                    "wake-normal",
                    "Wakeup undeclared task",
                    "Undeclared completion wakeup.",
                    reply_to={"name": "reviewer"},
                ),
                "task_id": "wake-normal",
                "status": "pending",
                "stop_kind": "normal",
                "summary": "Undeclared summary.",
            },
        ],
        "operation": "deliver_once",
    },
    {
        "name": "wakeup_duplicate",
        "task_id": "wake-fail",
        "payload": base_payload(
            "wake-fail",
            "Wakeup failure task",
            "Deliver a failure wakeup once.",
            reply_to={"name": "manager"},
        ),
        "wake_claims": [
            {
                "task_id": "wake-fail",
                "status": "pending",
                "stop_kind": "owner_exited",
                "summary": "Owner exited summary.",
            },
            {
                "payload": base_payload(
                    "wake-skip",
                    "Wakeup already reported task",
                    "Completion already reported to the requester.",
                    reply_to={"name": "manager"},
                ),
                "task_id": "wake-skip",
                "status": "done",
                "stop_kind": "completed",
                "summary": "Already reported summary.",
                "meta": {"reported_to": ["manager"]},
            },
        ],
        "operation": "deliver_twice",
    },
]


class GoldenBackgroundTaskManager(BackgroundTaskManager):
    """Real v1 manager semantics without persisting timestamped task JSON."""

    def _save_task(self, task):
        pass


class FakeAgent:
    def __init__(self, scenario, queue):
        self.scenario = scenario
        self.queue = queue
        self.calls = []
        self.interrupt_event = None
        self.cwd = None
        self.background_manager = GoldenBackgroundTaskManager(
            DATA / "animas" / "hina",
            "hina",
            eligible_tools={"faketool": 60},
            result_memory_retention_minutes=60,
            max_completed_tasks_in_memory=200,
        )

    def set_interrupt_event(self, event):
        self.interrupt_event = event

    def set_task_cwd(self, path):
        self.cwd = path

    def reset_reply_tracking(self, session_type="task"):
        pass

    def reset_read_paths(self):
        pass

    async def run_cycle_streaming(self, prompt, *, trigger="", thread_id="", model_config_override=None):
        override = None
        if model_config_override is not None:
            raw = model_config_override.model_dump(mode="json")
            override = {key: raw.get(key) for key in OVERRIDE_KEYS}
        self.calls.append(
            {
                "prompt": normalize_text(prompt, []),
                "trigger": trigger,
                "thread_id": thread_id,
                "model_override": override,
            }
        )
        declare = self.scenario.get("declare")
        if declare is not None:
            task_id, status, summary = declare
            self.queue.update_status(task_id, status, summary=summary)
        cycle = self.scenario["cycle"]
        yield {
            "type": "cycle_done",
            "cycle_result": {
                "trigger": trigger,
                "action": cycle["action"],
                "summary": cycle["summary"],
                "stop_kind": cycle["stop_kind"],
                "reason": "",
                "error_category": "",
                "tool_call_records": [],
            },
        }


class FakeAnima:
    def __init__(self, queue, agent):
        self.agent = agent
        self.model_config = load_model_config(DATA / "animas" / "hina")
        self.messenger = Messenger(DATA / "shared", "hina")
        self._background_worker_pool_size = 4
        self._activity = ActivityLogger(DATA / "animas" / "hina")

    def _clear_busy_status_sidecar_if_idle(self):
        pass


def normalize_identity(value):
    if isinstance(value, dict):
        keys = list(value.keys())
        if "pid" in value or "process_start_time" in value:
            out = {}
            for key in keys:
                if key in ("pid", "task_pid"):
                    out[key] = "<PID>"
                elif key == "process_start_time":
                    out[key] = "<START>"
                else:
                    out[key] = normalize_identity(value[key])
            return out
    return value


def normalize_json_value(value):
    if isinstance(value, dict):
        return {str(k): normalize_json_value(v) for k, v in value.items()}
    if isinstance(value, (list, tuple, set)):
        return [normalize_json_value(v) for v in value]
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, FakeUUID):
        return value.hex
    if isinstance(value, REAL_DATETIME):
        return value.isoformat()
    return value


def normalize_text(value: str, tokens: list[str]) -> str:
    value = value.replace(str(DATA), "<DATA>")
    value = value.replace(str(Path.cwd()), "<CWD>")
    for token in sorted(tokens, key=len, reverse=True):
        if token:
            value = value.replace(token, "<TOKEN>")
    return value


def collect_tokens_from_tables(tables: dict) -> list[str]:
    raw = json.dumps(tables, ensure_ascii=False)
    return sorted(set(re.findall(r"\b[0-9a-f]{32}\b", raw)))


def normalize_tree(value, tokens: list[str]):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            new_key = normalize_text(str(key), tokens)
            if key == "identity_json":
                out[new_key] = normalize_identity(item)
            else:
                out[new_key] = normalize_tree(item, tokens)
        return out
    if isinstance(value, list):
        return [normalize_tree(item, tokens) for item in value]
    if isinstance(value, str):
        return normalize_text(value, tokens)
    if isinstance(value, dict):
        return normalize_tree(value, tokens)
    return value


def dump_tables(db_path: Path) -> dict:
    conn = sqlite3.connect(db_path)
    conn.row_factory = sqlite3.Row
    try:
        out = {}
        for table in TABLES:
            rows = []
            exists = conn.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name=?", (table,)
            ).fetchone()
            if not exists:
                out[table] = []
                continue
            for row in conn.execute(f"SELECT * FROM {table}"):
                item = dict(row)
                for column in JSON_COLUMNS.get(table, []):
                    if item.get(column):
                        item[column] = json.loads(item[column])
                item = normalize_json_value(item)
                if "identity_json" in item and isinstance(item["identity_json"], dict):
                    item["identity_json"] = normalize_identity(item["identity_json"])
                rows.append(item)
            rows.sort(key=lambda r: json.dumps(r, sort_keys=True, ensure_ascii=False))
            out[table] = rows
        return out
    finally:
        conn.close()


def dump_sql(db_path: Path) -> str:
    conn = sqlite3.connect(db_path)
    try:
        text = "\n".join(conn.iterdump()) + "\n"
    finally:
        conn.close()
    return text.replace(str(DATA), "<DATA>")


def snapshot_result_files() -> dict[str, str]:
    out = {}
    base = DATA / "animas" / "hina" / "state" / "task_results"
    if base.exists():
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[path.relative_to(DATA).as_posix()] = path.read_text(encoding="utf-8")
    return out


def snapshot_notifications() -> dict[str, str]:
    """Raw text of each inbox message file, so byte-level formatting is compared."""
    out = {}
    base = DATA / "shared" / "inbox"
    if base.exists():
        for path in sorted(base.rglob("*")):
            if path.is_file() and path.suffix == ".json":
                out[path.relative_to(DATA).as_posix()] = path.read_text(encoding="utf-8")
    return out


def snapshot_activity() -> dict[str, str]:
    """Raw text of each activity log file, so byte-level formatting is compared."""
    out = {}
    base = DATA / "animas" / "hina" / "activity_log"
    if base.exists():
        for path in sorted(base.glob("*.jsonl")):
            out[path.relative_to(DATA).as_posix()] = path.read_text(encoding="utf-8")
    return out


def snapshot_scratch() -> dict[str, str]:
    out = {}
    base = DATA / "animas" / "hina" / "scratch"
    if base.exists():
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[path.relative_to(DATA / "animas" / "hina").as_posix()] = path.read_text(
                    encoding="utf-8"
                )
    return out


def seed_case(case: dict) -> None:
    if DATA.exists():
        shutil.rmtree(DATA)
    write_base_data()
    TOKEN_COUNTER[0] = 0
    queue = TaskQueueManager(DATA / "animas" / "hina")
    queue.submit(case["payload"], source="human")
    for extra in case.get("extra_seed", []):
        extra = dict(extra)
        payload = extra.pop("payload")
        status = extra.pop("status", None)
        summary = extra.pop("summary", None)
        meta_patch = extra.pop("meta", None)
        queue.submit(payload, source="human")
        task_id = payload["task_id"]
        if meta_patch:
            queue.update_meta(task_id, meta_patch, summary=None)
        if status:
            queue.update_status(task_id, status, summary=summary)
    for spec in case.get("dead_claims", []):
        if spec.get("payload") is not None:
            queue.submit(spec["payload"], source="human")
        task_id = spec["task_id"]
        claim = queue.store.claim(
            "hina", task_id, {"pid": 999999999, "process_start_time": 0}, max_active=10
        )
        assert claim is not None, task_id
        if spec.get("meta"):
            queue.update_meta(task_id, spec["meta"], summary=None)
        if spec.get("status"):
            queue.update_status(task_id, spec["status"], summary=spec.get("summary"))
    for spec in case.get("wake_claims", []):
        if spec.get("payload") is not None:
            queue.submit(spec["payload"], source="human")
        task_id = spec["task_id"]
        claim = queue.store.claim(
            "hina", task_id, {"pid": 1234, "process_start_time": 0}
        )
        assert claim is not None, task_id
        if spec.get("meta"):
            queue.update_meta(task_id, spec["meta"], summary=None)
        queue.store.finish(
            claim["_attempt_token"],
            status=spec["status"],
            stop_kind=spec["stop_kind"],
            summary=spec.get("summary"),
        )
    task_id = case["task_id"]
    scratch_dir = DATA / "animas" / "hina" / "scratch" / f"task-{task_id}"
    scratch_dir.mkdir(parents=True, exist_ok=True)
    (scratch_dir / "item.txt").write_text(f"scratch {task_id}\n", encoding="utf-8")
    return queue


async def run_case(case: dict, root: Path) -> dict:
    queue = seed_case(case)
    db_path = DATA / "shared" / "taskboard.sqlite3"
    seed_dir = root / "seed" / case["name"]
    seed_dir.mkdir(parents=True, exist_ok=True)
    (seed_dir / "taskboard.sql").write_text(dump_sql(db_path), encoding="utf-8")

    scenario = {key: case.get(key) for key in ("declare", "cycle")}
    agent = FakeAgent(scenario, queue)
    anima = FakeAnima(queue, agent)
    executor = PendingTaskExecutor(
        anima,
        "hina",
        DATA / "animas" / "hina",
        asyncio.Event(),
    )
    original_timeout = pending_mod._PENDING_TASK_SUBPROCESS_TIMEOUT
    if case.get("command_timeout") is not None:
        pending_mod._PENDING_TASK_SUBPROCESS_TIMEOUT = case["command_timeout"]
    try:
        operation = case.get("operation", "execute")
        if operation == "recover":
            executor._recover_task_attempts(queue.store)
            claims = []
        elif operation in {"deliver_once", "deliver_twice"}:
            executor._deliver_task_wakeups(queue.store)
            if operation == "deliver_twice":
                before_second = (
                    dump_sql(db_path),
                    snapshot_notifications(),
                    snapshot_activity(),
                )
                executor._deliver_task_wakeups(queue.store)
                after_second = (
                    dump_sql(db_path),
                    snapshot_notifications(),
                    snapshot_activity(),
                )
                assert before_second == after_second, (case["name"], "second pass changed state")
            claims = []
        else:
            claims = executor._claim_canonical_pending_tasks()
            assert len(claims) == 1, (case["name"], claims)
            await executor._execute_canonical_task(claims[0])
    finally:
        pending_mod._PENDING_TASK_SUBPROCESS_TIMEOUT = original_timeout

    tables = dump_tables(db_path)
    tokens = collect_tokens_from_tables(tables)
    result_files = normalize_tree(snapshot_result_files(), tokens)
    notifications = normalize_tree(snapshot_notifications(), tokens)
    activity = normalize_tree(snapshot_activity(), tokens)
    scratch_files = normalize_tree(snapshot_scratch(), tokens)
    tables = normalize_tree(tables, tokens)
    cycles = normalize_tree(agent.calls, tokens)
    return {
        "case_id": case["name"],
        "task_id": case["task_id"],
        "claimed_task_ids": [c["task_id"] for c in claims],
        "cycles": cycles,
        "tables": tables,
        "result_files": result_files,
        "notifications": notifications,
        "activity": activity,
        "seed_scratch": {f"scratch/task-{case['task_id']}/item.txt": f"scratch {case['task_id']}\n"},
        "scratch_files": scratch_files,
    }


def main() -> None:
    try:
        if len(sys.argv) != 2:
            raise SystemExit("usage: task_lane.py <fixture-dir>")
        root = Path(sys.argv[1]).resolve()
        # Only ever rewrite a fixture dir named task_lane: seed/ and expected/ are deleted.
        if root.name != "task_lane":
            raise SystemExit(f"refusing {root}: the fixture dir must be named task_lane")
        seed_dir = root / "seed"
        expected_dir = root / "expected"
        if seed_dir.exists():
            shutil.rmtree(seed_dir)
        if expected_dir.exists():
            shutil.rmtree(expected_dir)
        seed_dir.mkdir(parents=True)
        expected_dir.mkdir(parents=True)
        write_base_data()
        shutil.copytree(DATA, seed_dir / "data")
        patch_time()
        for case in CASES:
            expected = asyncio.run(run_case(case, root))
            write_json(expected_dir / f"{case['name']}.json", expected)
    finally:
        if DATA.exists():
            shutil.rmtree(DATA)

if __name__ == "__main__":
    main()
