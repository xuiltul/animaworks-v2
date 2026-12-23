#!/usr/bin/env python3
"""Generate v1 golden outputs for prompt groups 1-3 and the assembler fixture.

Run read-only against the AnimaWorks v1 checkout (default /Users/user/dev/animaworks):

    cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
        ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
        /Users/user/dev/animaworks-v2-feat/psys/scripts/golden/prompt_a.py

Time is frozen to 2026-03-15 10:30 JST so interaction/resolution windows are stable.
"""

from __future__ import annotations

import json
import os
import sys
from datetime import UTC, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

FIXTURE_ROOT = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt" / "prompt_a"
DATA_DIR = FIXTURE_ROOT / "data"
GOLDEN_DIR = FIXTURE_ROOT / "golden"
V1_DIR = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks"))

os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA_DIR)
if str(V1_DIR) not in sys.path:
    sys.path.insert(0, str(V1_DIR))

import core.memory.manager as manager_module  # noqa: E402
import core.notification.interactive as interactive_module  # noqa: E402
import core.prompt.builder as builder  # noqa: E402
from core.memory import MemoryManager  # noqa: E402
from core.memory.priming.result import EventContext  # noqa: E402
from core.prompt.assembler import (  # noqa: E402
    SectionEntry,
    _allocate_sections,
    _assemble_with_tags,
    _compute_system_budget,
)
from core.time_utils import configure_timezone  # noqa: E402

TOKYO = ZoneInfo("Asia/Tokyo")
FIXED_LOCAL = datetime(2026, 3, 15, 10, 30, 0, tzinfo=TOKYO)
FIXED_UTC = datetime(2026, 3, 15, 1, 30, 0, tzinfo=UTC)
REFERENCE_WINDOW = 128_000
CONTEXT_WINDOW = 200_000

TRIGGERS = ["", "chat", "inbox:boss", "heartbeat", "cron:daily-report", "task:t1"]
ANIMAS = ["mika", "taro"]
WINDOWS = [8000, 32000, 200000]


class FixedDateTime(datetime):
    @classmethod
    def now(cls, tz=None):  # noqa: D401
        if tz is None:
            return FIXED_UTC.replace(tzinfo=None)
        return FIXED_UTC.astimezone(tz)


def freeze_time() -> None:
    configure_timezone("Asia/Tokyo")
    builder.now_local = lambda: FIXED_LOCAL
    manager_module.now_local = lambda: FIXED_LOCAL
    interactive_module.datetime = FixedDateTime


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


EVENT_CONTEXT = EventContext(
    sender_profile="Sender is Alice, an external partner manager.",
    pending_tasks="- Follow up with the design review\n- Confirm the deployment window",
    recent_outbound="Replied to Alice about the roadmap and release checklist.",
    pending_human_notifications="Pending human notification: the budget approval is still waiting for a human response.",
)
SHORTTERM_TEXT = "Recent turns discussed the release checklist, pending approval, and design review."


def build_group_goldens() -> int:
    from core.execution.session.session_types import (
        SESSION_TYPE_HEARTBEAT,
        SESSION_TYPE_INBOX,
        resolve_runtime_session_type,
        trigger_uses_chat_session,
    )
    from core.prompt.builder import (
        _build_group1,
        _build_group2,
        _build_group3,
        _load_section_strings,
    )

    section_strings = _load_section_strings()
    count = 0
    for anima in ANIMAS:
        anima_dir = DATA_DIR / "animas" / anima
        memory = MemoryManager(anima_dir, read_only=True)
        permissions = memory.read_permissions()
        assert permissions == "", f"expected no permissions deviations, got {permissions!r}"
        for trigger in TRIGGERS:
            session_type = resolve_runtime_session_type(trigger)
            is_heartbeat = session_type == SESSION_TYPE_HEARTBEAT
            is_inbox = session_type == SESSION_TYPE_INBOX
            is_chat = trigger_uses_chat_session(trigger)
            is_background_auto = not is_chat
            scale = min(CONTEXT_WINDOW / REFERENCE_WINDOW, 1.0)

            groups = {
                1: _build_group1(
                    anima_dir,
                    DATA_DIR,
                    memory,
                    section_strings,
                    is_chat=is_chat,
                    is_inbox=is_inbox,
                ),
                2: _build_group2(
                    memory,
                    permissions,
                    is_background_auto,
                    section_strings,
                ),
                3: _build_group3(
                    anima_dir,
                    memory,
                    scale,
                    EVENT_CONTEXT,
                    is_heartbeat,
                    is_chat,
                    section_strings,
                    shortterm_text=SHORTTERM_TEXT,
                ),
            }
            for group_num, entries in groups.items():
                path = GOLDEN_DIR / f"{anima}__{trigger}__group{group_num}.json"
                with path.open("w", encoding="utf-8") as fd:
                    json.dump([entry_to_dict(entry) for entry in entries], fd, ensure_ascii=False, indent=2)
                    fd.write("\n")
                count += 1
    return count


