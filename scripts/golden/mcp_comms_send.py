#!/usr/bin/env python3
"""Generate golden send_message (internal path) results with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=/Users/user/dev/animaworks-v2-feat/mcomms/tests/fixtures/rt/mcp_comms/golden/data \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/mcomms/scripts/golden/mcp_comms_send.py \
    /Users/user/dev/animaworks-v2-feat/mcomms/tests/fixtures/rt/mcp_comms/golden
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import urllib.parse
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock

import requests

import core.activity.logger as activity_logger
import core.anima.chat_attachments as chat_attachments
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
        "alice": {"supervisor": "boss", "aliases": ["アリス"]},
        "bob": {"supervisor": "alice", "aliases": ["ボブ"]},
    },
    "external_messaging": {
        "preferred_channel": "slack",
        "user_aliases": {
            "boss": {
                "slack_user_id": "U12345678",
                "outbound_dm": True,
            }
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


def write_json(path: Path, value, indent=2) -> None:
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_base(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    for name in ("alice", "bob"):
        anima_dir = base / "animas" / name
        anima_dir.mkdir(parents=True, exist_ok=True)
        (anima_dir / "status.json").write_text("{}", encoding="utf-8")
        (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")
    (base / "shared").mkdir(parents=True, exist_ok=True)
    work_dir = base / "animas" / "alice" / "work"
    work_dir.mkdir(parents=True, exist_ok=True)
    (work_dir / "raw.md").write_text("# Summary\n\n- item 1\n", encoding="utf-8")


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for rel_dir in (
        "shared/inbox",
        "animas/alice/activity_log",
        "animas/alice/run/replied_to",
        "animas/alice/attachments",
        "animas/alice/run/chat_attachments",
    ):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[str(path.relative_to(data))] = path.read_text(encoding="utf-8")
    return out


def set_clock(dt: datetime) -> None:
    CLOCK["now"] = dt


def install_clock_patches(fixed_iso: str) -> None:
    messenger_mod.now_local = lambda: CLOCK["now"]
    schemas.now_local = lambda: CLOCK["now"]
    schemas.Message.model_fields["id"].default_factory = (
        lambda: CLOCK["now"].strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CLOCK["now"]
    schemas.Message.model_rebuild(force=True)
    activity_logger.now_iso = lambda: CLOCK["now"].isoformat()
    activity_logger.now_local = lambda: CLOCK["now"]
    time_utils.now_local = lambda: CLOCK["now"]
    chat_attachments.now_local = lambda: CLOCK["now"]
    # Keep fixed_iso referenced for parity with the existing messenger generator.
    _ = fixed_iso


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
    # The golden compares the comms tool itself, not the generic tool_use/tool_result
    # wrapper activity entries written by ToolHandler.handle.
    handler._log_tool_activity = lambda *args, **kwargs: None
    handler._log_tool_result_activity = lambda *args, **kwargs: None
    return handler


REQUESTS: list[dict] = []
_HTTP_PATCHED = False


def install_http_patches() -> None:
    global _HTTP_PATCHED
    if _HTTP_PATCHED:
        return
    _HTTP_PATCHED = True
    from slack_sdk.web.base_client import BaseClient

    def slack_http(self, *, url, args):
        parsed = urllib.parse.urlparse(url)
        body = args.get("json") or {}
        headers = args.get("headers") or {}
        auth_header = ""
        for key in headers:
            if key.lower() == "authorization":
                auth_header = "Authorization"
                break
        REQUESTS.append(
            {
                "method": "POST",
                "path": parsed.path,
                "body": body,
                "auth_header": auth_header,
            }
        )
        channel = body.get("channel", "")
        if channel == "U22222222":
            payload = {"ok": False, "error": "channel_not_found"}
        else:
            payload = {"ok": True, "ts": "1700000000.000100", "channel": channel}
        return {"status": 200, "headers": {}, "body": json.dumps(payload)}

    BaseClient._perform_urllib_http_request = slack_http

    def chatwork_http(self, method, url, **kwargs):
        parsed = urllib.parse.urlparse(url)
        data = kwargs.get("data") or {}
        body = {key: value for key, value in data.items()}
        headers = self.headers
        auth_header = "X-ChatWorkToken" if "X-ChatWorkToken" in headers else ""
        REQUESTS.append(
            {
                "method": method,
                "path": parsed.path,
                "body": body,
                "auth_header": auth_header,
            }
        )

        class _Response:
            status_code = 200
            headers = {}
            text = json.dumps({"message_id": "cw-msg-1"})

            def json(self):
                return {"message_id": "cw-msg-1"}

            def raise_for_status(self):
                return None

        return _Response()

    requests.Session.request = chatwork_http

    from core.channels.discord import DiscordClient

    def discord_request(self, method, path, **kwargs):
        body = kwargs.get("json")
        REQUESTS.append(
            {
                "method": method,
                "path": f"/api/v10{path}",
                "body": body,
                "auth_header": "Authorization",
            }
        )
        if path == "/users/@me/channels":
            return {"id": "dm-chan-1"}
        if path == "/channels/dm-chan-1/messages":
            return {"id": "msg-1"}
        return {}

    DiscordClient._request = discord_request


def normalize_data_path(value, data: Path):
    root = str(data)
    if isinstance(value, str):
        return value.replace(root, "<DATA>")
    if isinstance(value, dict):
        return {key: normalize_data_path(val, data) for key, val in value.items()}
    if isinstance(value, list):
        return [normalize_data_path(val, data) for val in value]
    return value


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_comms_send.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed/data"
    data = root / "data"
    if seed.exists():
        shutil.rmtree(seed)
    if data.exists():
        shutil.rmtree(data)
    seed.mkdir(parents=True)
    data.mkdir(parents=True)
    write_base(seed)
    write_base(data)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    install_clock_patches(BASE.isoformat())
    install_http_patches()
    results = {}

    # 1. Internal send: report, new thread, feedback includes the just-sent message.
    set_clock(BASE)
    handler = make_handler(data)
    results["internal_send"] = handler.handle(
        "send_message", {"to": "bob", "content": "hello bob", "intent": "report"}
    )

    # 2. Reply with thread: triggers auto-fill reply_to/thread_id/meta.
    set_clock(BASE + timedelta(minutes=1))
    os.environ["ANIMAWORKS_RUN_TRIGGERS"] = json.dumps(
        [
            {
                "id": "trig-1",
                "from": "bob",
                "type": "message",
                "thread_id": "thread-9",
            }
        ]
    )
    handler = make_handler(data)
    results["reply_with_thread"] = handler.handle(
        "send_message", {"to": "bob", "content": "reply body", "intent": "report"}
    )
    os.environ.pop("ANIMAWORKS_RUN_TRIGGERS", None)

    # 3. Duplicate recipient in one run: first succeeds, second is rejected.
    set_clock(BASE + timedelta(minutes=2))
    handler = make_handler(data)
    first = handler.handle(
        "send_message", {"to": "bob", "content": "first in run", "intent": "report"}
    )
    second = handler.handle(
        "send_message", {"to": "bob", "content": "second in run", "intent": "report"}
    )
    results["duplicate_recipient"] = {"first": first, "second": second}

    # 4. Self-address.
    set_clock(BASE + timedelta(minutes=3))
    handler = make_handler(data)
    results["self_address"] = handler.handle(
        "send_message", {"to": "alice", "content": "note to self", "intent": "report"}
    )

    # 5. Unknown recipient (non-chat session hint).
    set_clock(BASE + timedelta(minutes=4))
    handler = make_handler(data)
    results["unknown_recipient"] = handler.handle(
        "send_message", {"to": "nobody", "content": "hi", "intent": "report"}
    )

    # 6. Anima alias resolving to bob.
    set_clock(BASE + timedelta(minutes=5))
    handler = make_handler(data)
    results["alias_to_anima"] = handler.handle(
        "send_message", {"to": "ボブ", "content": "via alias", "intent": "report"}
    )

    # 7. External Slack alias with shared token: sender prefix is added.
    set_clock(BASE + timedelta(minutes=10))
    handler = make_handler(data)
    results["external_slack_alias"] = handler.handle(
        "send_message",
        {"to": "boss", "content": "deploy **finished**", "intent": "report"},
    )

    # 8. Explicit slack: prefix with shared token: sender prefix is added.
    set_clock(BASE + timedelta(minutes=11))
    handler = make_handler(data)
    results["external_slack_prefix"] = handler.handle(
        "send_message",
        {"to": "slack:U99999999", "content": "status <ok>", "intent": "question"},
    )

    # 9. Chatwork recipient without an assigned token: exact identity error.
    set_clock(BASE + timedelta(minutes=12))
    handler = make_handler(data)
    results["external_chatwork_missing_token"] = handler.handle(
        "send_message",
        {"to": "chatwork:424242", "content": "hello chatwork", "intent": "report"},
    )

    # Per-anima tokens and bot token for the remaining external cases.
    write_json(
        data / "shared" / "credentials.json",
        {
            "SLACK_BOT_TOKEN__alice": "xoxb-alice-test",
            "CHATWORK_API_TOKEN__alice": "cw-alice-test",
            "DISCORD_BOT_TOKEN": "discord-test",
        },
    )

    # 10. Slack prefix with a per-anima token: sender prefix is omitted.
    set_clock(BASE + timedelta(minutes=13))
    handler = make_handler(data)
    results["external_slack_per_anima"] = handler.handle(
        "send_message",
        {"to": "slack:U88888888", "content": "per-anima *token*", "intent": "report"},
    )

    # 11. Chatwork success: markdown converted and form body sent.
    set_clock(BASE + timedelta(minutes=14))
    handler = make_handler(data)
    results["external_chatwork"] = handler.handle(
        "send_message",
        {"to": "chatwork:424242", "content": "chatwork **bold**", "intent": "report"},
    )

    # 12. Discord success: open DM then send message.
    set_clock(BASE + timedelta(minutes=15))
    handler = make_handler(data)
    results["external_discord"] = handler.handle(
        "send_message",
        {"to": "discord:987654321", "content": "discord *hi*", "intent": "report"},
    )

    # 13. Slack API error response: exact DeliveryFailed string.
    set_clock(BASE + timedelta(minutes=16))
    handler = make_handler(data)
    results["external_slack_error"] = handler.handle(
        "send_message",
        {"to": "slack:U22222222", "content": "will fail", "intent": "report"},
    )

    # 14. attach_file success in a web-chat reply, and same-second collision.
    set_clock(BASE + timedelta(minutes=20))
    handler = make_handler(
        data,
        request_id="attach-req-1",
        session_type="chat",
        thread_id="chat-thread",
        trigger="message:chat-1",
    )
    results["attach_file"] = handler.handle(
        "attach_file", {"path": "work/raw.md", "name": "summary.md"}
    )
    results["attach_file_collision"] = handler.handle(
        "attach_file", {"path": "work/raw.md", "name": "summary.md"}
    )

    # 15. attach_file main errors: missing file, non-chat trigger, invalid args.
    set_clock(BASE + timedelta(minutes=21))
    handler = make_handler(
        data,
        request_id="attach-req-missing",
        session_type="chat",
        thread_id="chat-thread",
        trigger="message:chat-2",
    )
    results["attach_file_not_found"] = handler.handle(
        "attach_file", {"path": "work/missing.md"}
    )

    set_clock(BASE + timedelta(minutes=22))
    handler = make_handler(data)
    results["attach_file_not_chat"] = handler.handle(
        "attach_file", {"path": "work/raw.md"}
    )
    results["attach_file_invalid_path"] = handler.handle("attach_file", {"path": "  "})

    set_clock(BASE + timedelta(minutes=23))
    handler = make_handler(
        data,
        request_id="attach-req-bad-name",
        session_type="chat",
        thread_id="chat-thread",
        trigger="message:chat-3",
    )
    results["attach_file_invalid_name"] = handler.handle(
        "attach_file", {"path": "work/raw.md", "name": 123}
    )

    results = normalize_data_path(results, data)
    write_json(root / "expected.json", results)
    write_json(root / "snapshot.json", snapshot(data))
    write_json(root / "requests.json", REQUESTS)
    # The post-run tree is only the source of snapshot.json; it holds randomly named live
    # event files (run/events/*/ta_*.json), so do not keep it in the fixture.
    shutil.rmtree(data)


if __name__ == "__main__":
    main()
