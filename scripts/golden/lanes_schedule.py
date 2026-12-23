#!/usr/bin/env python3
"""Generate v1 golden data for the Rust schedule lane.

Usage (run from the v1 checkout, with an empty DATA dir):

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR="$(mktemp -d)" \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/sched/scripts/golden/lanes_schedule.py \
    /Users/user/dev/animaworks-v2-feat/sched/tests/fixtures/rt/lanes_schedule

The generator writes only ``inputs/`` and ``expected/`` below the output
directory.  Temporary state is created under a private temp root and every
occurrence of that root is replaced with ``<ROOT>`` before writing JSON.
"""
from __future__ import annotations

import json
import logging
import os
import shutil
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import patch

# Deterministic timezone / data dir before importing v1 modules.
os.environ["TZ"] = "Asia/Tokyo"
try:
    time.tzset()
except AttributeError:
    pass
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
sys.path.insert(0, os.getcwd())

_TMP_RAW = tempfile.mkdtemp(prefix="lanes_schedule_")
ROOT = Path(_TMP_RAW).resolve()
DATA = ROOT / "data"
DATA.mkdir(parents=True, exist_ok=True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)

from core.activity.logger import ActivityLogger  # noqa: E402
from core.anima.heartbeat_pacing import (  # noqa: E402
    effective_interval_minutes,
    read_base_interval,
)
from core.runtime import scheduler_manager  # noqa: E402
from core.runtime.schedule_parser import (  # noqa: E402
    parse_cron_md,
    parse_heartbeat_config,
    parse_schedule,
)
from core.runtime.scheduler_manager import SchedulerManager  # noqa: E402
from core.schemas import CronTask  # noqa: E402

JST = timezone(timedelta(hours=9))


def dt(value: str) -> datetime:
    return datetime.fromisoformat(value)


