#!/usr/bin/env python3
"""Generate golden Board channel / DM history tool results with frozen time.

  cd <v1 checkout> && PYTHONDONTWRITEBYTECODE=1 .venv/bin/python \
    <this repo>/scripts/golden/mcp_board_channels.py \
    <this repo>/tests/fixtures/rt/mcp_comms/board_channels_golden

The working DATA lives in a temp dir; only the seed and the expected outputs are written
into the fixture.
"""
from __future__ import annotations

import asyncio
import tempfile
import json
import threading
import os
import shutil
import sys
import urllib.parse
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.messaging.board as board_mod
import core.messaging.board_reads as board_reads_mod
import core.messaging.messenger as messenger_mod
import core.schemas as schemas
import core.time_utils as time_utils
from core.execution.session.session_context import RuntimeSessionContext
from core.memory import MemoryManager
from core.messaging.messenger import Messenger
from core.tooling.handler import ToolHandler

BASE = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}

CONFIG = {
    "locale": "ja",
    "animas": {
        "alice": {"aliases": []},
        "bob": {"aliases": []},
    },
    "external_messaging": {
        "preferred_channel": "slack",
        "slack": {
            "enabled": True,
            "board_mapping": {"C777": "ops"},
            "board_outbound_sync": ["ops"],
        },
    },
    "credentials": {
        "slack": {
            "type": "api_key",
            "api_key": "xoxb-placeholder",
        }
    },
}

PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)

POST_IDS = [
    "1111111111111111",
    "2222222222222222",
    "3333333333333333",
    "4444444444444444",
    "5555555555555555",
    "6666666666666666",
]


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_jsonl(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows),
        encoding="utf-8",
    )


def board_row(ts: str, sender: str, text: str, post_id: str, source: str = "anima", kind: str = "anima") -> dict:
    return {
        "ts": ts,
        "from": sender,
        "text": text,
        "source": source,
        "id": post_id,
        "kind": kind,
    }


