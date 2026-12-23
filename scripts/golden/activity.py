#!/usr/bin/env python3
"""Generate golden ActivityLogger output (JSONL + read queries) with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/found/scripts/golden/activity.py <fixture-root>
"""
from __future__ import annotations

import json
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

import core.activity.logger as activity_logger
from core.activity.logger import ActivityLogger
from core.activity.models import ActivityPage

FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
SEED_LINES = [
    '{"ts":"2026-01-01T10:00:00+09:00","type":"message_sent","content":"old","summary":"old","from_person":"alice","to_person":"bob","channel":"chat"}\n',
    '{"ts":"2026-01-01T11:00:00+09:00","event":"heartbeat","content":"legacy"}\n',
    'not json\n',
    '[]\n',
    '{"ts":"2026-01-01T12:00:00+09:00","type":"heartbeat"}\n',
    '\n',
]
EXPECTED_DIR_NAMES = ["2026-01-02.jsonl", "2026-01-02.jsonl.lock"]


def dump(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def page_dict(page: ActivityPage) -> dict:
    return {
        "entries": [e.to_api_dict("alice") for e in page.entries],
        "total": page.total,
        "offset": page.offset,
        "limit": page.limit,
        "has_more": page.has_more,
    }


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: activity.py <fixture-root>")
    root = Path(sys.argv[1])
    data = root / "data"
    anima = data / "animas/alice"
    log_dir = anima / "activity_log"
    log_dir.mkdir(parents=True, exist_ok=True)
    (root / "expected").mkdir(parents=True, exist_ok=True)

    # Seed previous day and reset generated day.
    (log_dir / "2026-01-01.jsonl").write_text("".join(SEED_LINES), encoding="utf-8")
    for name in EXPECTED_DIR_NAMES:
        p = log_dir / name
        if p.exists():
            p.unlink()

    activity_logger.now_iso = lambda: FIXED.isoformat()
    activity_logger.now_local = lambda: FIXED

    logger = ActivityLogger(anima)

    class Ctx:
        trigger = "heartbeat"
        session_type = ""

    logger.bind_runtime_session(Ctx())
    logger.log("heartbeat", content="heartbeat check", summary="hb", meta={"a": 1, "nested": [True, None]})
    logger.log(
        "message_sent",
        content="こんにちは → hello",
        summary="→ bob: hi",
        from_person="alice",
        to_person="bob",
        channel="chat",
        meta={"message_id": "m1", "intent": "report"},
        origin="human",
        origin_chain=["external"],
        ctx="chat",
    )
    logger.log(
        "tool_use",
        content="x" * 20005,
        summary="long",
        tool="run_command",
        meta={"is_error": False},
    )
    logger.log("dm_received", content="legacy", from_person="bob", to_person="alice")
    logger.log("noop")

    generated = log_dir / "2026-01-02.jsonl"
    (root / "expected/2026-01-02.jsonl").write_text(generated.read_text(encoding="utf-8"), encoding="utf-8")

    recent = logger.recent(days=2, limit=100)
    alias = logger.recent(days=2, limit=100, types=["dm_sent"])
    involving = logger.recent(days=2, limit=100, involving="bob")
    page = logger.recent_page(days=2, limit=2, offset=1)
    page_all = logger.recent_page(days=2, limit=0, offset=0)
    dump(root / "expected/queries.json", {
        "recent": [e.to_api_dict("alice") for e in recent],
        "alias": [e.to_api_dict("alice") for e in alias],
        "involving": [e.to_api_dict("alice") for e in involving],
        "page": page_dict(page),
        "page_limit_zero": page_dict(page_all),
    })


if __name__ == "__main__":
    main()
