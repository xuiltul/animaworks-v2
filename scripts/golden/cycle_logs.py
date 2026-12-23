#!/usr/bin/env python3
"""Generate prompt-log / streaming-journal golden fixtures with v1 code.

Generator:
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/cyc3/scripts/golden/cycle_logs.py \
    /Users/user/dev/animaworks-v2-feat/cyc3/tests/fixtures/rt/cycle_logs

Recovery helper used by the cross-compatibility tests:
  .venv/bin/python scripts/golden/cycle_logs.py --recover \
    <anima-dir> [session_type] [thread_id]

Everything runs on a synthetic anima tree with a frozen clock
(2026-07-21T09:30:15+09:00), never on real DATA.
"""
from __future__ import annotations

import asyncio
import dataclasses
import json
import os
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 7, 21, 9, 30, 15, tzinfo=timezone(timedelta(hours=9)))


def frozen_now_local():
    return FIXED


def frozen_now_iso():
    return FIXED.isoformat()


def install_frozen_time():
    # Patch every module that imported now_local/now_iso/today_local by value.
    from core.agent import prompt_log
    from core.memory.conversation import streaming_journal
    from core.platform import state_writer

    prompt_log.now_local = frozen_now_local
    prompt_log.now_iso = frozen_now_iso
    state_writer.now_local = frozen_now_local
    state_writer.now_iso = frozen_now_iso
    state_writer.today_local = lambda: FIXED.date()
    streaming_journal.now_local = frozen_now_local


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def recovery_dict(recovery) -> dict:
    return dataclasses.asdict(recovery)


