#!/usr/bin/env python3
"""Generate Slack Events / Chatwork HTTP webhook differential fixtures from v1.

Usage:
    ANIMAWORKS_V1_ROOT=/Users/user/dev/animaworks \
        /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/webhooks_http.py <out-dir>

The script builds synthetic DATA in a resolved temp directory, drives v1
`create_webhooks_router()` through FastAPI's `TestClient` with a fixed clock,
deterministic message ids, and monkeypatched Slack Web API calls, then saves
the seed data, requests, per-request status/body, and per-request side-effect
snapshots. No real credentials or network calls are used.
"""
from __future__ import annotations

import asyncio
import base64
import hashlib
import hmac
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve()
DEFAULT_OUT = HERE.parents[2] / "tests" / "fixtures" / "rt" / "webhooks_http"
OUT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else DEFAULT_OUT
SEED_DATA = OUT / "seed" / "data"
DATA = Path(tempfile.mkdtemp(prefix="webhooks-http-")).resolve() / "data"
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

import core.activity.logger as activity_logger  # noqa: E402
import core.config.io as config_io  # noqa: E402
import core.messaging.board as board_mod  # noqa: E402
import core.messaging.messenger as messenger_mod  # noqa: E402
import core.messaging.reply_grants as reply_grants_mod  # noqa: E402
import core.schemas as schemas  # noqa: E402
import server.routes.webhooks as webhooks_mod  # noqa: E402
from core.integrations import slack as slack_integration  # noqa: E402
from fastapi import FastAPI, Request  # noqa: E402
from fastapi.responses import JSONResponse  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402

FIXED_BASE = datetime(2026, 2, 3, 4, 5, 6, 123456, tzinfo=timezone(timedelta(hours=9)))
CURRENT_NOW = FIXED_BASE

SLACK_SIGNING_SECRET = "slack-signing-secret-placeholder"
SLACK_SIGNING_SECRET_SUMIRE = "slack-signing-secret-sumire-placeholder"
SLACK_SHARED_TOKEN = "xoxb-shared-token-placeholder"
SLACK_SUMIRE_TOKEN = "xoxb-sumire-token-placeholder"
CHATWORK_TOKEN = base64.b64encode(b"chatwork-webhook-token-placeholder").decode("utf-8")

CHANNELS = {"C_MAPPED": "ops", "C_APP": "app-room"}
USERS = {"U_SHARED": "Shared Bot", "U_SUMIRE": "Sumire"}


class FakeUuid:
    def __init__(self, value: int) -> None:
        self.hex = f"{value:016x}"


class FakeUuidNamespace:
    def __init__(self) -> None:
        self._next = 0

    def uuid4(self) -> FakeUuid:
        value = self._next
        self._next += 1
        return FakeUuid(value)


class FakeMonotonic:
    @staticmethod
    def monotonic() -> float:
        return 1000.0


class FakeWebhookTime:
    @staticmethod
    def time() -> float:
        return CURRENT_NOW.timestamp()


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):  # type: ignore[override]
        if tz is None:
            return CURRENT_NOW
        return CURRENT_NOW.astimezone(tz)


class FakeSlackClient:
    """Canned v1 `core.integrations.slack.SlackClient` responses."""

    def __init__(self, token: str = "", **_kwargs) -> None:
        self.token = token

    def resolve_user_name(self, user_id: str) -> str:
        return USERS.get(user_id, user_id)

    def auth_test(self) -> str:
        if self.token == SLACK_SUMIRE_TOKEN:
            return "U_SUMIRE"
        return "U_SHARED"


class FakeAsyncWebClient:
    """Canned v1 `slack_sdk.web.async_client.AsyncWebClient`."""

    def __init__(self, token: str | None = None, **_kwargs) -> None:
        self.token = token or ""

    async def auth_test(self) -> dict:
        if self.token == SLACK_SUMIRE_TOKEN:
            return {"ok": True, "user_id": "U_SUMIRE"}
        if self.token == SLACK_SHARED_TOKEN:
            return {"ok": True, "user_id": "U_SHARED"}
        return {"ok": False, "error": "invalid_auth"}


class FakeWebClient:
    """Canned v1 `slack_sdk.WebClient` conversations.info responses."""

    def __init__(self, token: str | None = None, **_kwargs) -> None:
        self.token = token or ""

    def conversations_info(self, channel: str | None = None, **_kwargs) -> dict:
        return {"ok": True, "channel": {"name": CHANNELS.get(channel or "", "")}}