def S(
    sid: str,
    priority: int,
    kind: str,
    content: str,
    *,
    items: tuple[str, ...] | None = None,
    trim_from: str = "tail",
    budget_group: str = "framework",
) -> SectionEntry:
    return SectionEntry(
        id=sid,
        priority=priority,
        kind=kind,
        content=content,
        items=items,
        trim_from=trim_from,
        budget_group=budget_group,
    )


def assembler_cases() -> dict[str, list[SectionEntry]]:
    framework_elastic = (
        "first framework paragraph " + "a" * 2400
        + "\n\nsecond framework paragraph " + "b" * 2400
        + "\n\nthird framework paragraph " + "c" * 2400
    )
    sender_profile = (
        '<priming source="sender" trust="medium">\nline one\n\nline two\n</priming>'
        + "\n\nprofile detail " + "d" * 1200
    )
    framework_case = [
        S("group1_header", 1, "rigid", "1. Rules"),
        S("identity", 1, "rigid", "# Identity\nbody line"),
        S("framework_notes", 4, "elastic", framework_elastic),
        S("group2_header", 1, "rigid", "2. Self"),
        S("self_notes", 2, "rigid", "self line"),
        S("shortterm", 3, "elastic", "old turn\n\nnew turn", trim_from="head"),
    ]
    # Rigid eviction differs across 8k / 32k / 200k ceilings.
    p2 = "p2-block " + "x" * 6450  # ~2002 tokens each
    p3 = "p3-block " + "y" * 2500  # ~777 tokens
    rigid_case = [
        S("group1_header", 1, "rigid", "1. Rules"),
        S("identity", 1, "rigid", "# Identity\n" + "z" * 900),
        S("p2_a", 2, "rigid", p2),
        S("p2_b", 2, "rigid", p2),
        S("p2_c", 2, "rigid", p2),
        S("p3_note", 3, "rigid", p3),
    ]
    recall_case = [
        S("group1_header", 1, "rigid", "1. Rules"),
        S("identity", 1, "rigid", "# Identity\nbody line"),
        S("sender_profile", 2, "elastic", sender_profile, budget_group="recall"),
        S("pending_tasks", 1, "rigid", '<priming source="pending_tasks" trust="medium">\ntask</priming>'),
        S("framework_notes", 4, "elastic", framework_elastic),
        S("shortterm", 3, "elastic", "old turn\n\nnew turn", trim_from="head"),
    ]
    long_paragraph = "duplicate paragraph " + "q" * 120
    dedupe_case = [
        S("group1_header", 1, "rigid", "1. Rules"),
        S("rigid_first", 1, "rigid", long_paragraph + "\n\nrigid only"),
        S("dup_elastic", 2, "elastic", long_paragraph + "\n\nelastic only"),
        S("group2_header", 1, "rigid", "2. Self"),
        S("preset", 3, "elastic", "preset one\n\npreset two", items=("preset one", "preset two")),
    ]
    return {
        "framework": framework_case,
        "rigid": rigid_case,
        "recall": recall_case,
        "dedupe": dedupe_case,
    }


def build_assembler_goldens() -> int:
    count = 0
    for case_name, sections in assembler_cases().items():
        for window in WINDOWS:
            budget = _compute_system_budget(window, None)
            allocated = _allocate_sections(sections, budget)
            prompt = _assemble_with_tags(allocated)
            path = GOLDEN_DIR / f"assembler__{case_name}_{window}.txt"
            path.write_text(prompt, encoding="utf-8")
            count += 1
    return count


def main() -> None:
    freeze_time()
    GOLDEN_DIR.mkdir(parents=True, exist_ok=True)
    group_count = build_group_goldens()
    assembler_count = build_assembler_goldens()
    print(f"wrote {group_count} group goldens and {assembler_count} assembler goldens to {GOLDEN_DIR}")


if __name__ == "__main__":
    main()
