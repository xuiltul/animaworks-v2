#!/usr/bin/env python3
"""Generate session-hooks golden fixtures with v1 code.

Generator:
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/hooks/scripts/golden/session_hooks.py \
    /Users/user/dev/animaworks-v2-feat/hooks/tests/fixtures/rt/session_hooks

The script copies committed inputs from ``<out-dir>/inputs/files`` into a fresh
temporary tree (``mkdtemp().resolve()``), runs v1 1a/1c/1d/1e on a frozen clock,
writes ``expected/files``, ``expected/absent.json`` and ``expected/results.json``,
and removes only its own temp tree (never ``<out-dir>``).
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

sys.dont_write_bytecode = True

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 12, 20, 10, 0, 0, tzinfo=timezone(timedelta(hours=9)))


class FrozenDateTime(datetime):
    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return FIXED.replace(tzinfo=None)
        return FIXED.astimezone(tz)


def frozen_now_local() -> datetime:
    return FIXED


def frozen_now_iso() -> str:
    return FIXED.isoformat()


def install_frozen_time() -> None:
    import core.time_utils as time_utils
    from core.activity import logger as activity_logger
    from core.agent import cycle
    from core.platform import state_writer

    time_utils.now_local = frozen_now_local
    time_utils.now_iso = frozen_now_iso
    time_utils.today_local = lambda: FIXED.date()

    state_writer.now_local = frozen_now_local
    state_writer.now_iso = frozen_now_iso
    state_writer.today_local = lambda: FIXED.date()

    activity_logger.now_local = frozen_now_local
    activity_logger.now_iso = frozen_now_iso

    cycle.now_local = frozen_now_local
    cycle.now_iso = frozen_now_iso
    cycle.datetime = FrozenDateTime


def write_json(path: Path, value, *, trailing_newline: bool = True) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    text = json.dumps(value, indent=2, ensure_ascii=False)
    if trailing_newline:
        text += "\n"
    path.write_text(text, encoding="utf-8")


def relative_files(root: Path, base: Path) -> list[str]:
    return sorted(
        path.relative_to(base).as_posix()
        for path in root.rglob("*")
        if path.is_file()
    )


def guard_state_dict(state) -> dict | None:
    if state is None:
        return None
    fields = (
        "session_id",
        "timestamp",
        "created_at",
        "updated_at",
        "baseline_tokens",
        "last_tokens",
        "last_ratio",
        "model",
        "swept_at",
    )
    return {field: getattr(state, field) for field in fields}


def normalize_result(value, roots: list[str]):
    if isinstance(value, str):
        for root in roots:
            value = value.replace(root, "")
        return value
    if isinstance(value, list):
        return [normalize_result(item, roots) for item in value]
    if isinstance(value, dict):
        return {key: normalize_result(item, roots) for key, item in value.items()}
    return value


def run_v1(temp_root: Path, out_dir: Path) -> None:
    install_frozen_time()
    os.environ["ANIMAWORKS_DATA_DIR"] = str(temp_root / "data")

    from core.agent.cycle import CycleMixin, _save_handoff_shortterm
    from core.agent.session_compactor import _compact_mode_s_shared
    from core.execution.session.engine_session import clear_all_engine_sessions
    from core.execution.session.session_context import (
        RuntimeSessionContext,
        runtime_session_scope,
    )
    from core.memory.conversation.shortterm import ShortTermMemory

    # ── 1a: clear_all_engine_sessions ──────────────────────────────
    clear_root = temp_root / "animas/clear"
    clear_before = relative_files(clear_root, temp_root)
    clear_returned = clear_all_engine_sessions(clear_root, "chat", "default")
    clear_after = relative_files(clear_root, temp_root)
    cleared = sorted(set(clear_before) - set(clear_after))
    surviving = sorted(clear_after)

    # ── 1c: compact_mode_s_shared ──────────────────────────────────
    compact_root = temp_root / "animas/compact"
    compact_returned = asyncio.run(
        _compact_mode_s_shared(
            compact_root,
            "compact",
            "default",
            trigger="manual_compaction",
            notes="",
        )
    )

    # ── 1d: guard_chat_sdk_session ─────────────────────────────────
    class _DummyAgent(CycleMixin):
        def __init__(self, anima_dir: Path) -> None:
            self.anima_dir = anima_dir

    executor = SimpleNamespace(tracks_sdk_session_state=True)
    model_config = SimpleNamespace(
        context_absolute_ceiling=0.75,
        max_session_age_hours=48.0,
    )

    def run_guard(anima_name: str):
        anima_dir = temp_root / "animas" / anima_name
        with runtime_session_scope(
            RuntimeSessionContext.create(
                session_type="chat",
                thread_id="default",
                trigger="chat",
            )
        ):
            return asyncio.run(
                CycleMixin._guard_chat_sdk_session(
                    _DummyAgent(anima_dir),
                    executor=executor,
                    uses_chat_session=True,
                    active_model_config=model_config,
                    thread_id="default",
                )
            )

    guard_ceiling = guard_state_dict(run_guard("guard_ceiling"))
    guard_age = guard_state_dict(run_guard("guard_age"))
    guard_keep = guard_state_dict(run_guard("guard_keep"))

    # ── 1e: save_handoff_shortterm ─────────────────────────────────
    handoff_root = temp_root / "animas/handoff"
    shortterm = ShortTermMemory(handoff_root, session_type="chat", thread_id="default")
    tracker = SimpleNamespace(usage_ratio=0.55)
    tool_records = [
        {
            "name": "search",
            "input": "query=rust",
            "result": "found docs",
        },
        {
            "name": "read",
            "input": "path=README.md",
        },
    ]

    async def run_handoff():
        return await _save_handoff_shortterm(
            shortterm,
            result_text="Handoff response\nline two",
            tool_records=tool_records,
            session_id="sdk-handoff",
            turn_count=4,
            trigger="chat",
            prompt="Please summarize the release notes.",
            tracker=tracker,
        )

    handoff_returned = asyncio.run(run_handoff())

    roots = sorted(
        {str(temp_root), str(temp_root.resolve())},
        key=len,
        reverse=True,
    )
    results = normalize_result(
        {
            "clear_all_engine_sessions": {
                "returned": clear_returned,
                "cleared": cleared,
                "surviving": surviving,
            },
            "compact_mode_s_shared": {"returned": compact_returned},
            "guard_chat_sdk_session": {
                "ceiling": {"returned": guard_ceiling},
                "max_age": {"returned": guard_age},
                "under_both": {"returned": guard_keep},
            },
            "save_handoff_shortterm": {"returned": handoff_returned},
        },
        roots,
    )

    absent = [
        "animas/clear/state/current_session_chat.json",
        "animas/clear/shortterm/chat/codex_thread_id.txt",
        "animas/clear/shortterm/chat/cursor_chat_id.txt",
        "animas/clear/shortterm/chat/default/grok_session_id.txt",
        "animas/clear/shortterm/chat/default/agy_session_id.txt",
        "animas/compact/state/current_session_chat.json",
        "animas/guard_ceiling/state/current_session_chat.json",
        "animas/guard_age/state/current_session_chat.json",
    ]
    for rel in absent:
        assert not (temp_root / rel).exists(), f"expected absent file exists: {rel}"

    out_dir.mkdir(parents=True, exist_ok=True)
    write_json(out_dir / "expected/results.json", results)
    write_json(out_dir / "expected/absent.json", absent)

    expected_files = out_dir / "expected/files"
    if expected_files.exists():
        shutil.rmtree(expected_files)
    for path in sorted(temp_root.rglob("*")):
        if not path.is_file():
            continue
        rel = path.relative_to(temp_root)
        target = expected_files / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(path.read_bytes())
    print(f"wrote session_hooks fixture to {out_dir}")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} <out-dir>")
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir.name != "session_hooks" or ".." in Path(sys.argv[1]).parts:
        raise SystemExit("output dir must be .../tests/fixtures/rt/session_hooks")
    inputs_dir = out_dir / "inputs/files"
    if not inputs_dir.is_dir():
        raise SystemExit(f"missing committed inputs: {inputs_dir}")
    temp_root = Path(tempfile.mkdtemp(prefix="aw-session-hooks-")).resolve()
    try:
        shutil.copytree(inputs_dir, temp_root, dirs_exist_ok=True)
        run_v1(temp_root, out_dir)
    finally:
        shutil.rmtree(temp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
