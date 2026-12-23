#!/usr/bin/env python3
"""Generate v1 golden outputs for prompt groups 4-6 and context windows.

Run read-only against the AnimaWorks v1 checkout (default /Users/user/dev/animaworks):

    cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
        ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
        /Users/user/dev/animaworks-v2-feat/psys3/scripts/golden/prompt_c.py

Time is frozen to 2026-03-15 10:30 JST.
"""

from __future__ import annotations

import json
import os
import sys
from datetime import UTC, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

FIXTURE_ROOT = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt" / "prompt_c"
DATA_DIR = FIXTURE_ROOT / "data"
GOLDEN_DIR = FIXTURE_ROOT / "golden"
V1_DIR = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks"))

os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA_DIR)
if str(V1_DIR) not in sys.path:
    sys.path.insert(0, str(V1_DIR))

import core.prompt.builder as builder  # noqa: E402
from core.config.models import load_config, load_permissions  # noqa: E402
from core.execution.session.session_types import (  # noqa: E402
    resolve_runtime_session_type,
    trigger_uses_chat_session,
)
from core.integrations import discover_common_tools, discover_personal_tools  # noqa: E402
from core.prompt.assembler import SectionEntry  # noqa: E402
from core.prompt.builder import (  # noqa: E402
    _build_group4,
    _build_group5,
    _build_group6,
    _load_section_strings,
)
from core.prompt.context import resolve_context_window  # noqa: E402
from core.prompt.org_context import _discover_other_animas  # noqa: E402
from core.tooling.permissions import get_permitted_tools  # noqa: E402
from core.execution.session.session_types import SESSION_TYPE_HEARTBEAT  # noqa: E402

TOKYO = ZoneInfo("Asia/Tokyo")
FIXED_LOCAL = datetime(2026, 3, 15, 10, 30, 0, tzinfo=TOKYO)

ANIMAS = ["riku", "sora", "kaito"]
TRIGGERS = ["", "chat", "inbox:boss", "heartbeat", "task:t1"]
MODES = ["c", "s", "a", "x", "y"]
MODELS = [
    "claude-sonnet-4-6",
    "openai/gpt-4o",
    "jp.anthropic.claude-opus-4-6",
    "gemini-2.5-pro",
    "custom-model",
    "provider/custom-model",
    "override/special",
    "models-json-model",
    "fixture-prefix/test-model",
    "provider/fixture-prefix/test-model",
    "mystery-model",
]
USAGE_STATE = DATA_DIR / "animas" / "riku" / "state" / "skill_usage.jsonl"


def freeze_time() -> None:
    from core.time_utils import configure_timezone

    configure_timezone("Asia/Tokyo")
    builder.now_local = lambda: FIXED_LOCAL


def entry_to_dict(entry: SectionEntry) -> dict:
    return {
        "id": entry.id,
        "priority": entry.priority,
        "kind": entry.kind,
        "content": entry.content,
        "items": list(entry.items) if entry.items is not None else None,
        "trim_from": entry.trim_from,
        "budget_group": entry.budget_group,
    }


def build_group_goldens() -> int:
    section_strings = _load_section_strings()
    count = 0
    for anima in ANIMAS:
        anima_dir = DATA_DIR / "animas" / anima
        other_animas = _discover_other_animas(anima_dir)
        try:
            permissions = load_permissions(anima_dir)
            tool_registry = sorted(get_permitted_tools(permissions))
        except Exception:
            tool_registry = []
        try:
            personal_tools = {
                **discover_common_tools(DATA_DIR),
                **discover_personal_tools(anima_dir),
            }
        except Exception:
            personal_tools = {}

        for trigger in TRIGGERS:
            session_type = resolve_runtime_session_type(trigger)
            is_heartbeat = session_type == SESSION_TYPE_HEARTBEAT
            is_chat = trigger_uses_chat_session(trigger)
            is_background_auto = not is_chat

            for mode in MODES:
                groups = {
                    4: _build_group4(
                        anima_dir,
                        mode,
                        is_heartbeat,
                        is_chat,
                        tool_registry,
                        personal_tools,
                        section_strings,
                        thread_id="default",
                    ),
                    5: _build_group5(
                        anima_dir,
                        other_animas,
                        mode,
                        is_background_auto,
                        section_strings,
                    ),
                    6: _build_group6(
                        mode,
                        is_chat,
                        is_background_auto,
                        section_strings,
                    ),
                }
                for group_num, entries in groups.items():
                    path = GOLDEN_DIR / f"{anima}__{trigger}__{mode}__group{group_num}.json"
                    text = json.dumps(
                        [entry_to_dict(entry) for entry in entries],
                        ensure_ascii=False,
                        indent=2,
                    )
                    # The fixture path differs per checkout: store it as <DATA>.
                    for data_path in {str(DATA_DIR.resolve()), str(DATA_DIR)}:
                        text = text.replace(data_path, "<DATA>")
                    path.write_text(text + "\n", encoding="utf-8")
                    count += 1
    return count


def build_context_window_golden() -> int:
    cfg = load_config()
    rows = [
        {
            "model": model,
            "context_window": resolve_context_window(model, overrides=cfg.model_context_windows),
        }
        for model in MODELS
    ]
    path = GOLDEN_DIR / "context_window.json"
    with path.open("w", encoding="utf-8") as fd:
        json.dump(rows, fd, ensure_ascii=False, indent=2)
        fd.write("\n")
    return len(rows)


def main() -> None:
    freeze_time()
    GOLDEN_DIR.mkdir(parents=True, exist_ok=True)
    # v1 active-skill resolution records usage into the fixture anima dir;
    # keep golden generation deterministic and side-effect-free on disk.
    USAGE_STATE.unlink(missing_ok=True)
    try:
        groups = build_group_goldens()
        contexts = build_context_window_golden()
    finally:
        USAGE_STATE.unlink(missing_ok=True)
    print(f"wrote {groups} group goldens and {contexts} context window rows")


if __name__ == "__main__":
    main()
