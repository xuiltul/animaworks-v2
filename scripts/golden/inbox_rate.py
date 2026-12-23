#!/usr/bin/env python3
"""Generate v1 inbox rate-limiter goldens with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/inboxlane/scripts/golden/inbox_rate.py \
    /Users/user/dev/animaworks-v2-feat/inboxlane/tests/fixtures/rt/inbox_rate

The fixture contains only seed scripts and expected raw traces.  Every scenario
runs against a synthetic DATA directory in a throwaway temp root; the temp root
is removed in a ``finally`` around the whole of ``main``.  ``ANIMAWORKS_DATA_DIR``
is pointed at the synthetic DATA before v1 ``core`` is imported, so the script
never touches a real data dir or an empty ``HOME``.
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

TZ = timezone(timedelta(hours=9))
BASE_DT = datetime(2026, 1, 2, 3, 4, 5, tzinfo=TZ)
BASE_TS = BASE_DT.timestamp()
EXPECTED = "expected"


def fmt_time(ts: float | None) -> str:
    if ts is None:
        return "-"
    dt = datetime.fromtimestamp(ts, TZ)
    if dt.microsecond == 0:
        return dt.strftime("%Y-%m-%dT%H:%M:%S%:z")
    return dt.isoformat(timespec="microseconds")


def fmt_num(value: float) -> str:
    if float(value).is_integer():
        return str(int(value))
    return str(value)


def fmt_bool(value: bool) -> str:
    return "true" if value else "false"


def write_json(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, ensure_ascii=False) + "\n", encoding="utf-8")


class FakeClock:
    def __init__(self) -> None:
        self.now = BASE_TS


class FakeTimeProxy:
    def __init__(self, clock: FakeClock) -> None:
        self._clock = clock

    def monotonic(self) -> float:
        return self._clock.now

    def __getattr__(self, name: str):
        return getattr(time, name)


class FakeTimer:
    def __init__(self, due_at: float, callback, args, kwargs) -> None:
        self.due_at = due_at
        self.callback = callback
        self.args = args
        self.kwargs = kwargs
        self.cancelled = False

    def cancel(self) -> None:
        self.cancelled = True


class AsyncioProxy:
    def __init__(self, fake_wait_for) -> None:
        # Instance attribute keeps the plain function unbound, so the caller
        # frame seen by fake_wait_for is v1's inbox_watcher_loop.
        self.wait_for = fake_wait_for

    def __getattr__(self, name: str):
        return getattr(asyncio, name)


class Driver:
    def __init__(self, limiter, clock: FakeClock, loop, module, quiet_seconds: float,
                 max_wait_seconds: float, inbox_dir: Path, anima_dir: Path, scheduler) -> None:
        self.limiter = limiter
        self.clock = clock
        self.loop = loop
        self.module = module
        self.quiet_seconds = quiet_seconds
        self.max_wait_seconds = max_wait_seconds
        self.inbox_dir = inbox_dir
        self.anima_dir = anima_dir
        self.scheduler = scheduler
        self.external_busy = False
        self.wait_state: dict | None = None
        self.quiet_snapshot = {
            "quiet_wait_started_at": None,
            "quiet_wait_last_arrival_at": None,
            "quiet_wait_message_count": 0,
        }
        self.spawned: list[asyncio.Task] = []
        self.run_tasks: set[asyncio.Task] = set()
        self.finish_futures: dict[asyncio.Task, asyncio.Future] = {}
        self.watcher_task: asyncio.Task | None = None

    async def start(self) -> None:
        self.watcher_task = asyncio.create_task(self.limiter.inbox_watcher_loop())
        await self._settle()

    async def stop(self) -> None:
        if self.watcher_task is not None:
            self.watcher_task.cancel()
            try:
                await self.watcher_task
            except asyncio.CancelledError:
                pass
        for task in self.spawned:
            if not task.done():
                task.cancel()
                try:
                    await task
                except asyncio.CancelledError:
                    pass
            elif not task.cancelled():
                exc = task.exception()
                if exc is not None:
                    raise exc

    def _fake_wait_for(self, awaitable, timeout):
        frame = sys._getframe(1)
        self.quiet_snapshot = {
            "quiet_wait_started_at": frame.f_locals.get("quiet_wait_started_at"),
            "quiet_wait_last_arrival_at": frame.f_locals.get("quiet_wait_last_arrival_at"),
            "quiet_wait_message_count": int(frame.f_locals.get("quiet_wait_message_count", 0)),
        }
        if asyncio.iscoroutine(awaitable):
            awaitable.close()
        future = self.loop.create_future()
        self.wait_state = {
            "start": self.clock.now,
            "timeout": float(timeout),
            "future": future,
        }

        async def wait_decision():
            decision = await future
            if decision == "timeout":
                raise TimeoutError
            return True

        return wait_decision()

    def _fake_spawn(self, coro, name=None):
        task = asyncio.create_task(coro, name=name)
        self.spawned.append(task)
        return task

    def _fake_call_later(self, delay, callback, *args, **kwargs):
        return FakeTimer(self.clock.now + float(delay), callback, args, kwargs)

    async def _settle(self) -> None:
        for _ in range(200):
            await asyncio.sleep(0)
            if self.wait_state is None:
                continue
            ready = True
            for task in self.spawned:
                if task.done():
                    if not task.cancelled() and task.exception() is not None:
                        raise task.exception()
                    continue
                if task in self.run_tasks and self.finish_futures.get(task) is not None:
                    continue
                ready = False
                break
            if ready:
                return
        raise RuntimeError("v1 watcher/run did not settle")

    async def _release_wait(self, decision: str) -> None:
        state = self.wait_state
        if state is None:
            raise RuntimeError("watcher was not waiting")
        self.wait_state = None
        state["future"].set_result(decision)
        await self._settle()

    async def _release_due(self, now: float) -> None:
        while True:
            if self.wait_state is None:
                await self._settle()
            state = self.wait_state
            if state is None:
                raise RuntimeError("watcher is not waiting")
            if self.limiter._inbox_wake_event.is_set():
                await self._release_wait("wake")
                continue
            deadline = state["start"] + state["timeout"]
            if now >= deadline:
                await self._release_wait("timeout")
                continue
            break

    def _fire_due_timers(self, now: float) -> None:
        timer = self.limiter._deferred_timer
        if timer is not None and not timer.cancelled and timer.due_at <= now:
            timer.callback(*timer.args, **timer.kwargs)

    def _active_run_task(self):
        for task in self.run_tasks:
            if not task.done():
                return task
        return None

    def _fake_run_inbox(self):
        async def run():
            task = asyncio.current_task()
            self.run_tasks.add(task)
            future = self.loop.create_future()
            self.finish_futures[task] = future
            return await future
        return run

    def snapshot(self) -> dict:
        limiter = self.limiter
        timer = limiter._deferred_timer
        deferred_due = None if timer is None or getattr(timer, "cancelled", False) else timer.due_at
        failure_until = limiter._failure_retry_until
        disabled_log = limiter._last_disabled_skip_log
        snapshot = self.quiet_snapshot
        return {
            "pending": bool(limiter._pending_trigger),
            "accepting": bool(limiter._accepting_work),
            "running": self._active_run_task() is not None,
            "wake": bool(limiter._inbox_wake_event.is_set()),
            "deferred_due": deferred_due,
            "trigger_due": bool(limiter._deferred_trigger_due),
            "failure_retry_until": failure_until if failure_until > 0 else None,
            "quiet_started": snapshot["quiet_wait_started_at"],
            "quiet_last": snapshot["quiet_wait_last_arrival_at"],
            "quiet_count": snapshot["quiet_wait_message_count"],
            "anima_busy": self.external_busy,
            "disabled_skip_log": disabled_log if disabled_log > 0 else None,
            "silent": False,
            "unread": len(list(self.inbox_dir.glob("*.json"))),
            "enabled": bool(self._enabled()),
        }

    def _enabled(self) -> bool:
        from core.platform.status_store import read_status
        return bool(read_status(self.anima_dir).get("enabled", True))

    async def run_step(self, step: dict) -> tuple[str, str]:
        op = step["op"]
        now = self.clock.now
        if op in ("add_file", "message"):
            filename = step["file"]
            write_json(self.inbox_dir / filename, step["message"])
            if op == "message":
                self.limiter._inbox_wake_event.set()
            return f"{op} {filename}", "-"
        if op == "remove_file":
            filename = step["file"]
            (self.inbox_dir / filename).unlink()
            return f"remove_file {filename}", "-"
        if op == "set_enabled":
            enabled = bool(step["enabled"])
            write_json(self.anima_dir / "status.json", {"enabled": enabled})
            return f"set_enabled {fmt_bool(enabled)}", "-"
        if op == "set_lock_busy":
            busy = bool(step["busy"])
            self.external_busy = busy
            self.scheduler.heartbeat_running = busy
            return f"set_lock_busy {fmt_bool(busy)}", "-"
        if op == "lock_released":
            self.external_busy = False
            self.scheduler.heartbeat_running = False
            self.limiter.on_anima_lock_released()
            return "lock_released", "-"
        if op == "next_due":
            state = self.snapshot()
            due = compute_next_due(state, now, self.quiet_seconds, self.max_wait_seconds)
            return "next_due", fmt_time(due) if due is not None else "-"
        if op == "begin":
            active = self._active_run_task()
            if active is not None:
                if self.limiter._inbox_wake_event.is_set() and self.wait_state is not None:
                    await self._release_wait("wake")
                state = self.snapshot()
                return "begin", begin_decision(state, False, now, self.quiet_seconds, self.max_wait_seconds)
            self._fire_due_timers(now)
            before = len(self.spawned)
            await self._release_due(now)
            new_tasks = self.spawned[before:]
            began = any(task in self.run_tasks and not task.done() for task in new_tasks)
            state = self.snapshot()
            return "begin", begin_decision(state, began, now, self.quiet_seconds, self.max_wait_seconds)
        if op == "finish":
            active = self._active_run_task()
            if active is None:
                raise RuntimeError("finish without an active run")
            success = bool(step.get("success", True))
            action = str(step.get("action", ""))
            reason = str(step.get("reason", ""))
            wrapper = {
                "success": success,
                "result": {
                    "action": action,
                    "reason": reason,
                    "summary": "golden",
                },
            }
            self.finish_futures[active].set_result(wrapper)
            await self._settle()
            state = self.snapshot()
            event = f"finish success={fmt_bool(success)} action={action} reason={reason or '-'}"
            return event, finish_decision(state, now)
        if op == "quiesce":
            self.limiter.quiesce()
            return "quiesce", "quiesced"
        raise ValueError(f"unknown op: {op}")


def compute_next_due(state: dict, now: float, quiet_seconds: float, max_wait_seconds: float):
    if not state["accepting"] or state["running"]:
        return None
    if state["wake"]:
        return now
    due = now + 45.0
    if state["deferred_due"] is not None:
        due = min(due, state["deferred_due"])
    if state["quiet_started"] is not None:
        started = state["quiet_started"]
        if quiet_seconds <= 0:
            due = min(due, now)
        else:
            last = state["quiet_last"] if state["quiet_last"] is not None else started
            quiet_deadline = last + quiet_seconds
            max_deadline = started + max_wait_seconds
            deadline = min(quiet_deadline, max_deadline)
            due = min(due, deadline)
    return due


def begin_decision(state: dict, began: bool, now: float, quiet_seconds: float,
                   max_wait_seconds: float) -> str:
    if began:
        return "run now"
    if state["running"]:
        return "skip (running)"
    if not state["accepting"]:
        return "skip (quiesced)"
    if state["unread"] == 0:
        return "skip (no unread)"
    if not state["enabled"]:
        return "skip (disabled)"
    if state["deferred_due"] is not None and state["deferred_due"] > now:
        return f"defer until {fmt_time(state['deferred_due'])}"
    if state["quiet_started"] is not None:
        started = state["quiet_started"]
        last = state["quiet_last"] if state["quiet_last"] is not None else started
        deadline = min(last + quiet_seconds, started + max_wait_seconds)
        if deadline > now:
            return f"defer until {fmt_time(deadline)}"
    return "skip"


def finish_decision(state: dict, now: float) -> str:
    if state["deferred_due"] is not None and state["deferred_due"] > now:
        return f"defer until {fmt_time(state['deferred_due'])}"
    if state["wake"]:
        return "wake now"
    return "idle"


def format_state(state: dict) -> str:
    return " ".join(
        [
            f"pending={fmt_bool(state['pending'])}",
            f"accepting={fmt_bool(state['accepting'])}",
            f"running={fmt_bool(state['running'])}",
            f"wake={fmt_bool(state['wake'])}",
            f"deferred_due={fmt_time(state['deferred_due'])}",
            f"trigger_due={fmt_bool(state['trigger_due'])}",
            f"failure_retry_until={fmt_time(state['failure_retry_until'])}",
            f"quiet_started={fmt_time(state['quiet_started'])}",
            f"quiet_last={fmt_time(state['quiet_last'])}",
            f"quiet_count={state['quiet_count']}",
            f"anima_busy={fmt_bool(state['anima_busy'])}",
            f"disabled_skip_log={fmt_time(state['disabled_skip_log'])}",
            f"silent={fmt_bool(state['silent'])}",
            f"unread={state['unread']}",
            f"enabled={fmt_bool(state['enabled'])}",
        ]
    )


async def scenario_body(script: dict, data: Path, anima_dir: Path, inbox_dir: Path) -> str:
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    from core.config import invalidate_cache
    invalidate_cache()
    from core.messaging.messenger import Messenger
    from core.runtime import inbox_rate_limiter as v1mod

    quiet_seconds = float(script["quiet_seconds"])
    max_wait_seconds = float(script["max_wait_seconds"])
    write_json(data / "config.json", {
        "inbox": {
            "inbox_quiet_seconds": quiet_seconds,
            "inbox_quiet_max_wait_seconds": max_wait_seconds,
        },
    })

    clock = FakeClock()
    loop = asyncio.get_running_loop()
    messenger = Messenger(data / "shared", "alice")
    anima = __import__("unittest.mock", fromlist=["MagicMock"]).MagicMock()
    anima.anima_dir = anima_dir
    anima.name = "alice"
    anima.messenger = messenger
    anima.agent = __import__("types").SimpleNamespace(model_config=None)
    scheduler = __import__("types").SimpleNamespace(
        heartbeat_running=False,
        _task_runner_supervisor=__import__("types").SimpleNamespace(run_inbox=None),
    )
    limiter = v1mod.InboxRateLimiter(
        anima=anima,
        anima_name="alice",
        shutdown_event=asyncio.Event(),
        scheduler_mgr=scheduler,
    )
    limiter._start_inbox_observer = lambda _loop: None

    driver = Driver(
        limiter=limiter,
        clock=clock,
        loop=loop,
        module=v1mod,
        quiet_seconds=quiet_seconds,
        max_wait_seconds=max_wait_seconds,
        inbox_dir=inbox_dir,
        anima_dir=anima_dir,
        scheduler=scheduler,
    )
    scheduler._task_runner_supervisor.run_inbox = driver._fake_run_inbox()

    original_time = v1mod.time
    original_asyncio = v1mod.asyncio
    original_spawn = v1mod.spawn
    original_call_later = loop.call_later
    v1mod.time = FakeTimeProxy(clock)
    v1mod.asyncio = AsyncioProxy(driver._fake_wait_for)
    v1mod.spawn = driver._fake_spawn
    loop.call_later = driver._fake_call_later
    try:
        await driver.start()
        lines = [
            f"scenario={script['name']} quiet_seconds={fmt_num(quiet_seconds)} "
            f"max_wait_seconds={fmt_num(max_wait_seconds)}"
        ]
        for step in script["steps"]:
            now = BASE_TS + float(step["at"])
            clock.now = now
            event, decision = await driver.run_step(step)
            state = driver.snapshot()
            lines.append(
                f"{fmt_time(now)} | {event} | decision={decision} | state={format_state(state)}"
            )
        return "\n".join(lines) + "\n"
    finally:
        await driver.stop()
        loop.call_later = original_call_later
        v1mod.time = original_time
        v1mod.asyncio = original_asyncio
        v1mod.spawn = original_spawn


def run_scenario(script: dict, tmp_root: Path, run_label: str) -> str:
    data = tmp_root / run_label / script["name"] / "data"
    anima_dir = data / "animas" / "alice"
    inbox_dir = data / "shared" / "inbox" / "alice"
    inbox_dir.mkdir(parents=True)
    anima_dir.mkdir(parents=True)
    write_json(anima_dir / "status.json", {"enabled": True})
    return asyncio.run(scenario_body(script, data, anima_dir, inbox_dir))


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: inbox_rate.py <fixture-dir>")
    raw = Path(sys.argv[1])
    resolved = raw.resolve()
    if ".." in raw.parts or resolved.name != "inbox_rate":
        raise SystemExit("fixture dir must be named inbox_rate and contain no '..'")
    script_dir = resolved / "seed" / "scripts"
    expected_dir = resolved / EXPECTED
    scripts = sorted(
        ((json.loads(path.read_text(encoding="utf-8")), path)
         for path in script_dir.glob("*.json")),
        key=lambda item: item[1].name,
    )
    if not scripts:
        raise SystemExit(f"no seed scripts under {script_dir}")
    tmp_root = Path(tempfile.mkdtemp(prefix="rt_inbox_rate_"))
    try:
        expected_dir.mkdir(parents=True, exist_ok=True)
        for script, _path in scripts:
            first = run_scenario(script, tmp_root, "a")
            second = run_scenario(script, tmp_root, "b")
            if first.encode("utf-8") != second.encode("utf-8"):
                raise AssertionError(f"non-deterministic trace for {script['name']}")
            (expected_dir / f"{script['name']}.txt").write_text(first, encoding="utf-8")
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
