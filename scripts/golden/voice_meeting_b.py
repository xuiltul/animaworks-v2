#!/usr/bin/env python3
"""Generate WP rt-voice VO3b-1b-1 differential fixtures from v1.

Usage (from /Users/user/dev/animaworks with its .venv):
    /Users/user/dev/animaworks/.venv/bin/python \
        <worktree>/scripts/golden/voice_meeting_b.py \
        <worktree>/tests/fixtures/rt/voice_meeting_b

Drives v1 `core.voice.meeting.VoiceMeeting` with a fixed clock and a fake
diarize function through scripted sequences (utterances and own lines,
attendees/mic log naming, speaker labelling, wake-word checks, addressed
prompts and greeting).  Writes `golden.json` into the one accepted fixture
directory; a temporary directory holds v1's data dir and is removed in a
`finally`.  Nothing is written under /Users/user/dev/animaworks.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

TMP_ROOT = Path(tempfile.mkdtemp(prefix="voice-meeting-b-"))
(TMP_ROOT / "data").mkdir(parents=True, exist_ok=True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(TMP_ROOT / "data")

from core.voice.meeting import Attendee, MeetingSettings, VoiceMeeting  # noqa: E402

EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
LOCAL_TZ = timezone(timedelta(hours=9))
BASE_LOCAL = datetime(2026, 1, 1, 9, 0, 0, tzinfo=LOCAL_TZ)
BASE_AT_US = int((BASE_LOCAL.astimezone(timezone.utc) - EPOCH).total_seconds() * 1_000_000)


def dt_us(dt: datetime) -> int:
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=LOCAL_TZ)
    delta = dt.astimezone(timezone.utc) - EPOCH
    return delta.days * 86_400_000_000 + delta.seconds * 1_000_000 + delta.microseconds


def us_dt_local(us: int) -> datetime:
    return BASE_LOCAL + timedelta(microseconds=us - BASE_AT_US)


def base_plus(seconds: float) -> int:
    return BASE_AT_US + int(seconds * 1_000_000)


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


def fixed_clock() -> datetime:
    return BASE_LOCAL


def line_value(line) -> dict:
    return {"at_us": dt_us(line.at), "speaker": line.speaker, "text": line.text}


def conversation_value(meeting: VoiceMeeting) -> list[dict]:
    return [line_value(line) for line in meeting.conversation()]


def recent_value(meeting: VoiceMeeting) -> list[str]:
    return list(meeting._recent)


def build_matching_cases() -> list[dict]:
    settings = make_settings()
    checks: list[tuple[str, str, bool]] = [
        ("addressed", "さくら、元気？", True),
        ("addressed", "ＳＡＫＵＲＡ", True),
        ("addressed", "さ く ら", True),
        ("addressed", "桜です", True),
        ("addressed", "さくらんぼ", False),
        ("addressed", "桜井さん", False),
        ("addressed", "佐藤", False),
        ("addressed", "さくら", True),
        ("called", "さくら", True),
        ("called", "さくら、自己紹介して", True),
        ("called", "さくらさん？", True),
        ("called", "さくらさん、自己紹介して", True),
        ("called", "さくらさん自己紹介して", False),
        ("called", "さくらー", True),
        ("called", "さくら~", True),
        ("called", "さくら～", True),
        ("called", "さくらちゃん", True),
        ("called", "さくらくん", True),
        ("called", "さくら。自己紹介", True),
        ("called", "さくら！", True),
        ("called", "さくら（呼んだ）", True),
        ("called", "さくら…", True),
        ("called", "さくら・", True),
        ("called", "ＳＡＫＵＲＡ？", True),
        ("called", "さくらさくら", True),
        ("called", "サクラちゃんが参加してますね", False),
        ("called", "サクラに指示して", False),
        ("called", "さくらと話す", False),
        ("called", "桜井さん？", False),
        ("called", "さくら ？", False),
        ("called", "さくらんぼ", False),
    ]
    meeting = VoiceMeeting(settings, clock=fixed_clock)
    out_checks = []
    for kind, text, expected in checks:
        got = meeting.is_addressed(text) if kind == "addressed" else meeting.is_called(text)
        if got != expected:
            raise AssertionError(
                f"unexpected {kind}({text!r}): got {got}, expected {expected}"
            )
        out_checks.append({"kind": kind, "text": text, "expected": got})
    return [
        {
            "name": "wake_words_exclusions_honorifics_and_pauses",
            "settings": settings_to_dict(settings),
            "checks": out_checks,
        }
    ]


def build_greeting_cases() -> list[dict]:
    definitions = [
        ("default_greeting", make_settings(greeting=None)),
        ("profile_greeting_with_name", make_settings(greeting="ようこそ {name} さん")),
        ("profile_greeting_repeated_name", make_settings(greeting="{name} と {name} です")),
        ("profile_greeting_without_name", make_settings(greeting="名前なし")),
        ("empty_greeting_silent", make_settings(greeting="")),
        ("other_display_name", make_settings(display_name="桜", greeting=None)),
    ]
    cases = []
    for name, settings in definitions:
        meeting = VoiceMeeting(settings, clock=fixed_clock)
        cases.append(
            {
                "name": name,
                "settings": settings_to_dict(settings),
                "expected": meeting.greeting(),
            }
        )
    return cases


def run_step(
    meeting: VoiceMeeting,
    step: dict,
    answers: list,
    requests: list,
) -> tuple[object, dict]:
    op = step["op"]
    result: object = None
    if op == "add_utterance":
        audio_spec = step.get("audio")
        audio = None
        if audio_spec is not None:
            audio = bytes([audio_spec["fill"]]) * audio_spec["len"]
        started_us = step.get("started_at_us")
        started_at = us_dt_local(started_us) if started_us is not None else None
        result = meeting.add_utterance(
            step["text"], audio=audio, started_at=started_at
        )
    elif op == "add_own":
        meeting.add_own(
            step["text"],
            chat=step.get("chat", False),
            board=step.get("board", False),
        )
    elif op == "note_attendees":
        meeting.note_attendees(
            [Attendee(a["name"], a["muted"]) for a in step["attendees"]]
        )
    elif op == "use_speakers":
        async def diarize(audio: bytes) -> dict:
            requests.append(
                {"len": len(audio), "sha256": hashlib.sha256(audio).hexdigest()}
            )
            if not answers:
                raise AssertionError("diarize called with no fake answer left")
            answer = answers.pop(0)
            if answer is None:
                raise RuntimeError("scripted diarization failure")
            return answer

        meeting.use_speakers(diarize)
    elif op == "label_pending":
        asyncio.run(meeting.label_pending())
    elif op == "recent_lines":
        result = list(meeting._recent)
    elif op == "addressed_prompt":
        result = meeting.addressed_prompt(
            step["text"],
            screen=step.get("screen", False),
            acked=step.get("acked", False),
        )
    elif op == "greeting":
        result = meeting.greeting()
    else:
        raise AssertionError(f"unknown op {op}")
    expected = {
        "result": result,
        "conversation": conversation_value(meeting),
        "recent": recent_value(meeting),
    }
    return result, expected


def build_meeting_cases() -> list[dict]:
    definitions = [
        {
            "name": "utterances_own_attendees_and_prompts",
            "settings": make_settings(
                title="定例",
                meeting_id="m-1",
                instructions="丁寧に",
                ack="了解",
                context_lines=3,
                context_max_chars=1000,
            ),
            "answers": [],
            "steps": [
                {
                    "op": "add_utterance",
                    "text": "  こんにちは  ",
                    "audio": None,
                    "started_at_us": None,
                },
                {"op": "add_own", "text": " 今日の議題 ", "chat": False, "board": False},
                {"op": "add_own", "text": "メモ", "chat": True, "board": False},
                {"op": "add_own", "text": "図", "chat": False, "board": True},
                {"op": "add_own", "text": "   ", "chat": False, "board": False},
                {
                    "op": "addressed_prompt",
                    "text": " さくら、議題は？ ",
                    "screen": False,
                    "acked": False,
                },
                {
                    "op": "note_attendees",
                    "attendees": [
                        {"name": "佐藤", "muted": False},
                        {"name": "鈴木", "muted": True},
                        {"name": "さくら（AI）", "muted": False},
                    ],
                },
                {
                    "op": "add_utterance",
                    "text": "さくら、次は？",
                    "audio": None,
                    "started_at_us": None,
                },
                {"op": "recent_lines"},
                {
                    "op": "addressed_prompt",
                    "text": "さくら",
                    "screen": True,
                    "acked": True,
                },
                {
                    "op": "addressed_prompt",
                    "text": "さくら",
                    "screen": False,
                    "acked": False,
                },
            ],
        },
        {
            "name": "speaker_labeling_mic_vote_and_prompts",
            "settings": make_settings(
                title="声の会議",
                meeting_id="m-2",
                instructions="短く",
                ack="了解",
                context_lines=10,
                context_max_chars=2000,
            ),
            "answers": [
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "こんにちは、さくら",
                            "start": 0.1,
                            "end": 0.9,
                            "speaker_id": "speaker_0",
                        }
                    ]
                },
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "遅い発言",
                            "start": 0.0,
                            "end": 0.9,
                            "speaker_id": "speaker_0",
                        }
                    ]
                },
            ],
            "steps": [
                {
                    "op": "note_attendees",
                    "attendees": [
                        {"name": "佐藤", "muted": False},
                        {"name": "鈴木", "muted": True},
                        {"name": "さくら（AI）", "muted": False},
                    ],
                },
                {"op": "use_speakers"},
                {
                    "op": "add_utterance",
                    "text": "こんにちは、さくら",
                    "audio": {"len": 32000, "fill": 1},
                    "started_at_us": None,
                },
                {"op": "label_pending"},
                {
                    "op": "add_utterance",
                    "text": "遅い発言",
                    "audio": {"len": 32000, "fill": 2},
                    "started_at_us": base_plus(2),
                },
                {"op": "label_pending"},
                {
                    "op": "addressed_prompt",
                    "text": " さくら、まとめて ",
                    "screen": False,
                    "acked": False,
                },
                {"op": "add_own", "text": "了解しました", "chat": False, "board": False},
                {
                    "op": "addressed_prompt",
                    "text": "さくら",
                    "screen": True,
                    "acked": True,
                },
                {
                    "op": "addressed_prompt",
                    "text": "さくら",
                    "screen": False,
                    "acked": False,
                },
            ],
        },
        {
            "name": "label_failures_fallback_and_omitted_lines",
            "settings": make_settings(
                title="短い",
                meeting_id="m-3",
                instructions="",
                ack="",
                context_lines=2,
                context_max_chars=40,
            ),
            "answers": [
                None,
                None,
                None,
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "次の発言",
                            "start": 0.0,
                            "end": 0.5,
                            "speaker_id": "speaker_0",
                        }
                    ]
                },
            ],
            "steps": [
                {"op": "use_speakers"},
                {
                    "op": "add_utterance",
                    "text": "最初の発言",
                    "audio": {"len": 32000, "fill": 3},
                    "started_at_us": BASE_AT_US,
                },
                {"op": "label_pending"},
                {"op": "label_pending"},
                {"op": "label_pending"},
                {
                    "op": "add_utterance",
                    "text": "次の発言",
                    "audio": {"len": 32000, "fill": 4},
                    "started_at_us": base_plus(1),
                },
                {"op": "label_pending"},
                {"op": "add_own", "text": "あいうえお", "chat": False, "board": False},
                {"op": "add_own", "text": "かきくけこ", "chat": False, "board": False},
                {"op": "recent_lines"},
                {
                    "op": "addressed_prompt",
                    "text": "さくら、まとめて",
                    "screen": False,
                    "acked": True,
                },
            ],
        },
        {
            "name": "muted_unknown_mic_and_mic_only_prompt",
            "settings": make_settings(
                title="マイク",
                meeting_id="m-4",
                context_lines=5,
                context_max_chars=1000,
            ),
            "answers": [],
            "steps": [
                {
                    "op": "note_attendees",
                    "attendees": [
                        {"name": "高橋", "muted": None},
                        {"name": "鈴木", "muted": True},
                        {"name": "さくら（AI）", "muted": False},
                    ],
                },
                {
                    "op": "add_utterance",
                    "text": "さくら、聞こえますか？",
                    "audio": None,
                    "started_at_us": None,
                },
                {"op": "recent_lines"},
                {
                    "op": "addressed_prompt",
                    "text": "さくら",
                    "screen": False,
                    "acked": False,
                },
            ],
        },
    ]

    cases = []
    for spec in definitions:
        settings = spec["settings"]
        meeting = VoiceMeeting(settings, clock=fixed_clock)
        answers = list(spec["answers"])
        requests: list[dict] = []
        steps = []
        for step in spec["steps"]:
            _, expected = run_step(meeting, step, answers, requests)
            steps.append({**step, "expected": expected})
        if answers:
            raise AssertionError(f"unused fake answers in {spec['name']}: {answers}")
        cases.append(
            {
                "name": spec["name"],
                "settings": settings_to_dict(settings),
                "answers": spec["answers"],
                "steps": steps,
                "expected_requests": requests,
            }
        )
    return cases


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False, sort_keys=True) + "\n",
        encoding="utf-8",
    )


def run() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(
            "usage: voice_meeting_b.py <worktree>/tests/fixtures/rt/voice_meeting_b"
        )
    expected_out = Path(__file__).resolve().parents[2] / "tests/fixtures/rt/voice_meeting_b"
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir != expected_out:
        raise SystemExit(
            f"refusing output directory {out_dir}; expected only {expected_out}"
        )
    out_dir.mkdir(parents=True, exist_ok=True)

    golden = {
        "matching_cases": build_matching_cases(),
        "greeting_cases": build_greeting_cases(),
        "meeting_cases": build_meeting_cases(),
    }
    write_json(out_dir / "golden.json", golden)


if __name__ == "__main__":
    try:
        run()
    finally:
        shutil.rmtree(TMP_ROOT, ignore_errors=True)
