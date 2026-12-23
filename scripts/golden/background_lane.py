#!/usr/bin/env python3
"""Generate v1 background-lane goldens (heartbeat + cron) with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/hblane/scripts/golden/background_lane.py \
    /Users/user/dev/animaworks-v2-feat/hblane/tests/fixtures/rt/background_lane

The synthetic DATA lives in a throwaway temp directory (removed on exit); only
normalized expected outputs are written under ``<fixture-dir>/expected``.
The scenario is generated twice in independent temp dirs and must match
byte-for-byte before the first result is written.
"""
from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
from pathlib import Path
from unittest.mock import MagicMock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import prompt_triggers as pt

EXPECTED = "expected"
TASK_NAME = "daily-brief"
TASK_DESCRIPTION = "Summarize the current status."


def normalize_paths(text: str, paths: list[tuple[str, str]]) -> str:
    for raw, replacement in sorted(paths, key=lambda pair: len(pair[0]), reverse=True):
        text = text.replace(raw, replacement)
    return text


def read_text(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None


def run_scenario() -> dict[str, bytes]:
    tmp = tempfile.TemporaryDirectory(prefix="rt_background_lane_")
    try:
        tmp_root = Path(tmp.name).resolve()
        data = pt.build_fixture(tmp_root)
        pt.add_trigger_fixture(data)
        # The same DATA the committed trigger fixture holds (`prompt_triggers.main`).
        pt.create_tasks(data)
        pt.create_activity(data)
        anima = data / "animas" / pt.ANIMA
        pt.setup_runtime(data)

        # Full-profile defaults keep the per-attempt deadline, but lean lets a
        # heartbeat_done report schedule the next wake so it is part of the golden.
        (data / "models.json").write_text(
            json.dumps(
                {pt.ANIMA_MODEL if hasattr(pt, "ANIMA_MODEL") else "claude-sonnet-4-6": {"harness_profile": "lean"}}
            )
            + "\n",
            encoding="utf-8",
        )
        config_path = data / "config.json"
        config = json.loads(config_path.read_text(encoding="utf-8"))
        config.setdefault("heartbeat", {})
        config["heartbeat"]["min_next_wake_minutes"] = 20
        config["heartbeat"]["interval_minutes"] = 30
        config_path.write_text(
            json.dumps(config, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )

        from core.config import invalidate_cache
        from core.memory.maintenance import cron_logger as cron_logger_mod
        from core.paths import _prompt_cache

        cron_logger_mod.now_local = lambda: pt.FIXED
        cron_logger_mod.now_iso = lambda: pt.FIXED_ISO
        invalidate_cache()
        _prompt_cache.clear()

        dp = pt.make_digital_anima(data)
        from core.schemas import CycleResult

        captured: list[dict] = []
        background = dp._lane_agents["background"]

        async def fake_run_cycle_streaming(
            prompt,
            trigger="heartbeat",
            prior_messages=None,
            **kwargs,
        ):
            captured.append(
                {
                    "trigger": trigger,
                    "thread_id": "default",
                    "model": getattr(background.model_config, "model", None),
                    "prompt": prompt,
                }
            )
            done_path = anima / "state" / "heartbeat_done.json"
            done_path.parent.mkdir(parents=True, exist_ok=True)
            done_path.write_text(
                json.dumps(
                    {
                        "ts": pt.FIXED_ISO,
                        "outcome": "act",
                        "next_wake_minutes": 25,
                        "wake_reason": "golden synthetic wake",
                    },
                    ensure_ascii=False,
                )
                + "\n",
                encoding="utf-8",
            )
            yield {"type": "text_delta", "text": "Heartbeat synthetic cycle"}
            yield {
                "type": "cycle_done",
                "cycle_result": {
                    "trigger": "heartbeat",
                    "action": "responded",
                    "summary": "Heartbeat synthetic cycle",
                    "duration_ms": 100,
                },
            }

        async def fake_run_cycle(
            prompt,
            trigger="manual",
            thread_id="",
            model_config_override=None,
            **kwargs,
        ):
            model_name = getattr(model_config_override, "model", None)
            captured.append(
                {
                    "trigger": trigger,
                    "thread_id": thread_id,
                    "model": model_name,
                    "prompt": prompt,
                }
            )
            return CycleResult(
                trigger=trigger,
                action="responded",
                summary="Cron synthetic cycle",
                duration_ms=50,
            )

        background.run_cycle_streaming = fake_run_cycle_streaming
        background.run_cycle = fake_run_cycle

        async def exercise():
            hb = await dp.run_heartbeat()
            cron = await dp.run_cron_task(
                TASK_NAME,
                TASK_DESCRIPTION,
                command_output=None,
                skills=[],
            )
            return hb, cron

        hb_result, cron_result = asyncio.run(exercise())

        outputs: dict[str, bytes] = {}
        heartbeat_capture = next(c for c in captured if c["trigger"] == "heartbeat")
        cron_capture = next(c for c in captured if c["trigger"] == f"cron:{TASK_NAME}")
        outputs["heartbeat_prompt.txt"] = heartbeat_capture["prompt"].encode("utf-8")
        outputs["cron_prompt.txt"] = cron_capture["prompt"].encode("utf-8")
        outputs["triggers.json"] = (
            json.dumps(
                [
                    {
                        "scenario": "heartbeat",
                        "trigger": heartbeat_capture["trigger"],
                        "thread_id": heartbeat_capture["thread_id"],
                        "model": heartbeat_capture["model"],
                        "action": hb_result.action,
                        "summary": hb_result.summary,
                    },
                    {
                        "scenario": "cron",
                        "trigger": cron_capture["trigger"],
                        "thread_id": cron_capture["thread_id"],
                        "model": cron_capture["model"],
                        "action": cron_result.action,
                        "summary": cron_result.summary,
                    },
                ],
                indent=2,
                ensure_ascii=False,
            )
            + "\n"
        ).encode("utf-8")
        activity_paths = sorted((anima / "activity_log").glob("*.jsonl"))
        outputs["activity.jsonl"] = "".join(
            read_text(path) or "" for path in activity_paths
        ).encode("utf-8")

        state_files = {
            "state/heartbeat_next.json": anima / "state" / "heartbeat_next.json",
            "state/cron_logs/2026-01-02.jsonl": anima / "state/cron_logs/2026-01-02.jsonl",
            "state/current_state.md": anima / "state" / "current_state.md",
        }
        for rel, path in state_files.items():
            text = read_text(path)
            if text is not None:
                outputs[rel] = text.encode("utf-8")

        paths = [
            (str(anima.resolve()), "<ANIMA>"),
            (str((data / "shared").resolve()), "<SHARED>"),
            (str(data.resolve()), "<DATA>"),
            (str(tmp_root), "<TMP>"),
            (str(anima), "<ANIMA>"),
            (str(data / "shared"), "<SHARED>"),
            (str(data), "<DATA>"),
        ]
        text_outputs: dict[str, bytes] = {}
        for rel, raw in outputs.items():
            try:
                text = raw.decode("utf-8")
            except UnicodeDecodeError:
                text_outputs[rel] = raw
                continue
            text_outputs[rel] = normalize_paths(text, paths).encode("utf-8")
        return text_outputs
    finally:
        tmp.cleanup()


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: background_lane.py <fixture-dir>")
    fixture_dir = Path(sys.argv[1]).resolve()
    expected_dir = fixture_dir / EXPECTED
    if any(part == ".." for part in Path(sys.argv[1]).parts):
        raise SystemExit("fixture dir must not contain '..'")

    first = run_scenario()
    second = run_scenario()
    if first != second:
        raise SystemExit(f"two runs differ: {sorted(set(first) ^ set(second))}")
    for rel in sorted(first):
        if first[rel] != second.get(rel):
            raise SystemExit(f"output differs between runs: {rel}")

    expected_dir.mkdir(parents=True, exist_ok=True)
    for rel, data in sorted(first.items()):
        path = expected_dir / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


if __name__ == "__main__":
    main()