def write_json(path: Path, value, indent: int = 2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def base_config() -> dict:
    return {
        "animas": {"sakura": {}, "sumire": {}},
        "external_messaging": {
            "preferred_channel": "slack",
            "slack": {
                "enabled": True,
                "mode": "socket",
                "anima_mapping": {"C_MAPPED": "sakura"},
                "default_anima": "",
                "app_id_mapping": {"A_SUMIRE": "sumire"},
            },
            "chatwork": {
                "enabled": True,
                "anima_mapping": {"R_CHAT": "sakura"},
            },
        },
    }


def disabled_slack_config() -> dict:
    config = base_config()
    config["external_messaging"]["slack"]["enabled"] = False
    return config


def disabled_chatwork_config() -> dict:
    config = base_config()
    config["external_messaging"]["slack"]["enabled"] = False
    config["external_messaging"]["chatwork"]["enabled"] = False
    return config


def write_initial_data() -> None:
    for tree in (SEED_DATA, DATA):
        if tree.exists():
            shutil.rmtree(tree)
    SEED_DATA.mkdir(parents=True)
    DATA.mkdir(parents=True)

    config = base_config()
    credentials = {
        "SLACK_SIGNING_SECRET": SLACK_SIGNING_SECRET,
        "SLACK_SIGNING_SECRET__sumire": SLACK_SIGNING_SECRET_SUMIRE,
        "SLACK_BOT_TOKEN": SLACK_SHARED_TOKEN,
        "SLACK_BOT_TOKEN__sumire": SLACK_SUMIRE_TOKEN,
        "CHATWORK_WEBHOOK_TOKEN": CHATWORK_TOKEN,
    }

    def write_tree(base: Path) -> None:
        write_json(base / "config.json", config)
        for name in ("sakura", "sumire"):
            (base / "animas" / name).mkdir(parents=True, exist_ok=True)
        write_json(base / "shared/credentials.json", credentials)

    write_tree(SEED_DATA)
    write_tree(DATA)


def slack_signature(secret: str, timestamp: str, body: bytes) -> str:
    basestring = f"v0:{timestamp}:{body.decode('utf-8')}"
    digest = hmac.new(secret.encode("utf-8"), basestring.encode("utf-8"), hashlib.sha256).hexdigest()
    return f"v0={digest}"


def chatwork_signature(body: bytes) -> str:
    secret_key = base64.b64decode(CHATWORK_TOKEN)
    digest = hmac.new(secret_key, body, hashlib.sha256).digest()
    return base64.b64encode(digest).decode("utf-8")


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
            bucket[f"<DATA>/{rel}"] = content.replace(str(DATA), "<DATA>")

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
        "dedupe": {"external": sorted(messenger_mod._external_seen.keys())},
    }


