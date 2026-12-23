#!/usr/bin/env python3
"""Generate golden call_human results with frozen time and fake HTTP endpoints.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=/Users/user/dev/animaworks-v2-feat/mcomms/tests/fixtures/rt/mcp_comms/call_human_golden/data \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/mcomms/scripts/golden/mcp_call_human.py \
    /Users/user/dev/animaworks-v2-feat/mcomms/tests/fixtures/rt/mcp_comms/call_human_golden
"""
from __future__ import annotations

import json
import os
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.time_utils as time_utils
from core.config.models import load_config
from core.execution.session.session_context import RuntimeSessionContext
from core.memory import MemoryManager
from core.messaging.messenger import Messenger
from core.notification.notifier import HumanNotifier
from core.tooling.handler import ToolHandler

BASE = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}

PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)

FULL_CONFIG = {
    "locale": "ja",
    "animas": {"alice": {"aliases": []}},
    "human_notification": {
        "enabled": True,
        "web_ui": True,
        "channels": [
            {
                "type": "slack",
                "enabled": True,
                "config": {"bot_token": "xoxb-golden-placeholder", "channel": "C123"},
            },
            {"type": "web", "enabled": True, "config": {}},
        ],
    },
    "interaction": {"default_approver_ids": ["U_DEFAULT", "U_DUP"]},
}

WEB_ONLY_CONFIG = {
    "locale": "ja",
    "animas": {"alice": {"aliases": []}},
    "human_notification": {"enabled": True, "web_ui": True, "channels": []},
    "interaction": {"default_approver_ids": []},
}

MISSING_CONFIG = {
    "locale": "ja",
    "animas": {"alice": {"aliases": []}},
    "human_notification": {"enabled": False, "web_ui": False, "channels": []},
    "interaction": {"default_approver_ids": []},
}

