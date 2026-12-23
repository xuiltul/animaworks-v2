#!/usr/bin/env python3
"""Generate normalized v1 HTTP golden responses for the W1 web API surface.

Usage:
    ANIMAWORKS_V1_ROOT=/Users/user/dev/animaworks \
      /Users/user/dev/animaworks/.venv/bin/python scripts/golden/web_api.py <out-dir>

The script copies ``tests/fixtures/rt/web/seed`` to a temporary data directory,
restores the synthetic task-board SQL dump, builds the v1 FastAPI app in-process
(no lifespan/network), issues deterministic requests, and writes
``<out-dir>/golden.json``. Volatile timestamps/paths are normalized.
"""
from __future__ import annotations

import base64
import json
import os
import re
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
SEED = ROOT / "tests" / "fixtures" / "rt" / "web" / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if len(sys.argv) != 2:
    raise SystemExit("usage: web_api.py <out-dir>")
OUT = Path(sys.argv[1])
OUT.mkdir(parents=True, exist_ok=True)

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORK = Path(tempfile.mkdtemp(prefix="animaworks-web-api-golden-")).resolve()
import atexit

atexit.register(shutil.rmtree, WORK, True)
DATA = WORK / "data"


def reset_data() -> None:
    """Restore DATA from the seed (fresh copy for every write case)."""
    if DATA.exists():
        shutil.rmtree(DATA)
    shutil.copytree(SEED / "data", DATA, symlinks=True)
    permissions_path = DATA / "animas" / "alice" / "permissions.json"
    if permissions_path.exists():
        permissions_path.write_text(
            permissions_path.read_text(encoding="utf-8").replace("__DATA_ROOT__", str(DATA)),
            encoding="utf-8",
        )
    db_path = DATA / "shared" / "taskboard.sqlite3"
    if db_path.exists():
        db_path.unlink()
    conn = sqlite3.connect(db_path)
    conn.executescript((DATA / "shared" / "taskboard.sql").read_text(encoding="utf-8"))
    conn.close()


reset_data()

# Keep providers deterministic: isolate HOME and provider credential paths.
HOME = WORK / "home"
HOME.mkdir()
os.environ["HOME"] = str(HOME)
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA)

# Deterministic fake CLIs: the golden expects Claude aliases and a logged-in Codex
# CLI, while the Rust replay injects the same answers through `rt::cli_env::FakeCli`.
FAKEBIN = DATA / "fakebin"
FAKEBIN.mkdir()
CLAUDE_HELP = """Usage: claude [options]
  --model <model>  Model for the current session. Provide an alias for the latest model (e.g. 'fable', 'opus', or 'sonnet') or a model's full name.
  --verbose        Print verbose output
"""
(FAKEBIN / "claude").write_text(
    "#!/bin/sh\n"
    "case \"$1\" in\n"
    "  --version) echo '2.1.0 (Claude Code)'; exit 0;;\n"
    "  --help) cat <<'EOF'\n" + CLAUDE_HELP + "EOF\n"
    "  exit 0;;\n"
    "esac\n"
    "exit 0\n",
    encoding="utf-8",
)
(FAKEBIN / "codex").write_text(
    "#!/bin/sh\n"
    "case \"$1\" in\n"
    "  --help) echo 'codex help'; exit 0;;\n"
    "  login)\n"
    "    if [ \"$2\" = 'status' ]; then echo 'Logged in as golden@example.test'; exit 0; fi\n"
    "    exit 0;;\n"
    "  debug)\n"
    "    if [ \"$2\" = 'models' ]; then printf '{\"models\":[]}\\n'; exit 0; fi\n"
    "    exit 0;;\n"
    "esac\n"
    "exit 0\n",
    encoding="utf-8",
)
for _fake in (FAKEBIN / "claude", FAKEBIN / "codex"):
    _fake.chmod(0o755)
os.environ["PATH"] = f"{FAKEBIN}:/usr/bin:/bin:/usr/sbin:/usr/bin:/sbin"

from fastapi import Query, Request  # noqa: E402
from fastapi.testclient import TestClient  # noqa: E402
from core.infra import startup_progress  # noqa: E402

# v1 retired the memory connections routes (0840f51fe); the golden records what HEAD answers.

from server.app import create_app  # noqa: E402
from core.config.io import load_config  # noqa: E402
from core.paths import get_data_dir  # noqa: E402

app = create_app(DATA / "animas", DATA / "shared")

# Deterministic internal auth (matches the Rust golden replay secret `[0; 32]`).
from server.internal_auth import InternalAuth, set_current_auth  # noqa: E402

_INTERNAL_AUTH = InternalAuth(b"\x00" * 32)
app.state.internal_auth = _INTERNAL_AUTH
set_current_auth(_INTERNAL_AUTH)
INTERNAL_HEADERS = {"X-AnimaWorks-Internal-Auth": _INTERNAL_AUTH.operator_token()}

# Freeze "today" for /api/channels activity_14d (v1 `datetime.now(_JST).date()`); the Rust
# replay uses the same instant (`golden_recorded_now` in src/web_golden_tests.rs).
import server.routes.channels as _channels_routes  # noqa: E402

_FROZEN_NOW = _channels_routes.datetime(2026, 12, 20, 12, 0, tzinfo=_channels_routes._JST)


class _FrozenDatetime(_channels_routes.datetime):
    @classmethod
    def now(cls, tz=None):
        return _FROZEN_NOW.astimezone(tz) if tz is not None else _FROZEN_NOW.replace(tzinfo=None)


_channels_routes.datetime = _FrozenDatetime

# /api/system/frontend-logs picks today's file by `now_local()`; freeze it to the same day. The
# POST goes through v1's TimedRotatingFileHandler (when="midnight"), which rotates on the first
# write when the seed file's mtime is before the last midnight; give it the current mtime so the
# POST appends to the seed file as it did when this golden was recorded.
import server.routes.system as _system_routes  # noqa: E402

_system_routes.now_local = lambda: _FROZEN_NOW

# The activity log window (`ActivityLogger` load, `core/activity/logger.py` 402), the
# conversation feed (`core/activity/conversation.py`) and /api/notifications/awaiting
# (`server/routes/sessions.py` 684) read `now_local()`: freeze them to the same instant the
# Rust replay uses (`App.now`), so the cases do not change with the real date.
import core.activity.conversation as _activity_conversation  # noqa: E402
import core.activity.logger as _activity_logger  # noqa: E402
import server.routes.sessions as _sessions_routes  # noqa: E402

