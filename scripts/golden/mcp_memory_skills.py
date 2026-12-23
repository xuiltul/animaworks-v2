#!/usr/bin/env python3
"""Generate golden M2 skill-tool results with a frozen clock.

  cd <v1 checkout> && PYTHONDONTWRITEBYTECODE=1 .venv/bin/python \
    <v2 checkout>/scripts/golden/mcp_memory_skills.py \
    <v2 checkout>/tests/fixtures/rt/mcp_memory_skills
"""
from __future__ import annotations

import json
import os
import re
import shutil
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock

import core.activity.logger as activity_logger
import core.anima.initiatives as initiatives_mod
import core.memory.frontmatter as frontmatter_mod
import core.notification.interactive as interactive_mod
import core.skills.curator as curator_mod
import core.skills.promotion as promotion_mod
import core.skills.promotion_utils as promotion_utils_mod
import core.skills.reference_rewriter as reference_rewriter_mod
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
    "consolidation": {"curator_auto_apply_enabled": False},
    "skills": {
        # Pin the external roots inside DATA: v1's default is ~/.claude/skills and friends,
        # which would make the curator report depend on the machine's HOME.
        "external_roots": [
            {"path": "<DATA>/external/claude-skills", "engine": "claude", "trust_level": "trusted", "enabled": True}
        ],
        "promotion": {
            "success_count_threshold": 3,
            "confidence_threshold": 0.8,
            "failure_count_max": 1,
            "last_used_within_days": 180,
        }
    },
    "animas": {
        "alice": {"supervisor": "boss"},
        "bob": {"supervisor": "alice"},
        "carol": {"supervisor": "boss"},
    },
}

PERMISSIONS = (
    '{"version":1,"file_roots":["/"],"file_roots_denied":['
    '"<DATA>/animas/alice/denied","<DATA>/common_skills/restricted"],'
    '"commands":{"allow_all":true,"allow":[],"deny":[]},'
    '"external_tools":{"allow_all":true},"tool_creation":{"personal":true,"shared":false}}'
)


def skill_text(name: str, description: str, extras: str = "") -> str:
    return (
        "---\n"
        f"name: {name}\n"
        f"description: {description}\n"
        f"{extras}"
        "---\n\n"
        f"# {name}\n\n"
        "Body.\n"
    )


SKILLS = {
    "my-skill": skill_text("my-skill", "'「テスト」スキル'"),
    "proposal-skill": skill_text("proposal-skill", "Proposal pending skill", "use_when:\n- proposal use\n"),
    "legacy-skill": skill_text(
        "legacy-skill",
        "Legacy skill",
        "trigger_phrases:\n- legacy trigger\nuse_when:\n- legacy use\ndomains:\n- legacy\n",
    ),
    "blocked-skill": skill_text("blocked-skill", "Blocked skill"),
    "deleted-skill": skill_text("deleted-skill", "Deleted skill"),
    "lifecycle-skill": skill_text("lifecycle-skill", "Lifecycle skill"),
    "dangerous-skill": skill_text(
        "dangerous-skill",
        "Dangerous skill",
        "trust_level: trusted\nsecurity:\n  verdict: dangerous\n",
    ),
}

PROMOTE_PROCEDURE = (
    "---\n"
    "name: promote-me\n"
    "description: Promote this procedure\n"
    "success_count: 4\n"
    "failure_count: 0\n"
    "confidence: 0.9\n"
    "last_used_at: '2025-12-20T00:00:00+09:00'\n"
    "use_when:\n"
    "- promote procedure\n"
    "trigger_phrases:\n"
    "- promote trigger\n"
    "domains:\n"
    "- ops\n"
    "tags:\n"
    "- deploy\n"
    "risk:\n"
    "  external_send: true\n"
    "---\n\n"
    "# Promote Me\n\n"
    "Steps for promotion.\n"
)

YOUNG_PROCEDURE = (
    "---\n"
    "name: young-procedure\n"
    "description: Too young procedure\n"
    "success_count: 1\n"
    "failure_count: 2\n"
    "confidence: 0.2\n"
    "last_used_at: '2025-06-01T00:00:00+09:00'\n"
    "---\n\n"
    "# Young Procedure\n\n"
    "Young body.\n"
)

BOB_INITIATIVES = (
    '{"ts":"2026-01-01T00:00:00+09:00","op":"open","id":"ini-bob-open",'
    '"objective":"Bob objective","evidence":"heartbeat note",'
    '"trigger":"heartbeat","next_step":"Bob next step"}\n'
)

