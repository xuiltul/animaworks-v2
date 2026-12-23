#!/usr/bin/env python3
"""Generate S1 system scheduler golden fixtures with v1 code.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_PROCESS_ROLE=root .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/sysjobs/scripts/golden/system_markers.py \
    /Users/user/dev/animaworks-v2-feat/sysjobs/tests/fixtures/rt/system

  # verify a Rust-written marker is readable by v1 `_read_marker`:
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python <this script> verify-marker <marker-path>
"""
from __future__ import annotations

import json
import os
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

from apscheduler.triggers.cron import CronTrigger  # noqa: E402

from core.config import invalidate_cache  # noqa: E402
from core.config.models import ActivityScheduleEntry, AnimaWorksConfig  # noqa: E402
from server.supervisor import _mgr_scheduler as scheduler_mod  # noqa: E402
from server.supervisor.activity_schedule import (  # noqa: E402
    apply_activity_schedule,
    resolve_scheduled_level,
    time_in_range,
)

TZ = ZoneInfo("Asia/Tokyo")
FIXED_MARKER = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=TZ)


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def dt(value: str) -> datetime:
    return datetime.fromisoformat(value)


def iso(value: datetime) -> str:
    return value.isoformat()


# ── Next fire expectations ────────────────────────────────────────────────


def initiative_trigger_args(value: str) -> dict:
    parts = value.split(":")
    dow = parts[0] if len(parts) == 3 else "thu"
    return {
        "day_of_week": dow,
        "hour": int(parts[-2]),
        "minute": int(parts[-1]),
    }


def trigger_for_job(job_name: str, config: dict) -> CronTrigger:
    if job_name == "system_activity_log_rotation":
        hour, minute = (int(x) for x in config["activity_log"]["rotation_time"].split(":"))
        return CronTrigger(timezone=TZ, hour=hour, minute=minute)
    if job_name == "system_housekeeping":
        hour, minute = (int(x) for x in config["housekeeping"]["run_time"].split(":"))
        return CronTrigger(timezone=TZ, hour=hour, minute=minute)
    if job_name == "system_workspace_sweep":
        return CronTrigger(timezone=TZ, minute=0)
    if job_name == "system_initiative_evaluation":
        return CronTrigger(
            timezone=TZ,
            **initiative_trigger_args(
                config["heartbeat"]["initiative_evaluation_time"]
            ),
        )
    if job_name == "system_activity_schedule":
        return CronTrigger(timezone=TZ, minute="*")
    raise ValueError(job_name)


def enabled_jobs(config: dict) -> list[str]:
    jobs = []
    if config["activity_log"]["rotation_enabled"]:
        jobs.append("system_activity_log_rotation")
    hk = config["housekeeping"]
    if hk["enabled"]:
        jobs.append("system_housekeeping")
    if hk["workspace_sweep_enabled"]:
        jobs.append("system_workspace_sweep")
    hb = config["heartbeat"]
    if hb["initiative_evaluation_enabled"]:
        jobs.append("system_initiative_evaluation")
    jobs.append("system_activity_schedule")
    return jobs


