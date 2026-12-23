#!/usr/bin/env python3
"""Generate the command-cron golden fixture from v1 code.

Usage:
  PYTHONDONTWRITEBYTECODE=1 ANIMAWORKS_DATA_DIR=/tmp/none \
    .venv/bin/python scripts/golden/command_cron.py <out-dir>

Runs v1 `core/runtime/scheduler_manager.py` command-cron paths on synthetic
temporary DATA trees with a frozen clock (2026-07-21T09:30:15+09:00).  Never
touches real DATA.  Writes `<out-dir>/expected/command_cron.json` plus a copy of
`fake_bridge.py` at `<out-dir>/fake_bridge.py`.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPT_DIR = Path(__file__).resolve().parent
SOURCE_FAKE_BRIDGE = SCRIPT_DIR / "fake_bridge.py"

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 7, 21, 9, 30, 15, tzinfo=timezone(timedelta(hours=9)))
OWNER = "worker"
CLAIM_ID = "0123456789abcdef0123456789abcdef"
FROZEN_DATE = FIXED.date().isoformat()


def frozen_now_local() -> datetime:
    return FIXED


def frozen_now_iso() -> str:
    return FIXED.isoformat()


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def install_frozen_time() -> None:
    from core.activity import logger as activity_logger
    from core.anima import lifecycle
    from core.memory.maintenance import cron_logger
    from core.runtime import cron_followup

    activity_logger.now_local = frozen_now_local
    activity_logger.now_iso = frozen_now_iso
    cron_logger.now_local = frozen_now_local
    cron_logger.now_iso = frozen_now_iso
    cron_followup.now_local = frozen_now_local
    lifecycle.now_local = frozen_now_local


def install_fake_bridge(fake_bridge: Path) -> None:
    from core.runtime.rust_cron import RustCron

    def patched_for_owner(cls, directory: Path):
        if not isinstance(directory, Path):
            return None
        root = directory.parent.parent
        if not (root / "run" / "cron-v2" / "enabled" / directory.name).is_file():
            return None
        return cls(fake_bridge, root, directory.name)

    RustCron.for_owner = classmethod(patched_for_owner)


def normalize_text(text: str, root: Path, fake_bridge: Path) -> str:
    return text.replace(str(root), "<DATA>").replace(str(fake_bridge), "<BRIDGE>")


def normalize_result(result: dict | None, root: Path, fake_bridge: Path) -> dict | None:
    if result is None:
        return None
    normalized = dict(result)
    normalized["duration_ms"] = 0
    for key in ("stdout", "stderr"):
        if isinstance(normalized.get(key), str):
            normalized[key] = normalize_text(normalized[key], root, fake_bridge)
    return normalized


def normalize_cron_log_line(line: str, root: Path, fake_bridge: Path) -> str:
    line = normalize_text(line, root, fake_bridge)
    return re.sub(r'"duration_ms":\s*\d+', '"duration_ms":0', line)


def read_jsonl(path: Path) -> list[str]:
    if not path.exists():
        return []
    return path.read_text(encoding="utf-8").splitlines()


def read_activity_lines(anima_dir: Path, root: Path, fake_bridge: Path) -> list[str]:
    log_dir = anima_dir / "activity_log"
    lines: list[str] = []
    if log_dir.is_dir():
        for path in sorted(log_dir.glob("*.jsonl")):
            for line in read_jsonl(path):
                lines.append(normalize_text(line, root, fake_bridge))
    return lines


def read_cron_log_lines(anima_dir: Path, root: Path, fake_bridge: Path) -> list[str]:
    path = anima_dir / "state" / "cron_logs" / f"{FROZEN_DATE}.jsonl"
    return [normalize_cron_log_line(line, root, fake_bridge) for line in read_jsonl(path)]


def read_fingerprint_state(anima_dir: Path) -> str | None:
    path = anima_dir / "state" / "cron_followup_fingerprints.json"
    return path.read_text(encoding="utf-8") if path.exists() else None


def read_bridge_calls(root: Path, fake_bridge: Path) -> list[dict]:
    path = root / "fake-bridge-calls.jsonl"
    calls: list[dict] = []
    for line in read_jsonl(path):
        if not line:
            continue
        raw = json.loads(line)
        argv = [normalize_text(arg, root, fake_bridge) for arg in raw.get("argv", [])]
        calls.append({"argv": argv, "stdin": normalize_text(raw.get("stdin", ""), root, fake_bridge)})
    return calls


def make_task(
    name: str,
    *,
    command: str | None = None,
    tool: str | None = None,
    args: dict | None = None,
    schedule: str = "* * * * *",
    trigger_heartbeat: bool = True,
    skip_pattern: str | None = None,
):
    from core.schemas import CronTask

    return CronTask(
        name=name,
        schedule=schedule,
        type="command",
        command=command,
        tool=tool,
        args=args,
        trigger_heartbeat=trigger_heartbeat,
        skip_pattern=skip_pattern,
    )


def build_env() -> dict:
    import asyncio as _asyncio  # noqa: F401
    from core.runtime.task_runner_supervisor import TaskRunnerSupervisor

    class FakeSupervisor:
        def __init__(self, root: Path, owner: str, anima_dir: Path) -> None:
            self.anima_name = owner
            self.anima_dir = anima_dir
            self.shared_dir = root / "shared"
            self.root_epoch = "00000000-0000-4000-8000-000000000001"
            self.socket_path = root / "run" / "sockets" / f"{owner}.task-v2.sock"
            self.followups: list[dict] = []

        def _url_environment(self) -> dict[str, str]:
            return TaskRunnerSupervisor._url_environment()

        def _build_child_environment(self, url_env, *, attempt: int, display_lane: str):
            return TaskRunnerSupervisor._build_child_environment(
                self, url_env, attempt=attempt, display_lane=display_lane
            )

        def build_cron_command_environment(self) -> dict[str, str]:
            return TaskRunnerSupervisor.build_cron_command_environment(self)

        async def run_cron_followup(self, task, command_output: str) -> dict:
            self.followups.append({"task": task.name, "command_output": command_output})
            return {"result": {"text": "stub followup"}, "success": True, "usage": None}

    class FakeAnima:
        pass

    from core.activity.logger import ActivityLogger
    from core.anima.lifecycle import LifecycleMixin
    from core.memory.maintenance.cron_logger import CronLogger

    class FakeAnimaImpl(LifecycleMixin):
        def __init__(self, root: Path, owner: str, anima_dir: Path) -> None:
            self.name = owner
            self._anima_dir = anima_dir
            self.shared_dir = root / "shared"
            self._activity = ActivityLogger(anima_dir)
            self.memory = CronLogger(anima_dir)
            self._background_lock = asyncio.Lock()
            self._status_slots: dict = {}
            self._task_slots: dict = {}
            self._active_cron_commands: dict = {}
            self._last_activity = None
            self._notify_lock_released_count = 0

        def _notify_lock_released(self) -> None:
            self._notify_lock_released_count += 1

        def _mark_busy_start(self) -> None:
            pass

        def _mark_busy_progress(self) -> None:
            pass

    from core.runtime.scheduler_manager import SchedulerManager

    class FakeScheduler:
        def __init__(self, root: Path, owner: str, anima_dir: Path) -> None:
            self._anima_name = owner
            self._anima_dir = anima_dir
            self._anima = FakeAnimaImpl(root, owner, anima_dir)
            self._cron_running: set[str] = set()
            self._direct_cron_tasks: set = set()
            self._task_runner_supervisor = FakeSupervisor(root, owner, anima_dir)
            self.events: list[dict] = []
            self.finished: list[str] = []
            self._emit_event = lambda event_type, payload: self.events.append(
                {"type": event_type, "payload": payload}
            )

        def _log_cron_event(self, task, event: str, reason: str = "") -> None:
            try:
                self._anima.memory.append_cron_event(
                    task.name,
                    event,
                    reason=reason,
                    schedule=task.schedule,
                )
            except Exception:
                pass

        def _finish_cron_occurrence(self, task_name: str) -> None:
            self.finished.append(task_name)

        async def _run_command_cron(self, task, *, dispatcher=None):
            return await SchedulerManager._run_command_cron(self, task, dispatcher=dispatcher)

        async def _run_cron_task(self, task, *, rerun: bool = False) -> None:
            await SchedulerManager._run_cron_task(self, task, rerun=rerun)

    return {
        "FakeScheduler": FakeScheduler,
    }


async def execute_case(
    case_name: str,
    task,
    *,
    state_label: str,
    rerun: bool = False,
    bridge_enabled: bool = False,
    bridge_config: dict | None = None,
    timeout: float | None = None,
    cancel_marker: str | None = None,
    fake_bridge: Path,
    fake_bridge_path: Path,
) -> dict:
    from core.anima import lifecycle
    from core.runtime import cron_followup

    class_bundle = build_env()
    FakeScheduler = class_bundle["FakeScheduler"]

    old_timeout = lifecycle._CRON_COMMAND_TIMEOUT_SECONDS
    if timeout is not None:
        lifecycle._CRON_COMMAND_TIMEOUT_SECONDS = timeout

    try:
        with tempfile.TemporaryDirectory(prefix=f"aw-cmdcron-{case_name}-") as tmp:
            root = Path(tmp).resolve()
            anima_dir = root / "animas" / OWNER
            anima_dir.mkdir(parents=True, exist_ok=True)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(root)

            if bridge_enabled:
                marker = root / "run" / "cron-v2" / "enabled" / OWNER
                write_text(marker, "")
                write_json(root / "fake-bridge-config.json", bridge_config or {})

            scheduler = FakeScheduler(root, OWNER, anima_dir)
            if cancel_marker is not None:
                runner = asyncio.create_task(scheduler._run_cron_task(task, rerun=rerun))
                deadline = time.monotonic() + 10.0
                while not (root / cancel_marker).exists():
                    if runner.done():
                        break
                    if time.monotonic() > deadline:
                        raise RuntimeError(f"marker {cancel_marker} did not appear for {case_name}")
                    await asyncio.sleep(0.01)
                runner.cancel()
                try:
                    await runner
                except asyncio.CancelledError:
                    pass
            else:
                await scheduler._run_cron_task(task, rerun=rerun)

            result = None
            for event in scheduler.events:
                if event["type"] == "anima.cron":
                    result = event["payload"].get("result")

            followup = None
            if scheduler._task_runner_supervisor.followups:
                entry = scheduler._task_runner_supervisor.followups[-1]
                followup = {
                    "task": entry["task"],
                    "command_output": normalize_text(
                        entry["command_output"], root, fake_bridge_path
                    ),
                }

            success = False
            if case_name == "bridge_duplicate":
                success = True
            elif result is not None:
                success = result.get("exit_code", 1) == 0

            return {
                "name": case_name,
                "state": state_label,
                "success": success,
                "task": task.model_dump(mode="json"),
                "rerun": rerun,
                "timeout_seconds": timeout,
                "bridge_enabled": bridge_enabled,
                "bridge_config": bridge_config or {},
                "cancel_marker": cancel_marker,
                "result": normalize_result(result, root, fake_bridge_path),
                "followup": followup,
                "activity_lines": read_activity_lines(anima_dir, root, fake_bridge_path),
                "cron_log_lines": read_cron_log_lines(anima_dir, root, fake_bridge_path),
                "fingerprint_state": read_fingerprint_state(anima_dir),
                "bridge_calls": read_bridge_calls(root, fake_bridge_path),
            }
    finally:
        lifecycle._CRON_COMMAND_TIMEOUT_SECONDS = old_timeout


async def run_followup_sequence() -> dict:
    from core.runtime import cron_followup

    output = "repeat output\n"
    with tempfile.TemporaryDirectory(prefix="aw-cmdcron-followup-") as tmp:
        root = Path(tmp).resolve()
        anima_dir = root / "animas" / OWNER
        anima_dir.mkdir(parents=True, exist_ok=True)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(root)
        decisions = []
        snapshots = []
        for offset_hours in (0, 2, 7):
            now = FIXED + timedelta(hours=offset_hours)
            decisions.append(
                cron_followup.should_suppress_cron_followup(
                    anima_dir, "repeat-task", output, now=now
                )
            )
            snapshots.append(read_fingerprint_state(anima_dir))
        return {
            "task": "repeat-task",
            "output": output,
            "decisions": decisions,
            "fingerprint_states": snapshots,
        }


def run_followup_policy() -> list[dict]:
    from core.runtime.cron_followup import command_followup_output

    cases = [
        {
            "name": "trigger_heartbeat_false",
            "task": {"name": "policy-1", "schedule": "* * * * *", "trigger_heartbeat": False},
            "result": {"exit_code": 0, "stdout": "quiet\n", "stderr": ""},
        },
        {
            "name": "nonzero_exit",
            "task": {"name": "policy-2", "schedule": "* * * * *"},
            "result": {"exit_code": 3, "stdout": " out \n", "stderr": ""},
        },
        {
            "name": "stderr_nonempty",
            "task": {"name": "policy-3", "schedule": "* * * * *"},
            "result": {"exit_code": 0, "stdout": "out\n", "stderr": " warn \n"},
        },
        {
            "name": "empty_stdout_success",
            "task": {"name": "policy-4", "schedule": "* * * * *"},
            "result": {"exit_code": 0, "stdout": " \n", "stderr": ""},
        },
        {
            "name": "skip_pattern_match",
            "task": {"name": "policy-5", "schedule": "* * * * *", "skip_pattern": "^quiet"},
            "result": {"exit_code": 0, "stdout": "quiet result\n", "stderr": ""},
        },
        {
            "name": "skip_pattern_invalid",
            "task": {"name": "policy-6", "schedule": "* * * * *", "skip_pattern": "("},
            "result": {"exit_code": 0, "stdout": "visible result\n", "stderr": ""},
        },
        {
            "name": "unicode_output",
            "task": {"name": "policy-7", "schedule": "* * * * *"},
            "result": {"exit_code": 0, "stdout": "こんにちは\n", "stderr": ""},
        },
    ]
    results = []
    for case in cases:
        task = make_task(
            case["task"]["name"],
            command="ignored",
            schedule=case["task"]["schedule"],
            trigger_heartbeat=case["task"].get("trigger_heartbeat", True),
            skip_pattern=case["task"].get("skip_pattern"),
        )
        # For trigger_heartbeat=False, keep the Pydantic model identical to
        # what the Rust side deserializes.
        if not case["task"].get("trigger_heartbeat", True):
            task = make_task(case["task"]["name"], command="ignored", trigger_heartbeat=False)
        output = command_followup_output(task, case["result"])
        results.append(
            {
                "name": case["name"],
                "task": {
                    "name": case["task"]["name"],
                    "schedule": case["task"]["schedule"],
                    "command": "ignored",
                    "type": "command",
                    "trigger_heartbeat": case["task"].get("trigger_heartbeat", True),
                    "skip_pattern": case["task"].get("skip_pattern"),
                },
                "result": case["result"],
                "expected": output,
            }
        )
    return results


async def generate(out_dir: Path) -> None:
    out_dir = out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    fake_bridge_path = out_dir / "fake_bridge.py"
    shutil.copy2(SOURCE_FAKE_BRIDGE, fake_bridge_path)
    os.chmod(fake_bridge_path, 0o755)

    install_frozen_time()
    install_fake_bridge(fake_bridge_path)

    long_padding = "abcdefghij" * 10
    direct_large_command = (
        f"long='{long_padding}'; "
        "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do "
        'echo "stdout-$i-$long"; done; '
        "for i in 1 2 3 4 5 6 7 8 9 10 11 12; do "
        'echo "stderr-$i" >&2; done'
    )

    cases = []
    cases.append(
        await execute_case(
            "direct_success",
            make_task("direct-success", command="printf 'hello\\nworld\\n'"),
            state_label="ran",
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "direct_nonzero",
            make_task(
                "direct-nonzero",
                command="printf 'oops'; printf 'bad' >&2; exit 3",
            ),
            state_label="ran",
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "direct_timeout",
            make_task("direct-timeout", command="sleep 30"),
            state_label="ran",
            timeout=0.25,
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "direct_large",
            make_task("direct-large", command=direct_large_command),
            state_label="ran",
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "direct_rerun",
            make_task("direct-rerun", command="printf 'rerun\\n'"),
            state_label="ran",
            rerun=True,
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_success",
            make_task(
                "bridge-success",
                command="echo bridge ignored",
                schedule="*/5 * * * *",
            ),
            state_label="ran",
            bridge_enabled=True,
            bridge_config={"exec": {"stdout": "bridge ok\n", "stderr": "", "exit_code": 0}},
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_failure",
            make_task("bridge-failure", command="echo bridge ignored"),
            state_label="ran",
            bridge_enabled=True,
            bridge_config={"exec": {"stdout": "boom\n", "stderr": "bad\n", "exit_code": 2}},
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_duplicate",
            make_task("bridge-duplicate", command="echo bridge ignored"),
            state_label="duplicate",
            bridge_enabled=True,
            bridge_config={"claim": "duplicate"},
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_claim_failure",
            make_task("bridge-claim-failure", command="echo bridge ignored"),
            state_label="claim_failed",
            bridge_enabled=True,
            bridge_config={"claim": "fail", "claim_exit": 7, "claim_stderr": "boom claim\n"},
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_rerun_skip",
            make_task("bridge-rerun-skip", command="echo bridge ignored"),
            state_label="rerun_skipped",
            rerun=True,
            bridge_enabled=True,
            bridge_config={},
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )
    cases.append(
        await execute_case(
            "bridge_interrupted",
            make_task("bridge-interrupted", command="echo bridge ignored"),
            state_label="interrupted",
            bridge_enabled=True,
            bridge_config={
                "exec": {
                    "marker": "exec-started",
                    "sleep": 30,
                    "stdout": "never\n",
                    "stderr": "",
                    "exit_code": 0,
                }
            },
            cancel_marker="exec-started",
            fake_bridge=SOURCE_FAKE_BRIDGE,
            fake_bridge_path=fake_bridge_path,
        )
    )

    fixture = {
        "fixed_now": FIXED.isoformat(),
        "claim_id": CLAIM_ID,
        "cases": cases,
        "followup_sequence": await run_followup_sequence(),
        "followup_policy": run_followup_policy(),
    }
    write_json(out_dir / "expected" / "command_cron.json", fixture)
    print(f"wrote command_cron fixture to {out_dir}")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: command_cron.py <out-dir>")
    asyncio.run(generate(Path(sys.argv[1])))


if __name__ == "__main__":
    main()