def write_base(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    for name in ("alice", "bob"):
        anima_dir = base / "animas" / name
        anima_dir.mkdir(parents=True, exist_ok=True)
        (anima_dir / "status.json").write_text('{"enabled": true}', encoding="utf-8")
        (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")
    shared = base / "shared"
    (shared / "channels").mkdir(parents=True, exist_ok=True)
    write_json(shared / "credentials.json", {"SLACK_BOT_TOKEN": "xoxb-golden-placeholder"})

    write_jsonl(
        shared / "channels" / "general.jsonl",
        [
            board_row("2026-01-02T02:00:00+09:00", "bob", "bob first note", "gen-1"),
            board_row("2026-01-02T02:01:00+09:00", "human", "human note one", "gen-2", "human", "human"),
            board_row("2026-01-02T02:02:00+09:00", "alice", "alice reply", "gen-3"),
            board_row("2026-01-02T02:03:00+09:00", "bob", "bob second note @alice", "gen-4"),
            board_row("2026-01-02T02:04:00+09:00", "human", "human note two", "gen-5", "human", "human"),
            board_row("2026-01-02T02:05:00+09:00", "bob", "bob latest", "gen-6"),
        ],
    )
    write_jsonl(
        shared / "channels" / "team.jsonl",
        [
            board_row("2026-01-02T02:10:00+09:00", "bob", "team alpha", "team-1"),
            board_row("2026-01-02T02:11:00+09:00", "alice", "team beta", "team-2"),
            board_row("2026-01-02T02:12:00+09:00", "bob", "team gamma", "team-3"),
            board_row("2026-01-02T02:13:00+09:00", "human", "team delta", "team-4", "human", "human"),
            board_row("2026-01-02T02:14:00+09:00", "bob", "team epsilon", "team-5"),
        ],
    )
    write_json(
        shared / "reads" / "board" / "team.json",
        {
            "stream": "board/team",
            "readers": {
                "anima:alice": {
                    "upto_id": "team-1",
                    "upto_ts": "2026-01-02T02:10:00+09:00",
                    "updated_at": "2026-01-01T10:00:00+09:00",
                }
            },
            "picked": {},
        },
    )
    write_jsonl(
        shared / "channels" / "ops.jsonl",
        [
            board_row("2026-01-02T02:20:00+09:00", "bob", "ops seed", "ops-1"),
        ],
    )
    write_jsonl(
        shared / "channels" / "restricted.jsonl",
        [
            board_row("2026-01-02T02:30:00+09:00", "bob", "restricted seed", "restricted-1"),
        ],
    )
    write_json(
        shared / "channels" / "restricted.meta.json",
        {"members": ["bob"], "company": ""},
    )

    write_jsonl(
        base / "animas" / "alice" / "activity_log" / "2026-01-02.jsonl",
        [
            {
                "ts": "2026-01-02T02:20:00+09:00",
                "type": "message_sent",
                "content": "hello bob dm",
                "summary": "→ bob: hello bob dm",
                "channel": "chat",
                "meta": {"message_id": "seed-1", "intent": "report"},
                "ctx": "chat",
                "from": "alice",
                "to": "bob",
            },
            {
                "ts": "2026-01-02T02:21:00+09:00",
                "type": "message_received",
                "content": "reply from bob",
                "summary": "reply from bob",
                "channel": "chat",
                "meta": {"from_type": "anima", "message_id": "seed-2"},
                "ctx": "chat",
                "from": "bob",
                "to": "alice",
            },
            {
                "ts": "2026-01-02T02:22:00+09:00",
                "type": "message_received",
                "content": "human relay from bob",
                "summary": "human relay",
                "channel": "chat",
                "meta": {"from_type": "human"},
                "ctx": "chat",
                "from": "bob",
                "to": "alice",
            },
            {
                "ts": "2026-01-02T02:23:00+09:00",
                "type": "message_sent",
                "content": "another bob update",
                "summary": "→ bob: another bob update",
                "channel": "chat",
                "meta": {"message_id": "seed-4", "intent": "report"},
                "ctx": "chat",
                "from": "alice",
                "to": "bob",
            },
        ],
    )


SNAPSHOT_DIRS = (
    "shared/channels",
    "shared/inbox",
    "shared/reads",
    "shared/board_deliveries",
    "animas/alice/activity_log",
    "animas/alice/run",
)


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for rel_dir in SNAPSHOT_DIRS:
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[str(path.relative_to(data))] = path.read_text(encoding="utf-8")
    return out


def set_clock(dt: datetime) -> None:
    CLOCK["now"] = dt


def install_clock_patches() -> None:
    time_utils.now_local = lambda: CLOCK["now"]
    time_utils.now_iso = lambda: CLOCK["now"].isoformat()
    board_mod.now_iso = lambda: CLOCK["now"].isoformat()
    board_reads_mod.now_iso = lambda: CLOCK["now"].isoformat()
    messenger_mod.now_local = lambda: CLOCK["now"]
    activity_logger.now_iso = lambda: CLOCK["now"].isoformat()
    activity_logger.now_local = lambda: CLOCK["now"]
    schemas.now_local = lambda: CLOCK["now"]
    schemas.Message.model_fields["id"].default_factory = (
        lambda: CLOCK["now"].strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CLOCK["now"]
    schemas.Message.model_rebuild(force=True)


class FakeUUID:
    def __init__(self, hex_value: str) -> None:
        self.hex = hex_value


_UUID_INDEX = {"n": 0}


def fake_uuid4() -> FakeUUID:
    value = POST_IDS[_UUID_INDEX["n"]]
    _UUID_INDEX["n"] += 1
    return FakeUUID(value)


def make_handler(
    data: Path,
    *,
    request_id: str = "req-1",
    session_type: str = "inbox",
    thread_id: str = "default",
    trigger: str = "",
) -> ToolHandler:
    memory = MagicMock(spec=MemoryManager)
    memory.read_permissions.return_value = ""
    shared = data / "shared"
    handler = ToolHandler(
        anima_dir=data / "animas" / "alice",
        memory=memory,
        messenger=Messenger(shared, "alice"),
        tool_registry=[],
    )
    ctx = RuntimeSessionContext(
        request_id=request_id,
        session_type=session_type,
        thread_id=thread_id,
        trigger=trigger,
        tool_session_id="toolsess1",
        origin="",
        origin_chain=(),
    )
    handler.bind_runtime_session(ctx)
    handler.set_active_session_type(session_type)
    handler._log_tool_activity = lambda *args, **kwargs: None
    handler._log_tool_result_activity = lambda *args, **kwargs: None
    return handler


REQUESTS: list[dict] = []
_HTTP_PATCHED = False
_HOOK_LOOP: dict = {}


class FakeResponse:
    def __init__(self, payload, status_code=200):
        self._payload = payload
        self.status_code = status_code
        self.text = json.dumps(payload)

    def json(self):
        return self._payload

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code}")


def install_http_patches(data: Path) -> None:
    global _HTTP_PATCHED
    if _HTTP_PATCHED:
        return
    _HTTP_PATCHED = True
    from core.channels.slack import SlackHTTPClient
    from core.internal_api import host_api

    async def fake_post_message(self, token, payload):
        REQUESTS.append(
            {
                "method": "POST",
                "path": "/api/chat.postMessage",
                "body": payload,
                "auth_header": "Authorization",
            }
        )
        channel = payload.get("channel", "")
        return {"ok": True, "ts": "1700000000.000100", "channel": channel}

    SlackHTTPClient.post_message = fake_post_message

    def fake_host_post(path: str, **kwargs):
        body = kwargs.get("json") or {}
        if path != "/api/internal/post-channel":
            raise AssertionError(f"unexpected host path: {path}")
        from core.messaging.board import anima_principal, post_to_board, reply_metadata_for_post

        principal = anima_principal(body["from_anima"], animas_dir=data / "animas")
        reply_to, trigger = reply_metadata_for_post(body["channel"], body.get("triggers") or [])
        post = post_to_board(
            body["channel"],
            body["text"],
            principal,
            request_id=body.get("request_id"),
            origin="mirror" if body.get("source") == "human" and body.get("suppress_mentions") else "internal",
            notify=not body.get("suppress_mentions", False),
            shared_dir=data / "shared",
            reply_to=reply_to,
            trigger=trigger,
        )
        if post.error == "not_found":
            return FakeResponse({"detail": "Channel not found"}, 404)
        if post.error and post.error.startswith("denied:"):
            return FakeResponse({"detail": post.error}, 403)
        if post.error == "invalid_name":
            return FakeResponse({"detail": "Invalid channel name"}, 400)
        if post.error:
            return FakeResponse({"detail": post.error}, 500)
        return FakeResponse({"ok": True, "post": post.to_dict()})

    host_api.post = fake_host_post

    board_mod.uuid = SimpleNamespace(uuid4=fake_uuid4)

    from server.board_hooks import register_board_post_hooks

    app = SimpleNamespace(
        state=SimpleNamespace(
            shared_dir=data / "shared",
            ws_manager=None,
            disable_external_sync=False,
        )
    )

    loop = asyncio.new_event_loop()
    ready = threading.Event()

    def _run_loop() -> None:
        asyncio.set_event_loop(loop)
        ready.set()
        loop.run_forever()

    thread = threading.Thread(target=_run_loop, daemon=True)
    thread.start()
    ready.wait()

    async def _register() -> None:
        register_board_post_hooks(app)

    asyncio.run_coroutine_threadsafe(_register(), loop).result()
    _HOOK_LOOP["loop"] = loop
    _HOOK_LOOP["thread"] = thread


def call(handler: ToolHandler, name: str, args: dict) -> str:
    return handler.handle(name, args)


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_board_channels.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    seed = root / "seed/data"
    data = Path(tempfile.mkdtemp(prefix="board-channels-")).resolve() / "data"
    if seed.exists():
        shutil.rmtree(seed)
    seed.mkdir(parents=True)
    data.mkdir(parents=True)
    write_base(seed)
    write_base(data)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    install_clock_patches()
    install_http_patches(data)
    results: dict[str, object] = {}

    # 1. Post to a normal channel (no mentions).
    set_clock(BASE + timedelta(minutes=5))
    handler = make_handler(data)
    results["post_general"] = call(
        handler,
        "post_channel",
        {"channel": "general", "text": "deploy note for the team"},
    )

    # 2. Post with an explicit mention, fanning out to bob's inbox.
    set_clock(BASE + timedelta(minutes=6))
    handler = make_handler(data)
    results["post_mention"] = call(
        handler,
        "post_channel",
        {"channel": "general", "text": "@bob please review @all"},
    )

    # 3. Post to the outbound-synced channel (fake Slack records the request).
    set_clock(BASE + timedelta(minutes=7))
    handler = make_handler(data)
    results["post_ops_outbound"] = call(
        handler,
        "post_channel",
        {"channel": "ops", "text": "deploy **finished** <ok>"},
    )

    # 4. Invalid channel name.
    set_clock(BASE + timedelta(minutes=8))
    handler = make_handler(data)
    results["post_invalid_name"] = call(
        handler,
        "post_channel",
        {"channel": "Bad Channel", "text": "nope"},
    )

    # 5. ACL refusal on write.
    set_clock(BASE + timedelta(minutes=9))
    handler = make_handler(data)
    results["post_acl_denied"] = call(
        handler,
        "post_channel",
        {"channel": "restricted", "text": "denied post"},
    )

    # 6. Reply-triggered post: suppressed fan-out and reply metadata on the post.
    set_clock(BASE + timedelta(minutes=10))
    os.environ["ANIMAWORKS_BOARD_REPLY_CHANNELS"] = "general"
    os.environ["ANIMAWORKS_RUN_TRIGGERS"] = json.dumps(
        [
            {
                "id": "trig-board",
                "from": "bob",
                "type": "board_mention",
                "board_channel": "general",
                "board_post_id": "gen-6",
            }
        ]
    )
    handler = make_handler(data)
    results["post_reply_suppressed"] = call(
        handler,
        "post_channel",
        {"channel": "general", "text": "@bob reply in thread"},
    )
    os.environ.pop("ANIMAWORKS_BOARD_REPLY_CHANNELS", None)
    os.environ.pop("ANIMAWORKS_RUN_TRIGGERS", None)

    # 7. Same-run duplicate channel post (first succeeds, second is rejected).
    set_clock(BASE + timedelta(minutes=11))
    handler = make_handler(data)
    first = call(handler, "post_channel", {"channel": "general", "text": "first run post"})
    second = call(handler, "post_channel", {"channel": "general", "text": "second run post"})
    results["post_same_run_duplicate"] = {"first": first, "second": second}

    # 8. Read channel first slice: unread summary and cursor initialization.
    set_clock(BASE + timedelta(minutes=12))
    handler = make_handler(data)
    results["read_unread"] = call(
        handler,
        "read_channel",
        {"channel": "general", "limit": 2},
    )

    # 9. Read latest/human-only slice (marks picked ids, does not move cursor).
    set_clock(BASE + timedelta(minutes=13))
    handler = make_handler(data)
    results["read_human_only"] = call(
        handler,
        "read_channel",
        {"channel": "general", "limit": 2, "human_only": True},
    )

    # 10. Read continuation with no new posts: cursor path returns none.
    set_clock(BASE + timedelta(minutes=14))
    handler = make_handler(data)
    results["read_none"] = call(
        handler,
        "read_channel",
        {"channel": "general", "limit": 5},
    )

    # 11. Read with a seeded cursor and limit (continuation rows + remaining).
    set_clock(BASE + timedelta(minutes=15))
    handler = make_handler(data)
    results["read_cursor_limit"] = call(
        handler,
        "read_channel",
        {"channel": "team", "limit": 2},
    )
    set_clock(BASE + timedelta(minutes=16))
    handler = make_handler(data)
    results["read_cursor_continuation"] = call(
        handler,
        "read_channel",
        {"channel": "team", "limit": 2},
    )

    # 12. Invalid channel name on read.
    set_clock(BASE + timedelta(minutes=17))
    handler = make_handler(data)
    results["read_invalid_name"] = call(
        handler,
        "read_channel",
        {"channel": "Bad Channel"},
    )

    # 13. ACL refusal on read.
    set_clock(BASE + timedelta(minutes=18))
    handler = make_handler(data)
    results["read_acl_denied"] = call(
        handler,
        "read_channel",
        {"channel": "restricted"},
    )

    # 14. DM history between alice and bob.
    set_clock(BASE + timedelta(minutes=19))
    handler = make_handler(data)
    results["dm_history"] = call(
        handler,
        "read_dm_history",
        {"peer": "bob"},
    )

    # 15. Filtered DM history: direction + keyword + limit.
    set_clock(BASE + timedelta(minutes=20))
    handler = make_handler(data)
    results["dm_history_filtered"] = call(
        handler,
        "read_dm_history",
        {
            "peer": "bob",
            "direction": "sent",
            "keyword": "update",
            "limit": 1,
        },
    )

    # 16. Empty DM history.
    set_clock(BASE + timedelta(minutes=21))
    handler = make_handler(data)
    results["dm_history_empty"] = call(
        handler,
        "read_dm_history",
        {"peer": "bob", "keyword": "no-such-keyword"},
    )

    loop = _HOOK_LOOP.get("loop")
    if loop is not None:
        loop.call_soon_threadsafe(loop.stop)
        _HOOK_LOOP["thread"].join(timeout=2)

    results = normalize_data_path(results, data)
    write_json(root / "expected.json", results)
    write_json(root / "snapshot.json", snapshot(data))
    write_json(root / "requests.json", REQUESTS)
    shutil.rmtree(data.parent)


def normalize_data_path(value, data: Path):
    root = str(data)
    if isinstance(value, str):
        return value.replace(root, "<DATA>")
    if isinstance(value, dict):
        return {key: normalize_data_path(val, data) for key, val in value.items()}
    if isinstance(value, list):
        return [normalize_data_path(val, data) for val in value]
    return value


if __name__ == "__main__":
    main()
