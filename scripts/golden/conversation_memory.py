#!/usr/bin/env python3
"""Generate deterministic golden output for conversation memory (v1 driver).

Usage:
    cd <v1 checkout> && PYTHONDONTWRITEBYTECODE=1 .venv/bin/python \
        <v2 checkout>/scripts/golden/conversation_memory.py <out-dir>

The driver runs v1 against a throw-away synthetic data directory, replaces the
helper LLM with a recording fake, and writes normalized expected files plus the
recorded helper calls and sequence observations into <out-dir>.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
from dataclasses import asdict
from datetime import datetime, timedelta, timezone
from pathlib import Path

FIXED = datetime(2026, 1, 2, 3, 0, 0, tzinfo=timezone(timedelta(hours=9)))
CURRENT = [FIXED]

COMPRESS_SUMMARY = "Compressed summary from fake helper."

FINALIZE_A = """## Episode Summary
Deploy session summary

Investigated release pipeline and discussed deployment checks.

## State Changes
### Resolved
- Fixed login timeout
- Removed stale cache
### New Tasks
- Follow up on metrics
### Current State
Working on deploy"""

FINALIZE_B = """## Episode Summary
Release verification

Checked rollback steps and confirmed the service was healthy.

## State Changes
### Resolved
- Verified rollback
### New Tasks
none
### Current State
idle"""


def normalize_text(text: str, root: Path) -> str:
    # The clock is frozen on both sides, so timestamps and dates are compared
    # as they are; only the temp root (resolved form first: /private/var is
    # longer than /var) and the random timeline ids are replaced.
    for form in sorted({str(root.resolve()), str(root)}, key=len, reverse=True):
        text = text.replace(form, "<ROOT>")
    return re.sub(r"\btl_[0-9a-f]{16}\b", "tl_<ID>", text)


def normalize_value(value, root: Path):
    if isinstance(value, str):
        return normalize_text(value, root)
    if isinstance(value, list):
        return [normalize_value(v, root) for v in value]
    if isinstance(value, dict):
        return {normalize_text(str(k), root): normalize_value(v, root) for k, v in value.items()}
    return value


def dump(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


async def drive(root: Path, out_dir: Path) -> None:
    anima = root / "animas" / "hana"
    anima.mkdir(parents=True, exist_ok=True)
    (anima / "state").mkdir(parents=True, exist_ok=True)
    (anima / "state" / "conversations").mkdir(parents=True, exist_ok=True)
    (anima / "transcripts").mkdir(parents=True, exist_ok=True)
    (anima / "activity_log").mkdir(parents=True, exist_ok=True)

    import core.activity.logger as activity_logger
    import core.hub.timeline as hub_timeline
    import core.memory.conversation.compression as compression
    import core.memory.conversation.finalize as finalize_mod
    import core.memory.conversation.memory as memory_mod
    import core.memory.conversation.models as models_mod
    import core.memory.maintenance.resolution_tracker as resolution_tracker
    import core.memory.manager as manager_mod
    import core.platform.state_writer as state_writer
    import core.time_utils as time_utils
    from core.memory.conversation.memory import ConversationMemory
    from core.memory.conversation.models import ToolRecord
    from core.schemas import ModelConfig

    def now_local():
        return CURRENT[0]

    def now_iso() -> str:
        return CURRENT[0].isoformat()

    def today_local():
        return CURRENT[0].date()

    time_utils.now_local = now_local
    time_utils.now_iso = now_iso
    time_utils.today_local = today_local
    models_mod.now_iso = now_iso
    finalize_mod.now_local = now_local
    finalize_mod.today_local = today_local
    state_writer.now_local = now_local
    state_writer.now_iso = now_iso
    state_writer.today_local = today_local
    manager_mod.now_local = now_local
    manager_mod.today_local = today_local
    activity_logger.now_local = now_local
    activity_logger.now_iso = now_iso
    hub_timeline.now_local = now_local
    hub_timeline.now_iso = now_iso
    resolution_tracker.now_local = now_local
    resolution_tracker.now_iso = now_iso
    # Avoid the memory module's directly-imported time fallback path.
    memory_mod.now_iso = now_iso

    model_config = ModelConfig(model="test-model", conversation_history_threshold=0.10)
    calls: list[dict] = []
    llm_mode = {"mode": "compress"}

    async def fake_call_llm(
        system: str,
        user_content: str,
        max_tokens: int = 1000,
        *,
        helper_role: str = "episode_summary",
        anima_dir: Path | None = None,
    ) -> str:
        del anima_dir
        calls.append(
            {
                "role": helper_role,
                "system": system,
                "user": user_content,
                "max_tokens": max_tokens,
            }
        )
        mode = llm_mode["mode"]
        if mode == "fail":
            raise RuntimeError("boom")
        if mode == "compress":
            return COMPRESS_SUMMARY
        if mode == "finalize_a":
            return FINALIZE_A
        if mode == "finalize_b":
            return FINALIZE_B
        raise AssertionError(f"unknown mode {mode}")

    compression._call_llm = fake_call_llm
    finalize_mod._call_llm = fake_call_llm

    # Seed transcript fixture (valid, blank, malformed) before writes/reads.
    transcript_path = anima / "transcripts" / "2026-01-02.jsonl"
    transcript_path.write_text(
        '{"ts":"2026-01-02T02:00:00+09:00","role":"human","content":"seeded transcript line"}\n'
        "\n"
        "not json\n",
        encoding="utf-8",
    )

    # Seed existing state for a non-default thread.
    existing_path = anima / "state" / "conversations" / "existing.json"
    existing_path.write_text(
        json.dumps(
            {
                "anima_name": "hana",
                "turns": [
                    {
                        "role": "human",
                        "content": "seeded question",
                        "attachments": ["seed.txt"],
                        "tool_records": [],
                    },
                    {
                        "role": "assistant",
                        "content": "seeded answer",
                        "token_estimate": 0,
                        "tool_records": [
                            {
                                "tool_name": "grep",
                                "tool_id": "seed-1",
                                "input_summary": "x" * 510,
                                "result_summary": "y" * 2010,
                                "is_error": False,
                            }
                        ],
                    },
                ],
                "compressed_summary": "earlier compacted context",
                "compressed_turn_count": 2,
                "last_finalized_turn_index": 1,
                "unknown_top_level": "ignored",
            },
            ensure_ascii=False,
            indent=2,
        ),
        encoding="utf-8",
    )

    # Activity fixture inside finalize A's turn window (content fallback).
    activity_path = anima / "activity_log" / "2026-01-02.jsonl"
    activity_path.write_text(
        json.dumps(
            {
                "ts": "2026-01-02T03:20:00+09:00",
                "type": "message_sent",
                "content": "status ping from ops",
                "from_person": "hana",
            },
            ensure_ascii=False,
        )
        + "\n",
        encoding="utf-8",
    )

    observations: dict = {}

    # 1. Missing-state load.
    default_mem = ConversationMemory(anima, model_config)
    observations["missing_load"] = default_mem._serialized_state()

    # 2. Existing-state load and canonical save.
    existing_mem = ConversationMemory(anima, model_config, thread_id="existing")
    existing_state = existing_mem.load()
    observations["existing_load"] = existing_state_obj(default_mem, existing_state, existing_mem)
    await existing_mem.asave()

    # 3. Append turns with tool-record truncation/cap and content truncation.
    default_mem.append_turn("human", "human long " + "a" * 5010, attachments=["note.txt"])
    tool_records = [
        ToolRecord(
            tool_name="search",
            tool_id=f"tool-{i}",
            input_summary="i" * 510 if i == 0 else f"input {i}",
            result_summary="r" * 2010 if i == 0 else f"result {i}",
            is_error=(i == 1),
        )
        for i in range(12)
    ]
    default_mem.append_turn(
        "assistant",
        "assistant reply with tools",
        tool_records=tool_records,
    )
    await default_mem.asave()
    observations["append_turn_state"] = default_mem._serialized_state()

    # 4. Transcript write (both option-rich and default) and read.
    await default_mem.awrite_transcript(
        "assistant",
        "hello transcript",
        from_person="alice",
        thread_id="thread-1",
        attachments=["doc.md"],
        tool_names=["Bash", "Read"],
    )
    await default_mem.awrite_transcript("human", "next message")
    observations["transcript_read"] = default_mem.load_transcript("2026-01-02")
    observations["transcript_invalid_date"] = default_mem.load_transcript("2026/01/02")

    # 5. Compression below threshold (4 short turns; tokens <= 400).
    below_mem = ConversationMemory(anima, model_config, thread_id="below")
    below_mem.load()
    for i in range(4):
        below_mem.append_turn("human" if i % 2 == 0 else "assistant", f"short turn {i} " + "s" * 90)
    await below_mem.asave()
    below_needs = below_mem.needs_compression()
    below_result = await below_mem.compress_if_needed_detailed()
    observations["below_threshold"] = {
        "needs": below_needs,
        "result": asdict(below_result),
        "state": below_mem._serialized_state(),
    }

    # 6. Compression above threshold, helper succeeds (LLM primary).
    above_mem = ConversationMemory(anima, model_config, thread_id="above")
    above_mem.load()
    for i in range(4):
        above_mem.append_turn("human" if i % 2 == 0 else "assistant", f"large turn {i} " + "L" * 600)
    await above_mem.asave()
    llm_mode["mode"] = "compress"
    above_needs = above_mem.needs_compression()
    above_result = await above_mem.compress_if_needed_detailed()
    observations["above_threshold"] = {
        "needs": above_needs,
        "result": asdict(above_result),
        "state": above_mem._serialized_state(),
    }

    # 7. Compression above threshold, helper fails -> deterministic fallback.
    fallback_mem = ConversationMemory(anima, model_config, thread_id="fallback")
    fallback_mem.load()
    fallback_mem.append_turn(
        "human",
        "fallback first\nwith   spacing " + "Q" * 600,
        tool_records=[
            ToolRecord(tool_name="alpha", tool_id="a1"),
            ToolRecord(tool_name="beta", tool_id="b1"),
        ],
    )
    fallback_mem.append_turn("assistant", "fallback second " + "F" * 600)
    for i in range(2):
        fallback_mem.append_turn("human", f"fallback extra {i} " + "Z" * 600)
    await fallback_mem.asave()
    llm_mode["mode"] = "fail"
    fallback_needs = fallback_mem.needs_compression()
    fallback_result = await fallback_mem.compress_if_needed_detailed()
    observations["fallback"] = {
        "needs": fallback_needs,
        "result": asdict(fallback_result),
        "state": fallback_mem._serialized_state(),
    }

    # 8. Finalize with enough turns: non-idle false, then idle true.
    # Idle current_state.md is updated; non-idle current_state.md is preserved.
    current_state = anima / "state" / "current_state.md"

    CURRENT[0] = datetime(2026, 1,2, 3, 20, 0, tzinfo=timezone(timedelta(hours=9)))
    current_state.write_text("status: idle\n", encoding="utf-8")
    finalize_a = ConversationMemory(anima, model_config, thread_id="finalize-a")
    finalize_a.load()
    for i in range(3):
        finalize_a.append_turn("human" if i % 2 == 0 else "assistant", f"finalize A turn {i}")
    llm_mode["mode"] = "finalize_a"
    non_idle_performed = await finalize_a.finalize_if_session_ended()
    observations["finalize_non_idle"] = {
        "performed": non_idle_performed,
        "state": finalize_a._serialized_state(),
    }
    CURRENT[0] = datetime(2026, 1, 2, 3, 31, 0, tzinfo=timezone(timedelta(hours=9)))
    idle_a_performed = await finalize_a.finalize_if_session_ended()
    observations["finalize_idle_case_a"] = {
        "performed": idle_a_performed,
        "state": finalize_a._serialized_state(),
        "current_state": current_state.read_text(encoding="utf-8"),
    }
    observations["finalize_idle_case_a_repeat"] = await finalize_a.finalize_if_session_ended()

    # 9. Finalize case B: non-idle current_state.md stays intact.
    CURRENT[0] = datetime(2026, 1, 2, 3, 45, 0, tzinfo=timezone(timedelta(hours=9)))
    current_state.write_text("status: working on release\n", encoding="utf-8")
    finalize_b = ConversationMemory(anima, model_config, thread_id="finalize-b")
    finalize_b.load()
    for i in range(3):
        finalize_b.append_turn("human" if i % 2 == 0 else "assistant", f"finalize B turn {i}")
    CURRENT[0] = datetime(2026, 1, 2, 3, 56, 0, tzinfo=timezone(timedelta(hours=9)))
    llm_mode["mode"] = "finalize_b"
    idle_b_performed = await finalize_b.finalize_if_session_ended()
    observations["finalize_idle_case_b"] = {
        "performed": idle_b_performed,
        "state": finalize_b._serialized_state(),
        "current_state": current_state.read_text(encoding="utf-8"),
    }

    # 10. Finalize with too few turns is skipped, even when idle.
    CURRENT[0] = datetime(2026, 1, 2, 4, 0, 0, tzinfo=timezone(timedelta(hours=9)))
    few_mem = ConversationMemory(anima, model_config, thread_id="finalize-few")
    few_mem.load()
    few_mem.append_turn("human", "first turn")
    few_mem.append_turn("assistant", "second turn")
    await few_mem.asave()
    CURRENT[0] = datetime(2026, 1, 2, 4, 11, 0, tzinfo=timezone(timedelta(hours=9)))
    llm_mode["mode"] = "finalize_a"
    few_performed = await few_mem.finalize_if_session_ended()
    observations["finalize_not_enough"] = {
        "performed": few_performed,
        "state": few_mem._serialized_state(),
    }

    # Emit normalized expected files, observations and helper calls.
    normalized_observations = normalize_value(observations, root)
    dump(out_dir / "observations.json", normalized_observations)
    dump(
        out_dir / "calls.json",
        normalize_value(calls, root),
    )

    out_files = out_dir / "files"
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        norm_rel = normalize_text(rel, root)
        normalized = normalize_text(path.read_text(encoding="utf-8"), root)
        target = out_files / norm_rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(normalized, encoding="utf-8")


def existing_state_obj(placeholder_default_mem, existing_state, existing_mem):
    del placeholder_default_mem
    return {
        "anima_name": existing_state.anima_name,
        "turns": [asdict(t) for t in existing_state.turns],
        "compressed_summary": existing_state.compressed_summary,
        "compressed_turn_count": existing_state.compressed_turn_count,
        "last_finalized_turn_index": existing_state.last_finalized_turn_index,
    }


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: conversation_memory.py <out-dir>")
    out_dir = Path(sys.argv[1])

    with tempfile.TemporaryDirectory(prefix="animaworks-conv-golden-") as tmp:
        root = Path(tmp)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(root)
        (root / "config.json").write_text(
            json.dumps({"model_context_windows": {"test-model": 4000}}, indent=2) + "\n",
            encoding="utf-8",
        )
        asyncio.run(drive(root, out_dir))


if __name__ == "__main__":
    main()