def write_generator_fixture(out_dir: Path) -> None:
    install_frozen_time()
    from core.agent import prompt_log
    from core.memory.conversation.streaming_journal import StreamingJournal

    temp_root = Path(tempfile.mkdtemp(prefix="aw-cycle-logs-"))
    try:
        animas_dir = temp_root / "animas"
        hana = animas_dir / "hana"
        beta = animas_dir / "beta"
        (animas_dir / "alpha").mkdir(parents=True, exist_ok=True)

        # ── Prompt logs: explicit rotation + normal start/end ──────────
        hana_logs = hana / "prompt_logs"
        hana_logs.mkdir(parents=True, exist_ok=True)
        write_text(hana_logs / "2026-07-17.jsonl", "old 17\n")
        write_text(hana_logs / "2026-07-18.jsonl", "old 18\n")
        write_text(hana_logs / "2026-07-17.txt", "keep\n")

        prompt_log._rotate_prompt_logs(hana_logs)
        assert not (hana_logs / "2026-07-17.jsonl").exists()
        assert (hana_logs / "2026-07-18.jsonl").exists()
        assert (hana_logs / "2026-07-17.txt").exists()

        asyncio.run(
            prompt_log._save_prompt_log(
                hana,
                trigger="chat",
                sender="tester",
                model="model-normal",
                mode="S",
                system_prompt="You are テスト。",
                user_message="こんにちは",
                tools=["tool_a", "tool_b"],
                session_id="sess-1",
                context_window=200000,
                prior_messages=[{"role": "human", "content": "hi"}],
                tool_schemas=[{"name": "tool_a", "input_schema": {"type": "object"}}],
                request_id="req-1",
                session_type="chat",
                thread_id="default",
                tool_session_id="tool-1",
                sdk_session_id="sdk-1",
            )
        )
        asyncio.run(
            prompt_log._save_prompt_log_end(
                hana,
                "sess-1",
                final_messages=[{"role": "assistant", "content": "こんにちは!"}],
                tool_call_count=2,
                total_tokens_estimate=123,
                request_id="req-1",
                session_type="chat",
                thread_id="default",
                trigger="chat",
                tool_session_id="tool-1",
                sdk_session_id="sdk-1",
            )
        )
        oversized_prompt = "x" * 1_200_001
        asyncio.run(
            prompt_log._save_prompt_log(
                hana,
                trigger="manual-big",
                sender="",
                model="model-big",
                mode="A",
                system_prompt=oversized_prompt,
                user_message="oversize",
                tools=[],
                session_id="sess-big",
                context_window=128000,
                prior_messages=[],
                tool_schemas=[],
                request_id="req-big",
                session_type="chat",
                thread_id="default",
            )
        )
        asyncio.run(
            prompt_log._save_prompt_log_end(
                hana,
                "sess-big",
                final_messages=[],
                tool_call_count=0,
                total_tokens_estimate=0,
                request_id="req-big",
                session_type="chat",
                thread_id="default",
                trigger="manual-big",
            )
        )
        prompt_line_count = len(
            (hana_logs / "2026-07-21.jsonl").read_text(encoding="utf-8").splitlines()
        )
        assert prompt_line_count == 4

        # ── Prompt logs: rotate_all_prompt_logs ────────────────────────
        beta_logs = beta / "prompt_logs"
        beta_logs.mkdir(parents=True, exist_ok=True)
        write_text(beta_logs / "2026-07-16.jsonl", "beta 16\n")
        write_text(beta_logs / "2026-07-17.jsonl", "beta 17\n")
        write_text(beta_logs / "2026-07-19.jsonl", "beta 19\n")
        rotate_all_result = prompt_log.rotate_all_prompt_logs(animas_dir)

        # ── Streaming journal: full lifecycle ──────────────────────────
        full = StreamingJournal(hana, session_type="chat", thread_id="default")
        full.open("chat", "tester", "full-sess")
        full.write_text("full streaming body")
        full.write_tool_start("search", "query=rust", tool_id="full-t1")
        full.write_tool_end("search", "found", tool_id="full-t1")
        full.finalize("all done")
        full_has_orphan_after_finalize = StreamingJournal.has_orphan(hana, "chat")
        full_recover_after_finalize = StreamingJournal.recover(
            hana, "chat", "default"
        )

        # ── Streaming journal: interrupted named-thread session ────────
        orphan = StreamingJournal(hana, session_type="chat", thread_id="thr-7")
        orphan.open("message:bob", "bob", "sess-2")
        orphan.write_text("partial ")
        orphan.write_tool_start("read", "path=a", tool_id="t1")
        orphan.write_tool_end("read", "found", tool_id="t1")
        orphan.write_text("中間 ")
        orphan.write_tool_start("write", "あ" * 205, tool_id="t2")
        orphan.write_tool_end("write", "い" * 205, tool_id="t2")
        orphan.write_tool_end("orphan_tool", "fallback")
        orphan.write_tool_start("pending", "still running", tool_id="t3")
        orphan.write_text("tail")
        orphan.close()

        orphan_path = orphan._journal_path
        assert orphan_path.exists()
        interrupted_bytes = orphan_path.read_bytes()
        has_orphan_before = StreamingJournal.has_orphan(hana, "chat")
        orphan_threads = StreamingJournal.list_orphan_thread_ids(hana, "chat")

        recovery = StreamingJournal.recover(hana, "chat", "thr-7")
        assert recovery is not None
        orphan._persist_recovery(recovery)
        episode_path = hana / "episodes" / "2026-07-21_recovered-093015.md"
        assert episode_path.exists()
        StreamingJournal.confirm_recovery(hana, "chat", "thr-7")
        assert not orphan_path.exists()
        confirmed_has_orphan = StreamingJournal.has_orphan(hana, "chat")

        results = {
            "prompt_log_paths": {
                "normal_and_oversized": "animas/hana/prompt_logs/2026-07-21.jsonl",
            },
            "prompt_line_count": prompt_line_count,
            "prompt_rotation_survivors": [
                "animas/hana/prompt_logs/2026-07-17.txt",
                "animas/hana/prompt_logs/2026-07-18.jsonl",
            ],
            "rotate_all": rotate_all_result,
            "journal_full_lifecycle": {
                "has_orphan_after_finalize": full_has_orphan_after_finalize,
                "recover_after_finalize": (
                    recovery_dict(full_recover_after_finalize)
                    if full_recover_after_finalize is not None
                    else None
                ),
            },
            "journal_has_orphan_before": has_orphan_before,
            "journal_orphan_thread_ids": orphan_threads,
            "journal_recovery": recovery_dict(recovery),
            "journal_has_orphan_after_confirm": confirmed_has_orphan,
            "episode_path": episode_path.relative_to(temp_root).as_posix(),
        }

        out_dir.mkdir(parents=True, exist_ok=True)
        write_json(out_dir / "expected/results.json", results)
        write_text(
            out_dir / "expected/interrupted_journal.jsonl",
            interrupted_bytes.decode("utf-8"),
        )

        # Save every resulting file verbatim under expected/files/<relative>.
        expected_files = out_dir / "expected/files"
        for path in sorted(temp_root.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(temp_root)
            target = expected_files / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(path.read_bytes())

        # Explicitly document files that must not exist after the run.
        absent = [
            "animas/hana/prompt_logs/2026-07-17.jsonl",
            "animas/beta/prompt_logs/2026-07-16.jsonl",
            "animas/beta/prompt_logs/2026-07-17.jsonl",
            "animas/hana/shortterm/streaming_journal_chat.jsonl",
            "animas/hana/shortterm/chat/thr-7/streaming_journal.jsonl",
        ]
        write_json(out_dir / "expected/absent.json", absent)
        print(f"wrote cycle_logs fixture to {out_dir}")
    finally:
        # Avoid recursive rm across unexpected paths; this is our fresh temp tree.
        import shutil

        shutil.rmtree(temp_root, ignore_errors=True)


def recover_mode(anima_dir: Path, session_type: str, thread_id: str) -> None:
    install_frozen_time()
    from core.memory.conversation.streaming_journal import StreamingJournal

    recovery = StreamingJournal.recover(anima_dir, session_type, thread_id)
    if recovery is None:
        print(json.dumps(None))
        raise SystemExit(2)
    journal = StreamingJournal(anima_dir, session_type, thread_id)
    journal._persist_recovery(recovery)
    print(
        json.dumps(
            {"recovery": recovery_dict(recovery)},
            ensure_ascii=False,
        )
    )


def main() -> None:
    if len(sys.argv) >= 2 and sys.argv[1] == "--recover":
        anima_dir = Path(sys.argv[2])
        session_type = sys.argv[3] if len(sys.argv) > 3 else "chat"
        thread_id = sys.argv[4] if len(sys.argv) > 4 else "default"
        recover_mode(anima_dir, session_type, thread_id)
        return
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} <out-dir> | --recover <anima-dir> [session_type] [thread_id]")
    write_generator_fixture(Path(sys.argv[1]))


if __name__ == "__main__":
    main()
