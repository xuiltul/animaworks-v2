#!/usr/bin/env python3
"""Generate v1 golden outputs for the full system-prompt facade.

Usage:
    python scripts/golden/system_prompt.py <out-dir>

Runs read-only against the v1 checkout (default /Users/user/dev/animaworks).
Each prompt fixture is copied to a temporary directory so v1 writes never touch
the committed fixture. Time is frozen to 2026-03-15 10:30 JST.
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
from datetime import UTC, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

FIXTURE_ROOT = Path(__file__).resolve().parents[2] / "tests" / "fixtures" / "rt"
V1_DIR = Path(os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks"))

# Avoid touching the real user data directory during module imports.
os.environ["ANIMAWORKS_DATA_DIR"] = str(FIXTURE_ROOT / "prompt_a" / "data")
if str(V1_DIR) not in sys.path:
    sys.path.insert(0, str(V1_DIR))

from core.agent.agent_core import AgentCore  # noqa: E402
from core.agent.priming import PrimingMixin, SystemPromptContext  # noqa: E402
from core.config import invalidate_cache  # noqa: E402
from core.config.models import load_permissions  # noqa: E402
from core.integrations import discover_common_tools, discover_personal_tools  # noqa: E402
from core.memory import MemoryManager  # noqa: E402
from core.memory.priming.result import EventContext  # noqa: E402
from core.time_utils import configure_timezone  # noqa: E402
from core.tooling.permissions import get_permitted_tools  # noqa: E402

TOKYO = ZoneInfo("Asia/Tokyo")
FIXED_LOCAL = datetime(2026, 3, 15, 10, 30, 0, tzinfo=TOKYO)
FIXED_UTC = datetime(2026, 3, 15, 1, 30, 0, tzinfo=UTC)

FIXTURES = {
    "prompt_a": ["mika", "taro"],
    "prompt_c": ["riku", "sora", "kaito"],
}
TRIGGERS = ["chat", "heartbeat", "cron:daily-report", "inbox:boss", "task:t1"]
MODES = ["a", "s", "c"]
CONTEXT_WINDOWS = [200000, 12000]

MESSAGE = "hello"
EVENT_CONTEXT = EventContext(
    sender_profile="Sender is Alice, an external partner manager.",
    pending_tasks="- Follow up with the design review\n- Confirm the deployment window",
    recent_outbound="Replied to Alice about the roadmap and release checklist.",
    pending_human_notifications="Pending human notification: the budget approval is still waiting for a human response.",
)
SHORTTERM_TEXT = "Recent turns discussed the release checklist, pending approval, and design review."


class FixedDateTime(datetime):
    @classmethod
    def now(cls, tz=None):  # noqa: D401
        if tz is None:
            return FIXED_UTC.replace(tzinfo=None)
        return FIXED_UTC.astimezone(tz)


def freeze_time() -> None:
    import core.memory.manager as manager_module
    import core.notification.interactive as interactive_module
    import core.prompt.builder as builder

    configure_timezone("Asia/Tokyo")
    builder.now_local = lambda: FIXED_LOCAL
    manager_module.now_local = lambda: FIXED_LOCAL
    interactive_module.datetime = FixedDateTime


class Stub(PrimingMixin):
    """Minimal AgentCore-compatible host for ``_compose_system_prompt``."""

    def __init__(self, anima_dir: Path, data_dir: Path) -> None:
        self.anima_dir = anima_dir
        self.memory = MemoryManager(anima_dir, read_only=True)
        try:
            permissions = load_permissions(anima_dir)
            self._tool_registry = sorted(get_permitted_tools(permissions))
        except Exception:
            self._tool_registry = []
        try:
            self._personal_tools = {
                **discover_common_tools(data_dir),
                **discover_personal_tools(anima_dir),
            }
        except Exception:
            self._personal_tools = {}


def normalize(text: str, data_dir: Path, original_data_dir: Path) -> str:
    # Longest first: on macOS the temp dir `/var/...` resolves to `/private/var/...`, and
    # replacing the shorter form first would leave `/private<DATA>` (set order varies per run).
    paths = {
        str(data_dir.resolve()),
        str(data_dir),
        str(original_data_dir.resolve()),
        str(original_data_dir),
    }
    for path in sorted(paths, key=len, reverse=True):
        text = text.replace(path, "<DATA>")
    return text


def clear_skill_usage(anima_dir: Path) -> None:
    (anima_dir / "state" / "skill_usage.jsonl").unlink(missing_ok=True)


def build_fixture_goldens(
    fixture_name: str,
    animas: list[str],
    out_dir: Path,
) -> int:
    original_data = FIXTURE_ROOT / fixture_name / "data"
    count = 0
    with tempfile.TemporaryDirectory(prefix=f"sysprompt_{fixture_name}_") as tmp:
        temp_data = Path(tmp).resolve() / "data"
        shutil.copytree(original_data, temp_data)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(temp_data)
        invalidate_cache()

        fixture_out = out_dir / fixture_name
        fixture_out.mkdir(parents=True, exist_ok=True)

        for anima in animas:
            anima_dir = temp_data / "animas" / anima
            clear_skill_usage(anima_dir)
            stub = Stub(anima_dir, temp_data)
            for trigger in TRIGGERS:
                for mode in MODES:
                    for context_window in CONTEXT_WINDOWS:
                        for shortterm_index, shortterm in enumerate(["", SHORTTERM_TEXT]):
                            clear_skill_usage(anima_dir)
                            ctx = SystemPromptContext(
                                event_context=EVENT_CONTEXT,
                                execution_mode=mode,
                                message=MESSAGE,
                                trigger=trigger,
                                context_window=context_window,
                                thread_id="default",
                                shortterm_text=shortterm,
                            )
                            text = stub._compose_system_prompt(ctx)
                            text = normalize(text, temp_data, original_data)
                            name = (
                                f"{anima}__{trigger}__{mode}"
                                f"__cw{context_window}__st{shortterm_index}.txt"
                            )
                            (fixture_out / name).write_text(text, encoding="utf-8")
                            count += 1
    return count


def build_preflight_goldens(out_dir: Path) -> None:
    preflight_dir = out_dir / "preflight"
    preflight_dir.mkdir(parents=True, exist_ok=True)

    nul_system = "system\0prompt\0here"
    nul_prompt = "user\0prompt"
    nul_system_out, nul_prompt_out = asyncio.run(
        PrimingMixin._preflight_size_check(nul_system, nul_prompt)
    )
    (preflight_dir / "nul.json").write_text(
        json.dumps(
            {
                "system_input": nul_system,
                "prompt_input": nul_prompt,
                "system_output": nul_system_out,
                "prompt_output": nul_prompt_out,
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )

    large_system = "S" * 10
    large_prompt = "P" * 1_200_010
    large_system_out, large_prompt_out = asyncio.run(
        PrimingMixin._preflight_size_check(large_system, large_prompt)
    )
    (preflight_dir / "oversized_system.txt").write_text(large_system_out, encoding="utf-8")
    (preflight_dir / "oversized_prompt.txt").write_text(large_prompt_out, encoding="utf-8")

    sender_cases = [
        "message:alice",
        "message:alice:team",
        "message:",
        "chat",
        "heartbeat",
        "inbox:boss",
        "task:t1",
    ]
    rows = []
    for trigger in sender_cases:
        rows.append(
            {
                "prompt": "Sender hint that must be ignored",
                "trigger": trigger,
                "sender": AgentCore._extract_sender("Sender hint that must be ignored", trigger),
            }
        )
    (preflight_dir / "extract_sender.json").write_text(
        json.dumps(rows, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: system_prompt.py <out-dir>")
    out_dir = Path(sys.argv[1])
    out_dir.mkdir(parents=True, exist_ok=True)
    freeze_time()

    total = 0
    for fixture_name, animas in FIXTURES.items():
        total += build_fixture_goldens(fixture_name, animas, out_dir)
    build_preflight_goldens(out_dir)
    print(f"wrote {total} system prompt goldens to {out_dir}")


if __name__ == "__main__":
    main()
