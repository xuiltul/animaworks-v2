#!/usr/bin/env python3
"""Generate WP rt-voice VO3b-1a differential fixtures from v1.

Usage (from /Users/user/dev/animaworks with its .venv):
    /Users/user/dev/animaworks/.venv/bin/python \
        <worktree>/scripts/golden/voice_meeting_a.py \
        <worktree>/tests/fixtures/rt/voice_meeting_a

Drives v1 `core.voice.meeting` (`load_meeting_profile`,
`MeetingSettings.from_query`, `parse_attendees`, `keyterms_for`) and
`core.voice.meeting_speakers.MeetingSpeakers.label` with fakes only.  Writes
`golden.json` into the one accepted fixture directory; a temporary directory
holds the `meeting.json` files and is removed in a `finally`.
"""
from __future__ import annotations

import asyncio
import base64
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

TMP_ROOT = Path(tempfile.mkdtemp(prefix="voice-meeting-a-"))
(TMP_ROOT / "data").mkdir(parents=True, exist_ok=True)
os.environ["ANIMAWORKS_DATA_DIR"] = str(TMP_ROOT / "data")

from core.voice.meeting import (  # noqa: E402
    MeetingProfile,
    MeetingSettings,
    keyterms_for,
    load_meeting_profile,
    parse_attendees,
)
from core.voice.meeting_speakers import HeardUtterance, MeetingSpeakers  # noqa: E402

EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
BASE_AT_US = 1_767_225_600_000_000  # 2026-01-01T00:00:00Z


def dt_us(dt: datetime) -> int:
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    delta = dt.astimezone(timezone.utc) - EPOCH
    return delta.days * 86_400_000_000 + delta.seconds * 1_000_000 + delta.microseconds


def us_dt(us: int) -> datetime:
    return EPOCH + timedelta(microseconds=us)