_activity_logger.now_local = lambda: _FROZEN_NOW
_activity_conversation.now_local = lambda: _FROZEN_NOW
_sessions_routes.now_local = lambda: _FROZEN_NOW

# Timeline month selection and append timestamps use core.hub.timeline's imported
# `now_local`/`now_iso`; freeze both to the replay clock.
import core.hub.timeline as _hub_timeline  # noqa: E402

_hub_timeline.now_local = lambda: _FROZEN_NOW
_hub_timeline.now_iso = lambda: _FROZEN_NOW.isoformat()
_fe_seed = DATA / "logs" / "frontend" / "frontend.jsonl"
if _fe_seed.exists():
    os.utime(_fe_seed, None)

# Active-skill state, trust promotion and usage events stamp assets with `now_iso()`/`datetime.now(UTC)`.
# Freeze those module bindings to the same instant as Rust `App.now`.
import core.skills.activation_state as _activation_state  # noqa: E402
import core.skills.promotion_utils as _promotion_utils  # noqa: E402
import core.skills.trust as _trust  # noqa: E402
import core.skills.usage as _usage  # noqa: E402

_FROZEN_NOW_ISO = _FROZEN_NOW.isoformat()
_activation_state.now_iso = lambda: _FROZEN_NOW_ISO
_trust.now_iso = lambda: _FROZEN_NOW_ISO
_usage.now_iso = lambda: _FROZEN_NOW_ISO
_promotion_utils.datetime = _FrozenDatetime

# Interaction resolve and approval side effects stamp interaction_map.json, the inbox message,
# the timeline item and the activity log with `now()`/`now_local()`/`now_iso()`. Freeze them to
# the same instant as Rust `App.now`.
import core.hub.timeline as _timeline  # noqa: E402
import core.notification.interactive as _interactive  # noqa: E402
import core.schemas as _schemas  # noqa: E402
import core.time_utils as _time_utils  # noqa: E402

_schemas.now_local = lambda: _FROZEN_NOW
_time_utils.datetime = _FrozenDatetime
_timeline.now_iso = lambda: _FROZEN_NOW_ISO
_timeline.now_local = lambda: _FROZEN_NOW
_activity_logger.now_iso = lambda: _FROZEN_NOW_ISO
_interactive.datetime = _FrozenDatetime


startup_progress.set_phase("ready", detail="test")

VOLATILE = {"generated_at", "cached_at", "snapshot_path", "trace_id"}

# The board cancel stamps its note and the task's updated_at with the real clock on both sides
# (v1 `datetime.now`, Rust `Utc::now` / `now_iso`), and the memory graph's fallback `created_at`
# comes from the file mtime on both sides. Only in the cases that read those back, mask exactly
# those values, and only when they are well-formed; anything else stays raw.
REAL_CLOCK_CASES = {"taskboard-after-cancel", "memory-graph-bob"}
# Internal timeline add creates a random `tl_<hex>` id; mask it only in that case.
MASK_ITEM_ID_CASES = {"internal-timeline-add"}
_ISO_UTC = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{6})?\+00:00$")
_ISO_JST = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d{6})?\+09:00$")
_HEX_RUN = re.compile(r"[0-9a-f]+")
_TIMELINE_ID = re.compile(r"tl_[0-9a-f]{16}")
_LIVE_EVENT_ID = re.compile(r"ta_[0-9a-f]{8}\.json")
_LEDGER_TIMESTAMP = re.compile(r'"timestamp":"[^"]+"')

# Write cases restart from a fresh copy of the seed and record every touched text file.
FRESH_CASES = {
    "skills-active-put-ok",
    "skills-active-put-empty",
    "skills-active-put-mixed",
    "skills-active-put-confirm-risk",
    "skills-active-put-bad-thread",
    "skills-active-put-invalid-body",
    "skills-active-put-bad-json",
    "skills-active-put-ghost",
    "skills-active-put-encoded-slash",
    "skills-trust-ok",
    "skills-trust-custom-reason",
    "skills-trust-missing-skill",
    "skills-trust-non-probation",
    "skills-trust-unsafe",
    "skills-trust-missing-ref",
    "skills-trust-bad-anima",
    "skills-trust-ghost",
    "skills-trust-encoded-slash",
    "skills-trust-bad-body",
    "interactions-resolve-ok",
    "interactions-resolve-already-resolved",
    "interactions-resolve-expired",
    "interactions-resolve-missing-decision",
    "interactions-resolve-invalid-json",
    "interactions-resolve-bad-anima",
    "interactions-resolve-encoded-slash",
    "approve-get-open",
    "approve-get-resolved",
    "approve-get-bad-token",
    "approve-get-expired",
    "approve-post-ok",
    "approve-post-unknown",
    "approve-post-bad-token",
    "approve-post-missing-decision",
    "approve-post-invalid-json",
    "channel-settings-description-ok",
    "channel-settings-members-add",
    "channel-settings-members-add-remove",
    "channel-settings-access-open",
    "channel-settings-access-closed",
    "channel-settings-access-members",
    "channel-settings-members-required",
}


def mask_uuid(text: str) -> str:
    text = _HEX_RUN.sub(lambda m: "<UUID>" if len(m.group(0)) == 32 else m.group(0), text)
    text = _TIMELINE_ID.sub("tl_<HEX>", text)
    return _LIVE_EVENT_ID.sub("ta_<HEX>.json", text)


def normalize_file_text(path: str, text: str) -> str:
    text = mask_uuid(text)
    text = re.sub(r'"id"\s*:\s*"[0-9a-f]{16}"', '"id": "<POST_ID>"', text)
    if path.endswith("skill_ledger.jsonl"):
        text = _LEDGER_TIMESTAMP.sub('"timestamp":"<TIMESTAMP>"', text)
    return text


def snapshot_data() -> dict[str, bytes]:
    out: dict[str, bytes] = {}
    for path in DATA.rglob("*"):
        if path.is_file():
            rel = path.relative_to(DATA).as_posix()
            out[rel] = path.read_bytes()
    return out


def changed_files(before: dict[str, bytes], after: dict[str, bytes]) -> list[dict[str, str]]:
    entries = []
    for rel in sorted(set(before) | set(after)):
        if rel.endswith(".lock") or ".tmp." in rel:
            continue
        if before.get(rel) == after.get(rel):
            continue
        if rel in after:
            entries.append(
                {
                    "path": mask_uuid(rel),
                    "text": normalize_file_text(rel, after[rel].decode("utf-8")),
                }
            )
        else:
            entries.append({"path": mask_uuid(rel), "deleted": True})
    entries.sort(key=lambda e: e["path"])
    return entries