SLACK_ONLY_CONFIG = {
    "locale": "ja",
    "animas": {"alice": {"aliases": []}},
    "human_notification": {
        "enabled": True,
        "web_ui": False,
        "channels": [
            {
                "type": "slack",
                "enabled": True,
                "config": {"bot_token": "xoxb-golden-placeholder", "channel": "C123"},
            }
        ],
    },
    "interaction": {"default_approver_ids": []},
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_base(base: Path) -> None:
    write_json(base / "config.json", FULL_CONFIG)
    anima_dir = base / "animas" / "alice"
    anima_dir.mkdir(parents=True, exist_ok=True)
    write_json(
        anima_dir / "status.json",
        {"icon_url": "https://cdn.example.test/alice.png"},
    )
    (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")


def snapshot(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for rel_dir in (
        "animas/alice/activity_log",
        "animas/alice/run",
    ):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file():
                out[str(path.relative_to(data))] = path.read_text(encoding="utf-8")
    map_path = data / "run" / "notification_map.json"
    if map_path.is_file():
        out[str(map_path.relative_to(data))] = map_path.read_text(encoding="utf-8")
    return out


def set_clock(dt: datetime) -> None:
    CLOCK["now"] = dt


def install_clock_patches() -> None:
    import core.notification.channels.web as web_mod
    import core.notification.interactive as interactive_mod
    import core.notification.reply_routing as reply_routing_mod
    import core.tooling.handler_comms as handler_comms_mod

    class FixedDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            now = CLOCK["now"]
            return now.astimezone(tz) if tz is not None else now

    time_utils.now_local = lambda: CLOCK["now"]
    activity_logger.now_iso = lambda: CLOCK["now"].isoformat()
    activity_logger.now_local = lambda: CLOCK["now"]
    handler_comms_mod.now_iso = lambda: CLOCK["now"].isoformat()
    web_mod.now_iso = lambda: CLOCK["now"].isoformat()
    reply_routing_mod.datetime = FixedDateTime
    interactive_mod.datetime = FixedDateTime


REQUESTS: list[dict] = []
_HOST_KEYS: dict[tuple[str, str], str] = {}
_SLACK_COUNT = {"n": 0}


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


def fake_host_post(path: str, **kwargs):
    body = kwargs.get("json")
    REQUESTS.append(
        {
            "method": "POST",
            "path": path,
            "body": body,
            "auth_header": "X-AnimaWorks-Internal-Auth",
        }
    )
    if path == "/api/internal/call-human/confirm":
        slot = (body["anima_name"], body["session_id"])
        key = _HOST_KEYS.get(slot)
        if key is None:
            key = _HOST_KEYS[slot] = "deadbeef"
        sha = str(body.get("sha") or "").strip().lower()
        ok = sha == key
        return FakeResponse({"ok": ok, "sha": "" if ok else key})
    if path == "/api/internal/notify-web":
        return FakeResponse({"ok": True})
    if path == "/api/internal/interaction/create":
        req = {
            "callback_id": body["callback_id"] or "cb-server-generated",
            "anima_name": body["anima_name"],
            "category": body["category"],
            "options": body["options"],
            "allowed_users": body.get("allowed_users") or {},
            "metadata": {},
            "created_at": "2026-01-01T18:10:05.123456+00:00",
            "approval_token": "approval-token-golden",
            "message_ts": {},
        }
        return FakeResponse({"ok": True, "request": req})
    if path == "/api/internal/interaction/message-ts":
        return FakeResponse({"ok": True})
    if path == "/api/internal/phone/alert":
        return FakeResponse({"status": "calling"})
    if path == "/api/internal/notification-mapping":
        return FakeResponse({"ok": True})
    raise AssertionError(f"unexpected host path: {path}")


def install_http_patches() -> None:
    import core.channels.slack as slack_client_mod
    from core.internal_api import host_api

    host_api.post = fake_host_post

    async def fake_post_message(token: str, payload: dict, request_timeout: float = 30.0):
        _SLACK_COUNT["n"] += 1
        ts = f"1700000000.{100 + _SLACK_COUNT['n']:06d}"
        REQUESTS.append(
            {
                "method": "POST",
                "path": "/api/chat.postMessage",
                "body": payload,
                "auth_header": "Authorization",
            }
        )
        return {"ok": True, "ts": ts, "channel": payload.get("channel", "C123")}

    async def fake_post_webhook(webhook_url: str, payload: dict):
        REQUESTS.append(
            {
                "method": "POST",
                "path": "/webhook",
                "body": payload,
                "auth_header": "",
            }
        )
        return None

    slack_client_mod.post_message = fake_post_message
    slack_client_mod.post_webhook = fake_post_webhook


def build_notifier() -> HumanNotifier | None:
    cfg = load_config()
    anima_cfg = cfg.animas.get("alice")
    if anima_cfg is not None and anima_cfg.supervisor is not None:
        return None
    notifier = HumanNotifier.from_config(
        cfg.human_notification,
        include_external=cfg.human_notification.enabled,
    )
    return notifier if notifier.channel_count else None


def make_handler(data: Path, *, request_id: str = "req-call-human") -> ToolHandler:
    memory = MagicMock(spec=MemoryManager)
    memory.read_permissions.return_value = ""
    shared = data / "shared"
    shared.mkdir(parents=True, exist_ok=True)
    handler = ToolHandler(
        anima_dir=data / "animas" / "alice",
        memory=memory,
        messenger=Messenger(shared, "alice"),
        tool_registry=[],
        human_notifier=build_notifier(),
    )
    ctx = RuntimeSessionContext(
        request_id=request_id,
        session_type="chat",
        thread_id="default",
        trigger="",
        tool_session_id="toolsess1",
        origin="",
        origin_chain=(),
    )
    handler.bind_runtime_session(ctx)
    handler.set_active_session_type("chat")
    return handler


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_call_human.py <fixture-root>")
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
    os.environ["ANIMAWORKS_TOOL_SESSION_ID"] = "server-sess-1"

    install_clock_patches()
    install_http_patches()
    results = {}

    def call(handler: ToolHandler, args: dict) -> str:
        return handler.handle("call_human", args)

    # 1. Plain notification through server-confirmed key (denied then sent).
    set_clock(BASE)
    handler = make_handler(data)
    plain_args = {
        "subject": "Deploy finished",
        "body": "deploy **finished** with <ok>\nsecond **bold**",
        "priority": "high",
    }
    plain_denied = call(handler, plain_args)
    plain_sent = call(handler, {**plain_args, "sha": "deadbeef"})
    results["plain"] = {"denied": plain_denied, "sent": plain_sent}

    # 2. Urgent notification: Slack prefix + phone alert + pending not queued.
    set_clock(BASE + timedelta(minutes=1))
    handler = make_handler(data)
    urgent_args = {
        "subject": "Server down",
        "body": "db **offline**",
        "priority": "urgent",
    }
    urgent_denied = call(handler, urgent_args)
    urgent_sent = call(handler, {**urgent_args, "sha": "deadbeef"})
    results["urgent"] = {"denied": urgent_denied, "sent": urgent_sent}

    # 3. Interactive approval request through the server API.
    set_clock(BASE + timedelta(minutes=2))
    handler = make_handler(data)
    interactive_args = {
        "subject": "Approve deploy",
        "body": "Please approve **release**",
        "priority": "normal",
        "interactive": True,
        "category": "approval",
        "options": ["approve", "reject", "comment", "custom"],
        "allowed_users": ["U_EXTRA", "U_DEFAULT"],
        "callback_id": "cb-golden-1",
    }
    interactive_denied = call(handler, interactive_args)
    interactive_sent = call(handler, {**interactive_args, "sha": "deadbeef"})
    results["interactive"] = {
        "denied": interactive_denied,
        "sent": interactive_sent,
    }

    # 4. Matching key sends every time (uppercase sha is normalised).
    set_clock(BASE + timedelta(minutes=3))
    handler = make_handler(data)
    dup_args = {
        "subject": "Duplicate notice",
        "body": "same message",
        "priority": "normal",
    }
    dup_denied = call(handler, dup_args)
    dup_first = call(handler, {**dup_args, "sha": "deadbeef"})
    dup_second = call(handler, {**dup_args, "sha": "DEADBEEF"})
    results["duplicate"] = {
        "denied": dup_denied,
        "first": dup_first,
        "second": dup_second,
    }

    # 5. Local CallHumanKeys path (no CLI session id in the environment).
    set_clock(BASE + timedelta(minutes=4))
    os.environ.pop("ANIMAWORKS_TOOL_SESSION_ID", None)
    handler = make_handler(data)
    handler._call_human_keys._keys[("alice", "toolsess1")] = "deadbeef"
    local_args = {
        "subject": "Local key check",
        "body": "local body",
        "priority": "low",
    }
    local_denied = call(handler, local_args)
    local_sent = call(handler, {**local_args, "sha": "deadbeef"})
    results["local_confirm"] = {"denied": local_denied, "sent": local_sent}

    # 6. Web-only channel: no external confirmation required.
    write_json(data / "config.json", WEB_ONLY_CONFIG)
    set_clock(BASE + timedelta(minutes=5))
    handler = make_handler(data)
    results["web_only"] = call(
        handler,
        {"subject": "Web only", "body": "to browser", "priority": "normal"},
    )

    # 7. Missing configuration: NotConfigured; urgent checks phone context.
    write_json(data / "config.json", MISSING_CONFIG)
    set_clock(BASE + timedelta(minutes=6))
    handler = make_handler(data)
    results["missing_config"] = call(
        handler,
        {"subject": "No channels", "body": "missing", "priority": "normal"},
    )
    results["missing_config_urgent"] = call(
        handler,
        {"subject": "No channels urgent", "body": "missing urgent", "priority": "urgent"},
    )

    # 8. Invalid arguments (empty subject) after channel gating.
    write_json(data / "config.json", WEB_ONLY_CONFIG)
    set_clock(BASE + timedelta(minutes=7))
    handler = make_handler(data)
    results["invalid_arguments"] = call(
        handler,
        {"subject": "", "body": "missing subject", "priority": "normal"},
    )

    # 9. Slack-only (web_ui false): delivered notification is appended to the
    # in-memory pending queue.  v1 has no queue file; snapshot the list separately.
    write_json(data / "config.json", SLACK_ONLY_CONFIG)
    set_clock(BASE + timedelta(minutes=8))
    os.environ["ANIMAWORKS_TOOL_SESSION_ID"] = "server-sess-1"
    handler = make_handler(data)
    queue_args = {
        "subject": "Queue notice",
        "body": "slack only body",
        "priority": "normal",
    }
    queue_denied = call(handler, queue_args)
    queue_sent = call(handler, {**queue_args, "sha": "deadbeef"})
    results["slack_only_queue"] = {"denied": queue_denied, "sent": queue_sent}
    pending_queue = handler._pending_notifications

    REQUESTS.sort(key=lambda item: (item["path"], json.dumps(item["body"], sort_keys=True, ensure_ascii=False, separators=(",", ":"), default=str)))
    write_json(root / "expected.json", results)
    write_json(root / "requests.json", REQUESTS)
    write_json(root / "snapshot.json", snapshot(data))
    write_json(root / "queue.json", pending_queue)
    shutil.rmtree(data)


if __name__ == "__main__":
    main()
