#!/usr/bin/env python3
"""Generate the priming/event-context fixture and golden outputs from v1.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/psys2/scripts/golden/priming.py <fixture-root>
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

FIXED = datetime(2026, 1, 2, 12, 0, 0, tzinfo=timezone(timedelta(hours=9)))
TRIGGERS = [
    "",
    "chat",
    "message:yuki",
    "inbox:boss",
    "heartbeat",
    "cron:daily",
    "cron:daily-report",
    "task:t1",
]


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def write_activity(anima: Path, entries_by_day: dict[str, list[dict]]) -> None:
    log_dir = anima / "activity_log"
    log_dir.mkdir(parents=True, exist_ok=True)
    for day, entries in entries_by_day.items():
        lines = "".join(json.dumps(e, ensure_ascii=False) + "\n" for e in entries)
        (log_dir / f"{day}.jsonl").write_text(lines, encoding="utf-8")


def activity_entries(anima_name: str, human_notify: bool) -> dict[str, list[dict]]:
    day = "2026-01-02"
    prev_day = "2026-01-01"
    entries = [
        {
            "ts": f"{day}T09:15:00+09:00",
            "type": "message_sent",
            "content": f"Earlier briefing from {anima_name}",
            "summary": "→ yuki: earlier briefing",
            "from": anima_name,
            "to": "yuki",
            "channel": "chat",
        },
        {
            "ts": f"{day}T11:05:00+09:00",
            "type": "channel_post",
            "content": f"{anima_name} posted the build status",
            "summary": "general: build green",
            "from": anima_name,
            "channel": "general",
        },
        {
            "ts": f"{day}T11:20:00+09:00",
            "type": "message_sent",
            "content": f"{anima_name} sent the latest report",
            "summary": "→ yuki: latest report",
            "from": anima_name,
            "to": "yuki",
            "channel": "chat",
        },
        {
            "ts": f"{day}T11:40:00+09:00",
            "type": "channel_post",
            "content": f"{anima_name} posted a second update",
            "summary": "general: tests passing",
            "from": anima_name,
            "channel": "general",
        },
        {
            "ts": f"{day}T11:50:00+09:00",
            "type": "message_sent",
            "content": f"{anima_name} sent the final reminder",
            "summary": "→ yuki: final reminder",
            "from": anima_name,
            "to": "yuki",
            "channel": "chat",
        },
    ]
    if human_notify:
        entries.extend(
            [
                {
                    "ts": f"{day}T10:05:00+09:00",
                    "type": "human_notify",
                    "content": "First notice body",
                    "via": "slack",
                    "meta": {"subject": "First notice", "notification_key": "key-first"},
                },
                {
                    "ts": f"{day}T11:15:00+09:00",
                    "type": "human_notify",
                    "content": "Second notice body without subject metadata",
                    "via": "ntfy",
                },
                {
                    "ts": f"{day}T11:30:00+09:00",
                    "type": "human_notify",
                    "content": "Latest notice body for yuki",
                    "via": "line",
                    "meta": {"subject": "Latest notice"},
                },
            ]
        )
    return {
        day: entries,
        prev_day: [
            {
                "ts": f"{prev_day}T23:00:00+09:00",
                "type": "channel_post",
                "content": "Old channel post outside the one-day scan",
                "summary": "general: old news",
                "from": anima_name,
                "channel": "general",
            },
            {
                "ts": f"{prev_day}T23:30:00+09:00",
                "type": "human_notify",
                "content": "Old human notice outside the one-day scan",
                "via": "slack",
            },
        ],
    }


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: priming.py <fixture-root>")
    root = Path(sys.argv[1])
    data = root / "data"
    golden_dir = root / "golden"
    if data.exists():
        shutil.rmtree(data)
    golden_dir.mkdir(parents=True, exist_ok=True)
    for existing in golden_dir.glob("*.txt"):
        existing.unlink()

    data.mkdir(parents=True)
    shared = data / "shared"
    animas = data / "animas"
    animas.mkdir(parents=True)
    shared.mkdir(parents=True)

    write_json(
        data / "config.json",
        {
            "locale": "ja",
            "system": {"mode": "server", "timezone": "Asia/Tokyo"},
            "hub": {"enabled": False, "timeline_enabled": True, "company": "acme"},
            "priming": {"max_tokens": 2000},
        },
    )

    # Two animas: mika is in the hub company (timeline path), sora is not
    # (activity human_notify fallback).
    for name, status in (
        ("mika", {"role": "manager", "company": "acme"}),
        ("sora", {"role": "worker"}),
    ):
        anima = animas / name
        anima.mkdir(parents=True)
        write_json(anima / "status.json", status)
        (anima / "peers").mkdir()
        (anima / "peers" / "human.md").write_text("# Human peer profile\n", encoding="utf-8")
        (anima / "peers" / "yuki.md").write_text("# Yuki peer profile\n", encoding="utf-8")
        write_activity(anima, activity_entries(name, human_notify=True))
        (anima / "state").mkdir(parents=True, exist_ok=True)
        (anima / "state" / "task_queue.jsonl").write_text("", encoding="utf-8")
        overflow = anima / "state" / "overflow_inbox"
        overflow.mkdir(parents=True)
        count = 2 if name == "mika" else 1
        for index in range(count):
            (overflow / f"20260102_100{index}_{name}.md").write_text(
                f"---\nfrom: yuki\n---\noverflow {index}\n", encoding="utf-8"
            )
        results = anima / "state" / "task_results"
        results.mkdir(parents=True)

    for user in ("human", "yuki"):
        (shared / "users" / user).mkdir(parents=True)
        (shared / "users" / user / "index.md").write_text(
            f"# {user} profile\n\nPreferred style: concise.\n", encoding="utf-8"
        )

    # Shared hub timeline (frozen clock for both append timestamps and month files).
    import core.hub.timeline as timeline

    os.environ["ANIMAWORKS_DATA_DIR"] = str(data.resolve())
    from core.config import invalidate_cache

    invalidate_cache()
    timeline.now_local = lambda: FIXED
    timeline.now_iso = lambda: FIXED.isoformat()
    item1 = timeline.append_item(
        shared,
        from_name="sora",
        company="acme",
        kind="notified",
        text="Deployment finished",
        source="anima",
    )
    timeline.append_item(
        shared,
        from_name="yuki",
        company="acme",
        kind="human",
        text="Please check the report",
        source="human",
        to="mika",
        via="web",
    )
    timeline.append_item(
        shared,
        from_name="mika",
        company="acme",
        kind="answered",
        text="Checked and summarized",
        source="anima",
        to="yuki",
    )
    timeline.append_item(
        shared,
        from_name="sora",
        company="acme",
        kind="activity",
        text="heartbeat cycle",
        source="anima",
        label="heartbeat",
    )
    timeline.append_item(
        shared,
        from_name="mika",
        company="acme",
        kind="activity",
        text="own heartbeat",
        source="anima",
        label="heartbeat",
    )
    timeline.append_item(
        shared,
        from_name="sora",
        company="acme",
        kind="decided",
        text="Will roll back",
        source="anima",
        about=item1["id"],
    )
    timeline.advance_timeline_read(shared, "human:mika", item1["id"])

    # Taskboard DB created with v1 code, with recent done tasks + result refs.
    from core.tasks.queue import TaskQueueManager

    import core.tasks.queue as queue_mod

    queue_mod.now_iso = lambda: FIXED.isoformat()
    queue_mod.now_local = lambda: FIXED
    for name, task_id, token in (
        ("mika", "task_mika_done", "tok_mika"),
        ("sora", "task_sora_done", "tok_sora"),
    ):
        anima = animas / name
        manager = TaskQueueManager(anima)
        manager.add_task(
            source="human",
            original_instruction=f"Prepare the summary for {name}",
            assignee=name,
            summary=f"Summary task for {name}",
            task_id=task_id,
        )
        manager.update(
            task_id,
            status="done",
            meta_patch={"last_attempt_token": token},
        )
        nested = anima / "state" / "task_results" / task_id
        nested.mkdir(parents=True)
        nested_result = nested / f"{token}.md"
        nested_result.write_text(
            f"Finished background work for {name} with plenty of detail.",
            encoding="utf-8",
        )

    # *.sqlite3 is gitignored: keep a SQL dump in the fixture and let the Rust test rebuild it.
    import sqlite3

    board = data / "shared" / "taskboard.sqlite3"
    conn = sqlite3.connect(board)
    dump = "\n".join(conn.iterdump()) + "\n"
    conn.close()
    (data / "shared" / "taskboard.sql").write_text(dump, encoding="utf-8")

    # Deterministic mtimes relative to the frozen clock.
    fresh_top_mtime = FIXED - timedelta(hours=1)
    nested_mtime = FIXED - timedelta(hours=2)
    stale_mtime = FIXED - timedelta(hours=30)
    for name, task_id, token in (
        ("mika", "task_mika_done", "tok_mika"),
        ("sora", "task_sora_done", "tok_sora"),
    ):
        results = animas / name / "state" / "task_results"
        fresh_top = results / f"{name}_fresh_top.md"
        fresh_top.write_text(
            f"Fresh top-level result for {name} with   extra   spacing.",
            encoding="utf-8",
        )
        stale_top = results / f"{name}_stale_top.md"
        stale_top.write_text(
            f"Stale top-level result for {name} outside the 24h window.",
            encoding="utf-8",
        )
        nested_result = results / task_id / f"{token}.md"
        os.utime(fresh_top, (fresh_top_mtime.timestamp(), fresh_top_mtime.timestamp()))
        os.utime(nested_result, (nested_mtime.timestamp(), nested_mtime.timestamp()))
        os.utime(stale_top, (stale_mtime.timestamp(), stale_mtime.timestamp()))

    # Freeze time for the priming collection and clear config caches.
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data.resolve())
    invalidate_cache()
    import core.activity.logger as activity_logger
    import core.memory.priming.channel_e as channel_e
    import core.memory.priming.outbound as outbound
    import core.time_utils as time_utils

    time_utils.now_local = lambda: FIXED
    time_utils.now_iso = lambda: FIXED.isoformat()
    outbound.now_local = lambda: FIXED
    channel_e.now_local = lambda: FIXED
    activity_logger.now_local = lambda: FIXED
    activity_logger.now_iso = lambda: FIXED.isoformat()

    from core.memory.priming import collect_event_context, format_priming_section
    from core.execution.session.session_types import resolve_runtime_session_type

    data_str = str(data.resolve())
    for anima_name in ("mika", "sora"):
        anima = animas / anima_name
        for trigger in TRIGGERS:
            sender = trigger.partition(":")[2] if trigger.startswith("message:") else "human"
            channel = resolve_runtime_session_type(trigger)
            result = asyncio.run(collect_event_context(anima, sender, channel=channel))
            text = format_priming_section(result, sender)
            safe_trigger = trigger.replace(":", "_")
            out = golden_dir / f"{anima_name}__{safe_trigger}.txt"
            out.write_text(text.replace(data_str, "<DATA>"), encoding="utf-8")


if __name__ == "__main__":
    main()
