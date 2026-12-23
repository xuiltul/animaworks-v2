#!/usr/bin/env python3
"""Generate golden cases for the six v1 /api/internal W2b routes.

  PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/internal_api_w2b.py tests/fixtures/rt/internal_api_w2b/golden
"""
from __future__ import annotations

import datetime as _dt
import json
import os
import shutil
import sys
import tempfile
from datetime import timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

BASE = _dt.datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
_real_datetime = _dt.datetime


class FrozenDateTime(_real_datetime):
    @classmethod
    def now(cls, tz=None):
        now = CLOCK["now"]
        return now.astimezone(tz) if tz is not None else now.replace(tzinfo=None)

    @classmethod
    def utcnow(cls):
        return CLOCK["now"].astimezone(timezone.utc).replace(tzinfo=None)


_dt.datetime = FrozenDateTime

from fastapi import FastAPI  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402
import core.config.io as config_io  # noqa: E402
import core.messaging.board as board_mod  # noqa: E402
import core.notification as notification_mod  # noqa: E402
import core.platform.atomic_io as atomic_io  # noqa: E402
import core.time_utils as time_utils  # noqa: E402
import server.routes.internal as internal_routes  # noqa: E402
from server.internal_auth import InternalAuth  # noqa: E402

SECRET = bytes(range(32))
AUTH = InternalAuth(SECRET)
AUTH_HEADER = "X-AnimaWorks-Internal-Auth"
POST_ID = "1111111111111111"
CALL_KEYS = [f"{i:08x}" for i in range(1, 20)]
KEY_STATE = {"index": 0}
PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)
CONFIG_BASE = {
    "locale": "ja",
    "server": {"internal_api_auth": "enforce"},
    "animas": {
        "boss": {},
        "alice": {"supervisor": "boss"},
        "bob": {"supervisor": "alice"},
        "carol": {"supervisor": "boss"},
    },
}
WAKE: list[list[str]] | None = None
NOTIFY: list[dict] | None = None


def write_json(path: Path, value, indent=2) -> None:
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def board_row(ts: str, sender: str, text: str, post_id: str, source: str = "anima", kind: str = "anima", **extra) -> dict:
    row = {
        "ts": ts,
        "from": sender,
        "text": text,
        "source": source,
        "id": post_id,
        "kind": kind,
        **extra,
    }
    return row