def generate_next_fires(root: Path) -> None:
    cases = [
        {
            "name": "default",
            "config": {
                "activity_log": {
                    "rotation_enabled": True,
                    "rotation_time": "05:00",
                },
                "housekeeping": {
                    "enabled": True,
                    "run_time": "05:30",
                    "workspace_sweep_enabled": True,
                },
                "heartbeat": {
                    "initiative_evaluation_enabled": True,
                    "initiative_evaluation_time": "thu:06:00",
                },
            },
        },
        {
            "name": "disabled",
            "config": {
                "activity_log": {
                    "rotation_enabled": False,
                    "rotation_time": "05:00",
                },
                "housekeeping": {
                    "enabled": False,
                    "run_time": "05:30",
                    "workspace_sweep_enabled": False,
                },
                "heartbeat": {
                    "initiative_evaluation_enabled": False,
                    "initiative_evaluation_time": "thu:06:00",
                },
            },
        },
        {
            "name": "initiative_hhmm_defaults_thursday",
            "config": {
                "activity_log": {
                    "rotation_enabled": False,
                    "rotation_time": "05:00",
                },
                "housekeeping": {
                    "enabled": False,
                    "run_time": "05:30",
                    "workspace_sweep_enabled": False,
                },
                "heartbeat": {
                    "initiative_evaluation_enabled": True,
                    "initiative_evaluation_time": "06:00",
                },
            },
        },
        {
            "name": "custom_times_cross_midnight",
            "config": {
                "activity_log": {
                    "rotation_enabled": True,
                    "rotation_time": "23:15",
                },
                "housekeeping": {
                    "enabled": True,
                    "run_time": "00:05",
                    "workspace_sweep_enabled": True,
                },
                "heartbeat": {
                    "initiative_evaluation_enabled": True,
                    "initiative_evaluation_time": "mon:00:00",
                },
            },
        },
    ]
    now_values = [
        datetime(2026, 1, 1, 0, 0, 0, tzinfo=TZ),
        datetime(2026, 1, 1, 5, 0, 0, tzinfo=TZ),
        datetime(2026, 1, 1, 5, 0, 0, 1, tzinfo=TZ),
        datetime(2026, 1, 1, 12, 0, 0, tzinfo=TZ),
        datetime(2026, 1, 1, 23, 59, 59, tzinfo=TZ),
        datetime(2026, 1, 7, 23, 59, 59, tzinfo=TZ),
        datetime(2026, 1, 8, 6, 0, 0, tzinfo=TZ),
    ]
    output = {"cases": []}
    for case in cases:
        config = case["config"]
        jobs = enabled_jobs(config)
        fires = []
        for job_name in jobs:
            trigger = trigger_for_job(job_name, config)
            for now in now_values:
                # start_date = now => strictly after now, matching
                # APScheduler's get_next_fire_time(now, now) behavior.
                next_fire = trigger.get_next_fire_time(now, now)
                fires.append(
                    {
                        "job": job_name,
                        "now": iso(now),
                        "next": iso(next_fire) if next_fire is not None else None,
                    }
                )
        output["cases"].append(
            {
                "name": case["name"],
                "config": config,
                "present_jobs": jobs,
                "fires": fires,
            }
        )
    write_json(root / "expected" / "next_fire.json", output)


def generate_catchup(root: Path) -> None:
    base = datetime(2026, 1, 3, 0, 0, 0, tzinfo=TZ)
    raw_cases = [
        ("missing", None, base),
        ("exact_36h", base - timedelta(hours=36), base),
        ("over_36h_1s", base - timedelta(hours=36, seconds=1), base),
        ("under_36h", base - timedelta(hours=35, minutes=59, seconds=59), base),
        ("future", base + timedelta(hours=1), base),
    ]
    output = []
    for name, last, now in raw_cases:
        # v1 catch-up condition (`_mgr_scheduler.py:413-414`).
        due = last is None or (now - last) > timedelta(hours=36)
        output.append(
            {
                "name": name,
                "last": iso(last) if last is not None else None,
                "now": iso(now),
                "due": bool(due),
            }
        )
    write_json(root / "expected" / "catchup.json", output)


# ── Activity schedule slot selection ──────────────────────────────────────


def generate_activity_schedule(root: Path) -> None:
    schedule = [
        ActivityScheduleEntry(start="22:00", end="06:00", level=30),
        ActivityScheduleEntry(start="06:00", end="12:00", level=100),
        ActivityScheduleEntry(start="12:00", end="22:00", level=60),
    ]
    range_inputs = [
        ("22:00", "06:00", "23:00"),
        ("22:00", "06:00", "00:00"),
        ("22:00", "06:00", "03:00"),
        ("22:00", "06:00", "05:59"),
        ("22:00", "06:00", "06:00"),
        ("22:00", "06:00", "21:59"),
        ("22:00", "06:00", "22:00"),
        ("09:00", "17:00", "09:00"),
        ("09:00", "17:00", "16:59"),
        ("09:00", "17:00", "17:00"),
        ("09:00", "17:00", "08:59"),
    ]
    ranges = [
        {
            "start": start,
            "end": end,
            "now": now,
            "in_range": bool(time_in_range(start, end, now)),
        }
        for start, end, now in range_inputs
    ]
    resolve_times = [
        "00:00",
        "03:00",
        "05:59",
        "06:00",
        "11:59",
        "12:00",
        "21:59",
        "22:00",
        "23:59",
    ]
    resolves = [
        {
            "schedule": [entry.model_dump(mode="json") for entry in schedule],
            "now": now,
            "level": resolve_scheduled_level(schedule, now),
        }
        for now in resolve_times
    ]
    write_json(
        root / "expected" / "activity_schedule.json",
        {"ranges": ranges, "resolves": resolves},
    )


