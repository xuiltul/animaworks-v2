#!/usr/bin/env python3
"""Generate golden M1 memory tool results with a frozen clock.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/mmem/scripts/golden/mcp_memory.py \
    /Users/user/dev/animaworks-v2-feat/mmem/tests/fixtures/rt/mcp_memory
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.anima.initiatives as initiatives_mod
import core.memory.frontmatter as frontmatter_mod
import core.skills.usage as usage_mod
import core.time_utils as time_utils
from core.execution.session.session_context import RuntimeSessionContext
from core.memory import MemoryManager
from core.tooling import handler_heartbeat, handler_memory, handler_skills
from core.tooling.handler import ToolHandler

BASE = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
PLACEHOLDER = "<DATA>"

CONFIG = {
    "locale": "ja",
    "heartbeat": {"interval_minutes": 30, "min_next_wake_minutes": 20},
    "skills": {
        "external_roots": [
            {
                "engine": "claude",
                "path": f"{PLACEHOLDER}/external_skill_root",
                "enabled": True,
            }
        ]
    },
    "animas": {"alice": {"supervisor": "boss"}},
}

PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"file_roots_denied":["'
    + PLACEHOLDER
    + '/animas/alice/denied"],"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)

SKILL_TEXT = (
    "---\n"
    "name: my-skill\n"
    "description: '「テスト」スキル'\n"
    "---\n\n"
    "# My Skill\n\n"
    "Do the thing.\n"
)

EXTERNAL_SKILL_TEXT = (
    "---\n"
    "name: ext-skill\n"
    "description: '「外部」スキル'\n"
    "---\n\n"
    "# External Skill\n\n"
    "External body.\n"
)

COMMON_SKILL_TEXT = (
    "---\n"
    "name: guide\n"
    "description: '「共通」スキル'\n"
    "---\n\n"
    "# Common Guide Skill\n"
)

TOPIC_TEXT = (
    "---\n"
    "confidence: 0.5\n"
    "created_at: '2026-01-01T00:00:00+09:00'\n"
    "updated_at: '2026-01-01T00:00:00+09:00'\n"
    "tags:\n"
    "- memory\n"
    "title: Topic\n"
    "---\n\n"
    "# Topic\n\n"
    "Alpha line one.\n"
    "Beta line two.\n"
)

PROCEDURE_TEXT = (
    "---\n"
    "confidence: 0.6666666666666666\n"
    "created_at: '2026-01-01T00:00:00+09:00'\n"
    "description: Deploy procedure\n"
    "failure_count: 1\n"
    "success_count: 2\n"
    "updated_at: '2026-01-01T00:00:00+09:00'\n"
    "---\n\n"
    "# Deploy\n\n"
    "Steps for deploy.\n"
)

INITIATIVES_TEXT = (
    '{"ts":"2026-01-01T00:00:00+09:00","op":"open","id":"ini-0101-abcd",'
    '"objective":"Prepare launch checklist","evidence":"heartbeat note",'
    '"trigger":"heartbeat","next_step":"Draft checklist"}\n'
)


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def write_seed(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    alice = base / "animas" / "alice"
    write_json(alice / "status.json", {"company": "acme"})
    write_text(alice / "permissions.json", PERMISSIONS)
    write_text(alice / "knowledge" / "topic.md", TOPIC_TEXT)
    write_text(alice / "knowledge" / "unread.md", "# Unread\n\nExisting unread content.\n")
    write_text(
        alice / "knowledge" / "project_alpha_notes.md",
        "# Project Alpha Notes\n\nExisting notes.\n",
    )
    write_text(alice / "knowledge" / "large.md", ("0123456789" * 5000) + "\n")
    write_text(
        alice / "knowledge" / "outcome-note.md",
        "---\n"
        "confidence: 1.0\n"
        "created_at: '2026-01-01T00:00:00+09:00'\n"
        "failure_count: 0\n"
        "success_count: 1\n"
        "updated_at: '2026-01-01T00:00:00+09:00'\n"
        "---\n\n"
        "# Outcome Note\n\n"
        "Outcome body.\n",
    )
    write_text(alice / "denied" / "secret.md", "# Secret\n\nDenied content.\n")
    write_text(alice / "procedures" / "deploy.md", PROCEDURE_TEXT)
    write_text(alice / "skills" / "my-skill" / "SKILL.md", SKILL_TEXT)
    write_text(alice / "state" / "initiatives.jsonl", INITIATIVES_TEXT)
    write_text(base / "common_knowledge" / "shared-guide.md", "# Shared Guide\n\nShared body.\n")
    write_text(base / "common_skills" / "guide" / "SKILL.md", COMMON_SKILL_TEXT)
    write_text(base / "reference" / "readme.md", "# Reference\n\nRead-only body.\n")
    write_text(
        base / "companies" / "acme" / "knowledge" / "company-guide.md",
        "# Company Guide\n\nCompany body.\n",
    )
    write_text(base / "external_skill_root" / "ext-skill" / "SKILL.md", EXTERNAL_SKILL_TEXT)


def copy_with_placeholder(seed: Path, data: Path, actual: str) -> None:
    data.mkdir(parents=True, exist_ok=True)
    for source in sorted(seed.rglob("*")):
        if not source.is_file():
            continue
        target = data / source.relative_to(seed)
        target.parent.mkdir(parents=True, exist_ok=True)
        text = source.read_text(encoding="utf-8")
        target.write_text(text.replace(PLACEHOLDER, actual), encoding="utf-8")


def snapshot(data: Path) -> dict[str, str]:
    actual = str(data)
    out: dict[str, str] = {}
    for rel_dir in (
        "animas/alice/activity_log",
        "animas/alice/knowledge",
        "animas/alice/procedures",
        "animas/alice/episodes",
        "animas/alice/archive",
        "common_knowledge",
    ):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if path.is_file() and not path.name.endswith(".lock"):
                out[str(path.relative_to(data))] = path.read_text(encoding="utf-8").replace(
                    actual, PLACEHOLDER
                )
    for rel_file in (
        "animas/alice/state/heartbeat_done.json",
        "animas/alice/state/initiatives.jsonl",
        "animas/alice/state/skill_usage.jsonl",
    ):
        path = data / rel_file
        if path.is_file():
            out[rel_file] = path.read_text(encoding="utf-8").replace(actual, PLACEHOLDER)
    return dict(sorted(out.items()))


def set_clock(minute: int) -> None:
    CLOCK["now"] = BASE + timedelta(minutes=minute)


def install_clock_patches() -> None:
    now_local = lambda: CLOCK["now"]
    now_iso = lambda: CLOCK["now"].isoformat()
    time_utils.now_local = now_local
    time_utils.now_iso = now_iso
    activity_logger.now_iso = now_iso
    activity_logger.now_local = now_local
    frontmatter_mod.now_iso = now_iso
    handler_heartbeat.now_iso = now_iso
    handler_skills.now_iso = now_iso
    handler_skills.now_local = now_local
    initiatives_mod.now_iso = now_iso
    initiatives_mod.now_local = now_local
    usage_mod.now_iso = now_iso


def make_handler(data: Path) -> ToolHandler:
    anima_dir = data / "animas" / "alice"
    handler = ToolHandler(
        anima_dir=anima_dir,
        memory=MemoryManager(anima_dir),
        messenger=MagicMock(),
        tool_registry=[],
    )
    ctx = RuntimeSessionContext(
        request_id="req-1",
        session_type="chat",
        thread_id="default",
        trigger="",
        tool_session_id="toolsess1",
        origin="",
        origin_chain=(),
    )
    handler.bind_runtime_session(ctx)
    handler.set_active_session_type("chat")
    handler._session_id = "toolsess1"
    handler._log_tool_activity = lambda *args, **kwargs: None
    handler._log_tool_result_activity = lambda *args, **kwargs: None
    return handler


def normalize_result(text: str, data: Path) -> str:
    return text.replace(str(data), PLACEHOLDER)


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_memory.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed" / "data"
    if root.exists():
        shutil.rmtree(root)
    seed.mkdir(parents=True, exist_ok=True)
    write_seed(seed)

    with tempfile.TemporaryDirectory(prefix="mcp-memory-") as temp:
        # Resolve the temp dir (/var -> /private/var on macOS) so v1's resolved paths
        # normalise to <DATA> too.
        temp_root = Path(temp).resolve()
        data = temp_root / "data"
        copy_with_placeholder(seed, data, str(data))
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        install_clock_patches()
        handler = make_handler(data)
        results: dict[str, object] = {}

        def call(name: str, minute: int, args: dict, heartbeat: bool = False) -> str:
            set_clock(minute)
            if heartbeat:
                handler.set_active_session_type("heartbeat")
            else:
                handler.set_active_session_type("chat")
            result = handler.handle(name, args)
            return normalize_result(result, data)

        results["read_topic"] = call("read_memory_file", 0, {"path": "knowledge/topic.md"})
        results["read_common_guide"] = call(
            "read_memory_file", 1, {"path": "common_knowledge/shared-guide.md"}
        )
        results["read_company_guide"] = call(
            "read_memory_file",
            2,
            {"path": "companies/acme/knowledge/company-guide.md"},
        )
        results["read_external_skill"] = call(
            "read_memory_file", 3, {"path": "external/claude/ext-skill/SKILL.md"}
        )
        results["read_reference"] = call(
            "read_memory_file", 4, {"path": "reference/readme.md"}
        )
        results["read_denied"] = call(
            "read_memory_file", 5, {"path": "denied/secret.md"}
        )
        results["read_oversize"] = call(
            "read_memory_file", 6, {"path": "knowledge/large.md"}
        )
        results["read_offset_past_end"] = call(
            "read_memory_file", 7, {"path": "knowledge/topic.md", "offset": 100}
        )
        results["read_missing"] = call(
            "read_memory_file", 8, {"path": "knowledge/missing.md"}
        )
        results["read_personal_skill"] = call(
            "read_memory_file", 9, {"path": "skills/my-skill/SKILL.md"}
        )
        results["read_common_skill"] = call(
            "read_memory_file", 10, {"path": "common_skills/guide/SKILL.md"}
        )
        results["report_skill_success"] = call(
            "report_procedure_outcome",
            11,
            {
                "path": "skills/my-skill/SKILL.md",
                "success": True,
                "notes": "worked well",
            },
        )
        results["report_procedure_success"] = call(
            "report_procedure_outcome",
            12,
            {
                "path": "procedures/deploy.md",
                "success": True,
                "notes": "deployed cleanly",
            },
        )
        results["report_procedure_missing"] = call(
            "report_procedure_outcome",
            13,
            {"path": "procedures/missing.md", "success": False},
        )
        results["report_knowledge_success"] = call(
            "report_knowledge_outcome",
            14,
            {
                "path": "knowledge/topic.md",
                "success": True,
                "notes": "useful knowledge",
            },
        )
        results["report_knowledge_missing"] = call(
            "report_knowledge_outcome",
            15,
            {"path": "knowledge/missing.md", "success": False},
        )
        results["write_new_knowledge"] = call(
            "write_memory_file",
            16,
            {
                "path": "knowledge/project_alpha_plan.md",
                "content": "# Plan\n\nSteps for project alpha plan.\n",
                "mode": "overwrite",
            },
        )
        results["write_topic_overwrite"] = call(
            "write_memory_file",
            17,
            {
                "path": "knowledge/topic.md",
                "content": "# Topic Updated\n\nFresh body.\n",
                "mode": "overwrite",
            },
        )
        results["write_topic_append"] = call(
            "write_memory_file",
            18,
            {
                "path": "knowledge/topic.md",
                "content": "Appended line.\n",
                "mode": "append",
            },
        )
        results["write_new_procedure"] = call(
            "write_memory_file",
            19,
            {
                "path": "procedures/new-runbook.md",
                "content": "# New Runbook\n\n1. First step.\n",
                "mode": "overwrite",
            },
        )
        results["write_new_episode"] = call(
            "write_memory_file",
            20,
            {
                "path": "episodes/2026-01-02_run.md",
                "content": "# Episode\n\nRecorded.\n",
                "mode": "overwrite",
            },
        )
        results["write_common_append"] = call(
            "write_memory_file",
            21,
            {
                "path": "common_knowledge/shared-guide.md",
                "content": "Shared append.\n",
                "mode": "append",
            },
        )
        results["write_protected"] = call(
            "write_memory_file",
            22,
            {"path": "permissions.json", "content": "{}", "mode": "overwrite"},
        )
        results["write_read_before_write"] = call(
            "write_memory_file",
            23,
            {
                "path": "knowledge/unread.md",
                "content": "# Overwritten\n",
                "mode": "overwrite",
            },
        )
        results["archive_success"] = call(
            "archive_memory_file",
            24,
            {"path": "knowledge/project_alpha_notes.md", "reason": "superseded"},
        )
        results["archive_missing"] = call(
            "archive_memory_file",
            25,
            {"path": "knowledge/missing.md", "reason": "cleanup"},
        )
        results["read_outcome_note"] = call(
            "read_memory_file", 29, {"path": "knowledge/outcome-note.md"}
        )
        results["report_knowledge_failure"] = call(
            "report_knowledge_outcome",
            30,
            {
                "path": "knowledge/outcome-note.md",
                "success": False,
                "notes": "not useful",
            },
        )
        results["heartbeat_not_session"] = call(
            "heartbeat_done", 31, {"outcome": "none", "step": "rest"}
        )
        results["heartbeat_followup"] = call(
            "heartbeat_done",
            32,
            {
                "outcome": "followup",
                "step": "午前の確認",
                "artifacts": ["daily-report.md", "daily-report.md", "notes.txt"],
                "output_kind": "notify",
                "empty_steps": [2, 2, 9, "3"],
                "next_wake_minutes": 10,
                "wake_reason": "確認が必要",
            },
            heartbeat=True,
        )
        results["heartbeat_initiative"] = call(
            "heartbeat_done",
            33,
            {
                "outcome": "initiative",
                "step": "チェック完了",
                "artifacts": ["artifacts/plan.md"],
                "initiative_id": "ini-0101-abcd",
                "next_step": "Review checklist",
                "initiative_state": "done",
                "empty_steps": [1, 4, 4],
                "next_wake_minutes": 120,
                "wake_reason": "launch ready",
            },
            heartbeat=True,
        )

        write_json(root / "expected.json", results)
        write_json(root / "snapshot.json", snapshot(data))


if __name__ == "__main__":
    main()
