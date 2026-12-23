#!/usr/bin/env python3
"""Generate WP rt-voice VO3b-1b-2 differential fixtures from v1.

Usage (from /Users/user/dev/animaworks with its .venv):
    /Users/user/dev/animaworks/.venv/bin/python \
        <worktree>/scripts/golden/voice_meeting_b2.py \
        <worktree>/tests/fixtures/rt/voice_meeting_b2

Drives v1 `core.voice.meeting.VoiceMeeting` through lifecycle, flush/delivery,
persistence and bridge-page actions with a fixed clock, a fake inject and a fake
page.  Writes `golden.json` into the one accepted fixture directory; a temporary
directory holds v1's data dir and is removed in a `finally`.  Nothing is written
under /Users/user/dev/animaworks.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

TMP_ROOT = Path(tempfile.mkdtemp(prefix="voice-meeting-b2-"))
(TMP_ROOT / "data").mkdir(parents=True, exist_ok=True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(TMP_ROOT / "data")

from core.voice.meeting import Attendee, MeetingSettings, VoiceMeeting  # noqa: E402
from core.voice.meeting_speakers import HeardUtterance  # noqa: E402

LOCAL_TZ = timezone(timedelta(hours=9))
BASE_LOCAL = datetime(2026, 1, 1, 9, 0, 0, tzinfo=LOCAL_TZ)
_now = [BASE_LOCAL]


def fixed_clock() -> datetime:
    return _now[0]


def advance(seconds: float) -> None:
    _now[0] = _now[0] + timedelta(seconds=seconds)


def reset_clock() -> None:
    _now[0] = BASE_LOCAL


BASE_SETTINGS = {
    "anima_name": "sakura",
    "display_name": "さくら",
    "title": "定例",
    "meeting_id": "meeting-1",
    "wake_words": ("さくら", "桜", "sakura"),
    "chunk_interval_seconds": 60.0,
    "chunk_max_chars": 4000,
    "context_lines": 15,
    "resume_grace_seconds": 90.0,
    "speaker_interval_seconds": 30.0,
    "speaker_batch_seconds": 90.0,
    "context_max_chars": 24000,
    "greeting": None,
    "wake_exclude": ("桜井", "さくらんぼ", "井"),
    "instructions": "丁寧に",
    "ack": "了解",
}


def make_settings(**overrides) -> MeetingSettings:
    values = dict(BASE_SETTINGS)
    values.update(overrides)
    return MeetingSettings(**values)


def settings_to_dict(s: MeetingSettings) -> dict:
    return {
        "anima_name": s.anima_name,
        "display_name": s.display_name,
        "title": s.title,
        "meeting_id": s.meeting_id,
        "wake_words": list(s.wake_words),
        "chunk_interval_seconds": s.chunk_interval_seconds,
        "chunk_max_chars": s.chunk_max_chars,
        "context_lines": s.context_lines,
        "resume_grace_seconds": s.resume_grace_seconds,
        "speaker_interval_seconds": s.speaker_interval_seconds,
        "speaker_batch_seconds": s.speaker_batch_seconds,
        "context_max_chars": s.context_max_chars,
        "greeting": s.greeting,
        "wake_exclude": list(s.wake_exclude),
        "instructions": s.instructions,
        "ack": s.ack,
    }


UUID_RE = re.compile(r"bridge-[0-9a-f]{12}")


def normalise(value):
    if isinstance(value, str):
        return UUID_RE.sub("{uuid}", value)
    if isinstance(value, list):
        return [normalise(v) for v in value]
    if isinstance(value, dict):
        return {k: normalise(v) for k, v in value.items()}
    return value


def local_iso(dt: datetime) -> str:
    return dt.astimezone(LOCAL_TZ).isoformat()


def line_obj(line) -> dict:
    return {
        "at": local_iso(line.at),
        "speaker": line.speaker,
        "text": line.text,
    }


def given_obj(lines) -> list[dict]:
    return [line_obj(line) for line in sorted(lines, key=lambda l: (l.at, l.speaker, l.text))]


def make_inject(calls: list[dict], fail_first: bool = False):
    state = {"failed": False}

    def inject(**kwargs):
        calls.append(normalise(kwargs))
        if fail_first and not state["failed"]:
            state["failed"] = True
            raise RuntimeError("delivery failed")

    return inject


async def build_start_flush_close() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-1")
    calls: list[dict] = []
    meeting = VoiceMeeting(settings, inject=make_inject(calls), clock=fixed_clock)
    meeting.start()
    meeting.add_utterance("こんにちは、今日はよろしくお願いします。")
    advance(10.0)
    meeting.add_own("了解です。")
    advance(5.0)
    meeting.add_utterance("次の話です。")
    flush_1 = await meeting.flush()
    flush_2 = await meeting.flush()
    advance(1.0)
    await meeting.close()
    return {
        "settings": settings_to_dict(settings),
        "timeline": [
            {"op": "start"},
            {"op": "utterance", "text": "こんにちは、今日はよろしくお願いします。", "advance": 0.0},
            {"op": "own", "text": "了解です。", "chat": False, "board": False, "advance": 10.0},
            {"op": "utterance", "text": "次の話です。", "advance": 5.0},
            {"op": "flush"},
            {"op": "flush"},
            {"op": "advance", "seconds": 1.0},
            {"op": "close"},
        ],
        "expected": {
            "flush_results": [flush_1, flush_2],
            "calls": normalise(calls),
            "closed": meeting._closed,
            "seq": meeting._seq,
            "delivered": meeting._delivered,
        },
    }


async def build_flush_retry() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-retry")
    calls: list[dict] = []
    meeting = VoiceMeeting(settings, inject=make_inject(calls, fail_first=True), clock=fixed_clock)
    meeting.add_utterance("失敗して再送する発言です。")
    first = await meeting.flush()
    second = await meeting.flush()
    await meeting.close()
    return {
        "settings": settings_to_dict(settings),
        "timeline": [
            {"op": "utterance", "text": "失敗して再送する発言です。", "advance": 0.0},
            {"op": "flush"},
            {"op": "flush"},
            {"op": "close"},
        ],
        "expected": {
            "flush_results": [first, second],
            "calls": normalise(calls),
            "seq": meeting._seq,
            "delivered": meeting._delivered,
        },
    }


async def build_page_actions() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-page")
    calls: list[dict] = []
    meeting = VoiceMeeting(settings, inject=make_inject(calls), clock=fixed_clock)
    requests: list[dict] = []
    answers = [
        {"ok": True, "shared": True},
        {"ok": True, "shared": True},
        {"posted": True},
        {"posted": False, "error": "no room"},
        None,
        {"leaving": True},
        {"leaving": False, "error": "busy"},
    ]

    async def page(request, wait):
        requests.append({"request": request, "wait": wait})
        return answers.pop(0)

    meeting.set_page(page, board=True)
    results = []
    results.append(await meeting.show_board("ボードです"))
    results.append(await meeting.show_board("あ" * 8001))
    results.append(await meeting.show_board(""))
    results.append(await meeting.post_chat("   "))
    results.append(await meeting.post_chat(" チャットです "))
    results.append(await meeting.post_chat("エラーになるチャット"))
    results.append(await meeting.post_chat("返事がないチャット"))
    results.append(await meeting.request_leave())
    results.append(await meeting.request_leave())
    meeting.set_page(page, board=False)
    results.append(await meeting.show_board("ボードです"))

    no_page_settings = make_settings(meeting_id="meeting-page-none")
    no_page = VoiceMeeting(no_page_settings, inject=make_inject(calls), clock=fixed_clock)
    no_page.set_page(None, board=True)
    no_page_results = [
        await no_page.show_board("x"),
        await no_page.post_chat("x"),
        await no_page.request_leave(),
    ]
    await no_page.close()
    no_page_results.append(await no_page.request_leave())

    return {
        "settings": settings_to_dict(settings),
        "no_page_settings": settings_to_dict(no_page_settings),
        "actions": [
            {"op": "show_board", "text": "ボードです", "advance": 0.0},
            {"op": "show_board", "text": "あ" * 8001, "advance": 0.0},
            {"op": "show_board", "text": "", "advance": 0.0},
            {"op": "post_chat", "text": "   ", "advance": 0.0},
            {"op": "post_chat", "text": " チャットです ", "advance": 0.0},
            {"op": "post_chat", "text": "エラーになるチャット", "advance": 0.0},
            {"op": "post_chat", "text": "返事がないチャット", "advance": 0.0},
            {"op": "request_leave", "advance": 0.0},
            {"op": "request_leave", "advance": 0.0},
            {"op": "set_board", "board": False},
            {"op": "show_board", "text": "ボードです", "advance": 0.0},
        ],
        "answers": answers,
        "expected": {
            "results": normalise(results),
            "requests": normalise(requests),
            "own_lines": [line_obj(line) for line in meeting._lines],
            "no_page_results": normalise(no_page_results),
            "inject_calls": normalise(calls),
        },
    }


async def build_lifecycle_release_reattach() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-life-1", resume_grace_seconds=0.05)
    calls: list[dict] = []
    inject = make_inject(calls)
    state_dir = TMP_ROOT / "life_state"
    meeting, resumed_1 = VoiceMeeting.attach(
        settings, inject=inject, clock=fixed_clock, state_dir=state_dir
    )
    meeting.add_utterance("配信前の発言です。")
    flush_1 = await meeting.flush()
    await meeting.release()
    closed_just_after_release = meeting._closed
    release_pending = meeting._release_task is not None
    again, resumed_2 = VoiceMeeting.attach(
        settings, inject=inject, clock=fixed_clock, state_dir=state_dir
    )
    release_cancelled = again._release_task is None
    await asyncio.sleep(0.2)
    closed_after_reattach_grace = again._closed
    advance(2.0)
    again.add_utterance("再参加後の発言です。")
    flush_2 = await again.flush()
    await again.release()
    await asyncio.sleep(0.2)
    closed_after_release = again._closed
    return {
        "settings": settings_to_dict(settings),
        "timeline": [
            {"op": "attach", "state_dir": "life_state"},
            {"op": "utterance", "text": "配信前の発言です。", "advance": 0.0},
            {"op": "flush"},
            {"op": "release"},
            {"op": "attach", "state_dir": "life_state"},
            {"op": "advance", "seconds": 2.0},
            {"op": "utterance", "text": "再参加後の発言です。", "advance": 0.0},
            {"op": "flush"},
            {"op": "release"},
        ],
        "expected": {
            "resumed": [resumed_1, resumed_2],
            "same_object": again is meeting,
            "closed_just_after_release": closed_just_after_release,
            "release_pending_before_reattach": release_pending,
            "release_cancelled": release_cancelled,
            "closed_after_reattach_grace": closed_after_reattach_grace,
            "closed_after_release": closed_after_release,
            "flush_results": [flush_1, flush_2],
            "calls": normalise(calls),
        },
    }


async def build_lifecycle_suspend() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-suspend")
    state_dir = TMP_ROOT / "suspend_state"
    calls_1: list[dict] = []
    calls_2: list[dict] = []
    meeting, resumed_1 = VoiceMeeting.attach(
        settings, inject=make_inject(calls_1), clock=fixed_clock, state_dir=state_dir
    )
    meeting.add_utterance("残す発言です。")
    await meeting.suspend()
    path = VoiceMeeting._state_path(state_dir, settings)
    state_exists = path.is_file()
    state_text = normalise(path.read_text(encoding="utf-8")) if state_exists else None
    state_name = path.name

    restored, resumed_2 = VoiceMeeting.attach(
        settings, inject=make_inject(calls_2), clock=fixed_clock, state_dir=state_dir
    )
    restored_summary = {
        "uuid": normalise(restored.meeting_uuid),
        "started": restored._started.isoformat(),
        "seq": restored._seq,
        "delivered": restored._delivered,
        "heard": restored._heard,
        "calls": restored._calls,
        "buffer": list(restored._buffer),
        "gap_pending": restored._gap_pending,
        "closed": restored._closed,
        "lines": [line_obj(line) for line in restored._lines],
    }
    await restored.close()
    state_exists_after_close = path.is_file()
    return {
        "settings": settings_to_dict(settings),
        "timeline": [
            {"op": "attach", "state_dir": "suspend_state"},
            {"op": "utterance", "text": "残す発言です。", "advance": 0.0},
            {"op": "suspend"},
            {"op": "attach", "state_dir": "suspend_state"},
            {"op": "close"},
        ],
        "expected": {
            "resumed": [resumed_1, resumed_2],
            "closed_after_suspend": meeting._closed,
            "state_name": state_name,
            "state_text": state_text,
            "state_exists_after_close": state_exists_after_close,
            "restored": restored_summary,
            "calls": normalise(calls_1 + calls_2),
        },
    }


async def build_save_restore() -> dict:
    reset_clock()
    settings = make_settings(meeting_id="meeting-save")
    state_dir = TMP_ROOT / "save_state"
    calls_1: list[dict] = []
    calls_2: list[dict] = []
    meeting = VoiceMeeting(
        settings, inject=make_inject(calls_1), clock=fixed_clock, state_dir=state_dir
    )
    meeting.add_utterance("最初の発言です。")
    meeting.addressed_prompt("さくら", screen=False, acked=False)
    advance(5.0)
    meeting.add_own("了解しました。")
    flush_1 = await meeting.flush()
    advance(7.0)
    meeting.add_utterance("フラッシュ後の発言です。")
    meeting._pending.append(
        HeardUtterance(BASE_LOCAL + timedelta(seconds=10), b"", "話者待ちの発言")
    )
    meeting._name_votes = {"A": {"高橋": 3.0, "鈴木": 1.5}}
    meeting.save()
    path = VoiceMeeting._state_path(state_dir, settings)
    state_name = path.name
    state_text = normalise(path.read_text(encoding="utf-8"))
    if meeting._save_handle is not None:
        meeting._save_handle.cancel()
        meeting._save_handle = None

    restored, resumed = VoiceMeeting.attach(
        settings, inject=make_inject(calls_2), clock=fixed_clock, state_dir=state_dir
    )
    restored_summary = {
        "resumed": resumed,
        "uuid": normalise(restored.meeting_uuid),
        "started": restored._started.isoformat(),
        "seq": restored._seq,
        "delivered": restored._delivered,
        "heard": restored._heard,
        "calls": restored._calls,
        "buffer": list(restored._buffer),
        "buffer_chars": restored._buffer_chars,
        "gap_pending": restored._gap_pending,
        "lines": [line_obj(line) for line in restored._lines],
        "given": given_obj(restored._given),
        "name_votes": restored._name_votes,
        "pending": len(restored._pending),
    }
    return {
        "settings": settings_to_dict(settings),
        "timeline": [
            {"op": "attach_new", "state_dir": "save_state"},
            {"op": "utterance", "text": "最初の発言です。", "advance": 0.0},
            {"op": "addressed_prompt", "text": "さくら"},
            {"op": "own", "text": "了解しました。", "chat": False, "board": False, "advance": 5.0},
            {"op": "flush"},
            {"op": "advance", "seconds": 7.0},
            {"op": "utterance", "text": "フラッシュ後の発言です。", "advance": 0.0},
            {"op": "add_pending", "at": (BASE_LOCAL + timedelta(seconds=10)).isoformat(), "text": "話者待ちの発言"},
            {"op": "set_name_votes", "votes": {"A": {"高橋": 3.0, "鈴木": 1.5}}},
            {"op": "save"},
            {"op": "attach", "state_dir": "save_state"},
        ],
        "expected": {
            "flush_result": flush_1,
            "state_name": state_name,
            "state_text": state_text,
            "restored": restored_summary,
        },
    }


async def build_cases() -> dict:
    return {
        "start_flush_close": await build_start_flush_close(),
        "flush_retry": await build_flush_retry(),
        "page_actions": await build_page_actions(),
        "lifecycle_release_reattach": await build_lifecycle_release_reattach(),
        "lifecycle_suspend": await build_lifecycle_suspend(),
        "save_restore": await build_save_restore(),
    }


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(normalise(value), indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


async def run() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(
            "usage: voice_meeting_b2.py <worktree>/tests/fixtures/rt/voice_meeting_b2"
        )
    script = Path(__file__).resolve()
    expected_out = script.parents[2] / "tests/fixtures/rt/voice_meeting_b2"
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir != expected_out:
        raise SystemExit(
            f"refusing output directory {out_dir}; expected only {expected_out}"
        )
    out_dir.mkdir(parents=True, exist_ok=True)
    golden = await build_cases()
    write_json(out_dir / "golden.json", golden)


if __name__ == "__main__":
    try:
        asyncio.run(run())
    finally:
        shutil.rmtree(TMP_ROOT, ignore_errors=True)