def build_steps() -> list[dict]:
    steps: list[dict] = []

    def add_slack(
        name: str,
        body_text: str,
        *,
        secret: str = SLACK_SIGNING_SECRET,
        timestamp: str | None = None,
        signature: str | None = None,
        extra_headers: dict[str, str] | None = None,
        config: dict | None = None,
        raw_body: bool = False,
    ) -> None:
        body = body_text.encode("utf-8")
        ts = timestamp if timestamp is not None else str(int(CURRENT_NOW.timestamp()))
        sig = signature if signature is not None else slack_signature(secret, ts, body)
        headers = {
            "Content-Type": "application/json",
            "X-Slack-Request-Timestamp": ts,
            "X-Slack-Signature": sig,
        }
        if extra_headers:
            headers.update(extra_headers)
        step = {
            "name": name,
            "path": "/api/webhooks/slack/events",
            "headers": headers,
            "body": body_text if raw_body else body_text,
        }
        if config is not None:
            step["config"] = config
        steps.append(step)

    def add_chatwork(
        name: str,
        body_text: str,
        *,
        signature: str | None = None,
        config: dict | None = None,
        raw_body: bool = False,
    ) -> None:
        body = body_text.encode("utf-8")
        sig = signature if signature is not None else chatwork_signature(body)
        step = {
            "name": name,
            "path": "/api/webhooks/chatwork",
            "headers": {
                "Content-Type": "application/json",
                "X-ChatWorkWebhookSignature": sig,
            },
            "body": body_text,
        }
        if config is not None:
            step["config"] = config
        steps.append(step)

    # 0: URL verification returns the challenge before signature/config checks.
    add_slack(
        "slack_url_verification",
        json.dumps(
            {"type": "url_verification", "challenge": "challenge-placeholder"},
            separators=(",", ":"),
        ),
        signature="v0=ignored-for-url-verification",
    )

    valid_mapped_body = json.dumps(
        {
            "type": "event_callback",
            "api_app_id": "A_SHARED",
            "event": {
                "type": "message",
                "channel": "C_MAPPED",
                "user": "U100",
                "text": "Deploy status update &amp; ok",
                "ts": "1700000100.000100",
            },
        },
        separators=(",", ":"),
    )
    add_slack("slack_valid_mapped_message", valid_mapped_body)

    valid_per_anima_body = json.dumps(
        {
            "type": "event_callback",
            "api_app_id": "A_SUMIRE",
            "event": {
                "type": "message",
                "channel": "C_APP",
                "user": "U101",
                "text": "<@U_SUMIRE> check status",
                "ts": "1700000101.000200",
            },
        },
        separators=(",", ":"),
        ensure_ascii=False,
    )
    add_slack(
        "slack_valid_per_anima_message",
        valid_per_anima_body,
        secret=SLACK_SIGNING_SECRET_SUMIRE,
    )

    add_slack(
        "slack_bad_signature",
        json.dumps(
            {
                "type": "event_callback",
                "api_app_id": "A_SHARED",
                "event": {
                    "type": "message",
                    "channel": "C_MAPPED",
                    "user": "U102",
                    "text": "should not deliver",
                    "ts": "1700000102.000300",
                },
            },
            separators=(",", ":"),
        ),
        signature="v0=deadbeef",
    )

    stale_ts = str(int(CURRENT_NOW.timestamp()) - 301)
    add_slack(
        "slack_stale_timestamp",
        json.dumps(
            {
                "type": "event_callback",
                "api_app_id": "A_SHARED",
                "event": {
                    "type": "message",
                    "channel": "C_MAPPED",
                    "user": "U103",
                    "text": "stale should not deliver",
                    "ts": "1700000103.000400",
                },
            },
            separators=(",", ":"),
        ),
        timestamp=stale_ts,
    )

    add_slack(
        "slack_retry_header_duplicate",
        valid_mapped_body,
        extra_headers={
            "X-Slack-Retry-Num": "1",
            "X-Slack-Retry-Reason": "http_timeout",
        },
    )

    add_slack("slack_bad_json", "not-json", signature="v0=ignored-before-parse", raw_body=True)

    add_slack(
        "slack_disabled",
        json.dumps(
            {
                "type": "event_callback",
                "api_app_id": "A_SHARED",
                "event": {
                    "type": "message",
                    "channel": "C_MAPPED",
                    "user": "U104",
                    "text": "disabled should not deliver",
                    "ts": "1700000104.000500",
                },
            },
            separators=(",", ":"),
        ),
        config=disabled_slack_config(),
    )

    chatwork_valid_payload = json.dumps(
        {
            "webhook_event_type": "message_created",
            "webhook_event": {
                "room_id": "R_CHAT",
                "message_id": "cw-msg-1",
                "body": "証明書パスワード: abcd12345 です",
                "account": {"account_id": "cw-acc-1"},
            },
        },
        ensure_ascii=False,
        separators=(",", ":"),
    )
    add_chatwork("chatwork_valid_message", chatwork_valid_payload)

    add_chatwork(
        "chatwork_bad_signature",
        json.dumps(
            {
                "webhook_event_type": "message_created",
                "webhook_event": {
                    "room_id": "R_CHAT",
                    "message_id": "cw-msg-bad-sig",
                    "body": "should not deliver",
                    "account": {"account_id": "cw-acc-2"},
                },
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ),
        signature="bad-signature",
    )

    add_chatwork("chatwork_bad_json", "not-json", raw_body=True)

    add_chatwork("chatwork_duplicate", chatwork_valid_payload)

    add_chatwork(
        "chatwork_disabled",
        json.dumps(
            {
                "webhook_event_type": "message_created",
                "webhook_event": {
                    "room_id": "R_CHAT",
                    "message_id": "cw-msg-2",
                    "body": "disabled should not deliver",
                    "account": {"account_id": "cw-acc-3"},
                },
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ),
        config=disabled_chatwork_config(),
    )

    return steps


def main() -> None:
    global CURRENT_NOW
    write_initial_data()
    steps = build_steps()

    # Patch clocks, generated ids, and all Slack Web API entry points.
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
    messenger_mod.time = FakeMonotonic()  # type: ignore[assignment]
    webhooks_mod.time = FakeWebhookTime  # type: ignore[assignment]
    webhooks_mod._slack_bot_user_ids.clear()
    messenger_mod._external_seen.clear()
    slack_integration.SlackClient = FakeSlackClient  # type: ignore[assignment]
    import slack_sdk
    import slack_sdk.web.async_client as slack_async_client

    slack_sdk.WebClient = FakeWebClient  # type: ignore[assignment]
    slack_async_client.AsyncWebClient = FakeAsyncWebClient  # type: ignore[assignment]

    app = FastAPI()

    @app.exception_handler(Exception)
    async def unhandled(_request: Request, _exc: Exception) -> JSONResponse:
        return JSONResponse({"error": "Internal server error"}, status_code=500)

    app.include_router(webhooks_mod.create_webhooks_router(), prefix="/api")
    client = TestClient(app, raise_server_exceptions=False)

    responses: dict[str, dict] = {}
    snapshots: dict[str, dict] = {}
    for index, step in enumerate(steps):
        CURRENT_NOW = FIXED_BASE + timedelta(seconds=index)
        if "config" in step:
            write_json(DATA / "config.json", step["config"])
            config_io.invalidate_cache()
        response = client.post(
            step["path"],
            content=step["body"].encode("utf-8"),
            headers=step["headers"],
        )
        responses[step["name"]] = {
            "status": response.status_code,
            "body": response.text,
        }
        snapshots[step["name"]] = snapshot()

    write_json(OUT / "requests.json", {"base_time": FIXED_BASE.isoformat(), "steps": steps})
    write_json(OUT / "expected.json", {"responses": responses, "snapshots": snapshots})
    # The v1 script copies the seed into the working tree; clean the fixture so
    # only committed seed/expected outputs remain.
    if OUT.joinpath("seed").exists() and DATA.exists():
        shutil.rmtree(DATA.parent, ignore_errors=True)


if __name__ == "__main__":
    main()
