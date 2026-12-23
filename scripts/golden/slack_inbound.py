#!/usr/bin/env python3
"""Generate Slack inbound (SL1) differential golden fixtures from v1.

Usage:
    ANIMAWORKS_DATA_DIR=<out-dir>/data .venv/bin/python \
        scripts/golden/slack_inbound.py <out-dir>

The script builds synthetic DATA, invokes the v1 Socket Mode handler closures
with a deterministic clock/id sequence while patching every Slack Web API call
(conversations.replies, conversations.info, users.info, auth.test), and saves
one normalized snapshot per event.  No network or real credentials are used.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve()
DEFAULT_OUT = HERE.parents[2] / "tests" / "fixtures" / "rt" / "slack_inbound"
OUT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else DEFAULT_OUT
SEED_DATA = OUT / "seed" / "data"
# v1 runs against a working copy of the seed outside the fixture (only seed and expected
# outputs are committed); resolve it so /var and /private/var paths normalize alike.
DATA = Path(tempfile.mkdtemp(prefix="slack-inbound-")).resolve() / "data"
import atexit as _atexit
import shutil as _shutil

_atexit.register(_shutil.rmtree, DATA.parent, True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

import core.activity.logger as activity_logger  # noqa: E402
import core.messaging.board as board_mod  # noqa: E402
import core.messaging.messenger as messenger_mod  # noqa: E402
import core.messaging.reply_grants as reply_grants_mod  # noqa: E402
import core.schemas as schemas  # noqa: E402
import server.gateways.slack_socket as slack_socket  # noqa: E402
from core.integrations import slack as slack_integration  # noqa: E402

FIXED_BASE = datetime(2026, 2, 3, 4, 5, 6, 123456, tzinfo=timezone(timedelta(hours=9)))
CURRENT_NOW = FIXED_BASE

SHARED_BOT_UID = "U_SHARED"
SUMIRE_BOT_UID = "U_SUMIRE"

USERS = {
    "UEXT01": "External Person",
    "U_PARENT": "Parent User",
    "U_SUMIRE": "Sumire",
    "U_SHARED": "Shared Bot",
}
CHANNELS = {
    "C_MAPPED": "ops",
    "C_APP": "app-room",
    "C_BOARD": "board-room",
    "C_CLOUD": "cloud-log",
}
THREAD_REPLIES = {
    ("C_NOTIF", "1700000000.000999"): [
        {
            "user": "U_PARENT",
            "text": "Approval needed for deploy\nplease reply",
            "ts": "1700000000.000999",
        },
        {
            "user": "U004",
            "text": "Thread reply *approved* _now_ ~old~ <@UEXT01>",
            "ts": "1700000003.000300",
        },
    ],
}


class FakeUuid:
    def __init__(self, value: int) -> None:
        # v1 slices uuid4().hex[:16]; emit 16 hex chars so the counter stays
        # visible in the first half of the synthetic UUID.
        self.hex = f"{value:016x}"


class FakeUuidNamespace:
    def __init__(self) -> None:
        self._next = 0

    def uuid4(self) -> FakeUuid:
        value = self._next
        self._next += 1
        return FakeUuid(value)


class FakeTime:
    @staticmethod
    def monotonic() -> float:
        return 1000.0


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):  # type: ignore[override]
        if tz is None:
            return CURRENT_NOW
        return CURRENT_NOW.astimezone(tz)


class FakeSlackClient:
    """Canned v1 Slack Web API responses for replies/users endpoints."""

    def __init__(self, token: str = "", **_kwargs) -> None:
        self.token = token

    def thread_replies(self, channel_id: str, thread_ts: str) -> list[dict]:
        return [dict(message) for message in THREAD_REPLIES.get((channel_id, thread_ts), [])]

    def resolve_user_name(self, user_id: str) -> str:
        return USERS.get(user_id, user_id)

    def auth_test(self) -> str:
        if self.token == "xoxb-sumire-token":
            return SUMIRE_BOT_UID
        return SHARED_BOT_UID


class FakeWebClient:
    """Canned v1 slack_sdk WebClient conversations.info response."""

    def __init__(self, token: str | None = None, **_kwargs) -> None:
        self.token = token

    def conversations_info(self, channel: str | None = None, **_kwargs) -> dict:
        return {"ok": True, "channel": {"name": CHANNELS.get(channel or "", "")}}


class FakeBoltClient:
    def __init__(self, bot_uid: str) -> None:
        self.bot_uid = bot_uid

    async def auth_test(self) -> dict:
        return {"ok": True, "user_id": self.bot_uid}


class FakeAsyncApp:
    def __init__(self, bot_uid: str) -> None:
        self.bot_uid = bot_uid
        self.client = FakeBoltClient(bot_uid)
        self.handlers: dict[str, object] = {}

    def event(self, name: str):
        def decorator(func):
            self.handlers[name] = func
            return func

        return decorator

    def action(self, _pattern):
        def decorator(func):
            return func

        return decorator

    def view(self, _pattern):
        def decorator(func):
            return func

        return decorator


def write_json(path: Path, value, indent: int = 2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_initial_data() -> None:
    import shutil

    for tree in (SEED_DATA, DATA):
        if tree.exists():
            shutil.rmtree(tree)
    SEED_DATA.mkdir(parents=True)
    DATA.mkdir(parents=True)

    config = {
        "animas": {"sakura": {}, "sumire": {}},
        "credentials": {"slack": {"api_key": "xoxb-shared-token"}},
        "external_messaging": {
            "preferred_channel": "slack",
            "user_aliases": {"alice": {"slack_user_id": "U_ALICE"}},
            "slack_cloudtrail_observers": {"C_CLOUD": "U_CLOUD"},
            "slack": {
                "enabled": True,
                "mode": "socket",
                "anima_mapping": {
                    "C_MAPPED": "sakura",
                    "C_BOARD": "sumire",
                    "D_DM01": "sakura",
                    "C_NOTIF": "sakura",
                    "C_EMPTY": "",
                },
                "default_anima": "sakura",
                "board_mapping": {"C_BOARD": "ops-board"},
                "app_id_mapping": {"A_SUMIRE": "sumire"},
            },
        },
    }
    def write_tree(base: Path) -> None:
        write_json(base / "config.json", config)
        for name in ("sakura", "sumire"):
            (base / "animas" / name).mkdir(parents=True, exist_ok=True)
        write_json(base / "shared/credentials.json", {"SLACK_BOT_TOKEN__sumire": "xoxb-sumire-token"})
        write_json(base / "shared/channels/ops-board.meta.json", {"members": []})
        write_json(
            base / "run/notification_map.json",
            {
                "1700000000.000999": {
                    "anima": "sumire",
                    "channel": "C_NOTIF",
                    "created_at": "2026-02-01T00:00:00+00:00",
                    "notification_text": "Approval needed for deploy\nplease reply",
                    "notification_key": "notif-key-1",
                }
            },
        )

    write_tree(SEED_DATA)
    write_tree(DATA)


def build_events() -> list[dict]:
    shared_handler = {"handler": {"kind": "shared"}, "app": {"name": "__shared__", "app_id": "A_SHARED", "bot_user_id": SHARED_BOT_UID}}
    sumire_handler = {
        "handler": {"kind": "per_anima", "anima": "sumire"},
        "app": {"name": "__shared__", "app_id": "A_SUMIRE", "bot_user_id": SUMIRE_BOT_UID},
    }

    def message_event(channel: str, user: str, text: str, ts: str, **extra) -> dict:
        event = {"type": "message", "channel": channel, "user": user, "text": text, "ts": ts}
        event.update(extra)
        return event

    cases = [
        {
            "case": "mapped_channel_message",
            **shared_handler,
            "event": message_event(
                "C_MAPPED",
                "U001",
                "Deploy status <@UEXT01> (<https://example.com|docs>) &amp; ok",
                "1700000000.000100",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "app_mention_per_anima_app",
            **sumire_handler,
            "event": {
                "type": "app_mention",
                "channel": "C_APP",
                "user": "U002",
                "text": "<@U_SUMIRE> please check status",
                "ts": "1700000001.000200",
            },
            "expect": {"handler_name": "sumire", "duplicate": False},
        },
        {
            "case": "dm",
            **shared_handler,
            "event": message_event("D_DM01", "U003", "Hello DM", "1700000002.000300"),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "thread_reply_to_notification",
            **shared_handler,
            "event": message_event(
                "C_NOTIF",
                "U004",
                "Thread reply *approved* _now_ ~old~ <@UEXT01>",
                "1700000003.000400",
                thread_ts="1700000000.000999",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": False, "notification_routed": True},
        },
        {
            "case": "board_mapped_channel_message",
            **shared_handler,
            "event": message_event(
                "C_BOARD",
                "U005",
                "Board update for team",
                "1700000004.000500",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": False, "board_posts": 1},
        },
        {
            "case": "cloudtrail_routine_message",
            **shared_handler,
            "event": message_event(
                "C_CLOUD",
                "U_CLOUD",
                ":information_source: AWS API Call via CloudTrail | lambda-invoke-1 | Account: 123456789012",
                "1700000005.000600",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "duplicate_ts",
            **shared_handler,
            "event": message_event(
                "C_MAPPED",
                "U001",
                "Deploy status <@UEXT01> (<https://example.com|docs>) &amp; ok",
                "1700000000.000100",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": True},
        },
        {
            "case": "bot_message",
            **shared_handler,
            "event": message_event("C_MAPPED", SHARED_BOT_UID, "Shared bot echo", "1700000007.000800"),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "message_changed_subtype",
            **shared_handler,
            "event": message_event(
                "C_BOARD",
                "U005",
                "Edited text",
                "1700000008.000900",
                subtype="message_changed",
            ),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "alias_user",
            **shared_handler,
            "event": message_event("C_MAPPED", "U_ALICE", "Alias user says hello", "1700000009.001000"),
            "expect": {"handler_name": "__shared__", "duplicate": False},
        },
        {
            "case": "per_anima_bot_message_to_board",
            **sumire_handler,
            "event": message_event(
                "C_BOARD",
                SUMIRE_BOT_UID,
                "Bot summary <@UEXT01>",
                "1700000010.001100",
            ),
            "expect": {"handler_name": "sumire", "duplicate": False, "board_posts": 1},
        },
    ]
    # Fill deterministic inbox message id expectations per event index.
    expected_inbox = {0: ["sakura"], 1: ["sumire"], 2: ["sakura"], 3: ["sumire"], 4: ["sumire"], 9: ["sakura"]}
    for index, case in enumerate(cases):
        expected_time = FIXED_BASE + timedelta(seconds=index)
        message_id = expected_time.strftime("%Y%m%d_%H%M%S_%f")
        case["expect"]["inbox_message_ids"] = [
            message_id for _anima in expected_inbox.get(index, [])
        ]
        case["expect"].setdefault("board_posts", 0)
        case["expect"].setdefault("notification_routed", False)
    return cases


def normalize_paths(text: str) -> str:
    return text.replace(str(DATA), "<DATA>")


def snapshot() -> dict:
    inbox: dict[str, str] = {}
    channels: dict[str, str] = {}
    activity: dict[str, str] = {}
    grants: dict[str, str] = {}
    timeline: dict[str, str] = {}

    def collect(base: Path, bucket: dict[str, str], predicate=None) -> None:
        if not base.exists():
            return
        for path in sorted(base.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(DATA).as_posix()
            if predicate is not None and not predicate(path):
                continue
            content = path.read_text(encoding="utf-8")
            bucket[f"<DATA>/{rel}"] = normalize_paths(content)

    collect(DATA / "shared/inbox", inbox)
    collect(DATA / "shared/channels", channels, lambda p: p.name.endswith(".jsonl"))
    collect(DATA / "shared/timeline", timeline, lambda p: p.name.endswith(".jsonl"))
    for anima_dir in sorted((DATA / "animas").glob("*")):
        if not anima_dir.is_dir():
            continue
        collect(anima_dir / "activity_log", activity, lambda p: p.name.endswith(".jsonl"))
        collect(anima_dir / "state", grants, lambda p: p.name == "external_reply_grants.json")

    return {
        "inbox": inbox,
        "channels": channels,
        "activity": activity,
        "grants": grants,
        "timeline": timeline,
        "dedupe": {
            "handler": sorted(slack_socket._recent_ts.keys()),
            "board": sorted(slack_socket._board_dedup_ts.keys()),
            "external": sorted(messenger_mod._external_seen.keys()),
        },
    }


def main() -> None:
    global CURRENT_NOW
    write_initial_data()
    events = build_events()

    # Patch all clocks, generated ids and Slack Web API entry points.
    schemas.Message.model_fields["id"].default_factory = (
        lambda: CURRENT_NOW.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CURRENT_NOW
    schemas.Message.model_rebuild(force=True)
    messenger_mod.now_local = lambda: CURRENT_NOW
    activity_logger.now_local = lambda: CURRENT_NOW
    activity_logger.now_iso = lambda: CURRENT_NOW.isoformat()
    board_mod.now_iso = lambda: CURRENT_NOW.isoformat()
    reply_grants_mod.datetime = FixedDatetime  # type: ignore[assignment]
    board_mod.uuid = FakeUuidNamespace()  # type: ignore[assignment]
    slack_socket.time = FakeTime()  # type: ignore[assignment]
    messenger_mod.time = FakeTime()  # type: ignore[assignment]
    slack_socket._channel_name_cache.clear()
    slack_socket._recent_ts.clear()
    slack_socket._board_dedup_ts.clear()
    messenger_mod._external_seen.clear()
    slack_integration.SlackClient = FakeSlackClient  # type: ignore[assignment]
    import slack_sdk

    slack_sdk.WebClient = FakeWebClient  # type: ignore[assignment]

    manager = slack_socket.SlackSocketModeManager()
    shared_app = FakeAsyncApp(SHARED_BOT_UID)
    sumire_app = FakeAsyncApp(SUMIRE_BOT_UID)
    manager._bot_user_ids = {
        "__shared__": asyncio.run(slack_socket._resolve_bot_user_id(shared_app)),
        "sumire": asyncio.run(slack_socket._resolve_bot_user_id(sumire_app)),
    }
    manager._register_shared_handler(shared_app, manager._bot_user_ids["__shared__"])
    manager._register_per_anima_handler(sumire_app, "sumire", manager._bot_user_ids["sumire"])

    snapshots: dict[str, dict] = {}
    for index, case in enumerate(events):
        CURRENT_NOW = FIXED_BASE + timedelta(seconds=index)
        kind = case["handler"]["kind"]
        app = shared_app if kind == "shared" else sumire_app
        handler = app.handlers[case["event"]["type"]]
        asyncio.run(handler(case["event"], None))
        snapshots[case["case"]] = snapshot()

    write_json(OUT / "events.json", {"base_time": FIXED_BASE.isoformat(), "events": events})
    write_json(OUT / "snapshot.json", snapshots)


if __name__ == "__main__":
    main()
