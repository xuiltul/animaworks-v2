#!/usr/bin/env python3
"""Capture the v1 short-term handoff files for fixed inputs.

Usage (from the v1 repo, using v1's venv):
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/elite2/scripts/golden/litellm_shortterm.py

Writes `tests/fixtures/rt/rt-engine-litellm/shortterm/golden/session_state.json`
and `session_state.md` from v1 `asave_threshold_shortterm` with a frozen clock.
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[2]
FIXTURE_ROOT = REPO_ROOT / "tests/fixtures/rt/rt-engine-litellm/shortterm"
GOLDEN_DIR = FIXTURE_ROOT / "golden"
WORK_DATA = FIXTURE_ROOT / "work_data"

MODEL = "openai/fixture-model"
FIXED_DT = datetime(2026, 1, 2, 3, 4, 5, tzinfo=timezone(timedelta(hours=9)))


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def prepare_work_data() -> Path:
    if WORK_DATA.exists():
        shutil.rmtree(WORK_DATA)
    data = WORK_DATA
    write_json(
        data / "config.json",
        {
            "locale": "ja",
            "system": {"mode": "server", "timezone": "Asia/Tokyo"},
        },
    )
    write_json(data / "models.json", {})
    anima_dir = data / "animas" / "golden"
    anima_dir.mkdir(parents=True, exist_ok=True)
    return anima_dir


def main() -> None:
    anima_dir = prepare_work_data()
    os.environ["ANIMAWORKS_DATA_DIR"] = str(WORK_DATA)

    from core.execution._shortterm_handoff import asave_threshold_shortterm
    from core.memory.conversation.shortterm import ShortTermMemory
    from core.platform import state_writer
    from core.prompt.context import ContextTracker
    import core.execution._shortterm_handoff as handoff_module

    tracker = ContextTracker(
        model=MODEL,
        threshold=0.5,
        absolute_ceiling=0.75,
        context_window_overrides={MODEL: 200000},
    )
    tracker.update_from_usage({"input_tokens": 10000, "output_tokens": 1})
    tracker.update_from_usage({"input_tokens": 110000, "output_tokens": 1})
    assert tracker.threshold_exceeded, "fixture tracker must cross threshold"

    shortterm = ShortTermMemory(anima_dir, session_type="chat", thread_id="default")
    tool_uses = [
        {"name": "Read", "input": '{"path":"a.txt"}', "result": "hello"},
        {"name": "Write", "input": '{"path":"b.txt"}'},
    ]
    with (
        patch.object(
            handoff_module, "now_iso", return_value=FIXED_DT.isoformat()
        ),
        patch.object(state_writer, "now_local", return_value=FIXED_DT),
    ):
        saved = asyncio.run(
            asave_threshold_shortterm(
                tracker,
                shortterm,
                session_id="litellm-a",
                trigger="a_tool_loop",
                original_prompt="元の依頼\nline2",
                accumulated_response="これまでの回答",
                current_text="現在の回答",
                turn_count=2,
                tool_uses=tool_uses,
            )
        )
    assert saved is True, "shortterm handoff should report saved=True"

    src_dir = anima_dir / "shortterm" / "chat"
    GOLDEN_DIR.mkdir(parents=True, exist_ok=True)
    for name in ("session_state.json", "session_state.md"):
        (GOLDEN_DIR / name).write_bytes((src_dir / name).read_bytes())

    shutil.rmtree(WORK_DATA)
    print(f"wrote {GOLDEN_DIR}")


if __name__ == "__main__":
    main()