def b64_bytes(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def profile_to_dict(p: MeetingProfile) -> dict:
    return {
        "display_name": p.display_name,
        "wake_words": list(p.wake_words),
        "wake_exclude": list(p.wake_exclude),
        "tts_provider": p.tts_provider,
        "tts_voice_id": p.tts_voice_id,
        "look": p.look,
        "keyterms": list(p.keyterms),
        "greeting": p.greeting,
        "instructions": p.instructions,
        "ack": p.ack,
    }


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


def build_profile_cases() -> list[dict]:
    animas = TMP_ROOT / "animas"
    definitions = [
        ("missing_file", "sakura", True, None),
        ("missing_anima_dir", "sakura", False, None),
        (
            "full_profile",
            "sakura",
            True,
            json.dumps(
                {
                    "display_name": " さくら ",
                    "wake_words": "さくら, 桜 ,, ",
                    "wake_exclude": ["桜井", 3, ""],
                    "tts": {"provider": " elevenlabs ", "voice_id": "voice-1"},
                    "look": "anime",
                    "keyterms": [" VOICE ", "meeting"],
                    "greeting": " こんにちは {name} ",
                    "instructions": " 丁寧に ",
                    "ack": " 了解 ",
                },
                ensure_ascii=False,
            ),
        ),
        ("empty_object", "sakura", True, "{}"),
        ("malformed_json", "sakura", True, '{"display_name": '),
        ("non_dict_json", "sakura", True, '["x"]'),
        (
            "empty_strings_and_scalars",
            "sakura",
            True,
            json.dumps(
                {
                    "display_name": "  ",
                    "wake_words": [" a ", 3, "", True],
                    "wake_exclude": " x , ",
                    "tts": {"provider": " p ", "voice_id": 0},
                    "keyterms": "k1, k2",
                    "greeting": "  ",
                    "instructions": "  ",
                    "ack": "",
                },
                ensure_ascii=False,
            ),
        ),
    ]
    cases = []
    for name, anima, has_dir, contents in definitions:
        anima_dir = animas / anima
        if anima_dir.exists():
            shutil.rmtree(anima_dir)
        if has_dir:
            anima_dir.mkdir(parents=True, exist_ok=True)
        if contents is not None:
            anima_dir.mkdir(parents=True, exist_ok=True)
            (anima_dir / "meeting.json").write_text(contents, encoding="utf-8")
        profile = load_meeting_profile(animas, anima)
        cases.append(
            {
                "name": name,
                "anima": anima,
                "has_anima_dir": has_dir,
                "contents": contents,
                "expected": profile_to_dict(profile),
            }
        )
    return cases


def build_settings_cases() -> list[dict]:
    definitions = [
        ("defaults_no_profile", "sakura", {}, None),
        (
            "query_fields",
            "sakura",
            {
                "wake": " さくら , 桜 ,, ",
                "display_name": " さくら ",
                "title": " 定例 ",
                "meeting_id": " m1 ",
                "chunk_seconds": "120",
                "resume_seconds": "30",
            },
            None,
        ),
        (
            "clamp_low",
            "sakura",
            {
                "wake": "a",
                "display_name": "Alice",
                "chunk_seconds": "1",
                "resume_seconds": "-5",
            },
            None,
        ),
        (
            "clamp_high",
            "sakura",
            {
                "wake": "a",
                "display_name": "Alice",
                "chunk_seconds": "9999",
                "resume_seconds": "9999",
            },
            None,
        ),
        (
            "invalid_floats_and_empty",
            "sakura",
            {
                "wake": "a",
                "display_name": "Alice",
                "chunk_seconds": "abc",
                "resume_seconds": "",
            },
            None,
        ),
        (
            "profile_values_and_empty_ack",
            "sakura",
            {},
            {
                "display_name": "桜",
                "wake_words": "さくら,桜",
                "wake_exclude": "桜井,さくらんぼ",
                "greeting": "ようこそ {name}",
                "instructions": "短く",
                "ack": "",
            },
        ),
        (
            "profile_with_query_override",
            "sakura",
            {
                "display_name": "クエリ名",
                "wake": "qw1,qw2",
                "chunk_seconds": "10",
                "resume_seconds": "600",
            },
            {
                "display_name": "プロフィール名",
                "wake_words": ["pw1", "pw2"],
                "ack": "了解",
            },
        ),
        (
            "profile_ack_default",
            "sakura",
            {},
            {"display_name": "X"},
        ),
    ]
    cases = []
    for name, anima_name, params, profile_dict in definitions:
        profile = MeetingProfile.from_dict(profile_dict) if profile_dict is not None else None
        settings = MeetingSettings.from_query(anima_name, params, profile)
        cases.append(
            {
                "name": name,
                "anima_name": anima_name,
                "params": params,
                "profile_dict": profile_dict,
                "expected": settings_to_dict(settings),
            }
        )
    return cases


def build_attendees_cases() -> list[dict]:
    definitions = [
        ("not_a_list_object", {"a": 1}),
        ("not_a_list_null", None),
        ("empty_list", []),
        (
            "mixed_entries",
            [
                {"name": " 佐藤   太郎 ", "muted": True},
                {"name": "鈴木", "muted": False},
                {"name": "高橋", "muted": "yes"},
                {"name": "   ", "muted": True},
                {"name": 123},
                "not-a-dict",
                {"muted": True},
                {"name": None, "muted": 0},
            ],
        ),
        (
            "long_name_and_whitespace",
            [
                {"name": "   " + "あ" * 120 + "  ", "muted": None},
                {"name": "a\tb\nc  d", "muted": True},
            ],
        ),
        (
            "limit_200",
            [{"name": f"p{i}", "muted": i % 2 == 0} for i in range(205)],
        ),
    ]
    cases = []
    for name, entries in definitions:
        found = parse_attendees(entries)
        cases.append(
            {
                "name": name,
                "input": entries,
                "expected": [{"name": a.name, "muted": a.muted} for a in found],
            }
        )
    return cases


def build_keyterms_cases() -> list[dict]:
    definitions = [
        (
            "query_wake_and_extra",
            "sakura",
            {"wake": "a,b", "display_name": "A"},
            None,
            ["b", "c", " A ", "", "  "],
        ),
        (
            "profile_terms",
            "sakura",
            {},
            {"display_name": "桜", "wake_words": "さくら,桜"},
            ["Zoom", "さくら"],
        ),
        ("only_default", "bob", {}, None, []),
        (
            "extra_dedup_trim",
            "alice",
            {"wake": "x,y", "display_name": "Alice"},
            None,
            [" y ", " 新語 ", "新語 ", "alice"],
        ),
    ]
    cases = []
    for name, anima_name, params, profile_dict, extra in definitions:
        profile = MeetingProfile.from_dict(profile_dict) if profile_dict is not None else None
        settings = MeetingSettings.from_query(anima_name, params, profile)
        terms = list(keyterms_for(settings, extra))
        cases.append(
            {
                "name": name,
                "anima_name": anima_name,
                "params": params,
                "profile_dict": profile_dict,
                "extra": extra,
                "expected": terms,
            }
        )
    return cases


def build_speaker_cases() -> list[dict]:
    clip_5 = bytes([5]) * 32_000
    clip_9 = bytes([9]) * 32_000
    definitions = [
        {
            "name": "empty_utterances",
            "options": None,
            "state": None,
            "answers": [],
            "calls": [[]],
        },
        {
            "name": "no_words_keeps_transcript",
            "options": None,
            "state": None,
            "answers": [{"words": []}],
            "calls": [
                [
                    {
                        "at_us": BASE_AT_US,
                        "pcm_len": 32_000,
                        "pcm_fill": 3,
                        "text": " 声だけ ",
                    },
                    {
                        "at_us": BASE_AT_US + 1_000_000,
                        "pcm_len": 32_000,
                        "pcm_fill": 3,
                        "text": "   ",
                    },
                ]
            ],
        },
        {
            "name": "references_map_known_and_new",
            "options": None,
            "state": {
                "count": 1,
                "refs": {"話者A": b64_bytes(clip_5)},
            },
            "answers": [
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "hello",
                            "start": 0.0,
                            "end": 0.9,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "こんにちは",
                            "start": 1.9,
                            "end": 2.5,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "spacing",
                            "text": " ",
                            "start": 2.5,
                            "end": 2.6,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "太郎",
                            "start": 2.6,
                            "end": 3.1,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "新しい",
                            "start": 3.7,
                            "end": 4.2,
                            "speaker_id": "speaker_1",
                        },
                    ]
                }
            ],
            "calls": [
                [
                    {
                        "at_us": BASE_AT_US,
                        "pcm_len": 32_000,
                        "pcm_fill": 5,
                        "text": "こんにちは 太郎",
                    },
                    {
                        "at_us": BASE_AT_US + 1_000_000,
                        "pcm_len": 32_000,
                        "pcm_fill": 6,
                        "text": "新しい",
                    },
                ]
            ],
        },
        {
            "name": "two_calls_learn_reference",
            "options": None,
            "state": None,
            "answers": [
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "最初",
                            "start": 0.1,
                            "end": 1.9,
                            "speaker_id": "speaker_0",
                        }
                    ]
                },
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "ref",
                            "start": 0.0,
                            "end": 1.9,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "また会いましょう",
                            "start": 2.9,
                            "end": 4.0,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "はい",
                            "start": 5.7,
                            "end": 6.5,
                            "speaker_id": "speaker_1",
                        },
                    ]
                },
            ],
            "calls": [
                [
                    {
                        "at_us": BASE_AT_US,
                        "pcm_len": 64_000,
                        "pcm_fill": 7,
                        "text": "最初",
                    }
                ],
                [
                    {
                        "at_us": BASE_AT_US + 1_000_000,
                        "pcm_len": 64_000,
                        "pcm_fill": 8,
                        "text": "また会いましょう",
                    },
                    {
                        "at_us": BASE_AT_US + 2_000_000,
                        "pcm_len": 44_800,
                        "pcm_fill": 4,
                        "text": "はい",
                    },
                ],
            ],
        },
        {
            "name": "groups_spacing_and_unlabeled",
            "options": None,
            "state": None,
            "answers": [
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "こんにちは",
                            "start": 0.1,
                            "end": 0.5,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "spacing",
                            "text": " ",
                            "start": 0.5,
                            "end": 0.6,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "元気",
                            "start": 0.6,
                            "end": 0.9,
                            "speaker_id": "speaker_1",
                        },
                        {
                            "type": "word",
                            "text": "です",
                            "start": 0.9,
                            "end": 1.1,
                            "speaker_id": "speaker_0",
                        },
                    ]
                }
            ],
            "calls": [
                [
                    {
                        "at_us": BASE_AT_US,
                        "pcm_len": 48_000,
                        "pcm_fill": 3,
                        "text": "こんにちは 元気 です",
                    },
                    {
                        "at_us": BASE_AT_US + 1_000_000,
                        "pcm_len": 10_001,
                        "pcm_fill": 3,
                        "text": " 区切り ",
                    },
                ]
            ],
        },
        {
            "name": "restore_existing_ref_count",
            "options": None,
            "state": {
                "count": 3,
                "refs": {"話者D": b64_bytes(clip_9)},
            },
            "answers": [
                {
                    "words": [
                        {
                            "type": "word",
                            "text": "ref",
                            "start": 0.0,
                            "end": 0.85,
                            "speaker_id": "speaker_0",
                        },
                        {
                            "type": "word",
                            "text": "確認",
                            "start": 1.9,
                            "end": 2.5,
                            "speaker_id": "speaker_0",
                        },
                    ]
                }
            ],
            "calls": [
                [
                    {
                        "at_us": BASE_AT_US,
                        "pcm_len": 32_000,
                        "pcm_fill": 9,
                        "text": "確認",
                    }
                ]
            ],
        },
    ]

    cases = []
    for spec in definitions:
        requests: list[dict] = []
        answers = list(spec["answers"])

        async def diarize(audio: bytes, *, _requests=requests, _answers=answers):
            _requests.append(
                {
                    "len": len(audio),
                    "sha256": hashlib.sha256(audio).hexdigest(),
                }
            )
            if not _answers:
                raise AssertionError("diarize called with no fake answer left")
            return _answers.pop(0)

        kwargs = spec["options"] or {}
        speakers = MeetingSpeakers(diarize, **kwargs)
        if spec["state"] is not None:
            speakers.restore_state(spec["state"])

        lines_by_call = []
        for call in spec["calls"]:
            utterances = [
                HeardUtterance(
                    at=us_dt(u["at_us"]),
                    pcm=bytes([u["pcm_fill"]]) * u["pcm_len"],
                    text=u["text"],
                )
                for u in call
            ]
            lines = asyncio.run(speakers.label(utterances)) if utterances else asyncio.run(
                speakers.label([])
            )
            lines_by_call.append(
                [
                    {"at_us": dt_us(line.at), "speaker": line.speaker, "text": line.text}
                    for line in lines
                ]
            )
        if answers:
            raise AssertionError(f"unused fake answers in {spec['name']}: {answers}")
        cases.append(
            {
                "name": spec["name"],
                "options": spec["options"],
                "state": spec["state"],
                "answers": spec["answers"],
                "calls": spec["calls"],
                "expected": {
                    "lines_by_call": lines_by_call,
                    "requests": requests,
                    "state": speakers.export_state(),
                    "known": speakers.known,
                    "version": speakers.version,
                },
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
            "usage: voice_meeting_a.py <worktree>/tests/fixtures/rt/voice_meeting_a"
        )
    expected_out = Path(__file__).resolve().parents[2] / "tests/fixtures/rt/voice_meeting_a"
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir != expected_out:
        raise SystemExit(
            f"refusing output directory {out_dir}; expected only {expected_out}"
        )
    out_dir.mkdir(parents=True, exist_ok=True)

    golden = {
        "profile_cases": build_profile_cases(),
        "settings_cases": build_settings_cases(),
        "attendees_cases": build_attendees_cases(),
        "keyterms_cases": build_keyterms_cases(),
        "speaker_cases": build_speaker_cases(),
    }
    write_json(out_dir / "golden.json", golden)


if __name__ == "__main__":
    try:
        run()
    finally:
        shutil.rmtree(TMP_ROOT, ignore_errors=True)
