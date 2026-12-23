#!/usr/bin/env python3
"""Generate the PH2 phone media-stream transport golden fixture from v1.

Run with the v1 Python environment (no network, vault, real data, or bytecode
writes), e.g.:

    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/phone_stream.py

Uses a synthetic 20 ms 24 kHz WAV, a fake WebSocket recording sends, and a fake
detector. The generated JSON is byte-compared by `src/rt/phone/stream_tests.rs`.
"""
from __future__ import annotations

import asyncio
import json
import os
import struct
import sys
from pathlib import Path

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
OUT_PATH = (
    Path(__file__).resolve().parents[2]
    / "tests"
    / "fixtures"
    / "rt"
    / "phone"
    / "stream_transport.json"
)

sys.dont_write_bytecode = True
sys.path.insert(0, str(V1_ROOT))

from core.phone.stream_transport import TwilioMediaStreamTransport  # noqa: E402


class FakeWebSocket:
    def __init__(self) -> None:
        self.sent: list[dict] = []

    def _record(self, payload: str) -> None:
        self.sent.append(json.loads(payload))

    async def send(self, payload: str) -> None:
        self._record(payload)

    async def send_text(self, payload: str) -> None:
        self._record(payload)

    async def send_json(self, payload: dict) -> None:
        self.sent.append(payload)


class FakeDetector:
    def resolve_barge_verdict(self, interrupt: bool) -> None:
        pass

    def set_playback_active(self, active: bool) -> None:
        pass

    def reset(self) -> None:
        pass


def synthetic_wav(sample_rate: int, sample: int, duration_ms: int) -> bytes:
    count = sample_rate * duration_ms // 1000
    data = struct.pack("<h", sample) * count
    return (
        b"RIFF"
        + struct.pack("<I", 36 + len(data))
        + b"WAVEfmt "
        + struct.pack("<IHHIIHH", 16, 1, 1, sample_rate, sample_rate * 2, 2, 16)
        + b"data"
        + struct.pack("<I", len(data))
        + data
    )


async def main() -> None:
    socket = FakeWebSocket()
    transport = TwilioMediaStreamTransport(
        socket, FakeDetector(), "MZ-STREAM"
    )
    await transport.send_audio(synthetic_wav(24000, 1000, 20))
    await transport.send_event({"type": "barge_verdict", "interrupt": True})
    OUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    OUT_PATH.write_text(
        json.dumps(socket.sent, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {OUT_PATH}")


if __name__ == "__main__":
    asyncio.run(main())