def mask_cancel_clock(value):
    for task in value.get("tasks", []):
        if task.get("anima_name") != "alice" or task.get("task_id") != "t1":
            continue
        if isinstance(task.get("updated_at"), str) and _ISO_JST.match(task["updated_at"]):
            task["updated_at"] = "<NOW_JST>"
        for note in (task.get("meta") or {}).get("notes", []):
            if isinstance(note.get("ts"), str) and _ISO_UTC.match(note["ts"]):
                note["ts"] = "<NOW_UTC>"
    if isinstance(value.get("nodes"), list):
        for node in value["nodes"]:
            if node.get("id") == "procedures:crlf" and node.get("memory_type") == "procedures":
                if isinstance(node.get("created_at"), str) and _ISO_JST.match(node["created_at"]):
                    node["created_at"] = "<MTIME_JST>"
    return value

def norm(value, data_prefix: str):
    if isinstance(value, dict):
        bootstrap = "retry_count" in value and "validation_errors" in value
        out = {}
        for k, v in value.items():
            if k == "id" and isinstance(v, str) and re.fullmatch(r"[0-9a-f]{16}", v):
                out[k] = "<POST_ID>"
            elif k in VOLATILE or (bootstrap and k == "updated_at"):
                out[k] = "<VOLATILE>"
            else:
                out[k] = norm(v, data_prefix)
        return out
    if isinstance(value, list):
        return [norm(v, data_prefix) for v in value]
    if isinstance(value, str):
        return re.sub(r"\?v=\d+", "?v=<MTIME>", value.replace(data_prefix, "<DATA>"))
    return value

