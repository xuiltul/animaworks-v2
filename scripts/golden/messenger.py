#!/usr/bin/env python3
"""Generate golden Messenger files + API results with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/found/scripts/golden/messenger.py <fixture-root>
"""
from __future__ import annotations

import json
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

import core.activity.logger as activity_logger
import core.messaging.messenger as messenger_mod
import core.schemas as schemas
from core.messaging.messenger import Messenger

FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
SEED_BOB = {
    "20260101_000000_000000.json": json.dumps(
        {
            "id": "20260101_000000_000000",
            "thread_id": "seed-thread",
            "from_person": "carol",
            "to_person": "bob",
            "content": "older valid",
            "timestamp": "2026-01-01T00:00:00+09:00",
        },
        indent=2,
    ),
    "legacy.json": '{"id":"legacy","from":"carol","to":"bob","content":"legacy body","timestamp":"2026-01-01T01:00:00+09:00"}',
    "bad.json": "not json",
    "stranger.json": '{"id":"stranger","from_person":"stranger","to_person":"bob","content":"who","timestamp":"2026-01-01T02:00:00+09:00"}',
    "note.txt": "agent sdk leftover\n",
}


def write_json(path: Path, value, indent=2) -> None:
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for rel_dir in ("shared/inbox", "animas/alice/activity_log"):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[str(path.relative_to(data))] = path.read_text(encoding="utf-8")
    return out


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: messenger.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed/data"
    if seed.exists():
        shutil.rmtree(seed)
    data = root / "data"
    if data.exists():
        shutil.rmtree(data)
    seed.mkdir(parents=True)
    data.mkdir(parents=True)

    config = {"animas": {"alice": {}, "bob": {}, "carol": {}}}
    for base in (seed, data):
        write_json(base / "config.json", config)
        for name in ("alice", "bob", "carol"):
            (base / "animas" / name).mkdir(parents=True, exist_ok=True)
        bob_inbox = base / "shared/inbox/bob"
        bob_inbox.mkdir(parents=True, exist_ok=True)
        for name, text in SEED_BOB.items():
            (bob_inbox / name).write_text(text, encoding="utf-8")

    fixed_iso = FIXED.isoformat()
    messenger_mod.now_local = lambda: FIXED
    schemas.now_local = lambda: FIXED
    # Message.timestamp default_factory captured core.time_utils.now_local at
    # class-definition time, so replace the FieldInfo factory directly too.
    schemas.Message.model_fields["id"].default_factory = (
        lambda: FIXED.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: FIXED
    schemas.Message.model_rebuild(force=True)
    activity_logger.now_iso = lambda: fixed_iso
    activity_logger.now_local = lambda: FIXED

    shared = data / "shared"
    alice = Messenger(shared, "alice")
    bob = Messenger(shared, "bob")

    sent = {}
    sent["deliv1"] = alice.send(
        "bob",
        "hello from alice",
        intent="report",
        meta={"trigger_id": "trig-1"},
        delivery_id="deliv-1",
    ).model_dump(mode="json")
    sent["generated"] = alice.send("carol", "generated id message").model_dump(mode="json")
    sent["question"] = alice.send("bob", "question?", delivery_id="q1").model_dump(mode="json")
    original = schemas.Message.model_validate(sent["question"])
    sent["reply"] = alice.reply(original, "answer", intent="report").model_dump(mode="json")
    sent["idempotent"] = alice.send(
        "bob", "ignored body", delivery_id="deliv-1"
    ).model_dump(mode="json")

    bob.unread_count_before = bob.unread_count()
    received = bob.receive()
    unread_after_receive = bob.unread_count()
    items = bob.receive_with_paths()
    archived = bob.archive_paths(items)
    archived_all = bob.archive_all()
    has_unread = bob.has_unread()
    processed = sorted(p.name for p in (bob.inbox_dir / "processed").iterdir())
    quarantine = sorted(p.name for p in (bob.inbox_dir / "quarantine").iterdir())

    results = {
        "sent": sent,
        "received": [m.model_dump(mode="json") for m in received],
        "unread_before": bob.unread_count_before,
        "unread_after_receive": unread_after_receive,
        "items_second_read": [m.msg.model_dump(mode="json") for m in items],
        "archived": archived,
        "archived_all": archived_all,
        "has_unread": has_unread,
        "processed": processed,
        "quarantine": quarantine,
    }
    write_json(root / "expected.json", results)
    write_json(root / "snapshot.json", snapshot(data))


if __name__ == "__main__":
    main()
