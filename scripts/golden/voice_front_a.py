#!/usr/bin/env python3
"""Generate VO3c-1a voice front golden fixtures from v1.

Usage:
    ANIMAWORKS_V1_DIR=/Users/user/dev/animaworks \
        /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/voice_front_a.py tests/fixtures/rt/voice_front_a

Covers v1 `core.voice.front` tool schemas, `extract_emotion`,
`_is_repeating`, and `core.voice.front_conversation.read_memory_snippets`
over a temporary anima directory created and removed here. No real model,
network, credentials, HOME config, or `.env` is consulted.
"""
from __future__ import annotations

import atexit
import json
import os
import shutil
import sys
import tempfile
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
DATA_TMP = Path(tempfile.mkdtemp(prefix="voice-front-a-golden-data-"))
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA_TMP)
os.environ.pop("ANIMAWORKS_ABCONFIG_PATH", None)
atexit.register(lambda: shutil.rmtree(DATA_TMP, ignore_errors=True))

from core.voice.front import (  # noqa: E402
    ASK_ANIMA_TOOL,
    READ_MEMORY_TOOL,
    _is_repeating,
    extract_emotion,
    localized_ask_anima_tool,
    meeting_leave_tool,
)
from core.voice.front_conversation import read_memory_snippets  # noqa: E402


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def memory_tree() -> list[dict]:
    episode_lines = "\n".join(
        f"episode line {i:02d}: 今日の出来事 {i}" for i in range(1, 16)
    )
    return [
        {
            "path": "episodes/2026-12-20.md",
            "content": "---\ntitle: ep20\n---\n" + episode_lines + "\n",
            "mtime": 1_700_000_700,
        },
        {
            "path": "episodes/2026-12-19.md",
            "content": "alpha old episode\n",
            "mtime": 1_700_000_800,
        },
        {
            "path": "episodes/recovered_1.md",
            "content": "recovered episode should not win\n",
            "mtime": 1_700_000_001,
        },
        {
            "path": "episodes/notes.txt",
            "content": "ignored non-markdown\n",
            "mtime": 1_700_000_000,
        },
        {
            "path": "knowledge/k1.md",
            "content": "---\r\ntitle: k1\r\n---\r\nKnowledge Alpha\r\nAlpha again\r\n",
            "mtime": 1_700_000_100,
        },
        {
            "path": "knowledge/k2.md",
            "content": "K2 " + "あ" * 250,
            "mtime": 1_700_000_200,
        },
        {
            "path": "knowledge/k3.md",
            "content": "K3 body",
            "mtime": 1_700_000_300,
        },
        {
            "path": "knowledge/k4.md",
            "content": "K4 body",
            "mtime": 1_700_000_400,
        },
        {
            "path": "knowledge/topics/beta.md",
            "content": "B" * 500 + "alpha beta " + "C" * 500,
            "mtime": 1_700_000_500,
        },
        {
            "path": "knowledge/archive/old.md",
            "content": "archiveterm alpha archived\n",
            "mtime": 1_700_000_600,
        },
        {
            "path": "procedures/proc1.md",
            "content": "## Raw notes: alpha noise\n### Raw notes: also noise\nalpha procedure\n",
            "mtime": 1_700_000_900,
        },
        {
            "path": "procedures/proc2.md",
            "content": "alpha latest procedure\n",
            "mtime": 1_700_000_950,
        },
    ]


def materialize_memory_tree(anima_dir: Path, tree: list[dict]) -> None:
    for entry in tree:
        path = anima_dir / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(entry["content"].encode("utf-8"))
        mtime = entry["mtime"]
        os.utime(path, (mtime, mtime))