# ── Activity schedule config update byte-equality ─────────────────────────


def generate_activity_config_cases(root: Path) -> None:
    base_schedule = [
        {"start": "22:00", "end": "06:00", "level": 30},
        {"start": "06:00", "end": "22:00", "level": 100},
    ]
    # Start from the full v1 default config so v1 and Rust rewrite the same
    # complete file (unknown sections preserved in v1 order).
    base_seed = AnimaWorksConfig().model_dump(mode="json")
    base_seed["system"]["mode"] = "server"
    base_seed["system"]["timezone"] = "Asia/Tokyo"
    base_seed["heartbeat"]["interval_minutes"] = 20
    base_seed["activity_level"] = 100
    base_seed["activity_schedule"] = base_schedule
    noop_seed = json.loads(json.dumps(base_seed))
    noop_seed["activity_level"] = 30
    replacement = [
        {"start": "00:00", "end": "12:00", "level": 20},
        {"start": "12:00", "end": "00:00", "level": 80},
    ]
    cases = [
        {
            "name": "tick",
            "seed": base_seed,
            "now_hhmm": "23:00",
            "activity_level": None,
            "activity_schedule": None,
        },
        {
            "name": "level_override",
            "seed": base_seed,
            "now_hhmm": "10:00",
            "activity_level": 50,
            "activity_schedule": None,
        },
        {
            "name": "schedule_replace",
            "seed": base_seed,
            "now_hhmm": "12:00",
            "activity_level": None,
            "activity_schedule": replacement,
        },
        {
            "name": "noop",
            "seed": noop_seed,
            "now_hhmm": "23:00",
            "activity_level": None,
            "activity_schedule": None,
        },
    ]
    cases_root = root / "activity" / "cases"
    if cases_root.exists():
        shutil.rmtree(cases_root)
    cases_root.mkdir(parents=True)
    os.environ["ANIMAWORKS_PROCESS_ROLE"] = "root"

    for case in cases:
        case_dir = cases_root / case["name"]
        data_dir = case_dir / "data"
        data_dir.mkdir(parents=True)
        write_json(case_dir / "seed_config.json", case["seed"])
        write_json(data_dir / "config.json", case["seed"])
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data_dir.resolve())
        invalidate_cache()
        kwargs = {"now_hhmm": case["now_hhmm"]}
        if case["activity_level"] is not None:
            kwargs["activity_level"] = case["activity_level"]
        if case["activity_schedule"] is not None:
            kwargs["activity_schedule"] = [
                ActivityScheduleEntry(**entry)
                for entry in case["activity_schedule"]
            ]
        result = apply_activity_schedule(**kwargs)
        (case_dir / "expected_config.json").write_bytes(
            (data_dir / "config.json").read_bytes()
        )
        write_json(
            case_dir / "meta.json",
            {
                "name": case["name"],
                "now_hhmm": case["now_hhmm"],
                "activity_level": case["activity_level"],
                "activity_schedule": case["activity_schedule"],
                "level_changed": result.activity_level_changed,
                "schedule_changed": result.activity_schedule_changed,
                "activity_level_after": result.config.activity_level,
            },
        )
        shutil.rmtree(data_dir)


def generate_markers(root: Path) -> None:
    data = root / "data"
    if data.exists():
        shutil.rmtree(data)
    run_dir = scheduler_mod._marker_dir(data)
    scheduler_mod._write_marker(run_dir / "last_housekeeping", FIXED_MARKER)
    marker_text = (run_dir / "last_housekeeping").read_text(encoding="utf-8")
    write_json(
        root / "expected" / "markers.json",
        {
            "last_housekeeping": iso(FIXED_MARKER),
            "marker_text": marker_text,
        },
    )


def generate(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    generate_markers(root)
    generate_next_fires(root)
    generate_catchup(root)
    generate_activity_schedule(root)
    generate_activity_config_cases(root)


def main() -> None:
    if len(sys.argv) == 3 and sys.argv[1] == "verify-marker":
        parsed = scheduler_mod._read_marker(Path(sys.argv[2]))
        print("None" if parsed is None else parsed.isoformat())
        return
    if len(sys.argv) != 2:
        raise SystemExit(
            "usage: system_markers.py <fixture-root> | verify-marker <path>"
        )
    generate(Path(sys.argv[1]))


if __name__ == "__main__":
    main()