CASES = [
    ("health", "GET", "/health", None, None),
    ("animas-list", "GET", "/api/animas", None, None),
    ("anima-detail-alice", "GET", "/api/animas/alice", None, None),
    ("anima-summary-alice", "GET", "/api/animas/alice/summary", None, None),
    ("anima-state-alice", "GET", "/api/animas/alice/state", None, None),
    ("anima-heartbeat-alice", "GET", "/api/animas/alice/heartbeat", None, None),
    ("anima-cron-alice", "GET", "/api/animas/alice/cron", None, None),
    ("anima-config-alice", "GET", "/api/animas/alice/config", None, None),
    ("anima-permissions-alice", "GET", "/api/animas/alice/permissions", None, None),
    ("assets-metadata-alice", "GET", "/api/animas/alice/assets/metadata", None, None),
    ("assets-file-alice", "GET", "/api/animas/alice/assets/avatar_bustup.png", None, None),
    ("assets-face-alice-happy", "GET", "/api/animas/alice/assets/face/happy", None, None),
    ("assets-face-alice-bad-size", "GET", "/api/animas/alice/assets/face/neutral", {"size": "L"}, None),
    ("assets-face-alice-bad-style", "GET", "/api/animas/alice/assets/face/neutral", {"style": "pixel"}, None),
    ("assets-face-bob-no-source", "GET", "/api/animas/bob/assets/face/neutral", None, None),
    ("assets-face-ghost", "GET", "/api/animas/ghost/assets/face/neutral", None, None),
    ("sessions-alice", "GET", "/api/animas/alice/sessions", None, None),
    ("session-detail-md", "GET", "/api/animas/alice/sessions/20261220T070000", None, None),
    ("session-detail-no-md", "GET", "/api/animas/alice/sessions/20261219T070000", None, None),
    ("session-detail-missing", "GET", "/api/animas/alice/sessions/nope", None, None),
    ("session-detail-corrupt", "GET", "/api/animas/alice/sessions/corrupt", None, None),
    ("session-detail-ghost", "GET", "/api/animas/ghost/sessions/20261220T070000", None, None),
    ("session-detail-encoded-slash", "GET", "/api/animas/alice/sessions/..%2F..%2Fstate%2Fx", None, None),
    ("transcript-alice-day", "GET", "/api/animas/alice/transcripts/2026-12-20", None, None),
    ("transcript-alice-missing-day", "GET", "/api/animas/alice/transcripts/2026-12-18", None, None),
    ("transcript-alice-invalid-date", "GET", "/api/animas/alice/transcripts/bad", None, None),
    ("transcript-ghost", "GET", "/api/animas/ghost/transcripts/2026-12-20", None, None),
    ("transcript-encoded-slash", "GET", "/api/animas/alice%2F..%2Fbob/transcripts/2026-12-20", None, None),
    ("bg-alice-default", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T08:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-alice-heartbeat", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-alice-thread-a", "GET", "/api/animas/alice/conversation/bg", {"thread_id": "thread-a", "from_ts": "2026-12-20T00:00:00+09:00", "to_ts": "2026-12-20T00:20:00+09:00", "strict_thread": "true"}, None),
    ("bg-alice-wide", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-01T00:00:00+09:00", "to_ts": "2026-12-20T12:00:00+09:00"}, None),
    ("bg-alice-empty", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T12:00:00+09:00", "to_ts": "2026-12-20T12:30:00+09:00"}, None),
    ("bg-alice-truncated-200", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-10-01T00:00:00+09:00", "to_ts": "2026-10-01T03:00:00+09:00"}, None),
    ("bg-missing-query", "GET", "/api/animas/alice/conversation/bg", None, None),
    ("bg-missing-and-bad-bool", "GET", "/api/animas/alice/conversation/bg", {"strict_thread": "maybe"}, None),
    ("bg-bad-bool", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00", "strict_thread": "maybe"}, None),
    ("bg-bad-thread", "GET", "/api/animas/alice/conversation/bg", {"thread_id": "bad thread!", "from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-bad-name", "GET", "/api/animas/.hidden/conversation/bg", {"from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-bad-from", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "not-a-date", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-bad-to", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "bad-date"}, None),
    ("bg-reversed", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T09:10:00+09:00", "to_ts": "2026-12-20T09:00:00+09:00"}, None),
    ("bg-mixed-awareness", "GET", "/api/animas/alice/conversation/bg", {"from_ts": "2026-12-20T09:00:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("bg-ghost", "GET", "/api/animas/ghost/conversation/bg", {"from_ts": "2026-12-20T09:00:00+09:00", "to_ts": "2026-12-20T09:10:00+09:00"}, None),
    ("tool-calls-activity-default", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-12-20T08:00:00+09:00"}, None),
    ("tool-calls-activity-old", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-11-01T10:00:00+09:00"}, None),
    ("tool-calls-activity-thread-a", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-11-01T10:05:00+09:00", "thread_id": "thread-a"}, None),
    ("tool-calls-fallback-thread-a", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-12-20T00:10:05+09:00", "thread_id": "thread-a"}, None),
    ("tool-calls-fallback-missing", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-12-20T00:10:00+09:00", "thread_id": "thread-a"}, None),
    ("tool-calls-inbox-missing", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-12-20T08:00:00+09:00", "thread_id": "inbox"}, None),
    ("tool-calls-invalid-ts", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "not-a-date"}, None),
    ("tool-calls-missing-query", "GET", "/api/animas/alice/conversation/tool-calls", None, None),
    ("tool-calls-bad-thread", "GET", "/api/animas/alice/conversation/tool-calls", {"message_ts": "2026-12-20T08:00:00+09:00", "thread_id": "bad thread!"}, None),
    ("tool-calls-bad-name", "GET", "/api/animas/.hidden/conversation/tool-calls", {"message_ts": "2026-12-20T08:00:00+09:00"}, None),
    ("tool-calls-ghost", "GET", "/api/animas/ghost/conversation/tool-calls", {"message_ts": "2026-12-20T08:00:00+09:00"}, None),
    ("feed-alice-default", "GET", "/api/animas/alice/conversation/feed", None, None),
    ("feed-alice-thread", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "thread-a"}, None),
    ("feed-alice-thread-b", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "thread-b"}, None),
    ("feed-alice-thread-strict", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "thread-a", "strict_thread": "true"}, None),
    ("feed-alice-thread-strict-one", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "thread-a", "strict_thread": "1"}, None),
    ("feed-alice-strict-default", "GET", "/api/animas/alice/conversation/feed", {"strict_thread": "true"}, None),
    ("feed-alice-inbox", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "inbox"}, None),
    ("feed-alice-min1", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "1"}, None),
    ("feed-alice-min1-before", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "1", "before": "__NEXT_BEFORE__:feed-alice-min1"}, None),
    ("feed-alice-before-z", "GET", "/api/animas/alice/conversation/feed", {"before": "2026-12-20T10:00:00Z"}, None),
    ("feed-alice-before-date", "GET", "/api/animas/alice/conversation/feed", {"before": "2026-12-20"}, None),
    ("feed-alice-min-5-00", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "5.00"}, None),
    ("feed-alice-repeated", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": ["0", "2"], "strict_thread": ["maybe", "false"], "before": ["badZ", "2026-12-20"]}, None),
    ("feed-alice-thread-quote", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "a'b"}, None),
    ("feed-alice-before-badZ", "GET", "/api/animas/alice/conversation/feed", {"before": "badZ"}, None),
    ("feed-alice-before-empty", "GET", "/api/animas/alice/conversation/feed", {"before": ""}, None),
    ("feed-alice-min-zero", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "0"}, None),
    ("feed-alice-min-abc", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "abc"}, None),
    ("feed-alice-min-51", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "51"}, None),
    ("feed-alice-strict-maybe", "GET", "/api/animas/alice/conversation/feed", {"strict_thread": "maybe"}, None),
    ("feed-alice-both-query-errors", "GET", "/api/animas/alice/conversation/feed", {"min_user_items": "0", "strict_thread": "maybe"}, None),
    ("feed-alice-query-before-handler", "GET", "/api/animas/ghost/conversation/feed", {"min_user_items": "0"}, None),
    ("feed-alice-thread-before-both", "GET", "/api/animas/alice/conversation/feed", {"thread_id": "a'b", "before": "badZ"}, None),
    ("feed-invalid-name", "GET", "/api/animas/.bad/conversation/feed", None, None),
    ("stream-active-alice", "GET", "/api/animas/alice/stream/active", None, None),
    ("conversation-alice", "GET", "/api/animas/alice/conversation", None, None),
    ("conversation-bob", "GET", "/api/animas/bob/conversation", None, None),
    ("conversation-carol", "GET", "/api/animas/carol/conversation", None, None),
    ("memory-stats-alice", "GET", "/api/animas/alice/memory/stats", None, None),
    ("memory-stats-bob", "GET", "/api/animas/bob/memory/stats", None, None),
    ("memory-stats-carol", "GET", "/api/animas/carol/memory/stats", None, None),
    ("memory-graph-alice", "GET", "/api/animas/alice/memory/graph", None, None),
    ("memory-graph-bob", "GET", "/api/animas/bob/memory/graph", None, None),
    ("memory-graph-carol", "GET", "/api/animas/carol/memory/graph", None, None),
    ("episodes-alice", "GET", "/api/animas/alice/episodes", None, None),
    ("episodes-bob", "GET", "/api/animas/bob/episodes", None, None),
    ("episodes-ghost", "GET", "/api/animas/ghost/episodes", None, None),
    ("episodes-calendar-alice", "GET", "/api/animas/alice/episodes/calendar", {"year": "2026", "month": "12"}, None),
    ("episodes-calendar-alice-feb", "GET", "/api/animas/alice/episodes/calendar", {"year": "2024", "month": "2"}, None),
    ("episodes-calendar-missing", "GET", "/api/animas/alice/episodes/calendar", None, None),
    ("episodes-calendar-bad", "GET", "/api/animas/alice/episodes/calendar", {"year": "0", "month": "13"}, None),
    ("episodes-calendar-text", "GET", "/api/animas/alice/episodes/calendar", {"year": "abc", "month": "12"}, None),
    ("episodes-calendar-ghost", "GET", "/api/animas/ghost/episodes/calendar", {"year": "2026", "month": "12"}, None),
    ("episodes-calendar-ghost-missing", "GET", "/api/animas/ghost/episodes/calendar", {"month": "12"}, None),
    ("episode-alice-day", "GET", "/api/animas/alice/episodes/2026-12-01", None, None),
    ("episode-alice-missing", "GET", "/api/animas/alice/episodes/2026-11-11", None, None),
    ("episode-alice-denied-link", "GET", "/api/animas/alice/episodes/denied-link", None, None),
    ("episode-alice-outside-link", "GET", "/api/animas/alice/episodes/outside-link", None, None),
    ("episode-ghost", "GET", "/api/animas/ghost/episodes/2026-12-01", None, None),
    ("knowledge-alice", "GET", "/api/animas/alice/knowledge", None, None),
    ("knowledge-alice-a", "GET", "/api/animas/alice/knowledge/a", None, None),
    ("knowledge-alice-missing", "GET", "/api/animas/alice/knowledge/zzz", None, None),
    ("knowledge-ghost", "GET", "/api/animas/ghost/knowledge", None, None),
    ("knowledge-ghost-topic", "GET", "/api/animas/ghost/knowledge/a", None, None),
    ("procedures-bob", "GET", "/api/animas/bob/procedures", None, None),
    ("procedure-bob-pr", "GET", "/api/animas/bob/procedures/pr", None, None),
    ("procedure-bob-crlf", "GET", "/api/animas/bob/procedures/crlf", None, None),
    ("procedure-bob-bad-utf8", "GET", "/api/animas/bob/procedures/bad-utf8", None, None),
    ("procedure-bob-missing", "GET", "/api/animas/bob/procedures/nope", None, None),
    ("procedures-ghost", "GET", "/api/animas/ghost/procedures", None, None),
    ("procedure-ghost", "GET", "/api/animas/ghost/procedures/pr", None, None),
    ("memory-connections-alice", "GET", "/api/animas/alice/memory/connections", None, None),
    ("memory-connections-alice-days7", "GET", "/api/animas/alice/memory/connections", {"days": "7", "limit": "10"}, None),
    ("memory-connections-alice-bad-days", "GET", "/api/animas/alice/memory/connections", {"days": "5"}, None),
    ("memory-connection-entity-alice", "GET", "/api/animas/alice/memory/connections/entity", {"name": "Alice"}, None),
    ("external-tasks-default", "GET", "/api/external-tasks", None, None),
    ("external-tasks-since", "GET", "/api/external-tasks", {"since": "2026-12-20T00:00:00+09:00"}, None),
    ("external-tasks-bad-since", "GET", "/api/external-tasks", {"since": "not-a-date"}, None),
    ("channels-list", "GET", "/api/channels", None, None),
    ("channel-general", "GET", "/api/channels/general", None, None),
    ("channel-secret-forbidden", "GET", "/api/channels/secret", None, None),
    ("channel-general-page", "GET", "/api/channels/general", {"limit": "1", "offset": "1"}, None),
    ("channel-general-since", "GET", "/api/channels/general", {"since": "2026-12-20T07:00:00+09:00"}, None),
    ("channel-general-around", "GET", "/api/channels/general", {"around": "p2", "limit": "1"}, None),
    ("channel-general-q", "GET", "/api/channels/general", {"q": "human"}, None),
    ("channel-general-kind-external", "GET", "/api/channels/general", {"kind": "external"}, None),
    ("channel-general-kind-bad", "GET", "/api/channels/general", {"kind": "bogus"}, None),
    ("channel-invalid-name", "GET", "/api/channels/Bad!", None, None),
    ("channel-missing", "GET", "/api/channels/missing", None, None),
    ("reads-team", "GET", "/api/channels/team/reads", None, None),
    ("reads-general-empty", "GET", "/api/channels/general/reads", None, None),
    ("reads-missing", "GET", "/api/channels/missing/reads", None, None),
    ("reads-invalid-name", "GET", "/api/channels/Bad!/reads", None, None),
    ("reads-locked-forbidden", "GET", "/api/channels/locked/reads", None, None),
    ("channel-info-team", "GET", "/api/channels/team/info", None, None),
    ("channel-info-secret", "GET", "/api/channels/secret/info", None, None),
    ("channel-info-locked-forbidden", "GET", "/api/channels/locked/info", None, None),
    ("channel-info-missing", "GET", "/api/channels/missing/info", None, None),
    ("channel-mentions-team-alice", "GET", "/api/channels/team/mentions/alice", None, None),
    ("channel-mentions-general-alice", "GET", "/api/channels/general/mentions/alice", None, None),
    ("channel-mentions-team-bad-anima", "GET", "/api/channels/team/mentions/Bad!", None, None),
    ("channel-mentions-team-limit-1", "GET", "/api/channels/team/mentions/alice", {"limit": "1"}, None),
    ("channel-mentions-team-limit-0", "GET", "/api/channels/team/mentions/alice", {"limit": "0"}, None),
    ("channel-mentions-team-limit-bad", "GET", "/api/channels/team/mentions/alice", {"limit": "x"}, None),
    ("dm-list", "GET", "/api/dm", None, None),
    ("notifications-awaiting", "GET", "/api/notifications/awaiting", None, None),
    ("activity-recent-flat", "GET", "/api/activity/recent", {"hours": "1000", "limit": "500"}, None),
    ("activity-recent-grouped", "GET", "/api/activity/recent", {"hours": "1000", "limit": "500", "grouped": "true"}, None),
    ("activity-recent-semantic-no-grouped", "GET", "/api/activity/recent", {"hours": "1000", "semantic": "true"}, None),
    ("activity-recent-semantic-no-replay", "GET", "/api/activity/recent", {"hours": "1000", "grouped": "true", "semantic": "true"}, None),
    ("activity-recent-semantic", "GET", "/api/activity/recent", {"hours": "1000", "limit": "500", "grouped": "true", "semantic": "true", "replay": "true"}, None),
    ("running-tasks", "GET", "/api/activity/running-tasks", None, None),
    ("activity-group-found", "GET", "/api/activity/group", {"anima": "alice", "id": "grp-alice:2026-12-20T09:38:00+09:00:chat"}, None),
    ("activity-group-missing", "GET", "/api/activity/group", {"anima": "alice", "id": "grp-alice:2026-12-20T09:00:00+09:00:dm"}, None),
    ("activity-group-unknown-anima", "GET", "/api/activity/group", {"anima": "ghost", "id": "grp-alice:2026-12-20T09:00:00+09:00:chat"}, None),
    ("shared-users", "GET", "/api/shared/users", None, None),
    ("taskboard-default", "GET", "/api/task-board", None, None),
    ("taskboard-archived", "GET", "/api/task-board", {"include_archived": "true", "history_limit": "2"}, None),
    ("taskboard-assignee", "GET", "/api/task-board", {"assignee": "alice"}, None),
    ("taskboard-missing-assignee", "GET", "/api/task-board", {"assignee": "ghost"}, None),
    ("taskboard-summary", "GET", "/api/task-board/summary", None, None),
    ("taskboard-outcomes", "GET", "/api/task-board/outcomes", None, None),
    ("taskboard-cancel", "POST", "/api/task-board/alice/t1/cancel", None, {"reason": "no longer needed"}),
    ("taskboard-after-cancel", "GET", "/api/task-board", {"assignee": "alice", "include_archived": "true"}, None),
    ("taskboard-cancel-unknown-anima", "POST", "/api/task-board/ghost/t1/cancel", None, {"reason": "cancel"}),
    ("taskboard-cancel-missing-task", "POST", "/api/task-board/alice/nope/cancel", None, {"reason": "cancel"}),
    ("taskboard-cancel-bad-body", "POST", "/api/task-board/alice/t1/cancel", None, {"reason": ""}),
    ("org-chart", "GET", "/api/org/chart", None, None),
    ("org-chart-disabled", "GET", "/api/org/chart", {"include_disabled": "true"}, None),
    ("timeline", "GET", "/api/timeline", None, None),
    ("timeline-read", "POST", "/api/timeline/read", None, {"upto_id": "tl_fedcba9876543210"}),
    ("internal-timeline", "GET", "/api/internal/timeline", {"limit": "50"}, None, INTERNAL_HEADERS),
    ("internal-timeline-add", "POST", "/api/internal/timeline/add", None, {"from_anima": "alice", "kind": "done", "text": "Golden internal timeline add"}, INTERNAL_HEADERS),
    ("hub-info", "GET", "/api/hub/info", None, None),
    ("hub-members", "GET", "/api/hub/members", None, None),
    ("hub-avatar", "GET", "/api/hub/members/vendor/avatar", None, None),
    ("hub-avatar-missing", "GET", "/api/hub/members/nobody/avatar", None, None),
    ("hub-avatar-bad-id", "GET", "/api/hub/members/Vendor/avatar", None, None),
    ("hub-avatar-short-id", "GET", "/api/hub/members/v/avatar", None, None),
    ("usage", "GET", "/api/usage", None, None),
    ("usage-claude-relogin", "POST", "/api/usage/claude/relogin", None, None),
    ("usage-openai-relogin", "POST", "/api/usage/openai/relogin", None, None),
    ("users", "GET", "/api/users", None, None),
    ("auth-me", "GET", "/api/auth/me", None, None),
    ("system-config", "GET", "/api/system/config", None, None),
    ("system-scheduler", "GET", "/api/system/scheduler", None, None),
    ("system-status", "GET", "/api/system/status", None, None),
    ("system-connections", "GET", "/api/system/connections", None, None),
    ("system-available-models", "GET", "/api/system/available-models", None, None),
    ("system-available-tools", "GET", "/api/system/available-tools", None, None),
    ("settings-activity-level", "GET", "/api/settings/activity-level", None, None),
    ("chat-ui-state-before", "GET", "/api/chat/ui-state", None, None),
    ("chat-ui-state-put", "PUT", "/api/chat/ui-state", None, {"state": {"active_anima": "bob", "extra": 1}}),
    ("chat-ui-state-after", "GET", "/api/chat/ui-state", None, None),
    ("frontend-logs-post", "POST", "/api/system/frontend-logs", None, [{"level": "info", "module": "test", "msg": "hello"}]),
    ("frontend-logs-bad-json", "POST", "/api/system/frontend-logs", None, "RAW:{bad"),
    ("frontend-logs-not-list", "POST", "/api/system/frontend-logs", None, {"level": "info"}),
    ("frontend-logs-too-many", "POST", "/api/system/frontend-logs", None, [{} for _ in range(501)]),
    ("frontend-logs-get", "GET", "/api/system/frontend-logs", {"date": "20261220"}, None),
    ("skills-alice-default", "GET", "/api/animas/alice/skills", None, None),
    ("skills-alice-thread-t1", "GET", "/api/animas/alice/skills", {"thread_id": "t1"}, None),
    ("skills-active-alice-default", "GET", "/api/animas/alice/skills/active", None, None),
    ("skills-active-alice-bad-thread", "GET", "/api/animas/alice/skills/active", {"thread_id": "bad thread!"}, None),
    ("skills-ghost", "GET", "/api/animas/ghost/skills", None, None),
    ("skills-encoded-slash", "GET", "/api/animas/alice%2Fbob/skills", None, None),
    ("background-tasks-alice", "GET", "/api/animas/alice/background-tasks", None, None),
    ("background-tasks-bob-empty", "GET", "/api/animas/bob/background-tasks", None, None),
    ("background-tasks-ghost", "GET", "/api/animas/ghost/background-tasks", None, None),
    ("background-task-found", "GET", "/api/animas/alice/background-tasks/task-a", None, None),
    ("background-task-missing", "GET", "/api/animas/alice/background-tasks/nope", None, None),
    ("background-task-bad-id", "GET", "/api/animas/alice/background-tasks/a%2Fb", None, None),
    ("error-anima-missing", "GET", "/api/animas/ghost", None, None),
    ("error-summary-invalid", "GET", "/api/animas/bad..name/summary", None, None),
    ("error-state-missing", "GET", "/api/animas/ghost/state", None, None),
    ("error-config-missing", "GET", "/api/animas/ghost/config", None, None),
    ("error-heartbeat-missing", "GET", "/api/animas/ghost/heartbeat", None, None),
    ("error-cron-missing", "GET", "/api/animas/ghost/cron", None, None),
    ("error-memory-stats-missing", "GET", "/api/animas/ghost/memory/stats", None, None),
    ("error-memory-graph-missing", "GET", "/api/animas/ghost/memory/graph", None, None),
    ("error-conversation-missing", "GET", "/api/animas/ghost/conversation", None, None),
    ("error-permissions-missing", "GET", "/api/animas/ghost/permissions", None, None),
    ("error-assets-metadata-missing", "GET", "/api/animas/ghost/assets/metadata", None, None),
    ("message-root", "GET", "/api/messages/msg-root", None, None),
    ("message-processed", "GET", "/api/messages/msg-proc", None, None),
    ("message-processed-first", "GET", "/api/messages/msg-both", None, None),
    ("message-sorted-boxes", "GET", "/api/messages/msg-dup", None, None),
    ("message-other-box", "GET", "/api/messages/msg-bob", None, None),
    ("message-missing", "GET", "/api/messages/msg-none", None, None),
    ("message-dotdot", "GET", "/api/messages/a..b", None, None),
    ("message-backslash", "GET", "/api/messages/a%5Cb", None, None),
    ("message-encoded-slash", "GET", "/api/messages/a%2Fb", None, None),
    (
        "skills-active-put-ok",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {"thread_id": "default", "refs": ["skills/draft-notes/SKILL.md"], "confirm_risk": False},
    ),
    (
        "skills-active-put-empty",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {"thread_id": "t1", "refs": []},
    ),
    (
        "skills-active-put-mixed",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {
            "thread_id": "new-thread",
            "refs": [
                "skills/nope/SKILL.md",
                "skills/draft-notes/SKILL.md",
                "skills/draft-notes/SKILL.md",
            ],
        },
    ),
    (
        "skills-active-put-confirm-risk",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {"thread_id": "default", "refs": ["common_skills/shared-checklist/SKILL.md"], "confirm_risk": True},
    ),
    (
        "skills-active-put-bad-thread",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {"thread_id": "bad thread!"},
    ),
    (
        "skills-active-put-invalid-body",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        {"thread_id": 123},
    ),
    (
        "skills-active-put-bad-json",
        "PUT",
        "/api/animas/alice/skills/active",
        None,
        "RAW:{bad",
    ),
    (
        "skills-active-put-ghost",
        "PUT",
        "/api/animas/ghost/skills/active",
        None,
        {},
    ),
    (
        "skills-active-put-encoded-slash",
        "PUT",
        "/api/animas/alice%2Fbob/skills/active",
        None,
        {},
    ),
    (
        "skills-trust-ok",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": "skills/draft-notes/SKILL.md"},
    ),
    (
        "skills-trust-custom-reason",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": "draft-notes", "trust_reason": "golden_reason"},
    ),
    (
        "skills-trust-missing-skill",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": "skills/nope/SKILL.md"},
    ),
    (
        "skills-trust-non-probation",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": "common_skills/shared-checklist/SKILL.md"},
    ),
    (
        "skills-trust-unsafe",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": "skills/risky-draft/SKILL.md"},
    ),
    (
        "skills-trust-missing-ref",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {},
    ),
    (
        "skills-trust-bad-anima",
        "POST",
        "/api/animas/bad..name/skills/trust",
        None,
        {"ref": "draft-notes"},
    ),
    (
        "skills-trust-ghost",
        "POST",
        "/api/animas/ghost/skills/trust",
        None,
        {"ref": "draft-notes"},
    ),
    (
        "skills-trust-encoded-slash",
        "POST",
        "/api/animas/alice%2Fbob/skills/trust",
        None,
        {"ref": "draft-notes"},
    ),
    (
        "skills-trust-bad-body",
        "POST",
        "/api/animas/alice/skills/trust",
        None,
        {"ref": 123},
    ),
    (
        "interactions-resolve-ok",
        "POST",
        "/api/animas/alice/interactions/cb-approve/resolve",
        None,
        {"decision": "approve", "comment": "ship it", "actor": "ignored_body_actor"},
    ),
    (
        "interactions-resolve-already-resolved",
        "POST",
        "/api/animas/alice/interactions/cb-resolved/resolve",
        None,
        {"decision": "approve"},
    ),
    (
        "interactions-resolve-expired",
        "POST",
        "/api/animas/alice/interactions/cb-expired/resolve",
        None,
        {"decision": "deny"},
    ),
    (
        "interactions-resolve-missing-decision",
        "POST",
        "/api/animas/alice/interactions/cb-web-approve/resolve",
        None,
        {"comment": "no decision"},
    ),
    (
        "interactions-resolve-invalid-json",
        "POST",
        "/api/animas/alice/interactions/cb-approve/resolve",
        None,
        "RAW:{bad",
    ),
    (
        "interactions-resolve-bad-anima",
        "POST",
        "/api/animas/bad..name/interactions/cb-approve/resolve",
        None,
        {"decision": "approve"},
    ),
    (
        "interactions-resolve-encoded-slash",
        "POST",
        "/api/animas/alice%2Fbob/interactions/cb-approve/resolve",
        None,
        {"decision": "approve"},
    ),
    (
        "approve-get-open",
        "GET",
        "/api/approve/cb-approve",
        {"token": "2c0b8c900cf130bb96c507668306ddf7d7c5c98fad6413309a093bff89798134"},
        None,
    ),
    (
        "approve-get-resolved",
        "GET",
        "/api/approve/cb-resolved",
        {"token": "028adebb0e88b873cc9f15138692341b30ba51b4278af5e48d09fbceab4ac2eb"},
        None,
    ),
    (
        "approve-get-bad-token",
        "GET",
        "/api/approve/cb-approve",
        {"token": "wrong"},
        None,
    ),
    (
        "approve-get-expired",
        "GET",
        "/api/approve/cb-expired",
        {"token": "0f42b2eb54991b09f146a256ed87d0eb56b19e4d488bbaa4ffd726d79571fa34"},
        None,
    ),
    (
        "approve-post-ok",
        "POST",
        "/api/approve/cb-web-approve",
        None,
        {
            "token": "21c1f2714c3bd802223fc7bc78619d3fe650fe351c28f3a44ff52467f2d2f81d",
            "decision": "approve",
            "comment": "from web",
        },
    ),
    (
        "approve-post-unknown",
        "POST",
        "/api/approve/cb-missing",
        None,
        {
            "token": "620d4a59380048a1eb6c5c30880d2ae042e19f245906fe07eb7b32bc3e53c77e",
            "decision": "approve",
        },
    ),
    (
        "approve-post-bad-token",
        "POST",
        "/api/approve/cb-approve",
        None,
        {"token": "wrong", "decision": "approve"},
    ),
    (
        "approve-post-missing-decision",
        "POST",
        "/api/approve/cb-approve",
        None,
        {
            "token": "2c0b8c900cf130bb96c507668306ddf7d7c5c98fad6413309a093bff89798134",
            "comment": "no decision",
        },
    ),
    (
        "approve-post-invalid-json",
        "POST",
        "/api/approve/cb-approve",
        None,
        "RAW:{bad",
    ),
    ("dm-pair-alice-bob", "GET", "/api/dm/alice-bob", None, None),
    ("dm-pair-bob-alice", "GET", "/api/dm/bob-alice", None, None),
    ("dm-pair-limit-1", "GET", "/api/dm/alice-bob", {"limit": "1"}, None),
    ("dm-pair-limit-zero", "GET", "/api/dm/alice-bob", {"limit": "0"}, None),
    ("dm-pair-limit-bad", "GET", "/api/dm/alice-bob", {"limit": "x"}, None),
    ("dm-pair-missing", "GET", "/api/dm/alice-ghost", None, None),
    ("dm-pair-invalid-name", "GET", "/api/dm/Bad!", None, None),
    ("dm-pair-invalid-format", "GET", "/api/dm/team", None, None),
    ("dm-pair-encoded-slash", "GET", "/api/dm/alice%2Fbob", None, None),
    ("flows-default", "GET", "/api/flows", None, None),
    ("flows-days-7", "GET", "/api/flows", {"days": "7"}, None),
    ("flows-days-5", "GET", "/api/flows", {"days": "5"}, None),
    ("flows-days-bad", "GET", "/api/flows", {"days": "abc"}, None),
    ("flows-days-empty", "GET", "/api/flows", {"days": ""}, None),
    ("flows-days-underscore", "GET", "/api/flows", {"days": "3_0"}, None),
    ("flows-days-plus", "GET", "/api/flows", {"days": "+30"}, None),
    ("flows-via-board", "GET", "/api/flows", {"via": "board"}, None),
    ("flows-via-dm", "GET", "/api/flows", {"via": "dm"}, None),
    ("flows-via-bad", "GET", "/api/flows", {"via": "bogus"}, None),
    ("flows-days-and-via-bad", "GET", "/api/flows", {"days": "5", "via": "bogus"}, None),
    ("channel-settings-description-ok", "PUT", "/api/channels/general/settings", None, {"description": "Updated general"}),
    ("channel-settings-description-readback", "GET", "/api/channels/general", None, None),
    ("channel-settings-list-readback", "GET", "/api/channels", None, None),
    ("channel-settings-members-add", "PUT", "/api/channels/general/settings", None, {"members": ["alice"]}),
    ("channel-settings-members-add-remove", "PUT", "/api/channels/team/settings", None, {"members": ["bob", "carol"]}),
    ("channel-settings-company-unresolved", "PUT", "/api/channels/team/settings", None, {"access": "open"}),
    ("channel-settings-access-open", "PUT", "/api/channels/team/settings", None, {"access": "open"}),
    ("channel-settings-access-closed", "PUT", "/api/channels/team/settings", None, {"access": "closed"}),
    ("channel-settings-access-members", "PUT", "/api/channels/general/settings", None, {"access": "members", "members": ["alice", "bob"]}),
    ("channel-settings-unknown", "PUT", "/api/channels/missing/settings", None, {"description": "x"}),
    ("channel-settings-bad-name", "PUT", "/api/channels/Bad!/settings", None, {"description": "x"}),
    ("channel-settings-bad-body-types", "PUT", "/api/channels/general/settings", None, {"description": 5, "access": "bogus", "members": "alice"}),
    ("channel-settings-bad-member-type", "PUT", "/api/channels/general/settings", None, {"members": ["alice", 3]}),
    ("channel-settings-invalid-json", "PUT", "/api/channels/general/settings", None, "RAW:{bad"),
    ("channel-settings-empty-body", "PUT", "/api/channels/general/settings", None, None),
    ("channel-settings-encoded-slash", "PUT", "/api/channels/team%2Fgeneral/settings", None, {"description": "x"}),
    ("channel-settings-description-too-long", "PUT", "/api/channels/general/settings", None, {"description": "x" * 501}),
    ("channel-settings-members-required", "PUT", "/api/channels/general/settings", None, {"access": "members"}),
    ("channel-settings-member-not-found", "PUT", "/api/channels/general/settings", None, {"members": ["alice", "ghost"]}),
    ("channel-settings-member-bad-name", "PUT", "/api/channels/general/settings", None, {"members": ["Bad!"]}),
]

# v1 auth_guard returns early in local_trust mode without setting request.state.user,
# while the settings route requires an owner/admin caller. Simulate that caller for
# settings requests only so the write branches are exercised.
from core.auth.manager import load_auth  # noqa: E402


@app.middleware("http")
async def _golden_settings_caller(request: Request, call_next):
    path = request.url.path
    if request.method == "PUT" and path.startswith("/api/channels/") and path.endswith("/settings"):
        owner = load_auth().owner
        if owner is not None:
            request.state.user = owner
    return await call_next(request)


client = TestClient(app)
cases_out = []
responses = {}

def flatten_query(query):
    pairs = []
    for key, value in query.items():
        if isinstance(value, list):
            for item in value:
                pairs.append((key, item))
        else:
            pairs.append((key, value))
    return pairs

for case in CASES:
    cid, method, path, query, body = case[:5]
    headers = case[5] if len(case) > 5 else None
    resolved_query = None
    if query is not None:
        resolved_query = {}
        for key, value in query.items():
            if isinstance(value, str) and value.startswith("__NEXT_BEFORE__:"):
                ref = value.split(":", 1)[1]
                value = responses[ref]["next_before"]
                assert value is not None, (cid, ref)
            resolved_query[key] = value
    before_snapshot = None
    if cid in FRESH_CASES:
        reset_data()
        before_snapshot = snapshot_data()
    kwargs = {}
    if resolved_query is not None:
        kwargs["params"] = flatten_query(resolved_query)
    if headers:
        kwargs["headers"] = dict(headers)
    if body is not None:
        if isinstance(body, str) and body.startswith("RAW:"):
            kwargs["content"] = body[4:].encode("utf-8")
            kwargs.setdefault("headers", {})["content-type"] = "text/plain"
        else:
            kwargs["json"] = body
    resp = client.request(method, path, **kwargs)
    content_type = resp.headers.get("content-type", "")
    entry = {
        "id": cid,
        "method": method,
        "path": path,
        "query": resolved_query,
        "body": body if not (isinstance(body, str) and body.startswith("RAW:")) else {"raw": body[4:]},
        "status": resp.status_code,
        "content_type": content_type,
    }
    if headers:
        entry["headers"] = headers
    if "json" in content_type:
        json_body = resp.json()
        responses[cid] = json_body
        entry["json"] = norm(json_body, str(DATA))
        if cid in REAL_CLOCK_CASES:
            entry["json"] = mask_cancel_clock(entry["json"])
        if cid in MASK_ITEM_ID_CASES and isinstance(entry["json"], dict):
            item = entry["json"].get("item")
            if isinstance(item, dict) and "id" in item:
                item["id"] = "<VOLATILE_ID>"
    else:
        entry["body_b64"] = base64.b64encode(resp.content).decode("ascii")
    if before_snapshot is not None:
        entry["fresh"] = True
        entry["files"] = changed_files(before_snapshot, snapshot_data())
    cases_out.append(entry)

(OUT / "golden.json").write_text(
    json.dumps({"seed": "tests/fixtures/rt/web/seed", "cases": cases_out}, ensure_ascii=False, indent=2) + "\n",
    encoding="utf-8",
)
print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