def build_golden(anima_dir: Path) -> dict:
    emotion_inputs = [
        "",
        "こんにちは",
        'こんにちは <!-- emotion: {"emotion": "smile"} -->',
        'こんにちは\n<!-- emotion: {\n  "emotion": "laugh"\n} -->',
        '<!-- emotion: {"emotion": "neutral"} -->',
        '<!-- emotion: {"emotion": "troubled"} -->',
        '<!-- emotion: {"emotion": "surprised"} -->',
        '<!-- emotion: {"emotion": "thinking"} -->',
        '<!-- emotion: {"emotion": "embarrassed"} -->',
        '<!-- emotion: {"emotion": "unknown"} -->',
        '<!-- emotion: {broken "emotion": "smile"} -->',
        'こんにちは <!-- emotion: {"emotion": "thinking"} ',
        '<!-- emotion: {"emotion": "smile"} --> text <!-- emotion: {"emotion": "laugh"} -->',
    ]

    repeat_cases = [
        ("", 30),
        ("short", 30),
        ("a" * 40 + "b" * 60, 30),
        ("a" * 70, 30),
        (" " * 100, 30),
        ("abcdef", 3),
        ("abc" * 10, 3),
        ("x" * 10 + "y" * 10, 5),
        ("あいう" * 10, 3),
        ("あ" * 40 + "い" * 60, 30),
        ("abcabc", 3),
        ("abcab", 3),
        ("abcdef", 0),
    ]

    tree = memory_tree()
    materialize_memory_tree(anima_dir, tree)
    memory_cases = [
        {"query": "", "max_chars": 1800, "page": 0},
        {"query": "", "max_chars": 1800, "page": 1},
        {"query": "", "max_chars": 120, "page": 0},
        {"query": "", "max_chars": 120, "page": 1},
        {"query": "", "max_chars": 120, "page": 2},
        {"query": "", "max_chars": 120, "page": 3},
        {"query": "", "max_chars": 120, "page": 4},
        {"query": "alpha", "max_chars": 1800, "page": 0},
        {"query": "alpha", "max_chars": 80, "page": 0},
        {"query": "alpha beta", "max_chars": 1800, "page": 0},
        {"query": "beta", "max_chars": 1800, "page": 0},
        {"query": "no-such-term", "max_chars": 1800, "page": 0},
        {"query": "  missing  ", "max_chars": 1800, "page": 0},
        {"query": "archiveterm", "max_chars": 1800, "page": 0},
        {"query": "noise", "max_chars": 1800, "page": 0},
    ]

    return {
        "tool_schemas": {
            "ask_anima": ASK_ANIMA_TOOL,
            "localized_ask_anima": localized_ask_anima_tool(),
            "meeting_leave": meeting_leave_tool(),
            "read_memory": READ_MEMORY_TOOL,
        },
        "emotion_cases": [
            {"input": text, "expected": extract_emotion(text)}
            for text in emotion_inputs
        ],
        "repeat_cases": [
            {
                "text": text,
                "window": window,
                "expected": _is_repeating(text, window),
            }
            for text, window in repeat_cases
        ],
        "memory_tree": tree,
        "memory_cases": [
            {
                **case,
                "output": read_memory_snippets(
                    anima_dir,
                    case["query"],
                    max_chars=case["max_chars"],
                    page=case["page"],
                ),
            }
            for case in memory_cases
        ],
    }


def main() -> int:
    if len(sys.argv) != 2:
        print(
            "usage: scripts/golden/voice_front_a.py <fixture-dir>",
            file=sys.stderr,
        )
        return 2
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir.name != "voice_front_a":
        print(
            f"fixture dir must be named voice_front_a: {out_dir}",
            file=sys.stderr,
        )
        return 2
    temp_dir = Path(tempfile.mkdtemp(prefix="voice-front-a-golden-"))
    anima_dir = Path(tempfile.mkdtemp(prefix="voice-front-a-anima-"))
    try:
        outputs = {"golden.json": build_golden(anima_dir)}
        for name, value in outputs.items():
            write_json(temp_dir / name, value)
        out_dir.mkdir(parents=True, exist_ok=True)
        for name in outputs:
            shutil.copyfile(temp_dir / name, out_dir / name)
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        shutil.rmtree(anima_dir, ignore_errors=True)
        if DATA_TMP.name.startswith("voice-front-a-golden-data-"):
            shutil.rmtree(DATA_TMP, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
