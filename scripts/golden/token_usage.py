#!/usr/bin/env python3
"""Generate golden token-usage / token-budget fixtures with frozen v1 code.

Usage:
  cd <v1 checkout> && PYTHONDONTWRITEBYTECODE=1 ANIMAWORKS_V1_DIR=<v1 checkout> \\
    .venv/bin/python <v2 checkout>/scripts/golden/token_usage.py \\
    <v2 checkout>/tests/fixtures/rt/token_usage

The generator seeds a synthetic anima in a tempdir (never real DATA), logs
entries over two current-month days plus a previous-month day, rebuilds the
monthly total/rollup, exercises `_check_monthly_token_budget` for unlimited /
under / exceeded (twice, proving the notification is once-per-month), copies
only the expected output files into the fixture root and removes the tempdir.
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 12, 20, 10, 0, 0, tzinfo=timezone(timedelta(hours=9)))
NOW = [FIXED]
ANIMA_REL = Path("animas/alice")
EXPECTED_FILES = [
    "animas/alice/token_usage/2026-11-30.jsonl",
    "animas/alice/token_usage/2026-12-19.jsonl",
    "animas/alice/token_usage/2026-12-20.jsonl",
    "animas/alice/token_usage/rollup.json",
    "animas/alice/activity_log/2026-12-20.jsonl",
    "animas/alice/state/token_budget_notifications/2026-12.notified",
    "animas/alice/state/background_notifications/token_budget_exceeded_2026-12.md",
]


def frozen_now_local():
    return NOW[0]


def frozen_now_iso():
    return NOW[0].isoformat()


def install_frozen_time() -> None:
    import core.activity.logger as activity_logger
    import core.agent.cycle as cycle_module
    import core.platform.state_writer as state_writer
    import core.usage.token_usage as token_usage

    token_usage.now_local = frozen_now_local
    token_usage.now_iso = frozen_now_iso
    token_usage.today_local = lambda: NOW[0].date()
    activity_logger.now_local = frozen_now_local
    activity_logger.now_iso = frozen_now_iso
    state_writer.now_local = frozen_now_local
    state_writer.now_iso = frozen_now_iso
    state_writer.today_local = lambda: NOW[0].date()
    cycle_module.now_local = frozen_now_local
    cycle_module.now_iso = frozen_now_iso

    # v1 best-effort exporters are intentionally omitted in Rust and disabled
    # here so no process DATA config is consulted.
    token_usage.TokenUsageLogger._export_event = lambda self, entry: None
    activity_logger.ActivityLogger._export_event = lambda self, entry: None


def result_dict(result) -> dict | None:
    if result is None:
        return None
    return {
        "trigger": result.trigger,
        "action": result.action,
        "stop_kind": result.stop_kind,
        "summary": result.summary,
    }


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: token_usage.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    temp_root = Path(tempfile.mkdtemp(prefix="aw-token-usage-")).resolve()
    try:
        os.environ["ANIMAWORKS_DATA_DIR"] = str(temp_root)
        install_frozen_time()

        from core.activity.logger import ActivityLogger
        from core.agent.cycle import CycleMixin
        from core.usage.token_usage import TokenUsageLogger

        anima = temp_root / ANIMA_REL
        anima.mkdir(parents=True, exist_ok=True)

        logger = TokenUsageLogger(anima)

        def log_at(when: datetime, **kwargs) -> None:
            NOW[0] = when
            logger.log(**kwargs)

        log_at(
            datetime(2026, 12, 19, 9, 15, tzinfo=timezone(timedelta(hours=9))),
            model="openai/mystery-model-x",
            trigger="heartbeat",
            mode="a",
            input_tokens=100,
            output_tokens=20,
            turns=2,
            chains=1,
            duration_ms=50,
        )
        log_at(
            datetime(2026, 12, 20, 8, 30, tzinfo=timezone(timedelta(hours=9))),
            model="codex/gpt-4o",
            trigger="chat",
            mode="c",
            auth="api-key",
            input_tokens=1000,
            output_tokens=200,
            cache_read_tokens=400,
            cache_write_tokens=100,
            turns=4,
            chains=2,
            duration_ms=2000,
        )
        log_at(
            datetime(2026, 12, 20, 9, 45, tzinfo=timezone(timedelta(hours=9))),
            model="claude-sonnet-4-6",
            trigger="heartbeat",
            mode="s",
            input_tokens=1000,
            output_tokens=500,
            cache_read_tokens=200,
            cache_write_tokens=100,
            turns=3,
            duration_ms=1500,
        )
        log_at(
            datetime(2026, 11, 30, 23, 0, tzinfo=timezone(timedelta(hours=9))),
            model="gemini-2.5-flash",
            trigger="cron:nightly",
            mode="s",
            input_tokens=50,
            output_tokens=10,
            turns=1,
            duration_ms=20,
        )
        NOW[0] = FIXED

        results = {
            "read_entries_days_2": logger.read_entries(days=2, target_date=date(2026, 12, 20)),
            "read_entries_days_30": logger.read_entries(days=30, target_date=date(2026, 12, 20)),
            "read_entries_prev_day": logger.read_entries(days=2, target_date=date(2026, 12, 19)),
            "summarize_days_30": logger.summarize(days=30, target_date=date(2026, 12, 20)),
            "monthly_total": logger.monthly_total(FIXED),
        }

        class MinimalCycle:
            def __init__(self) -> None:
                self.anima_dir = anima

            _check_monthly_token_budget = CycleMixin._check_monthly_token_budget
            _write_budget_exceeded_notification = CycleMixin._write_budget_exceeded_notification

        async def run_budget_checks() -> list:
            cycle = MinimalCycle()
            out = []
            for budget in (None, 5000, 1000, 1000):
                result = await cycle._check_monthly_token_budget(
                    trigger="heartbeat",
                    model_config=SimpleNamespace(token_budget_monthly=budget),
                )
                out.append(result_dict(result))
            return out

        results["budget_checks"] = asyncio.run(run_budget_checks())

        expected = root / "expected"
        for rel in EXPECTED_FILES:
            source = temp_root / rel
            target = expected / "files" / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(source.read_bytes())
        results_path = expected / "results.json"
        results_path.parent.mkdir(parents=True, exist_ok=True)
        results_path.write_text(
            json.dumps(results, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
    finally:
        shutil.rmtree(temp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
