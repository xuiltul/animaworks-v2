#!/usr/bin/env python3
"""Generate Slack interactive (SL2) differential golden fixtures from v1.

Usage:
    .venv/bin/python scripts/golden/slack_interactive.py <out-dir>

Builds synthetic DATA (temp working copy), fixes the clock, invokes the v1
interactive handlers directly with a fake Slack WebClient recording request
method/params plus header names only, and snapshots the interaction map,
inbox files, activity logs and recorded requests after each case.
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

HERE = Path(__file__).resolve()
DEFAULT_OUT = HERE.parents[2] / "tests" / "fixtures" / "rt" / "slack_interactive"
OUT = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else DEFAULT_OUT
SEED_DATA = OUT / "seed" / "data"
DATA = Path(tempfile.mkdtemp(prefix="slack-interactive-")).resolve() / "data"
import atexit as _atexit
import shutil as _shutil

_atexit.register(_shutil.rmtree, DATA.parent, True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

import core.activity.logger as activity_logger  # noqa: E402
import core.messaging.messenger as messenger_mod  # noqa: E402
import core.notification.interactive as interactive_mod  # noqa: E402
import core.schemas as schemas  # noqa: E402
import server.gateways.slack_interactive as slack_interactive  # noqa: E402

FIXED_BASE = datetime(
    2026, 2, 3, 4, 5, 6, 123456, tzinfo=timezone(timedelta(hours=9))
)
CURRENT_NOW = FIXED_BASE


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):  # type: ignore[override]
        if tz is None:
            return CURRENT_NOW
        return CURRENT_NOW.astimezone(tz)


class FakeClock:
    @staticmethod
    def monotonic() -> float:
        return 1000.0


class FakeLog:
    def warning(self, *_args, **_kwargs) -> None:
        pass

    def debug(self, *_args, **_kwargs) -> None:
        pass

    def info(self, *_args, **_kwargs) -> None:
        pass

    def exception(self, *_args, **_kwargs) -> None:
        pass


class FakeSlackClient:
    """Records Slack API calls; only header *names* are retained."""

    HEADER_NAMES = ["authorization", "content-type"]

    def __init__(self, calls: list[dict]) -> None:
        self.calls = calls

    def _record(self, method: str, kwargs: dict) -> None:
        self.calls.append(
            {
                "method": method,
                "params": kwargs,
                "headers": list(self.HEADER_NAMES),
            }
        )

    async def chat_postEphemeral(self, **kwargs) -> dict:
        self._record("chat.postEphemeral", kwargs)
        return {"ok": True}

    async def chat_update(self, **kwargs) -> dict:
        self._record("chat.update", kwargs)
        return {"ok": True}

    async def views_open(self, **kwargs) -> dict:
        self._record("views.open", kwargs)
        return {"ok": True}


async def _ack() -> None:
    return None


def write_json(path: Path, value, *, trailing_newline: bool = True) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(value, indent=2, ensure_ascii=False)
    if trailing_newline:
        text += "\n"
    path.write_text(text, encoding="utf-8")


def request_entry(
    callback_id: str,
    *,
    category: str,
    options: list[str],
    allowed: dict[str, list[str]],
    metadata: dict,
    message_ts: str,
    created_at: str,
) -> dict:
    return {
        "resolved": False,
        "request": {
            "callback_id": callback_id,
            "anima_name": "sakura",
            "category": category,
            "options": options,
            "allowed_users": allowed,
            "metadata": metadata,
            "created_at": created_at,
            "approval_token": f"tok-{callback_id}",
            "message_ts": {"slack": message_ts} if message_ts else {},
        },
        "result": None,
    }


def initial_interaction_map() -> dict:
    active = "2026-02-03T04:00:00+00:00"
    expired = "2026-01-20T04:00:00+00:00"
    return {
        "entries": {
            "cb-approve": request_entry(
                "cb-approve",
                category="approval",
                options=["approve", "reject", "comment"],
                allowed={"slack": ["U_ALICE"]},
                metadata={"ticket": "T-1"},
                message_ts="100.0.1",
                created_at=active,
            ),
            "cb-reject": request_entry(
                "cb-reject",
                category="design_gate",
                options=["approve", "reject"],
                allowed={},
                metadata={},
                message_ts="100.0.2",
                created_at=active,
            ),
            "cb-comment": request_entry(
                "cb-comment",
                category="approval",
                options=["approve", "reject", "comment"],
                allowed={"slack": ["U_CAROL"]},
                metadata={"ticket": "T-3"},
                message_ts="100.0.3",
                created_at=active,
            ),
            "cb-wrong": request_entry(
                "cb-wrong",
                category="approval",
                options=["approve", "reject"],
                allowed={"slack": ["U_ALICE"]},
                metadata={},
                message_ts="100.0.4",
                created_at=active,
            ),
            "cb-expired": request_entry(
                "cb-expired",
                category="approval",
                options=["approve", "reject"],
                allowed={},
                metadata={},
                message_ts="100.0.5",
                created_at=expired,
            ),
        }
    }


def write_initial_data() -> None:
    config = {
        "animas": {"sakura": {}},
        "external_messaging": {
            "preferred_channel": "slack",
            "slack": {"enabled": True, "mode": "socket"},
        },
    }
    map_value = initial_interaction_map()
    for tree in (SEED_DATA, DATA):
        if tree.exists():
            shutil.rmtree(tree)
        (tree / "animas" / "sakura").mkdir(parents=True, exist_ok=True)
        write_json(tree / "config.json", config)
        write_json(tree / "run" / "interaction_map.json", map_value, trailing_newline=False)


def build_cases() -> list[dict]:
    def action(
        callback_id: str,
        option: str,
        user_id: str,
        username: str,
        channel: str = "C_HUMAN",
        ts: str = "",
        trigger_id: str = "",
    ) -> dict:
        body = {
            "type": "block_actions",
            "actions": [
                {
                    "action_id": f"aw_interact_{option}",
                    "value": callback_id,
                }
            ],
            "user": {"id": user_id, "username": username},
            "channel": {"id": channel},
            "trigger_id": trigger_id,
        }
        if ts:
            body["message"] = {"ts": ts}
        return body

    return [
        {
            "name": "approve",
            "payload": action(
                "cb-approve", "approve", "U_ALICE", "alice", ts="100.0.1"
            ),
        },
        {
            "name": "reject",
            "payload": action(
                "cb-reject", "reject", "U_BOB", "bob", ts="100.0.2"
            ),
        },
        {
            "name": "comment_modal_open",
            "payload": action(
                "cb-comment",
                "comment",
                "U_CAROL",
                "carol",
                ts="100.0.3",
                trigger_id="trigger-comment",
            ),
        },
        {
            "name": "comment_modal_submit",
            "payload": {
                "type": "view_submission",
                "user": {"id": "U_CAROL", "username": "carol"},
                "view": {
                    "type": "modal",
                    "callback_id": "aw_interact_comment:cb-comment",
                    "state": {
                        "values": {
                            "comment_input": {
                                "comment_text": {
                                    "type": "plain_text_input",
                                    "value": "needs more tests",
                                }
                            }
                        }
                    },
                },
            },
        },
        {
            "name": "unknown",
            "payload": action(
                "cb-missing", "approve", "U_ALICE", "alice", ts="100.0.6"
            ),
        },
        {
            "name": "expired",
            "payload": action(
                "cb-expired", "approve", "U_ALICE", "alice", ts="100.0.5"
            ),
        },
        {
            "name": "wrong_user",
            "payload": action(
                "cb-wrong", "approve", "U_BOB", "bob", ts="100.0.4"
            ),
        },
        {
            "name": "already_resolved",
            "payload": action(
                "cb-approve", "reject", "U_ALICE", "alice", ts="100.0.1"
            ),
        },
    ]


def collect_files(base: Path, directory: Path, out: dict[str, str]) -> None:
    if not directory.exists():
        return
    paths = sorted(path for path in directory.rglob("*") if path.is_file())
    base_text = str(base)
    for path in paths:
        rel = path.relative_to(base).as_posix()
        text = path.read_text(encoding="utf-8").replace(base_text, "<DATA>")
        out[f"<DATA>/{rel}"] = text


def snapshot(calls: list[dict]) -> dict:
    map_path = DATA / "run" / "interaction_map.json"
    map_text = map_path.read_text(encoding="utf-8") if map_path.exists() else ""
    inbox: dict[str, str] = {}
    timeline: dict[str, str] = {}
    activity: dict[str, str] = {}
    collect_files(DATA, DATA / "shared" / "inbox", inbox)
    collect_files(DATA, DATA / "shared" / "timeline", timeline)
    animas_dir = DATA / "animas"
    if animas_dir.exists():
        base_text = str(DATA)
        for path in sorted(animas_dir.rglob("activity_log/*.jsonl")):
            rel = path.relative_to(DATA).as_posix()
            text = path.read_text(encoding="utf-8").replace(base_text, "<DATA>")
            activity[f"<DATA>/{rel}"] = text
    return {
        "interaction_map": map_text,
        "inbox": inbox,
        "timeline": timeline,
        "activity": activity,
        "recorded": [json.loads(json.dumps(call)) for call in calls],
    }


def main() -> None:
    global CURRENT_NOW
    OUT.mkdir(parents=True, exist_ok=True)
    write_initial_data()
    cases = build_cases()

    # Freeze clocks and generated message ids, and reset the v1 router singleton.
    schemas.Message.model_fields["id"].default_factory = (
        lambda: CURRENT_NOW.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: CURRENT_NOW
    schemas.Message.model_rebuild(force=True)
    messenger_mod.now_local = lambda: CURRENT_NOW
    activity_logger.now_local = lambda: CURRENT_NOW
    activity_logger.now_iso = lambda: CURRENT_NOW.isoformat()
    interactive_mod.datetime = FixedDatetime  # type: ignore[assignment]
    interactive_mod._router = None
    messenger_mod._external_seen.clear()

    calls: list[dict] = []
    client = FakeSlackClient(calls)
    snapshots: dict[str, dict] = {}
    for index, case in enumerate(cases):
        CURRENT_NOW = FIXED_BASE + timedelta(seconds=index)
        payload = case["payload"]
        if payload["type"] == "view_submission":
            asyncio.run(
                slack_interactive._handle_comment_submission(
                    _ack, payload, client, FakeLog()
                )
            )
        else:
            asyncio.run(
                slack_interactive._handle_interactive_action(
                    _ack, payload, client, FakeLog()
                )
            )
        snapshots[case["name"]] = snapshot(calls)

    write_json(
        OUT / "payloads.json",
        {"base_time": FIXED_BASE.isoformat(), "cases": cases},
    )
    write_json(OUT / "snapshot.json", snapshots)


if __name__ == "__main__":
    main()