REFERENCE_CRON = (
    "# Cron\n"
    "\n"
    "skills:\n"
    "- legacy-skill\n"
    "- other-skill\n"
    "\n"
    "skill: legacy-skill\n"
    "\n"
    "skill_name: skills/legacy-skill.md\n"
    "\n"
    'skills: ["legacy-skill", "other-inline"]\n'
    "\n"
    "skill_pointer: deleted-skill\n"
    "\n"
    "notes: keep\n"
)

REFERENCE_GOALS = (
    "# Notes\n"
    "skills:\n"
    "  - legacy-skill\n"
    "  - keep-me\n"
    "skill: 'deleted-skill'\n"
)

REFERENCE_TASKBOARD = {
    "entries": [
        {
            "skill": "legacy-skill",
            "skills": ["deleted-skill", "keep-me"],
            "note": "keep",
        }
    ]
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def write_seed(base: Path) -> None:
    write_json(base / "config.json", CONFIG)
    alice = base / "animas" / "alice"
    bob = base / "animas" / "bob"
    write_json(alice / "status.json", {"company": "acme"})
    write_json(bob / "status.json", {"company": "acme"})
    write_text(alice / "permissions.json", PERMISSIONS)
    for name, text in SKILLS.items():
        write_text(alice / "skills" / name / "SKILL.md", text)
    write_text(alice / "procedures" / "promote-me.md", PROMOTE_PROCEDURE)
    write_text(alice / "procedures" / "young.md", YOUNG_PROCEDURE)
    write_text(alice / "cron.md", REFERENCE_CRON)
    write_text(alice / "goals" / "notes.yaml", REFERENCE_GOALS)
    write_json(alice / "state" / "taskboard.json", REFERENCE_TASKBOARD)
    write_text(bob / "state" / "initiatives.jsonl", BOB_INITIATIVES)
    write_text(base / "common_skills" / "guide" / "SKILL.md", skill_text("guide", "'「共通」スキル'"))
    write_text(base / "common_skills" / "restricted" / "SKILL.md", skill_text("restricted", "Restricted skill"))
    write_text(
        base / "external" / "claude-skills" / "ext-tool" / "SKILL.md",
        skill_text("ext-tool", "External engine skill"),
    )


def copy_with_placeholder(seed: Path, data: Path, actual: str) -> None:
    data.mkdir(parents=True, exist_ok=True)
    for source in sorted(seed.rglob("*")):
        if not source.is_file():
            continue
        target = data / source.relative_to(seed)
        target.parent.mkdir(parents=True, exist_ok=True)
        text = source.read_text(encoding="utf-8")
        target.write_text(text.replace(PLACEHOLDER, actual), encoding="utf-8")


def normalize_snapshot_text(rel: str, text: str, actual: str) -> str:
    text = text.replace(actual, PLACEHOLDER)
    if rel == "run/interaction_map.json":
        text = re.sub(r'"approval_token": "[0-9a-f]{64}"', '"approval_token": "<TOKEN>"', text)
    if rel.endswith("SKILL.md"):
        text = re.sub(r"scanned_at: '[^']+'", "scanned_at: '<SCANNED_AT>'", text)
    return text


def snapshot(data: Path) -> dict[str, str]:
    actual = str(data)
    out: dict[str, str] = {}
    for rel_dir in (
        "animas/alice/activity_log",
        "animas/alice/skills",
        "animas/alice/state",
        "animas/bob/state",
        "common_skills",
    ):
        base = data / rel_dir
        if not base.exists():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file() or path.name.endswith(".lock"):
                continue
            rel = str(path.relative_to(data))
            if rel.startswith("animas/alice/state/skill_ledger"):
                continue
            out[rel] = normalize_snapshot_text(
                rel, path.read_text(encoding="utf-8"), actual
            )
    run_map = data / "run" / "interaction_map.json"
    if run_map.is_file():
        rel = "run/interaction_map.json"
        out[rel] = normalize_snapshot_text(rel, run_map.read_text(encoding="utf-8"), actual)
    return dict(sorted(out.items()))


def set_clock(minute: int) -> None:
    CLOCK["now"] = BASE + timedelta(minutes=minute)


class FakeDatetime(datetime):
    @classmethod
    def now(cls, tz=None):
        now = CLOCK["now"]
        if tz is None:
            return now.replace(tzinfo=None)
        return now.astimezone(tz)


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
    handler_skills.datetime = FakeDatetime
    initiatives_mod.now_iso = now_iso
    initiatives_mod.now_local = now_local
    usage_mod.now_iso = now_iso
    curator_mod.now_iso = now_iso
    promotion_mod.now_iso = now_iso
    promotion_utils_mod.datetime = FakeDatetime
    reference_rewriter_mod.now_iso = now_iso
    interactive_mod.datetime = FakeDatetime
    interactive_mod.secrets.token_urlsafe = lambda n=16: "golden-callback-1"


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


def read_map(data: Path) -> dict:
    path = data / "run" / "interaction_map.json"
    return json.loads(path.read_text(encoding="utf-8"))


def write_map(data: Path, value: dict) -> None:
    write_json(data / "run" / "interaction_map.json", value, indent=2)


def resolve_callback(data: Path, callback_id: str, decision: str, minute: int) -> None:
    set_clock(minute)
    resolved_at = CLOCK["now"].astimezone(timezone.utc).isoformat().replace("+00:00", "Z")
    value = read_map(data)
    entry = value["entries"][callback_id]
    entry["resolved"] = True
    entry["result"] = {
        "callback_id": callback_id,
        "decision": decision,
        "actor": "reviewer",
        "source": "web",
        "text": "",
        "resolved_at": resolved_at,
    }
    write_map(data, value)


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: mcp_memory_skills.py <fixture-root>")
    root = Path(sys.argv[1])
    seed = root / "seed" / "data"
    if root.name != "mcp_memory_skills":
        raise SystemExit("refusing to replace a directory not named mcp_memory_skills")
    if root.exists():
        shutil.rmtree(root)
    seed.mkdir(parents=True, exist_ok=True)
    write_seed(seed)

    with tempfile.TemporaryDirectory(prefix="mcp-memory-skills-") as temp:
        temp_root = Path(temp).resolve()
        data = temp_root / "data"
        copy_with_placeholder(seed, data, str(data))
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        install_clock_patches()
        handler = make_handler(data)
        results: dict[str, object] = {}

        def call(name: str, minute: int, args: dict) -> str:
            set_clock(minute)
            handler.set_active_session_type("chat")
            result = handler.handle(name, args)
            return normalize_result(result, data)

        results["create_skill_success"] = call(
            "create_skill",
            0,
            {
                "skill_name": "new-skill",
                "description": "デモ用スキル",
                "body": "# New Skill\n\nDo new things.\n",
                "location": "personal",
                "category": "demo",
                "use_when": ["when testing"],
                "trigger_phrases": ["new skill"],
                "domains": ["demo"],
                "allowed_tools": ["read_memory_file", "write_memory_file"],
                "references": [{"filename": "ref.md", "content": "# Ref\n"}],
                "templates": [{"filename": "tpl.txt", "content": "template\n"}],
                "source_origin": "test-origin",
            },
        )
        results["create_skill_invalid_name"] = call(
            "create_skill", 1, {"skill_name": "   ", "description": "d", "body": "b"}
        )
        results["create_skill_invalid_path"] = call(
            "create_skill", 2, {"skill_name": "bad/name", "description": "d", "body": "b"}
        )
        results["create_skill_invalid_location"] = call(
            "create_skill",
            3,
            {"skill_name": "x", "location": "shared", "description": "d", "body": "b"},
        )
        results["create_skill_missing_description"] = call(
            "create_skill", 4, {"skill_name": "x", "body": "b"}
        )
        results["create_skill_missing_body"] = call(
            "create_skill", 5, {"skill_name": "x", "description": "d"}
        )
        results["create_skill_read_before_write"] = call(
            "create_skill",
            6,
            {"skill_name": "my-skill", "description": "d", "body": "b"},
        )
        results["create_skill_common"] = call(
            "create_skill",
            7,
            {
                "skill_name": "common-new",
                "location": "common",
                "description": "共通スキル",
                "body": "# Common New\n\nShared body.\n",
                "use_when": ["shared use"],
            },
        )
        results["write_shared_skill_denied"] = call(
            "write_memory_file",
            8,
            {
                "path": "common_skills/restricted/SKILL.md",
                "content": "# Changed\n",
                "mode": "overwrite",
            },
        )
        results["archive_proposed"] = call(
            "archive_skill",
            9,
            {"skill_name": "proposal-skill", "reason": "pending cleanup"},
        )
        results["archive_proposed_duplicate"] = call(
            "archive_skill",
            10,
            {"skill_name": "proposal-skill", "reason": "pending cleanup again"},
        )
        results["block_skill"] = call(
            "block_skill",
            11,
            {"skill_name": "blocked-skill", "reason": "unsafe"},
        )

        # Enable auto-apply so the rest exercise actual lifecycle transitions.
        time.sleep(0.05)
        config_path = data / "config.json"
        current = json.loads(config_path.read_text(encoding="utf-8"))
        current["consolidation"]["curator_auto_apply_enabled"] = True
        write_json(config_path, current, indent=2)

        results["archive_applied"] = call(
            "archive_skill",
            12,
            {"skill_name": "legacy-skill", "reason": "legacy cleanup"},
        )
        results["restore_applied"] = call(
            "restore_skill",
            13,
            {"skill_name": "legacy-skill", "reason": "needed again"},
        )
        results["unblock_applied"] = call(
            "unblock_skill",
            14,
            {"skill_name": "blocked-skill", "reason": "fixed"},
        )
        results["delete_applied"] = call(
            "delete_skill",
            15,
            {"skill_name": "deleted-skill", "reason": "obsolete", "absorbed_into": "legacy-skill"},
        )
        results["set_lifecycle"] = call(
            "set_skill_lifecycle",
            16,
            {"skill_name": "lifecycle-skill", "state": "stale", "reason": "old"},
        )
        results["set_lifecycle_missing_state"] = call(
            "set_skill_lifecycle", 17, {"skill_name": "lifecycle-skill", "reason": "old"}
        )
        results["restore_dangerous_refused"] = call(
            "restore_skill", 18, {"skill_name": "dangerous-skill", "reason": "try"}
        )
        results["promotion_draft"] = call(
            "promote_procedure_to_skill",
            19,
            {
                "action": "draft",
                "path": "procedures/promote-me.md",
                "skill_name": "Promote Me!",
                "description": "Promoted override",
                "use_when": ["override use"],
                "domains": ["override-domain"],
                "risk": {"credential": True},
            },
        )
        results["promotion_draft_missing_path"] = call(
            "promote_procedure_to_skill", 20, {"action": "draft"}
        )
        results["promotion_draft_ineligible"] = call(
            "promote_procedure_to_skill",
            21,
            {"action": "draft", "path": "procedures/young.md"},
        )
        results["promotion_unsupported_action"] = call(
            "promote_procedure_to_skill", 22, {"action": "bogus"}
        )
        resolve_callback(data, "golden-callback-1", "reject", 23)
        results["promotion_approve_rejected"] = call(
            "promote_procedure_to_skill",
            23,
            {
                "action": "approve",
                "skill_name": "promote-me",
                "approval_callback_id": "golden-callback-1",
            },
        )
        resolve_callback(data, "golden-callback-1", "approve", 24)
        results["promotion_approve"] = call(
            "promote_procedure_to_skill",
            24,
            {
                "action": "approve",
                "skill_name": "promote-me",
                "approval_callback_id": "golden-callback-1",
            },
        )
        results["promotion_approve_missing_skill"] = call(
            "promote_procedure_to_skill",
            25,
            {"action": "approve", "approval_callback_id": "golden-callback-1"},
        )
        results["promotion_approve_missing_callback"] = call(
            "promote_procedure_to_skill",
            26,
            {"action": "approve", "skill_name": "promote-me"},
        )
        results["promotion_approve_unresolved"] = call(
            "promote_procedure_to_skill",
            27,
            {
                "action": "approve",
                "skill_name": "promote-me",
                "approval_callback_id": "golden-callback-999",
            },
        )
        results["promotion_draft_duplicate"] = call(
            "promote_procedure_to_skill",
            28,
            {"action": "draft", "path": "procedures/promote-me.md"},
        )
        results["review_initiative_open"] = call(
            "review_initiative",
            29,
            {
                "anima": "bob",
                "initiative_id": "ini-bob-open",
                "verdict": "accepted",
                "note": "looks good",
            },
        )
        results["review_initiative_missing"] = call(
            "review_initiative",
            30,
            {
                "anima": "bob",
                "initiative_id": "ini-bob-missing",
                "verdict": "ignored",
            },
        )
        results["review_initiative_self"] = call(
            "review_initiative",
            31,
            {
                "anima": "alice",
                "initiative_id": "ini-bob-open",
                "verdict": "accepted",
            },
        )
        results["review_initiative_not_subordinate"] = call(
            "review_initiative",
            32,
            {
                "anima": "carol",
                "initiative_id": "ini-bob-open",
                "verdict": "accepted",
            },
        )
        results["review_initiative_invalid_verdict"] = call(
            "review_initiative",
            33,
            {
                "anima": "bob",
                "initiative_id": "ini-bob-open",
                "verdict": "maybe",
            },
        )
        results["curate_skills"] = call("curate_skills", 34, {})

        write_json(root / "expected.json", results, indent=2)
        write_json(root / "snapshot.json", snapshot(data), indent=2)
        print(f"wrote {len(results)} results to {root}")


if __name__ == "__main__":
    main()
