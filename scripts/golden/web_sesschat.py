#!/usr/bin/env python3
"""Generate the v1 golden for web_sesschat routes (notification reply + voice call).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_sesschat.py tests/fixtures/rt/web_sesschat

The output directory must resolve to tests/fixtures/rt/web_sesschat.  A synthetic
DATA tree is seeded into the fixture and copied to a temporary directory removed
in ``finally``.  ``ANIMAWORKS_DATA_DIR`` is set before importing v1 modules and
HOME is left untouched.  Requests go through the v1 FastAPI app (sessions router)
using TestClient with the same proxy/auth headers as the other web goldens.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_sesschat"
SEED_DATA = FIXTURE / "seed" / "data"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_sesschat.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.resolve() != FIXTURE.resolve():
    raise SystemExit(f"refusing to write outside {FIXTURE}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-sesschat-golden-")).resolve()
HOST = "127.0.0.1:18500"
CLIENT_PORT = 50001
FIXED_NOW = datetime(2026, 12, 21, 10, 0, 0, tzinfo=timezone(timedelta(hours=9)))
CURRENT_NOW = FIXED_NOW


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):  # type: ignore[override]
        if tz is None:
            return CURRENT_NOW
        return CURRENT_NOW.astimezone(tz)


def write_json(path: Path, value, *, trailing_newline: bool = True) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(value, ensure_ascii=False, indent=2)
    if trailing_newline:
        text += "\n"
    path.write_text(text, encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def status(anima: str) -> dict:
    return {
        "name": anima,
        "display_name": anima.capitalize(),
        "model": "claude-sonnet-5-5",
        "credential": "anthropic",
        "execution_mode": "A",
        "role": "worker",
        "supervisor": None,
        "enabled": True,
        "company": "acme",
        "speciality": "general",
    }


def activity_line(ts: str, content: str, meta: dict) -> str:
    entry = {
        "ts": ts,
        "type": "human_notify",
        "content": content,
        "via": "call_human",
        "meta": meta,
    }
    return json.dumps(entry, ensure_ascii=False) + "\n"


def write_seed() -> None:
    if SEED_DATA.exists():
        shutil.rmtree(SEED_DATA)
    SEED_DATA.mkdir(parents=True, exist_ok=True)

    write_json(
        SEED_DATA / "auth.json",
        {
            "auth_mode": "password",
            "trust_localhost": True,
            "owner": {
                "username": "owner",
                "display_name": "Owner User",
                "bio": "bio",
                "password_hash": None,
                "role": "owner",
                "created_at": "2026-12-01T00:00:00+09:00",
            },
            "users": [],
            "token_version": 1,
            "sessions": {},
            "secret_key": "",
        },
    )
    write_json(
        SEED_DATA / "config.json",
        {
            "locale": "ja",
            "setup_complete": True,
            "system": {"mode": "server", "timezone": "Asia/Tokyo"},
            "animas": {
                "alice": {"company": "acme", "enabled": True},
                "bob": {"company": "acme", "enabled": True},
                "dora": {"company": "acme", "enabled": True},
                "sakura": {"company": "acme", "enabled": True},
            },
            "hub": {
                "enabled": True,
                "timeline_enabled": True,
                "company": "acme",
            },
            "external_messaging": {
                "preferred_channel": "slack",
                "slack": {"enabled": True, "mode": "socket"},
            },
        },
    )

    for anima in ("alice", "bob", "dora", "sakura"):
        write_json(SEED_DATA / "animas" / anima / "status.json", status(anima))

    write_text(
        SEED_DATA / "animas" / "sakura" / "activity_log" / "2026-12-21.jsonl",
        activity_line(
            "2026-12-21T09:00:00+09:00",
            "Build finished successfully.",
            {
                "subject": "Build update",
                "notification_id": "notif-ok",
                "notification_key": "key-ok",
            },
        ),
    )
    write_text(
        SEED_DATA / "animas" / "alice" / "activity_log" / "2026-12-21.jsonl",
        activity_line(
            "2026-12-21T09:10:00+09:00",
            "Pick an option.",
            {
                "subject": "Approval needed",
                "notification_id": "notif-callback",
                "notification_key": "key-cb",
                "callback_id": "cb-reply",
            },
        ),
    )
    write_text(
        SEED_DATA / "animas" / "dora" / "activity_log" / "2026-12-21.jsonl",
        activity_line(
            "2026-12-21T09:20:00+09:00",
            "Reply cannot be delivered.",
            {
                "subject": "Delivery failure",
                "notification_id": "notif-fail",
                "notification_key": "key-fail",
            },
        ),
    )

    # Force Messenger's inbox mkdir to fail in Rust for the 400 delivery branch.
    write_text(SEED_DATA / "shared" / "inbox" / "dora", "not a directory\n")

    write_json(
        SEED_DATA / "run" / "interaction_map.json",
        {
            "entries": {
                "cb-reply": {
                    "resolved": False,
                    "request": {
                        "callback_id": "cb-reply",
                        "anima_name": "alice",
                        "category": "approval",
                        "options": ["approve", "reject", "comment"],
                        "allowed_users": {},
                        "metadata": {"ticket": "T-2"},
                        "created_at": "2026-12-20T10:00:00+00:00",
                        "approval_token": "tok-cb-reply",
                        "message_ts": {},
                    },
                    "result": None,
                }
            }
        },
        trailing_newline=False,
    )
    write_text(
        SEED_DATA / "shared" / "timeline" / "2026-12.jsonl",
        json.dumps(
            {
                "id": "tl_1111111111111111",
                "ts": "2026-12-21T08:00:00+09:00",
                "from": "sakura",
                "company": "acme",
                "kind": "notified",
                "text": "Build update",
                "about": None,
                "urgent": False,
                "ref": None,
                "source": "anima",
                "priority": None,
                "delivered": None,
                "to": None,
                "via": None,
                "label": None,
                "key": "key-ok",
                "callback_id": None,
            },
            ensure_ascii=False,
        )
        + "\n",
    )


def json_body(value) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def build_cases() -> list[dict]:
    valid_call = {
        "thread_id": " thread-1 ",
        "duration_seconds": 12.9,
        "started_at": "2026-12-21T09:30:00+09:00",
        "summary": "Sprint sync summary that is longer than sixty characters so it is truncated by the route.",
        "transcript": [
            {"speaker": "user", "text": "Hello"},
            {"speaker": "assistant", "text": "Hi there"},
            {"speaker": "user"},
        ],
    }
    return [
        {
            "id": "calls-valid",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body(valid_call),
        },
        {
            "id": "calls-invalid-name",
            "method": "POST",
            "path": "/api/animas/.hidden/conversation/calls",
            "body": json_body({"started_at": "2026-12-21T09:30:00+09:00"}),
        },
        {
            "id": "calls-missing-anima",
            "method": "POST",
            "path": "/api/animas/ghost/conversation/calls",
            "body": json_body({}),
        },
        {
            "id": "calls-bad-thread",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body(
                {
                    "thread_id": "bad/thread",
                    "started_at": "2026-12-21T09:30:00+09:00",
                }
            ),
        },
        {
            "id": "calls-bad-duration",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body(
                {
                    "duration_seconds": True,
                    "started_at": "2026-12-21T09:30:00+09:00",
                }
            ),
        },
        {
            "id": "calls-bad-started-at",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body({"started_at": "yesterday"}),
        },
        {
            "id": "calls-bad-transcript",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body(
                {
                    "started_at": "2026-12-21T09:30:00+09:00",
                    "transcript": [
                        {"speaker": "user", "text": "a"},
                        {"speaker": "bot", "text": "b"},
                    ],
                }
            ),
        },
        {
            "id": "calls-422-body-list",
            "method": "POST",
            "path": "/api/animas/sakura/conversation/calls",
            "body": json_body([]),
        },
        {
            "id": "reply-resolved-callback",
            "method": "POST",
            "path": "/api/animas/alice/notifications/reply",
            "body": json_body(
                {"notification_id": "notif-callback", "text": " 2 "}
            ),
        },
        {
            "id": "reply-ok",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body(
                {
                    "notification_id": "notif-ok",
                    "text": "  Thanks for the update  ",
                }
            ),
        },
        {
            "id": "reply-not-delivered",
            "method": "POST",
            "path": "/api/animas/dora/notifications/reply",
            "body": json_body(
                {"notification_id": "notif-fail", "text": "hello"}
            ),
            "patch_deliver_false": True,
        },
        {
            "id": "reply-notification-missing",
            "method": "POST",
            "path": "/api/animas/bob/notifications/reply",
            "body": json_body(
                {"notification_id": "notif-missing", "text": "hello"}
            ),
        },
        {
            "id": "reply-anima-missing",
            "method": "POST",
            "path": "/api/animas/ghost/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": "hello"}),
        },
        {
            "id": "reply-invalid-name",
            "method": "POST",
            "path": "/api/animas/.hidden/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": "hello"}),
        },
        {
            "id": "reply-empty-text",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": "   "}),
        },
        {
            "id": "reply-422-missing",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"text": "hello"}),
        },
        {
            "id": "reply-422-string-type",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": 123}),
        },
        {
            "id": "reply-422-too-short",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": ""}),
        },
        {
            "id": "reply-422-too-long-id",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"notification_id": "n" * 301, "text": "hello"}),
        },
        {
            "id": "reply-422-too-long-text",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body({"notification_id": "notif-ok", "text": "t" * 4001}),
        },
        {
            "id": "reply-422-body-list",
            "method": "POST",
            "path": "/api/animas/sakura/notifications/reply",
            "body": json_body([]),
        },
    ]


def collect_all(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for path in sorted(p for p in data.rglob("*") if p.is_file()):
        rel = path.relative_to(data).as_posix()
        out[rel] = path.read_text(encoding="utf-8")
    return out


def normalize_text(text: str, data: Path) -> str:
    text = text.replace(str(data), "<DATA>")
    text = re.sub(r'"ts": "[^"]*"', '"ts": "<TS>"', text)
    text = re.sub(r'"ts":"[^"]*"', '"ts":"<TS>"', text)
    text = re.sub(r'"timestamp": "[^"]*"', '"timestamp": "<TS>"', text)
    text = re.sub(r'"resolved_at": "[^"]*"', '"resolved_at": "<TS>"', text)
    text = re.sub(
        r"tl_([0-9a-f]{16})",
        lambda m: m.group(0) if m.group(1) == "1111111111111111" else "tl_<HEX>",
        text,
    )
    text = re.sub(r"\d{8}_\d{6}_\d{6}", "<MSG_ID>", text)
    text = re.sub(r"[0-9a-f]{32}", "<UUID>", text)
    return text


def normalize_path(rel: str) -> str:
    rel = re.sub(r"ta_[0-9a-f]{8}\.json", "ta_<HEX>.json", rel)
    rel = re.sub(r"\d{8}_\d{6}_\d{6}\.json", "<MSG_ID>.json", rel)
    return f"<DATA>/{rel}"


def run() -> None:
    write_seed()
    data = WORK / "data"
    shutil.copytree(SEED_DATA, data)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

    import core.activity.logger as activity_logger
    import core.config.model_catalog as model_catalog
    import core.config.model_discovery as model_discovery
    import core.hub.timeline as timeline_mod
    import core.messaging.messenger as messenger_mod
    import core.notification.interactive as interactive_mod
    import core.notification.reply_routing as reply_routing_mod
    import core.schemas as schemas
    import core.time_utils as time_utils
    from core.config.models import load_config as v1_load_config
    from core.infra import startup_progress
    from fastapi.testclient import TestClient
    from server.app import create_app
    from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware

    v1_load_config()
    model_catalog.is_codex_login_available = lambda: False
    model_catalog.is_grok_authenticated = lambda: False
    model_catalog.is_agy_cli_available = lambda: False
    model_discovery._discover_uncached = lambda cfg=None: model_discovery._static_fallback(
        cfg or v1_load_config()
    )
    model_discovery.invalidate_cache()

    app = create_app(data / "animas", data / "shared")
    startup_progress.set_phase("ready", detail="test")
    app.state.supervisor = None
    asgi = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

    schemas.Message.model_fields["id"].default_factory = (
        lambda: CURRENT_NOW.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CURRENT_NOW
    schemas.Message.model_rebuild(force=True)
    messenger_mod.now_local = lambda: CURRENT_NOW
    activity_logger.now_local = lambda: CURRENT_NOW
    activity_logger.now_iso = lambda: CURRENT_NOW.isoformat()
    timeline_mod.now_local = lambda: CURRENT_NOW
    timeline_mod.now_iso = lambda: CURRENT_NOW.isoformat()
    time_utils.now_local = lambda: CURRENT_NOW
    time_utils.now_iso = lambda: CURRENT_NOW.isoformat()
    interactive_mod.datetime = FixedDatetime  # type: ignore[assignment]
    reply_routing_mod.datetime = FixedDatetime  # type: ignore[assignment]
    interactive_mod._router = None  # type: ignore[attr-defined]
    messenger_mod._external_seen.clear()

    original_deliver = reply_routing_mod.deliver_notification_reply

    async def fake_deliver(*_args, **_kwargs):
        return False

    cases_out: list[dict] = []
    before = collect_all(data)
    for case in build_cases():
        headers = {
            "Host": HOST,
            "Origin": f"http://{HOST}",
            "Content-Type": "application/json",
        }
        client = TestClient(asgi, client=("127.0.0.1", CLIENT_PORT))
        if case.get("patch_deliver_false"):
            reply_routing_mod.deliver_notification_reply = fake_deliver
        try:
            resp = client.request(
                case["method"],
                case["path"],
                content=case["body"].encode("utf-8"),
                headers=headers,
            )
        finally:
            reply_routing_mod.deliver_notification_reply = original_deliver
        after = collect_all(data)
        changed = {
            normalize_path(rel): normalize_text(text, data)
            for rel, text in after.items()
            if rel not in before or before[rel] != text
        }
        before = after
        body_text = normalize_text(resp.content.decode("utf-8"), data)
        entry = {
            "id": case["id"],
            "method": case["method"],
            "path": case["path"],
            "body": case["body"],
            "status": resp.status_code,
            "content_type": resp.headers.get("content-type", ""),
            "body_text": body_text,
            "files": changed,
        }
        cases_out.append(entry)

    OUT.mkdir(parents=True, exist_ok=True)
    write_json(OUT / "golden.json", {"base_time": FIXED_NOW.isoformat(), "cases": cases_out})
    print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")


try:
    run()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