def write_base(base: Path) -> None:
    write_json(base / "config.json", CONFIG_BASE)
    (base / "auth.json").write_text(json.dumps({"secret_key": SECRET.hex()}), encoding="utf-8")
    for name in CONFIG_BASE["animas"]:
        anima_dir = base / "animas" / name
        anima_dir.mkdir(parents=True, exist_ok=True)
        (anima_dir / "status.json").write_text('{"enabled": true}', encoding="utf-8")
        (anima_dir / "permissions.json").write_text(PERMISSIONS, encoding="utf-8")
    channels = base / "shared" / "channels"
    channels.mkdir(parents=True, exist_ok=True)
    (channels / "general.jsonl").write_text(
        json.dumps(board_row("2026-01-02T02:00:00+09:00", "bob", "seed note", "gen-1"), ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    (channels / "restricted.jsonl").write_text(
        json.dumps(board_row("2026-01-02T02:30:00+09:00", "bob", "restricted seed", "restricted-1"), ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    write_json(channels / "restricted.meta.json", {"members": ["bob"], "company": ""})


def install_clock() -> None:
    time_utils.now_local = lambda: CLOCK["now"]
    time_utils.now_iso = lambda: CLOCK["now"].isoformat()


def install_hooks() -> None:
    install_clock()

    orig_atomic = atomic_io.atomic_write_text

    def atomic_write_text(path, text, *args, **kwargs):
        existed = Path(path).exists()
        result = orig_atomic(path, text, *args, **kwargs)
        if WAKE is not None and not existed:
            p = Path(path)
            if len(p.parts) >= 2 and p.parent.parent.name == "inbox":
                WAKE.append([p.parent.name, "inbox"])
        return result

    atomic_io.atomic_write_text = atomic_write_text

    orig_emit_notification = internal_routes.emit_notification

    async def emit_notification(request, data):
        await orig_emit_notification(request, data)
        if NOTIFY is not None:
            NOTIFY.append(data)

    internal_routes.emit_notification = emit_notification

    board_mod.uuid = SimpleNamespace(uuid4=lambda: SimpleNamespace(hex=POST_ID))
    notification_mod.secrets = SimpleNamespace(token_hex=lambda n=4: _next_key())


def _next_key() -> str:
    index = KEY_STATE["index"]
    KEY_STATE["index"] += 1
    if index >= len(CALL_KEYS):
        raise RuntimeError("call-human key sequence exhausted")
    return CALL_KEYS[index]


def snapshot_files(data: Path) -> dict[str, str]:
    out = {}

    def add_tree(root: Path) -> None:
        if not root.exists():
            return
        if root.is_file():
            out[root.relative_to(data).as_posix()] = root.read_text(encoding="utf-8")
            return
        for path in sorted(root.rglob("*")):
            if path.is_file() and not path.name.endswith(".lock"):
                rel = path.relative_to(data).as_posix()
                out[rel] = path.read_text(encoding="utf-8")

    for relative in [
        "shared/channels",
        "shared/board_deliveries",
        "shared/inbox",
        "animas/alice/activity_log",
        "animas/bob/activity_log",
        "animas/carol/activity_log",
        "animas/boss/activity_log",
        "run/notification_map.json",
        "run/interaction_map.json",
    ]:
        add_tree(data / relative)
    return out


def header_for(caller: str | None, raw: str | None = None) -> dict[str, str]:
    if raw is not None:
        return {AUTH_HEADER: raw} if raw else {}
    if caller is None:
        return {}
    token = AUTH.operator_token() if caller == "operator" else AUTH.token_for_anima(caller)
    return {AUTH_HEADER: token}


def interaction_seed(callback_id: str, anima_name: str = "alice") -> str:
    payload = {
        "entries": {
            callback_id: {
                "resolved": False,
                "request": {
                    "callback_id": callback_id,
                    "anima_name": anima_name,
                    "category": "approval",
                    "options": ["ok"],
                    "allowed_users": {},
                    "metadata": {},
                    "created_at": "2026-01-01T00:00:00Z",
                    "approval_token": "seed-token",
                    "message_ts": {},
                },
                "result": None,
            }
        }
    }
    return json.dumps(payload, ensure_ascii=False, indent=2)


def main() -> None:
    global WAKE, NOTIFY
    if len(sys.argv) != 2:
        raise SystemExit("usage: internal_api_w2b.py <fixture-dir>")
    root = Path(sys.argv[1])
    if root.resolve().name != "golden" or root.resolve().parent.name != "internal_api_w2b":
        raise SystemExit("refusing: <fixture-dir> must be .../internal_api_w2b/golden")
    temp_root = Path(tempfile.mkdtemp(prefix="anima-golden-w2b-")).resolve()
    try:
        seed_temp = temp_root / "seed"
        seed_temp.mkdir(parents=True)
        write_base(seed_temp)
        install_hooks()
        os.environ["ANIMAWORKS_DATA_DIR"] = str(seed_temp)
        config_io.invalidate_cache()
        CLOCK["now"] = BASE

        seed_out = root / "seed" / "data"
        if seed_out.exists():
            shutil.rmtree(seed_out)
        shutil.copytree(seed_temp, seed_out)

        app = FastAPI()
        app.state.internal_auth = AUTH
        app.state.ws_manager = None
        app.include_router(internal_routes.create_internal_router(), prefix="/api")
        client = TestClient(app)

        def fresh_data(name: str) -> Path:
            data = temp_root / f"case-{name}"
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(seed_temp, data)
            return data

        cases = []

        def case(
            name: str,
            method: str,
            path: str,
            *,
            caller: str | None = None,
            mode: str = "enforce",
            body=None,
            raw_header: str | None = None,
            setup_files: dict[str, str] | None = None,
        ) -> None:
            global WAKE, NOTIFY
            data = fresh_data(name)
            config = json.loads(json.dumps(CONFIG_BASE))
            config["server"]["internal_api_auth"] = mode
            write_json(data / "config.json", config)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
            config_io.invalidate_cache()
            for rel, content in (setup_files or {}).items():
                target = data / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content, encoding="utf-8")
            CLOCK["now"] = BASE
            WAKE = []
            NOTIFY = []
            headers = header_for(caller, raw_header)
            response = client.post(path, headers=headers, json=body)
            recorded_wake = WAKE
            recorded_notify = NOTIFY
            recorded_notify_raw = [
                json.dumps(item, ensure_ascii=False, separators=(",", ":"))
                for item in recorded_notify
            ]
            WAKE = None
            NOTIFY = None
            try:
                response_json = response.json()
            except Exception:
                response_json = response.text
            cases.append(
                {
                    "name": name,
                    "method": method,
                    "path": path,
                    "headers": headers,
                    "auth_mode": mode,
                    "prelude_files": setup_files or {},
                    "body": body,
                    "status": response.status_code,
                    "json": response_json,
                    "raw": response.text,
                    "wake": recorded_wake,
                    "notify": recorded_notify,
                    "notify_raw": recorded_notify_raw,
                    "files": snapshot_files(data),
                }
            )

        # ---- post-channel ----
        case(
            "post_ok_mention",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "alice", "channel": "general", "text": "hello @bob"},
        )
        case(
            "post_operator_human_mirror",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "human note @bob",
                "source": "human",
                "from_name": "Visitor",
                "suppress_mentions": True,
            },
        )
        case(
            "post_human_mention",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "human mentions @bob",
                "source": "human",
                "from_name": "",
            },
        )
        case(
            "post_operator_anima",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={"from_anima": "carol", "channel": "general", "text": "operator post as carol"},
        )
        case(
            "post_operator_operator",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "operator note",
                "source": "operator",
                "from_name": "Ops",
            },
        )
        case(
            "post_operator_invalid_source",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={"from_anima": "alice", "channel": "general", "text": "x", "source": "robot"},
        )
        case(
            "post_anima_suppress_mentions",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "quiet @bob",
                "suppress_mentions": True,
            },
        )
        case(
            "post_triggers_reply",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "reply body",
                "triggers": [
                    {
                        "type": "board_mention",
                        "id": "m-1",
                        "board_channel": "general",
                        "board_post_id": "p-1",
                    },
                    {"type": "message", "id": "msg-9"},
                ],
            },
        )
        case(
            "post_duplicate_request_id",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            setup_files={
                "shared/channels/general.jsonl": json.dumps(
                    board_row(
                        "2026-01-02T02:00:00+09:00",
                        "bob",
                        "old",
                        "seed-req-1",
                        request_id="req-1",
                    ),
                    ensure_ascii=False,
                )
                + "\n"
            },
            body={
                "from_anima": "alice",
                "channel": "general",
                "text": "duplicate",
                "request_id": "req-1",
            },
        )
        case(
            "post_self_mismatch",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "bob", "channel": "general", "text": "x"},
        )
        case(
            "post_invalid_anima",
            "POST",
            "/api/internal/post-channel",
            caller="operator",
            body={"from_anima": "../bad", "channel": "general", "text": "x"},
        )
        case(
            "post_invalid_channel_name",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "alice", "channel": "Bad.Name", "text": "x"},
        )
        case(
            "post_channel_not_found",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "alice", "channel": "missing", "text": "x"},
        )
        case(
            "post_denied",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "alice", "channel": "restricted", "text": "x"},
        )
        case(
            "post_write_failed",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            setup_files={"shared/channels/writefail.jsonl/_dir": ""},
            body={"from_anima": "alice", "channel": "writefail", "text": "x"},
        )
        case(
            "post_auth_missing_human",
            "POST",
            "/api/internal/post-channel",
            body={"from_anima": "alice", "channel": "general", "text": "x", "source": "human"},
        )
        case(
            "post_log_missing_human",
            "POST",
            "/api/internal/post-channel",
            mode="log",
            body={"from_anima": "alice", "channel": "general", "text": "x", "source": "human"},
        )
        case(
            "post_log_mismatch",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            mode="log",
            body={"from_anima": "bob", "channel": "general", "text": "x"},
        )
        case(
            "post_invalid_model",
            "POST",
            "/api/internal/post-channel",
            caller="alice",
            body={"from_anima": "alice"},
        )
        case(
            "post_off_missing",
            "POST",
            "/api/internal/post-channel",
            mode="off",
            body={"from_anima": "alice", "channel": "general", "text": "off post"},
        )

        # ---- notify-web ----
        case(
            "notify_ok",
            "POST",
            "/api/internal/notify-web",
            caller="alice",
            body={"anima": "alice", "subject": "Hi", "body": "chore"},
        )
        case(
            "notify_extra_field",
            "POST",
            "/api/internal/notify-web",
            caller="alice",
            body={
                "anima": "alice",
                "subject": "s",
                "body": "b",
                "ignored_extra": {"x": 1},
            },
        )
        case(
            "notify_operator_other",
            "POST",
            "/api/internal/notify-web",
            caller="operator",
            body={
                "anima": "bob",
                "subject": "s",
                "body": "b",
                "priority": "high",
                "timestamp": "2026-01-02T03:04:05+09:00",
            },
        )
        case(
            "notify_invalid_anima",
            "POST",
            "/api/internal/notify-web",
            caller="operator",
            body={"anima": "../bad", "subject": "s", "body": "b"},
        )
        case(
            "notify_self_mismatch",
            "POST",
            "/api/internal/notify-web",
            caller="alice",
            body={"anima": "bob", "subject": "s", "body": "b"},
        )
        case(
            "notify_log_mismatch",
            "POST",
            "/api/internal/notify-web",
            caller="alice",
            mode="log",
            body={"anima": "bob", "subject": "s", "body": "b"},
        )
        case(
            "notify_log_missing",
            "POST",
            "/api/internal/notify-web",
            mode="log",
            body={"anima": "alice", "subject": "s", "body": "b"},
        )
        case(
            "notify_off",
            "POST",
            "/api/internal/notify-web",
            mode="off",
            body={"anima": "alice", "subject": "s", "body": "b"},
        )
        case(
            "notify_auth_missing",
            "POST",
            "/api/internal/notify-web",
            body={"anima": "alice", "subject": "s", "body": "b"},
        )
        case(
            "notify_invalid_model",
            "POST",
            "/api/internal/notify-web",
            caller="alice",
            body={"anima": "alice"},
        )

        # ---- notification-mapping ----
        case(
            "mapping_ok",
            "POST",
            "/api/internal/notification-mapping",
            caller="alice",
            body={
                "ts": "1234.5678",
                "channel": "C1",
                "anima_name": "alice",
                "notification_text": "hello mapping",
                "callback_id": "cb-map",
                "notification_key": "nk-1",
            },
        )
        case(
            "mapping_minimal",
            "POST",
            "/api/internal/notification-mapping",
            caller="bob",
            body={"ts": "999", "channel": "C2", "anima_name": "bob"},
        )
        case(
            "mapping_long_text",
            "POST",
            "/api/internal/notification-mapping",
            caller="carol",
            body={
                "ts": "42",
                "channel": "C3",
                "anima_name": "carol",
                "notification_text": "x" * 2005,
            },
        )
        case(
            "mapping_write_failed",
            "POST",
            "/api/internal/notification-mapping",
            caller="alice",
            setup_files={"run/notification_map.json/_dir": ""},
            body={"ts": "1", "channel": "C", "anima_name": "alice"},
        )
        case(
            "mapping_self_mismatch",
            "POST",
            "/api/internal/notification-mapping",
            caller="alice",
            body={"ts": "1", "channel": "C", "anima_name": "bob"},
        )
        case(
            "mapping_log_mismatch",
            "POST",
            "/api/internal/notification-mapping",
            caller="alice",
            mode="log",
            body={"ts": "1", "channel": "C", "anima_name": "bob"},
        )
        case(
            "mapping_off",
            "POST",
            "/api/internal/notification-mapping",
            mode="off",
            body={"ts": "1", "channel": "C", "anima_name": "alice"},
        )
        case(
            "mapping_auth_missing",
            "POST",
            "/api/internal/notification-mapping",
            body={"ts": "1", "channel": "C", "anima_name": "alice"},
        )
        case(
            "mapping_invalid_model",
            "POST",
            "/api/internal/notification-mapping",
            caller="alice",
            body={"ts": "1", "channel": "C"},
        )

        # ---- call-human/confirm ----
        case(
            "call_human_first",
            "POST",
            "/api/internal/call-human/confirm",
            caller="alice",
            body={"anima_name": "alice", "session_id": "sess-1", "sha": ""},
        )
        case(
            "call_human_match",
            "POST",
            "/api/internal/call-human/confirm",
            caller="alice",
            body={"anima_name": "alice", "session_id": "sess-1", "sha": "  00000001\n"},
        )
        case(
            "call_human_wrong",
            "POST",
            "/api/internal/call-human/confirm",
            caller="alice",
            body={"anima_name": "alice", "session_id": "sess-1", "sha": "ffffffff"},
        )
        case(
            "call_human_second_slot",
            "POST",
            "/api/internal/call-human/confirm",
            caller="bob",
            body={"anima_name": "bob", "session_id": "sess-1", "sha": ""},
        )
        case(
            "call_human_log_missing",
            "POST",
            "/api/internal/call-human/confirm",
            mode="log",
            body={"anima_name": "alice", "session_id": "sess-log", "sha": ""},
        )
        case(
            "call_human_self_mismatch",
            "POST",
            "/api/internal/call-human/confirm",
            caller="alice",
            body={"anima_name": "bob", "session_id": "sess-x", "sha": ""},
        )
        case(
            "call_human_after_mismatch",
            "POST",
            "/api/internal/call-human/confirm",
            caller="bob",
            body={"anima_name": "bob", "session_id": "sess-x", "sha": ""},
        )
        case(
            "call_human_off",
            "POST",
            "/api/internal/call-human/confirm",
            mode="off",
            body={"anima_name": "alice", "session_id": "sess-off", "sha": ""},
        )
        case(
            "call_human_auth_missing",
            "POST",
            "/api/internal/call-human/confirm",
            body={"anima_name": "alice", "session_id": "sess-1"},
        )
        case(
            "call_human_invalid_model",
            "POST",
            "/api/internal/call-human/confirm",
            caller="alice",
            body={"anima_name": "alice"},
        )

        # ---- interaction/create ----
        case(
            "interaction_create_ok",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            body={
                "anima_name": "alice",
                "category": "approval",
                "options": ["approve", "deny"],
                "allowed_users": {"slack": ["U1"], "web": ["u2"]},
                "callback_id": "cb-1",
            },
        )
        case(
            "interaction_create_minimal",
            "POST",
            "/api/internal/interaction/create",
            caller="bob",
            body={"anima_name": "bob", "options": [], "callback_id": "cb-min"},
        )
        case(
            "interaction_create_duplicate",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            setup_files={"run/interaction_map.json": interaction_seed("cb-dup")},
            body={"anima_name": "alice", "options": ["ok"], "callback_id": "cb-dup"},
        )
        case(
            "interaction_create_self_mismatch",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            body={"anima_name": "bob", "options": [], "callback_id": "cb-mismatch"},
        )
        case(
            "interaction_create_log_mismatch",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            mode="log",
            body={"anima_name": "bob", "options": [], "callback_id": "cb-log"},
        )
        case(
            "interaction_create_off",
            "POST",
            "/api/internal/interaction/create",
            mode="off",
            body={"anima_name": "alice", "options": ["yes"], "callback_id": "cb-off"},
        )
        case(
            "interaction_create_auth_missing",
            "POST",
            "/api/internal/interaction/create",
            body={"anima_name": "alice", "options": [], "callback_id": "cb-auth"},
        )
        case(
            "interaction_create_invalid_model",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            body={"anima_name": "alice"},
        )
        case(
            "interaction_create_invalid_allowed_users",
            "POST",
            "/api/internal/interaction/create",
            caller="alice",
            body={
                "anima_name": "alice",
                "options": ["ok"],
                "allowed_users": {"slack": "not-a-list"},
                "callback_id": "cb-bad",
            },
        )

        # ---- interaction/message-ts ----
        case(
            "interaction_message_ts_ok",
            "POST",
            "/api/internal/interaction/message-ts",
            caller="alice",
            setup_files={"run/interaction_map.json": interaction_seed("cb-ts")},
            body={"callback_id": "cb-ts", "platform": "slack", "ts": "123.456"},
        )
        case(
            "interaction_message_ts_default_platform",
            "POST",
            "/api/internal/interaction/message-ts",
            caller="alice",
            setup_files={"run/interaction_map.json": interaction_seed("cb-ts-default", "bob")},
            body={"callback_id": "cb-ts-default", "ts": "777"},
        )
        case(
            "interaction_message_ts_missing_callback",
            "POST",
            "/api/internal/interaction/message-ts",
            caller="operator",
            body={"callback_id": "ghost", "platform": "discord", "ts": "9"},
        )
        case(
            "interaction_message_ts_log_missing",
            "POST",
            "/api/internal/interaction/message-ts",
            mode="log",
            body={"callback_id": "ghost", "ts": "9"},
        )
        case(
            "interaction_message_ts_auth_missing",
            "POST",
            "/api/internal/interaction/message-ts",
            body={"callback_id": "ghost", "ts": "9"},
        )
        case(
            "interaction_message_ts_invalid_model",
            "POST",
            "/api/internal/interaction/message-ts",
            caller="alice",
            body={"platform": "slack"},
        )

        client.close()
        write_json(
            root / "expected.json",
            {
                "seed_auth_secret_hex": SECRET.hex(),
                "post_id": POST_ID,
                "call_human_key_sequence": CALL_KEYS,
                "cases": cases,
            },
        )
    finally:
        shutil.rmtree(temp_root)


if __name__ == "__main__":
    main()