def dump(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(value, ensure_ascii=False, indent=2) + "\n"
    path.write_text(text, encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


class CaptureHandler(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.WARNING)
        self.messages: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        if record.levelno >= logging.WARNING:
            self.messages.append(record.getMessage())


def capture_warnings(logger_names: list[str], fn):
    handler = CaptureHandler()
    loggers = [logging.getLogger(name) for name in logger_names]
    old = [(lg, lg.propagate) for lg in loggers]
    for lg in loggers:
        lg.propagate = False
        lg.addHandler(handler)
    try:
        result = fn()
    finally:
        for lg, propagate in old:
            lg.removeHandler(handler)
            lg.propagate = propagate
    return result, handler.messages


def normalize(value):
    raw = _TMP_RAW
    resolved = str(ROOT)
    pairs = sorted({resolved, raw}, key=len, reverse=True)
    if isinstance(value, str):
        for needle in pairs:
            value = value.replace(needle, "<ROOT>")
        return value
    if isinstance(value, list):
        return [normalize(item) for item in value]
    if isinstance(value, dict):
        return {key: normalize(item) for key, item in value.items()}
    return value


# ── Sentinel / static inputs ─────────────────────────────────────────────

CRON_CASES: list[tuple[str, str]] = [
    (
        "basic_quotes_comments",
        """## 朝の挨拶
schedule: "0 9 * * *"  # 毎朝
type: command # コマンド
description: 朝の挨拶
command: "echo hello" # 出力
skip_pattern: "hello" # skip
trigger_heartbeat: FALSE # no heartbeat
""",
    ),
    (
        "tool_args_skills",
        """## ツール実行
schedule: */10 * * * *
type: command
tool: notify
args:
  channel: general
  count: 3
skills:
  - skill/a
  - skill/b
trigger_heartbeat: no
""",
    ),
    (
        "llm_code_block",
        """## コード付き
schedule: 0 9 * * 1-5
type: llm
Here is code:
```bash
echo hi
```
""",
    ),
    (
        "empty_schedule_command",
        """## 空のスケジュール
schedule:
type: command
command: echo hi
""",
    ),
    (
        "invalid_skip_pattern",
        """## 壊れたスキップ
schedule: 5 4 * * *
description line
skip_pattern: "["
""",
    ),
    (
        "invalid_args_yaml",
        """## args壊れ
schedule: 0 1 * * *
args:
  key: [unclosed
""",
    ),
    (
        "invalid_skills_yaml",
        """## skills壊れ
schedule: 0 2 * * *
skills: [unclosed
""",
    ),
    (
        "skills_flow_list",
        """## skillsフロー
schedule: 0 2 * * *
skills: [alpha, beta]
""",
    ),
    (
        "skip_quotes_hash",
        """## スキップ
schedule: 0 3 * * *
skip_pattern: "x#y" # comment
trigger_heartbeat: 0
""",
    ),
    (
        "list_prefix_html_comment",
        """<!--
## コメント内
schedule: 0 0 * * *
-->
## 実タスク
- schedule: 7 8 * * 1-5
- type: command
- command: /bin/true # comment
- trigger_heartbeat: yes
""",
    ),
    (
        "multiline_description",
        """## 説明タスク
schedule: 30 12 * * *
type: llm
Line one
Line two

After blank
""",
    ),
    (
        "posix_dow_nested_args",
        """## 曜日
schedule: 0 6 * * 0-4
type: command
tool: run
args:
  a: 1
  nested:
    b: true
""",
    ),
    (
        "quoted_trigger_false",
        """## 引用トリガー
schedule: 0 7 * * *
type: llm
trigger_heartbeat: "false"
""",
    ),
    (
        "invalid_cron_and_quoted_skip",
        """## 不正な cron
schedule: 61 9 * * *
type: command
command: echo bad
## 引用スキップ
schedule: 0 4 * * *
skip_pattern: 'a"b'
""",
    ),
    (
        "mixed_inline_comments",
        """## mixed fields
schedule: "0 11 * * *" # daily
type: llm # model
tool: t # inline
skip_pattern: "x # not comment" # comment
trigger_heartbeat: False # off
""",
    ),
]

STRIP_CASES: list[tuple[str, str]] = [
    (
        "comments_and_fence",
        """Before
<!-- schedule: 0 9 * * * -->
```
## Fenced
schedule: */5 * * * *
```
After
""",
    ),
    (
        "nested_markers",
        """## Real
schedule: 0 9 * * *
```md
<!-- not a comment marker inside fence -->
```
Text
""",
    ),
    (
        "no_docs",
        """## Plain
schedule: 15 10 * * *
""",
    ),
]

HEARTBEAT_CASES: list[tuple[str, str]] = [
    ("section_japanese_cross_midnight", "## 活動時間\n22:00 - 06:00\n"),
    ("section_kansu_daytime", "### 稼働時間\n9:00-17:30\n## Other\n"),
    ("label_active_hours_full_day", "Active Hours: 0:00 - 24:00\n"),
    ("section_korean", "## 활동 시간\n7:30 - 20:00\n"),
    ("label_japanese_invalid_end", "活動時間：23:00 - 25:00\n"),
    ("heading_boundary_no_range", "## 活動時間\n説明だけ\n## 別見出し\n8:00-9:00\n"),
]

SCHEDULE_CASES: list[str] = [
    "0 9 * * *",
    "*/5 * * * *",
    "0,30 8-18 * * 1-5",
    "15 10 * * 0-4",
    "15 10 * * 0,6",
    "0 0 * * 7",
    "0 0 * * 1-5/2",
    "0 0 * * */2",
    "0 0 29 2 *",
    "0 0 * * SUN",
    " 0 9 * * * ",
    "",
    "   ",
    "not a cron",
    "0 9 * *",
    "0 9 * * * *",
    "60 9 * * *",
    "0 25 * * *",
    "*/0 * * * *",
    "0 0 31 2 *",
]

TRIGGER_NOWS: list[str] = [
    "2026-01-31T23:59:30+09:00",
    "2026-02-28T12:00:00+09:00",
    "2026-03-01T00:00:00+09:00",
    "2026-12-20T16:40:00+09:00",
    "2026-12-21T00:00:00+09:00",
    "2028-02-28T23:59:59+09:00",
]

# ── Heartbeat state definitions ──────────────────────────────────────────

HEARTBEAT_STATES: list[dict] = [
    {
        "id": "high_activity_interval_due",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 200,
        "status": {"heartbeat_interval_minutes": 30},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 3,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:15:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {
            "state/heartbeat_done.json": json.dumps(
                {
                    "ts": "2026-12-20T16:15:00+09:00",
                    "next_wake_minutes": 5,
                    "wake_reason": "interval",
                }
            )
        },
    },
    {
        "id": "low_activity_interval_not_elapsed",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 50,
        "status": {"heartbeat_interval_minutes": 2000},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 0,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:00:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {},
    },
    {
        "id": "self_scheduled_due",
        "anima_name": "alice",
        "now": "2026-12-20T16:30:00+09:00",
        "config_interval": 60,
        "activity_level": 100,
        "status": {"heartbeat_interval_minutes": 60},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 0,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:00:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {
            "state/heartbeat_next.json": json.dumps(
                {
                    "set_at": "2026-12-20T16:05:00+09:00",
                    "due_at": "2026-12-20T16:25:00+09:00",
                    "minutes": 20,
                    "requested_minutes": 20,
                    "interval_minutes": 60,
                    "reason": "waiting_for_reply",
                }
            )
        },
    },
    {
        "id": "outside_active_hours",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 100,
        "status": {},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": 22,
        "active_end": 6,
        "first_check_offset": 5,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:10:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {},
    },
    {
        "id": "cross_midnight_first_heartbeat",
        "anima_name": "alice",
        "now": "2026-12-21T02:00:00+09:00",
        "config_interval": 30,
        "activity_level": 100,
        "status": {},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": 22,
        "active_end": 6,
        "first_check_offset": 0,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [],
        "files": {},
    },
    {
        "id": "awaiting_initial_setup",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 100,
        "status": {},
        "heartbeat_enabled": True,
        "accepting_work": True,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 0,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:10:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {"BOOTSTRAP.md": "setup in progress\n"},
    },
    {
        "id": "heartbeat_disabled",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 100,
        "status": {},
        "heartbeat_enabled": False,
        "accepting_work": True,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 0,
        "first_check_done": True,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:10:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {},
    },
    {
        "id": "not_accepting_work",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "config_interval": 30,
        "activity_level": 100,
        "status": {},
        "heartbeat_enabled": True,
        "accepting_work": False,
        "active_start": None,
        "active_end": None,
        "first_check_offset": 0,
        "first_check_done": False,
        "min_next_wake_minutes": 20,
        "activity_entries": [
            {"ts": "2026-12-20T16:10:00+09:00", "type": "heartbeat_start", "content": "hb"}
        ],
        "files": {},
    },
]

# ── Cron setup / occurrences / recovery definitions ─────────────────────

SETUP_CASES: list[dict] = [
    {
        "id": "diagnostics_and_rejections",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "raw_config": """## 頻繁なLLM
schedule: */15 * * * *
type: llm
定期チェック
## スキップなしコマンド
schedule: */5 * * * *
type: command
command: echo tick
## 正常タスク
schedule: 0 9 * * 1-5
type: command
command: echo ok
skip_pattern: ok
## 不正タスク
schedule: 61 9 * * *
type: command
command: echo bad
""",
    },
    {
        "id": "unrecognized_and_indented",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "raw_config": """メモ:
  schedule: 0 9 * * *
 """,
    },
]


OCCURRENCE_CASE: dict = {
    "anima_name": "alice",
    "steps": [
        {
            "op": "record",
            "task": "alpha",
            "now": "2026-12-20T16:00:00+09:00",
            "rerun": False,
        },
        {
            "op": "record",
            "task": "beta",
            "now": "2026-12-20T16:05:00+09:00",
            "rerun": False,
        },
        {
            "op": "finish",
            "task": "alpha",
            "now": "2026-12-20T16:10:00+09:00",
        },
        {
            "op": "abandon",
            "task": "beta",
            "now": "2026-12-20T16:15:00+09:00",
            "reason": "boom",
        },
        {
            "op": "record",
            "task": "alpha",
            "now": "2026-12-20T16:20:00+09:00",
            "rerun": True,
        },
        {
            "op": "record",
            "task": "missing",
            "now": "2026-12-20T16:25:00+09:00",
            "rerun": True,
        },
    ],
}

RECOVERY_CASES: list[dict] = [
    {
        "id": "rerun_and_already_rerun",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "accepting_work": True,
        "jobs": [
            {"task_name": "recent", "schedule": "0 3 * * *", "next_run_time": None},
            {"task_name": "already", "schedule": "0 3 * * *", "next_run_time": None},
        ],
        "occurrences": {
            "recent": {
                "task_name": "recent",
                "scheduled_at": "2026-12-20T16:20:00+09:00",
                "started_at": "2026-12-20T16:20:00+09:00",
                "status": "running",
                "rerun": False,
            },
            "already": {
                "task_name": "already",
                "scheduled_at": "2026-12-20T16:10:00+09:00",
                "started_at": "2026-12-20T16:10:00+09:00",
                "status": "running",
                "rerun": True,
            },
        },
    },
    {
        "id": "old_soon_and_unregistered",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "accepting_work": True,
        "jobs": [
            {"task_name": "old", "schedule": "0 3 * * *", "next_run_time": None},
            {"task_name": "soon", "schedule": "*/10 * * * *", "next_run_time": None},
        ],
        "occurrences": {
            "unregistered": {
                "task_name": "unregistered",
                "scheduled_at": "2026-12-20T16:20:00+09:00",
                "started_at": "2026-12-20T16:20:00+09:00",
                "status": "running",
                "rerun": False,
            },
            "old": {
                "task_name": "old",
                "scheduled_at": "2026-12-20T08:30:00+09:00",
                "started_at": "2026-12-20T09:00:00+09:00",
                "status": "running",
                "rerun": False,
            },
            "soon": {
                "task_name": "soon",
                "scheduled_at": "2026-12-20T16:25:00+09:00",
                "started_at": "2026-12-20T16:25:00+09:00",
                "status": "running",
                "rerun": False,
            },
        },
    },
    {
        "id": "finished_and_bad_started_at",
        "anima_name": "alice",
        "now": "2026-12-20T16:40:00+09:00",
        "accepting_work": True,
        "jobs": [
            {"task_name": "done", "schedule": "0 3 * * *", "next_run_time": None},
            {"task_name": "bad_start", "schedule": "0 3 * * *", "next_run_time": None},
            {"task_name": "missing_start", "schedule": "0 3 * * *", "next_run_time": None},
        ],
        "occurrences": {
            "done": {
                "task_name": "done",
                "scheduled_at": "2026-12-20T16:20:00+09:00",
                "started_at": "2026-12-20T16:20:00+09:00",
                "status": "finished",
                "rerun": False,
            },
            "bad_start": {
                "task_name": "bad_start",
                "scheduled_at": "2026-12-20T16:20:00+09:00",
                "started_at": "not-a-date",
                "status": "running",
                "rerun": False,
            },
            "missing_start": {
                "task_name": "missing_start",
                "scheduled_at": "2026-12-20T16:20:00+09:00",
                "status": "running",
                "rerun": False,
            },
        },
    },
]


# ── Generator logic ──────────────────────────────────────────────────────

def trigger_snapshot(trigger) -> dict:
    return {
        "repr": str(trigger),
        "fields": [
            {
                "name": field.name,
                "expr": str(field),
                "is_default": bool(field.is_default),
            }
            for field in trigger.fields
        ],
    }


def make_manager(anima_dir: Path, anima_name: str, *, memory=None, scheduler=None):
    mgr = object.__new__(SchedulerManager)
    mgr._anima_dir = anima_dir
    mgr._anima_name = anima_name
    mgr._accepting_work = True
    mgr._cron_running = set()
    mgr._anima = type("AnimaStub", (), {})()
    mgr._anima.memory = memory or type("MemoryStub", (), {})()
    mgr._anima._activity = ActivityLogger(anima_dir)
    mgr.scheduler = scheduler
    return mgr


class FakeScheduler:
    def __init__(self, jobs=None) -> None:
        self.jobs = list(jobs or [])
        self.added = []

    def get_jobs(self):
        return list(self.jobs)

    def add_job(self, func, trigger, **kwargs):
        self.added.append({"func": func, "trigger": trigger, **kwargs})

    def remove_job(self, job_id):
        raise KeyError(job_id)


class FakeJob:
    def __init__(self, task_name: str, schedule: str, next_run_time=None) -> None:
        task = CronTask(name=task_name, schedule=schedule)
        trigger = parse_schedule(schedule, warn=False)
        if trigger is not None:
            trigger.start_date = None
        self.args = [task]
        self.trigger = trigger
        self.next_run_time = dt(next_run_time) if next_run_time else None


def generate_parser(out_dir: Path):
    inputs = {
        "cron": [{"id": case_id, "text": text} for case_id, text in CRON_CASES],
        "strip": [{"id": case_id, "text": text} for case_id, text in STRIP_CASES],
        "heartbeat": [
            {"id": case_id, "text": text} for case_id, text in HEARTBEAT_CASES
        ],
        "schedules": SCHEDULE_CASES,
    }
    dump(out_dir / "inputs" / "parser.json", inputs)
    for case_id, text in CRON_CASES:
        write_text(out_dir / "inputs" / "parser" / f"cron_{case_id}.md", text)
    for case_id, text in STRIP_CASES:
        write_text(out_dir / "inputs" / "parser" / f"strip_{case_id}.md", text)
    for case_id, text in HEARTBEAT_CASES:
        write_text(out_dir / "inputs" / "parser" / f"heartbeat_{case_id}.md", text)

    cron_expected = []
    for case_id, text in CRON_CASES:
        tasks, warnings = capture_warnings(
            ["core.runtime.schedule_parser"], lambda text=text: parse_cron_md(text)
        )
        cron_expected.append(
            {
                "id": case_id,
                "tasks": [task.model_dump(mode="json") for task in tasks],
                "warnings": warnings,
            }
        )

    strip_expected = []
    for case_id, text in STRIP_CASES:
        strip_expected.append(
            {"id": case_id, "output": scheduler_manager._strip_cron_documentation(text)}
        )

    heartbeat_expected = []
    for case_id, text in HEARTBEAT_CASES:
        start, end = parse_heartbeat_config(text)
        heartbeat_expected.append({"id": case_id, "start": start, "end": end})

    schedules_expected = []
    for index, schedule in enumerate(SCHEDULE_CASES):
        trigger, warnings = capture_warnings(
            ["core.runtime.schedule_parser"],
            lambda schedule=schedule: parse_schedule(schedule),
        )
        schedules_expected.append(
            {
                "index": index,
                "schedule": schedule,
                "valid": trigger is not None,
                "trigger": trigger_snapshot(trigger) if trigger is not None else None,
                "warnings": warnings,
            }
        )

    expected = {
        "cron": cron_expected,
        "strip": strip_expected,
        "heartbeat": heartbeat_expected,
        "schedules": schedules_expected,
    }
    dump(out_dir / "expected" / "parser.json", normalize(expected))


def generate_trigger(out_dir: Path):
    schedules_input = [
        {"index": index, "schedule": schedule, "valid": True}
        for index, schedule in enumerate(SCHEDULE_CASES)
    ]
    trigger_in = {
        "schedules": [
            {"index": index, "schedule": schedule} for index, schedule in enumerate(SCHEDULE_CASES)
        ],
        "nows": TRIGGER_NOWS,
    }
    dump(out_dir / "inputs" / "trigger.json", trigger_in)

    triggers = []
    for index, schedule in enumerate(SCHEDULE_CASES):
        trigger = parse_schedule(schedule, warn=False)
        if trigger is None:
            schedules_input[index]["valid"] = False
            continue
        trigger.start_date = None
        per_now = []
        for now_text in TRIGGER_NOWS:
            now = dt(now_text)
            fires = []
            previous = None
            call_now = now
            for _ in range(3):
                nxt = trigger.get_next_fire_time(previous, call_now)
                if nxt is None:
                    fires.append(None)
                    previous = None
                else:
                    fires.append(nxt.isoformat())
                    previous = nxt
                    call_now = nxt
            per_now.append({"now": now_text, "fires": fires})
        triggers.append(
            {
                "index": index,
                "schedule": schedule,
                "nows": per_now,
            }
        )

    dump(
        out_dir / "expected" / "trigger.json",
        normalize({"schedules": schedules_input, "triggers": triggers}),
    )


def generate_heartbeat(out_dir: Path):
    dump(out_dir / "inputs" / "heartbeat.json", {"states": HEARTBEAT_STATES})
    expected = []
    for state in HEARTBEAT_STATES:
        now = dt(state["now"])
        anima_dir = ROOT / "heartbeat" / state["id"] / state["anima_name"]
        anima_dir.mkdir(parents=True, exist_ok=True)
        for rel, content in state.get("files", {}).items():
            write_text(anima_dir / rel, content)
        if state.get("status") is not None:
            write_text(
                anima_dir / "state" / "status.json",
                json.dumps(state["status"], ensure_ascii=False),
            )
        if state.get("activity_entries"):
            log_path = anima_dir / "activity_log" / f"{now.date().isoformat()}.jsonl"
            log_path.parent.mkdir(parents=True, exist_ok=True)
            log_path.write_text(
                "".join(json.dumps(entry, ensure_ascii=False) + "\n" for entry in state["activity_entries"]),
                encoding="utf-8",
            )

        app_config = type("ConfigStub", (), {})()
        app_config.heartbeat = type(
            "HeartbeatCfg", (), {"interval_minutes": state["config_interval"]}
        )()
        app_config.activity_level = state["activity_level"]
        base_interval = read_base_interval(anima_dir, app_config)
        effective = effective_interval_minutes(base_interval, state["activity_level"])

        mgr = make_manager(anima_dir, state["anima_name"])
        mgr._hb_effective_interval = effective
        mgr._hb_active_start = state["active_start"]
        mgr._hb_active_end = state["active_end"]
        mgr._hb_first_check_offset = state["first_check_offset"]
        mgr._hb_first_check_done = state["first_check_done"]
        mgr._accepting_work = state["accepting_work"]
        mgr._anima.memory.read_model_config = lambda enabled=state["heartbeat_enabled"]: type(
            "ModelCfg", (), {"heartbeat_enabled": enabled}
        )()

        decision = {
            "should_run": False,
            "active_hours": True,
            "wake": None,
            "reason": "",
            "log_message": None,
            "elapsed_minutes": None,
            "required_minutes": None,
            "awaiting_initial_setup": False,
            "heartbeat_enabled": state["heartbeat_enabled"],
            "accepting_work": state["accepting_work"],
            "first_check_done_after": state["first_check_done"],
        }

        with patch.object(scheduler_manager, "now_local", lambda now=now: now), patch.object(
            scheduler_manager,
            "load_config",
            lambda min_minutes=state["min_next_wake_minutes"]: type(
                "Cfg",
                (),
                {
                    "heartbeat": type("Heartbeat", (), {"min_next_wake_minutes": min_minutes})()
                },
            )(),
        ), patch("core.activity.logger.now_local", lambda now=now: now):
            active = mgr._in_active_hours(now)
            if not active:
                decision["active_hours"] = False
                decision["reason"] = "outside_active_hours"
            else:
                wake = {"kind": "interval", "minutes": effective}
                last_hb = mgr._get_last_heartbeat_ts()
                interval_not_elapsed = False
                if last_hb is None:
                    wake = {"kind": "first"}
                else:
                    if last_hb.tzinfo is None:
                        last_hb = last_hb.replace(tzinfo=now.tzinfo)
                    elapsed_min = (now - last_hb).total_seconds() / 60.0
                    required = effective
                    if not state["first_check_done"]:
                        required += state["first_check_offset"]
                    decision["elapsed_minutes"] = elapsed_min
                    decision["required_minutes"] = required
                    self_due = mgr._self_scheduled_due(last_hb)
                    if self_due is not None and now >= self_due[0]:
                        wake = {
                            "kind": "self",
                            "reason": self_due[1],
                            "due_at": self_due[0].isoformat(),
                        }
                    elif elapsed_min < required:
                        interval_not_elapsed = True

                if interval_not_elapsed:
                    decision["reason"] = "interval_not_elapsed"
                else:
                    decision["wake"] = wake
                    decision["first_check_done_after"] = True
                    awaiting = mgr._awaiting_initial_setup()
                    decision["awaiting_initial_setup"] = awaiting
                    if not state["accepting_work"]:
                        decision["reason"] = "not_accepting_work"
                    elif not state["heartbeat_enabled"]:
                        decision["reason"] = "heartbeat_disabled"
                    elif awaiting:
                        decision["reason"] = "awaiting_initial_setup"
                        decision["log_message"] = (
                            f"Scheduled heartbeat deferred until setup completes: {state['anima_name']}"
                        )
                    else:
                        decision["should_run"] = True
                        decision["reason"] = wake["kind"]
                        decision["log_message"] = f"Scheduled heartbeat: {state['anima_name']}"

        expected.append({"id": state["id"], "decision": decision})

    dump(out_dir / "expected" / "heartbeat.json", normalize({"states": expected}))


def generate_cron_state(out_dir: Path):
    # Setup cases
    dump(
        out_dir / "inputs" / "cron_state.json",
        {
            "setup": SETUP_CASES,
            "occurrences": OCCURRENCE_CASE,
            "recovery": RECOVERY_CASES,
        },
    )
    for case in SETUP_CASES:
        write_text(
            out_dir / "inputs" / "cron_state" / f"setup_{case['id']}.md",
            case["raw_config"],
        )

    setup_expected = []
    for case in SETUP_CASES:
        now = dt(case["now"])
        anima_dir = ROOT / "setup" / case["id"] / case["anima_name"]
        write_text(anima_dir / "cron.md", case["raw_config"])
        memory = type("MemoryStub", (), {})()
        memory.read_cron_config = lambda raw=case["raw_config"]: raw
        memory.append_cron_event = lambda *args, **kwargs: None
        scheduler = FakeScheduler()
        mgr = make_manager(anima_dir, case["anima_name"], memory=memory, scheduler=scheduler)
        diagnostics: list[dict] = []
        captured_messages: list[str] = []

        orig_diagnose = scheduler_manager.diagnose_cron_task
        orig_notify = mgr._write_cron_health_notification

        def diagnose_wrapper(task, trigger, _orig=orig_diagnose, _diag=diagnostics):
            codes = _orig(task, trigger)
            if codes:
                _diag.append({"task_name": task.name, "codes": codes})
            return codes

        def notify_wrapper(message, _orig=orig_notify, _messages=captured_messages):
            _messages.append(message)
            return _orig(message)

        with patch.object(scheduler_manager, "now_local", lambda now=now: now), patch.object(
            scheduler_manager, "diagnose_cron_task", diagnose_wrapper
        ):
            mgr._write_cron_health_notification = notify_wrapper
            _, warnings = capture_warnings(
                ["core.runtime.schedule_parser", "core.runtime.scheduler_manager"],
                lambda: mgr._setup_cron_tasks(),
            )

        registration_text = (anima_dir / "state" / "cron_registration.json").read_text(
            encoding="utf-8"
        )
        registration = json.loads(registration_text)
        notif_dir = anima_dir / "state" / "background_notifications"
        notif_files = sorted(p.name for p in notif_dir.glob("*.md")) if notif_dir.is_dir() else []
        notification_file = notif_files[0] if notif_files else None
        notification_content = (
            (notif_dir / notification_file).read_text(encoding="utf-8")
            if notification_file
            else None
        )
        digest_path = anima_dir / "state" / "cron_health_digest.sha256"
        digest_marker = digest_path.read_text(encoding="utf-8") if digest_path.is_file() else None
        health_messages = (
            captured_messages[0].split("\n\n") if captured_messages else []
        )

        tasks = parse_cron_md(case["raw_config"], warn=False)
        jobs = []
        for i, task in enumerate(tasks):
            trigger = parse_schedule(task.schedule, warn=False)
            if trigger is None:
                continue
            trigger.start_date = None
            nxt = trigger.get_next_fire_time(None, now)
            jobs.append(
                {
                    "id": f"{case['anima_name']}_cron_{i}",
                    "name": f"{case['anima_name']}: {task.name}",
                    "task_name": task.name,
                    "schedule": task.schedule,
                    "next_run_time": nxt.isoformat() if nxt is not None else None,
                    "misfire_grace_time": 1800,
                    "max_instances": 1,
                }
            )

        setup_expected.append(
            {
                "id": case["id"],
                "registration": registration,
                "registration_text": registration_text,
                "diagnostics": diagnostics,
                "jobs": jobs,
                "warnings": warnings,
                "health_messages": health_messages,
                "notification_file": notification_file,
                "notification_content": notification_content,
                "digest_marker": digest_marker,
            }
        )

    # Occurrence ledger steps
    occ_dir = ROOT / "occurrences" / OCCURRENCE_CASE["anima_name"]
    occ_dir.mkdir(parents=True, exist_ok=True)
    occ_mgr = make_manager(occ_dir, OCCURRENCE_CASE["anima_name"])
    occurrence_steps = []
    for step in OCCURRENCE_CASE["steps"]:
        now = dt(step["now"])
        with patch.object(scheduler_manager, "now_local", lambda now=now: now):
            op = step["op"]
            result = None
            if op == "record":
                task = CronTask(name=step["task"], schedule="0 0 * * *")
                result = occ_mgr._record_cron_occurrence(task, rerun=step.get("rerun", False))
            elif op == "finish":
                occ_mgr._finish_cron_occurrence(step["task"])
            elif op == "abandon":
                occ_mgr._abandon_cron_occurrence(step["task"], step["reason"])
            else:
                raise ValueError(op)
        path = occ_mgr._cron_occurrences_path
        file_text = path.read_text(encoding="utf-8") if path.is_file() else None
        file_value = json.loads(file_text) if file_text is not None else None
        occurrence_steps.append(
            {
                "op": op,
                "task": step["task"],
                "now": step["now"],
                "rerun": step.get("rerun"),
                "reason": step.get("reason"),
                "result": result,
                "file": file_value,
                "file_text": file_text,
            }
        )

    # Recovery cases
    recovery_expected = []
    for case in RECOVERY_CASES:
        now = dt(case["now"])
        anima_dir = ROOT / "recovery" / case["id"] / case["anima_name"]
        state_dir = anima_dir / "state"
        state_dir.mkdir(parents=True, exist_ok=True)
        (state_dir / "cron_occurrences.json").write_text(
            json.dumps({"occurrences": case["occurrences"]}, ensure_ascii=False),
            encoding="utf-8",
        )
        jobs = [
            FakeJob(job["task_name"], job["schedule"], job.get("next_run_time"))
            for job in case["jobs"]
        ]
        scheduler = FakeScheduler(jobs)
        memory = type("MemoryStub", (), {})()
        memory.append_cron_event = lambda *args, **kwargs: None
        mgr = make_manager(anima_dir, case["anima_name"], memory=memory, scheduler=scheduler)
        mgr._accepting_work = case["accepting_work"]
        decisions: list[dict] = []
        spawned: list[str] = []
        orig_record = mgr._record_cron_occurrence
        orig_abandon = mgr._abandon_cron_occurrence

        def record_wrapper(task, *, rerun=False, _orig=orig_record, _mgr=mgr, _dec=decisions):
            snapshot = _mgr._read_cron_occurrences().get(task.name, {})
            ok = _orig(task, rerun=rerun)
            if rerun:
                scheduled_at = snapshot.get("scheduled_at") if isinstance(snapshot.get("scheduled_at"), str) else None
                started_at = snapshot.get("started_at") if isinstance(snapshot.get("started_at"), str) else None
                if ok:
                    _dec.append(
                        {
                            "task_name": task.name,
                            "decision": "rerun",
                            "reason": "interrupted occurrence",
                            "scheduled_at": scheduled_at,
                            "started_at": started_at,
                            "log_message": (
                                f"Rerunning interrupted cron: anima={_mgr._anima_name} "
                                f"task={task.name} scheduled_at={snapshot.get('scheduled_at')}"
                            ),
                        }
                    )
                else:
                    _dec.append(
                        {
                            "task_name": task.name,
                            "decision": "rerun_failed",
                            "reason": "Could not mark interrupted cron rerun before launch",
                            "scheduled_at": scheduled_at,
                            "started_at": started_at,
                            "log_message": (
                                f"Could not mark interrupted cron rerun before launch: "
                                f"{_mgr._anima_name} -> {task.name}"
                            ),
                        }
                    )
            return ok

        def abandon_wrapper(task_name, reason, _orig=orig_abandon, _mgr=mgr, _dec=decisions):
            snapshot = _mgr._read_cron_occurrences().get(task_name, {})
            ok = _orig(task_name, reason)
            scheduled_at = snapshot.get("scheduled_at") if isinstance(snapshot.get("scheduled_at"), str) else None
            started_at = snapshot.get("started_at") if isinstance(snapshot.get("started_at"), str) else None
            _dec.append(
                {
                    "task_name": task_name,
                    "decision": "abandoned",
                    "reason": reason,
                    "scheduled_at": scheduled_at,
                    "started_at": started_at,
                    "log_message": (
                        f"Abandoned interrupted cron: anima={_mgr._anima_name} "
                        f"task={task_name} reason={reason}"
                    ),
                }
            )
            return ok

        def fake_spawn(coro, name=None, _spawned=spawned):
            close = getattr(coro, "close", None)
            if close:
                close()
            _spawned.append(name or "")
            return None

        mgr._record_cron_occurrence = record_wrapper
        mgr._abandon_cron_occurrence = abandon_wrapper
        with patch.object(scheduler_manager, "now_local", lambda now=now: now), patch.object(
            scheduler_manager, "spawn", fake_spawn
        ):
            mgr._recover_interrupted_crons()

        occurrences_text = (state_dir / "cron_occurrences.json").read_text(encoding="utf-8")
        occurrences_file = json.loads(occurrences_text)
        recovery_expected.append(
            {
                "id": case["id"],
                "decisions": decisions,
                "occurrences_file": occurrences_file,
                "occurrences_text": occurrences_text,
                "cron_running": sorted(mgr._cron_running),
            }
        )

    dump(
        out_dir / "expected" / "cron_state.json",
        normalize(
            {
                "setup": setup_expected,
                "occurrences": {
                    "anima_name": OCCURRENCE_CASE["anima_name"],
                    "steps": occurrence_steps,
                },
                "recovery": recovery_expected,
            }
        ),
    )


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} <out-dir>")
    out_dir = Path(sys.argv[1])
    if out_dir.name != "lanes_schedule" or ".." in out_dir.parts:
        shutil.rmtree(ROOT, ignore_errors=True)
        raise SystemExit("output dir must be .../tests/fixtures/rt/lanes_schedule")
    out_dir.mkdir(parents=True, exist_ok=True)
    try:
        generate_parser(out_dir)
        generate_trigger(out_dir)
        generate_heartbeat(out_dir)
        generate_cron_state(out_dir)
    finally:
        shutil.rmtree(ROOT, ignore_errors=True)


if __name__ == "__main__":
    main()
