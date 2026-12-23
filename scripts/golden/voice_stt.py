#!/usr/bin/env python3
"""Generate voice STT differential fixtures from v1.

Usage:
    ANIMAWORKS_V1_DIR=/Users/user/dev/animaworks \
        /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/voice_stt.py tests/fixtures/rt/voice_stt

Drives v1 `core.voice.stt_stream`, `core.voice.turn_detector` and
`core.voice.stt_elevenlabs` with local fakes only (no real model, no real
network, no credentials/config). Writes deterministic JSON fixtures into a
temp dir first and removes that temp dir in a `finally`.
"""
from __future__ import annotations

import asyncio
import base64
import json
import os
import re
import shutil
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR")
    or os.environ.get("ANIMAWORKS_V1_ROOT")
    or "/Users/user/dev/animaworks"
)
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

# v1 core must never see the real DATA dir: give it an empty one of our own before import.
DATA_TMP = Path(tempfile.mkdtemp(prefix="voice-stt-golden-data-"))
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA_TMP)

from core.voice import stt_elevenlabs, stt_stream, turn_detector  # noqa: E402


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False, sort_keys=True) + "\n",
        encoding="utf-8",
    )


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def pattern_bytes(size: int) -> bytes:
    return bytes(i % 251 for i in range(size))


# ── Stream ─────────────────────────────────────────────────────


def build_stream() -> dict:
    common_prefix_cases = [
        ("", ""),
        ("abc", "abd"),
        ("abc", ""),
        ("あいう", "あいう"),
        ("日本語テスト", "日本語"),
        ("こんにちは世界", "こんにちは日本"),
        ("😀a", "😀b"),
    ]
    local_agreement_cases = [
        ("", "", ""),
        ("abc", "abd", ""),
        ("abc", "abc", ""),
        ("ab", "abc", ""),
        ("こんにちは", "こんにちは世界", ""),
        ("こんにちは", "こんにちは世界", "こんにちは"),
        ("こんにちは世界", "こんにちは世界です", "こんにちは"),
        ("xこんにちは", "yこんにちは", "こんにちは"),
        ("abc", "ab", "ab"),
    ]
    segment_cases = [
        ([], "abc", 32000),
        ([{"start": 0.0, "end": 0.1, "text": "こんにちは"}], "", 32000),
        (
            [
                {"start": 0.0, "end": 0.1, "text": "こんにちは"},
                {"start": 0.1, "end": 0.2, "text": "世界"},
            ],
            "こんにちは",
            32000,
        ),
        (
            [
                {"start": 0.0, "end": 0.1, "text": "こんにちは"},
                {"start": 0.1, "end": 0.2, "text": "世界"},
            ],
            "こんにちは世",
            32000,
        ),
        (
            [
                {"start": 0.0, "end": 0.1, "text": "こんにちは"},
                {"start": 0.1, "end": 0.2, "text": "世界"},
            ],
            "こんにちは世界",
            32000,
        ),
        ([{"text": "a"}], "a", 32000),
        ([{"start": 0.0, "end": 0.0001, "text": "a"}], "a", 32000),
        ([{"start": 0.0, "end": 0.1, "text": "日本語"}], "日本", 32000),
    ]
    overlap_cases = [
        ("確定", "確定確定", 200),
        ("こんにちは世界", "世界です", 200),
        ("abc", "xyz", 200),
        ("hello", "hello", 200),
        ("abcd", "bcde", 200),
        ("abcdef", "def", 2),
        ("abc", "", 200),
        ("", "abc", 200),
        ("あいうえお", "えおかき", 200),
    ]

    tables = {
        "common_prefix": [
            {
                "left": left,
                "right": right,
                "expected": stt_stream.common_prefix(left, right),
            }
            for left, right in common_prefix_cases
        ],
        "local_agreement": [
            {
                "previous": previous,
                "current": current,
                "committed": committed,
                "expected": stt_stream.local_agreement(
                    previous, current, committed
                ),
            }
            for previous, current, committed in local_agreement_cases
        ],
        "bytes_trimmed_for_prefix": [
            {
                "segments": segments,
                "prefix_text": prefix_text,
                "bytes_per_sec": bytes_per_sec,
                "expected": stt_stream._bytes_trimmed_for_prefix(
                    segments,
                    prefix_text,
                    bytes_per_sec=bytes_per_sec,
                ),
            }
            for segments, prefix_text, bytes_per_sec in segment_cases
        ],
        "remove_suffix_prefix_overlap": [
            {
                "left": left,
                "right": right,
                "max_overlap": max_overlap,
                "expected": stt_stream._remove_suffix_prefix_overlap(
                    left, right, max_overlap
                ),
            }
            for left, right, max_overlap in overlap_cases
        ],
    }

    params = {
        "sample_rate": 16000,
        "max_buffer_seconds": 1.0,
        "decode_min_sec": 0.1,
        "min_audio_seconds": 0.1,
    }
    operations = [
        {"op": "feed", "size": 1600},
        {"op": "feed", "size": 0},
        {"op": "run_decode"},
        {"op": "feed", "size": 1600},
        {"op": "run_decode"},
        {"op": "feed", "size": 3200},
        {"op": "run_decode"},
        {"op": "feed", "size": 3200},
        {"op": "run_decode"},
        {"op": "finalize"},
        {"op": "reset"},
        {"op": "feed", "size": 40000},
        {"op": "run_decode"},
        {"op": "reset"},
        {"op": "feed", "size": 3200},
        {"op": "run_decode"},
        {"op": "finalize"},
    ]
    decoder_responses = [
        {
            "raw_text": "こんにちは",
            "language": "ja",
            "duration": 0.1,
            "segments": [
                {"start": 0.0, "end": 0.1, "text": "こんにちは"}
            ],
        },
        {
            "raw_text": "こんにちは世界",
            "language": "ja",
            "duration": 0.2,
            "segments": [
                {"start": 0.0, "end": 0.1, "text": "こんにちは"},
                {"start": 0.1, "end": 0.2, "text": "世界"},
            ],
        },
        {
            "raw_text": "世界です",
            "language": "ja",
            "duration": 0.2,
            "segments": [
                {"start": 0.0, "end": 0.1, "text": "世界"},
                {"start": 0.1, "end": 0.2, "text": "です"},
            ],
        },
        {
            "raw_text": "こんにちは世界です",
            "language": "ja",
            "duration": 0.3,
            "segments": [
                {"start": 0.0, "end": 0.3, "text": "こんにちは世界です"}
            ],
        },
        {
            "raw_text": "最終",
            "language": "en",
            "duration": 0.1,
            "segments": [{"start": 0.0, "end": 0.1, "text": "最終"}],
        },
        {
            "raw_text": "再開",
            "language": "ja",
            "duration": 0.1,
            "segments": [{"start": 0.0, "end": 0.1, "text": "再開"}],
        },
        {
            "raw_text": "再開",
            "language": "ja",
            "duration": 0.1,
            "segments": [{"start": 0.0, "end": 0.1, "text": "再開"}],
        },
    ]

    decode_calls = []

    def fake_decoder(snapshot: bytes, initial_prompt: str) -> dict:
        index = len(decode_calls)
        decode_calls.append(
            {
                "pcm_len": len(snapshot),
                "initial_prompt": initial_prompt,
                "pcm_head_hex": snapshot[:16].hex(),
                "pcm_tail_hex": snapshot[-16:].hex() if snapshot else "",
            }
        )
        return decoder_responses[index]

    transcriber = stt_stream.StreamingTranscriber(
        fake_decoder,
        sample_rate=params["sample_rate"],
        max_buffer_seconds=params["max_buffer_seconds"],
        decode_min_sec=params["decode_min_sec"],
        min_audio_seconds=params["min_audio_seconds"],
    )

    def state() -> dict:
        return {
            "committed": transcriber.committed,
            "has_content": transcriber.has_content(),
            "last_language": transcriber.last_language,
        }

    steps = []
    for operation in operations:
        op = operation["op"]
        if op == "feed":
            size = operation["size"]
            ready = transcriber.feed(pattern_bytes(size))
            steps.append(
                {
                    "op": "feed",
                    "size": size,
                    "ready": ready,
                    **state(),
                }
            )
        elif op == "run_decode":
            result = transcriber.run_decode()
            steps.append(
                {
                    "op": "run_decode",
                    "result": result,
                    **state(),
                }
            )
        elif op == "finalize":
            result = transcriber.finalize()
            steps.append(
                {
                    "op": "finalize",
                    "result": result,
                    **state(),
                }
            )
        elif op == "reset":
            transcriber.reset()
            steps.append({"op": "reset", **state()})
        else:
            raise ValueError(f"unknown stream op: {op}")

    return {
        "tables": tables,
        "scenario": {
            "params": params,
            "operations": operations,
            "decoder_responses": decoder_responses,
            "output": {"decode_calls": decode_calls, "steps": steps},
        },
    }


# ── Turn detector ──────────────────────────────────────────────


def frame(tag: int) -> bytes:
    return tag.to_bytes(4, "little") + bytes([tag & 0xFF]) * 1020


def feed_frame(tag: int, probability: float, clock_ms: int) -> dict:
    return {
        "op": "feed_frame",
        "tag": tag,
        "prob": probability,
        "clock_ms": clock_ms,
    }


def playback_op(active: bool, clock_ms: int) -> dict:
    return {
        "op": "set_playback_active",
        "active": active,
        "clock_ms": clock_ms,
    }


def verdict_op(interrupt: bool, clock_ms: int) -> dict:
    return {
        "op": "resolve_barge_verdict",
        "interrupt": interrupt,
        "clock_ms": clock_ms,
    }


def build_turn() -> dict:
    scenarios = []

    # 1. Speech start after two pre-speech frames, 13 voiced frames, then 44
    # silence frames; speech_end only after 1400 ms redemption.
    ops = [
        feed_frame(0, 0.1, 0),
        feed_frame(1, 0.2, 32),
    ]
    for i in range(13):
        ops.append(feed_frame(2 + i, 0.8, 64 + i * 32))
    for i in range(43):
        ops.append(feed_frame(15 + i, 0.1, 480 + i * 32))
    ops.append(feed_frame(58, 0.1, 1856))
    scenarios.append(
        {
            "name": "speech_start_redemption_end",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    # 2. 12 voiced frames (<400 ms) then 44 silence frames -> misfire.
    ops = [feed_frame(i, 0.8, i * 32) for i in range(12)]
    for i in range(44):
        ops.append(feed_frame(12 + i, 0.1, 384 + i * 32))
    scenarios.append(
        {
            "name": "misfire_short",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    # 3. Playback suppression, short playback candidate reset, 0/1199 ms
    # echo-tail drops, then speech starts at exactly 1200 ms.
    ops = [
        playback_op(True, 0),
        feed_frame(0, 0.6, 0),
        feed_frame(1, 0.6, 32),
        feed_frame(2, 0.6, 64),
        playback_op(False, 96),
        feed_frame(3, 0.8, 96),
        feed_frame(4, 0.8, 1295),
        feed_frame(5, 0.8, 1296),
    ]
    scenarios.append(
        {
            "name": "playback_suppression_echo_tail",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    # 4. 7 voiced frames while playback active (224 ms >= 200 ms); playback
    # off carries held audio; next frame flushes 8 frames then speech_end.
    ops = [playback_op(True, 0)]
    ops += [feed_frame(i, 0.8, i * 32) for i in range(7)]
    ops.append(playback_op(False, 224))
    ops.append(feed_frame(7, 0.8, 256))
    ops += [feed_frame(8 + i, 0.8, 288 + i * 32) for i in range(5)]
    ops += [feed_frame(13 + i, 0.1, 448 + i * 32) for i in range(44)]
    scenarios.append(
        {
            "name": "playback_end_carry",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    # 5. 19 voiced frames while playback active -> barge_probe on frame 18
    # then held audio; interrupt verdict; one more voiced frame; speech_end.
    ops = [playback_op(True, 0)]
    ops += [feed_frame(i, 0.8, i * 32) for i in range(19)]
    ops.append(verdict_op(True, 600))
    ops.append(feed_frame(19, 0.8, 608))
    ops += [feed_frame(20 + i, 0.1, 640 + i * 32) for i in range(44)]
    scenarios.append(
        {
            "name": "barge_probe_interrupt",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    # 6. 19 voiced frames -> barge_probe; reject verdict resets segment,
    # playback remains active and next frame starts a held speech segment.
    ops = [playback_op(True, 0)]
    ops += [feed_frame(i, 0.8, i * 32) for i in range(19)]
    ops.append(verdict_op(False, 600))
    ops.append(feed_frame(19, 0.8, 608))
    scenarios.append(
        {
            "name": "barge_probe_reject",
            "redemption_ms": 1400,
            "operations": ops,
        }
    )

    def event_json(event) -> dict:
        return {
            "type": event.type,
            "audio_b64": b64(event.audio) if event.audio is not None else None,
        }

    output_scenarios = []
    for scenario in scenarios:
        probabilities = {
            op["tag"]: op["prob"]
            for op in scenario["operations"]
            if op["op"] == "feed_frame"
        }
        clock = {"ms": 0}

        def fake_clock() -> float:
            return clock["ms"] / 1000.0

        def fake_vad(frame_bytes: bytes) -> float:
            tag = int.from_bytes(frame_bytes[:4], "little")
            if frame_bytes != frame(tag):
                raise AssertionError("frame layout mismatch")
            return probabilities[tag]

        detector = turn_detector.TurnDetector(
            fake_vad,
            clock=fake_clock,
            redemption_ms=scenario["redemption_ms"],
        )
        steps = []
        for operation in scenario["operations"]:
            clock["ms"] = operation["clock_ms"]
            events = []
            op = operation["op"]
            if op == "feed_frame":
                events = [
                    event_json(event)
                    for event in detector.feed(frame(operation["tag"]))
                ]
            elif op == "set_playback_active":
                detector.set_playback_active(operation["active"])
            elif op == "resolve_barge_verdict":
                detector.resolve_barge_verdict(operation["interrupt"])
            else:
                raise ValueError(f"unknown turn op: {op}")
            ended_at = detector.playback_ended_at
            step = {
                key: value
                for key, value in operation.items()
                if key not in ("op", "prob")
            }
            step.update(
                {
                    "op": op,
                    "events": events,
                    "playback_active": detector.is_playback_active,
                    "playback_ended_at_ms": (
                        int(round(ended_at * 1000))
                        if ended_at is not None
                        else None
                    ),
                }
            )
            steps.append(step)
        output_scenarios.append({"name": scenario["name"], "steps": steps})

    return {
        "frame_layout": "tag_u32_le_then_1020_bytes_tag_mod_256",
        "inputs": {"scenarios": scenarios},
        "output": {"scenarios": output_scenarios},
    }


# ── ElevenLabs ─────────────────────────────────────────────────


def compact_json(value) -> str:
    return json.dumps(
        value,
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
    )


def parse_multipart(body: bytes, boundary: str) -> list[dict]:
    boundary_b = boundary.encode("ascii")
    marker_prefix = b"--" + boundary_b
    if not body.startswith(marker_prefix + b"\r\n"):
        raise AssertionError("multipart body lacks opening boundary")
    rest = body[len(marker_prefix) + 2 :]
    parts = []
    while True:
        header_end = rest.find(b"\r\n\r\n")
        if header_end < 0:
            raise AssertionError("multipart part lacks header terminator")
        headers_blob = rest[:header_end].decode("utf-8")
        rest = rest[header_end + 4 :]
        terminator = b"\r\n--" + boundary_b
        terminator_at = rest.find(terminator)
        if terminator_at < 0:
            raise AssertionError("multipart part lacks closing boundary")
        content = rest[:terminator_at]
        rest = rest[terminator_at + len(terminator) :]
        headers = {}
        for line in headers_blob.split("\r\n"):
            name, value = line.split(":", 1)
            headers[name.strip().lower()] = value.strip()
        disposition = headers["content-disposition"]
        name_match = re.search(r'name="([^"]*)"', disposition)
        if not name_match:
            raise AssertionError("multipart part lacks name")
        filename_match = re.search(r'filename="([^"]*)"', disposition)
        if filename_match:
            parts.append(
                {
                    "name": name_match.group(1),
                    "filename": filename_match.group(1),
                    "content_type": headers.get("content-type"),
                    "data_b64": b64(content),
                }
            )
        else:
            parts.append(
                {
                    "name": name_match.group(1),
                    "value": content.decode("utf-8"),
                }
            )
        if rest.startswith(b"--"):
            rest = rest[2:]
            if rest != b"\r\n":
                raise AssertionError("multipart body has trailing data")
            break
        if not rest.startswith(b"\r\n"):
            raise AssertionError("multipart boundary separator mismatch")
        rest = rest[2:]
    return parts


def normalized_request(raw: dict, api_key: str) -> dict:
    headers = raw["headers"]
    content_type = headers["content-type"]
    match = re.search(r"boundary=([^;]+)", content_type)
    if not match:
        raise AssertionError("content-type lacks boundary")
    boundary = match.group(1).strip().strip('"')
    body = raw["body"]
    if headers.get("content-length") != str(len(body)):
        raise AssertionError("content-length mismatch")
    if headers.get("xi-api-key") != api_key:
        raise AssertionError("xi-api-key mismatch")
    return {
        "method": raw["method"],
        "path": raw["path"],
        "headers": {
            "content-type": content_type.replace(boundary, "<boundary>"),
            "content-length": headers["content-length"],
            "xi-api-key": "<redacted>",
        },
        "boundary": {
            "length": len(boundary),
            "is_hex": bool(re.fullmatch(r"[0-9a-f]+", boundary)),
        },
        "multipart": parse_multipart(body, boundary),
    }


def build_elevenlabs() -> dict:
    api_key = "test-elevenlabs-key"
    audio = bytes((i * 7 + 3) % 256 for i in range(400))
    cases = [
        {
            "name": "normal",
            "model_id": "scribe_v3",
            "language": "ja",
            "keyterms": ["Anima", "  ", "声"],
            "timeout": 30.0,
            "call": "transcribe",
            "response": {
                "status": 200,
                "body": compact_json(
                    {
                        "text": " こんにちは 世界 ",
                        "language_code": "jpn",
                        "ignored": True,
                    }
                ),
            },
        },
        {
            "name": "diarized",
            "model_id": "scribe_v3",
            "language": "ja",
            "keyterms": ["Anima"],
            "timeout": 30.0,
            "call": "diarize",
            "response": {
                "status": 200,
                "body": compact_json(
                    {
                        "text": "こんにちは 世界",
                        "language_code": "jpn",
                        "words": [
                            {
                                "text": "こんにちは",
                                "start": 0.0,
                                "end": 0.5,
                                "type": "word",
                                "speaker_id": "speaker_1",
                            },
                            {
                                "text": "世界",
                                "start": 0.5,
                                "end": 1.0,
                                "type": "word",
                                "speaker_id": "speaker_2",
                            },
                        ],
                        "speakers": ["speaker_1", "speaker_2"],
                    }
                ),
            },
        },
        {
            "name": "custom_model",
            "model_id": "scribe_v2",
            "language": "en",
            "keyterms": ["ignored"],
            "timeout": 2.0,
            "call": "transcribe",
            "response": {
                "status": 200,
                "body": compact_json(
                    {"text": "hello", "language_code": "eng"}
                ),
            },
        },
        {
            "name": "http_422",
            "model_id": "scribe_v3",
            "language": "ja",
            "keyterms": [],
            "timeout": 30.0,
            "call": "transcribe",
            "response": {
                "status": 422,
                "body": "422: " + "あ" * 205,
            },
        },
        {
            "name": "http_500",
            "model_id": "scribe_v3",
            "language": "ja",
            "keyterms": [],
            "timeout": 30.0,
            "call": "transcribe",
            "response": {
                "status": 500,
                "body": "internal server error",
            },
        },
    ]

    captured = []
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):  # noqa: A002
            return

        def do_POST(self):  # noqa: N802
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            headers = {
                key.lower(): value for key, value in self.headers.items()
            }
            with lock:
                captured.append(
                    {
                        "method": self.command,
                        "path": self.path,
                        "headers": headers,
                        "body": body,
                    }
                )
                index = len(captured) - 1
            response = cases[index]["response"]
            payload = response["body"].encode("utf-8")
            self.send_response(response["status"])
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    fake_url = (
        f"http://127.0.0.1:{server.server_address[1]}/v1/speech-to-text"
    )
    original_url = stt_elevenlabs.API_URL
    stt_elevenlabs.API_URL = fake_url

    output_cases = []
    try:
        for case in cases:
            stt = stt_elevenlabs.ElevenLabsSTT(
                model_id=case["model_id"],
                language=case["language"],
                keyterms=case["keyterms"],
                timeout=case["timeout"],
                api_key_resolver=lambda key=api_key: key,
            )
            result = None
            error = None
            try:
                if case["call"] == "transcribe":
                    result = stt.transcribe_buffer(audio)
                elif case["call"] == "diarize":
                    result = asyncio.run(stt.diarize_async(audio))
                else:
                    raise AssertionError(f"unknown call: {case['call']}")
            except stt_elevenlabs.ElevenLabsSTTError as exc:
                error = str(exc)
            output_cases.append(
                {
                    "name": case["name"],
                    "result": result,
                    "error": error,
                }
            )
    finally:
        stt_elevenlabs.API_URL = original_url
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)

    if len(captured) != len(cases):
        raise AssertionError(
            f"captured {len(captured)} requests for {len(cases)} cases"
        )
    for case, raw, output in zip(cases, captured, output_cases):
        output["request"] = normalized_request(raw, api_key)

    return {
        "inputs": {
            "api_key": api_key,
            "audio_b64": b64(audio),
            "cases": cases,
        },
        "output": {"cases": output_cases},
    }


def main() -> int:
    if len(sys.argv) != 2:
        print(
            "usage: scripts/golden/voice_stt.py <fixture-dir>",
            file=sys.stderr,
        )
        return 2
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir.name != "voice_stt":
        print(
            f"fixture dir must be named voice_stt: {out_dir}",
            file=sys.stderr,
        )
        return 2
    temp_dir = Path(tempfile.mkdtemp(prefix="voice-stt-golden-"))
    try:
        outputs = {
            "stream.json": build_stream(),
            "turn.json": build_turn(),
            "elevenlabs.json": build_elevenlabs(),
        }
        for name, value in outputs.items():
            write_json(temp_dir / name, value)
        out_dir.mkdir(parents=True, exist_ok=True)
        for name in outputs:
            shutil.copyfile(temp_dir / name, out_dir / name)
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        if DATA_TMP.name.startswith("voice-stt-golden-data-"):
            shutil.rmtree(DATA_TMP, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
