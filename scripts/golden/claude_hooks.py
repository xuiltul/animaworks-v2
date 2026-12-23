#!/usr/bin/env python3
"""Generate golden Claude Mode S hook decisions/texts/activity/frontmatter.

Calls the v1 hook coroutines directly with synthetic payloads under a frozen
clock. Run from the adjacent v1 checkout so `core` and the SDK are importable:

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/chooks/scripts/golden/claude_hooks.py \
    /Users/user/dev/animaworks-v2-feat/chooks/tests/fixtures/rt/claude_hooks

The fixture root contains a pristine `input/` tree and receives
`expected/golden.json`. The working copy lives in a temporary directory inside
the fixture root and is removed before exit, so `input/` stays untouched.
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import tempfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

FIXED = datetime(2026, 4, 5, 6, 7, 8, tzinfo=timezone(timedelta(hours=9)))
FIXED_ISO = FIXED.isoformat()
ROOT_TOKEN = "${ROOT}"

FRONTMATTER_PATHS = [
    "animas/alice/knowledge/note.md",
    "animas/alice/knowledge/other.md",
    "animas/alice/knowledge/plain.txt",
    "animas/alice/knowledge/no_fm.md",
    "animas/alice/knowledge/missing.md",
    "animas/alice/outside.md",
    "shared/public.md",
]


def normalize(value: Any, root: str) -> Any:
    if isinstance(value, str):
        return value.replace(root, ROOT_TOKEN)
    if isinstance(value, list):
        return [normalize(v, root) for v in value]
    if isinstance(value, dict):
        return {k: normalize(v, root) for k, v in value.items()}
    return value


def cli_output(output: Any) -> Any:
    if not isinstance(output, dict):
        return output
    converted = {}
    for key, value in output.items():
        if key == "async_":
            converted["async"] = value
        elif key == "continue_":
            converted["continue"] = value
        else:
            converted[key] = value
    return converted


def session_stats(trigger: str, timeout: int, elapsed: float) -> dict[str, Any]:
    return {
        "trigger": trigger,
        "start_time": time.monotonic() - elapsed,
        "hb_soft_timeout": timeout,
        "hb_soft_warned": False,
        "tool_call_count": 0,
        "system_prompt_tokens": 0,
        "user_prompt_tokens": 0,
        "total_result_bytes": 0,
        "min_trust_seen": 2,
    }


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: claude_hooks.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    input_dir = root / "input"
    expected_dir = root / "expected"
    expected_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix=".work-", dir=root) as tmp:
        work = Path(tmp).resolve()
        shutil.copytree(input_dir, work, dirs_exist_ok=True)
        data = work / "data"
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

        import core.activity.logger as activity_logger
        import core.time_utils as time_utils
        from core.execution.engines.claude import _sdk_hooks
        from core.execution.session.session_context import (
            RuntimeSessionContext,
            runtime_session_scope,
        )
        from core.platform.tasks import _background_tasks

        activity_logger.now_iso = lambda: FIXED_ISO
        activity_logger.now_local = lambda: FIXED
        time_utils.now_iso = lambda: FIXED_ISO
        time_utils.now_local = lambda: FIXED

        # Trust tracking is outside this work package and writes per-session
        # state under the synthetic anima; suppress only its side effect.
        _sdk_hooks.record_session_trust = lambda *args, **kwargs: None

        anima = data / "animas" / "alice"

        cases: list[dict[str, Any]] = []
        hb_sessions: dict[str, dict[str, Any]] = {}

        def add_pre(
            name: str,
            tool_name: str,
            tool_input: dict[str, Any],
            *,
            trigger: str = "chat",
            session_type: str = "chat",
            tool_use_id: str | None = None,
            timeout: int = 300,
            state_group: str | None = None,
            state_elapsed: float = 0.0,
            divergence: str | None = None,
        ) -> None:
            payload: dict[str, Any] = {
                "session_id": "golden-session",
                "hook_event_name": "PreToolUse",
                "tool_name": tool_name,
                "tool_input": tool_input,
            }
            if tool_use_id is not None:
                payload["tool_use_id"] = tool_use_id
            if state_group is not None:
                if state_group not in hb_sessions:
                    hb_sessions[state_group] = session_stats(trigger, timeout, state_elapsed)
                stats = hb_sessions[state_group]
            else:
                stats = session_stats(trigger, timeout, state_elapsed)
            hook = _sdk_hooks._build_pre_tool_hook(
                anima,
                session_stats=stats,
                superuser=False,
                task_cwd=None,
            )
            ctx = RuntimeSessionContext.create(
                session_type=session_type,
                trigger=trigger,
                thread_id="default",
            )

            async def run() -> Any:
                return await hook(payload, tool_use_id, None)

            with runtime_session_scope(ctx):
                out = asyncio.run(run())
            out_cli = cli_output(out)
            cases.append({
                "name": name,
                "mode": "pre",
                "payload": normalize(payload, str(work)),
                "trigger": trigger,
                "session_type": session_type,
                "hb_soft_timeout": timeout,
                "state_group": state_group,
                "state_elapsed": state_elapsed,
                "divergence": divergence,
                "expected_output": normalize(out_cli, str(work)),
            })

        def add_post(
            name: str,
            tool_name: str,
            tool_input: dict[str, Any],
            *,
            tool_use_id: str | None = None,
            trigger: str = "chat",
            session_type: str = "chat",
        ) -> None:
            payload: dict[str, Any] = {
                "session_id": "golden-session",
                "hook_event_name": "PostToolUse",
                "tool_name": tool_name,
                "tool_input": tool_input,
            }
            if tool_use_id is not None:
                payload["tool_use_id"] = tool_use_id
            hook = _sdk_hooks._build_post_tool_hook(anima)
            ctx = RuntimeSessionContext.create(
                session_type=session_type,
                trigger=trigger,
                thread_id="default",
            )

            async def run() -> Any:
                out = await hook(payload, tool_use_id, None)
                pending = [task for task in list(_background_tasks) if not task.done()]
                if pending:
                    await asyncio.gather(*pending, return_exceptions=True)
                return out

            with runtime_session_scope(ctx):
                out = asyncio.run(run())
            out_cli = cli_output(out)
            cases.append({
                "name": name,
                "mode": "post",
                "payload": normalize(payload, str(work)),
                "trigger": trigger,
                "session_type": session_type,
                "hb_soft_timeout": 300,
                "state_group": None,
                "state_elapsed": 0.0,
                "divergence": None,
                "expected_output": normalize(out_cli, str(work)),
            })

        def p(*parts: str) -> str:
            return str(data.joinpath(*parts))

        # ── Guard table: Agent/Task/AgentOutput/TaskOutput ──
        add_pre("agent_deny", "Agent", {"prompt": "x", "description": "d"}, tool_use_id="tu-agent")
        add_pre("task_deny", "Task", {"prompt": "y", "description": "e"}, tool_use_id="tu-task")
        add_pre(
            "task_output_deny",
            "TaskOutput",
            {"task_id": "t1", "block": True},
            tool_use_id="tu-task-output",
        )
        add_pre(
            "agent_output_deny",
            "AgentOutput",
            {"agent_id": "a1"},
            tool_use_id="tu-agent-output",
        )

        # ── Guard table: submit_tasks / mcp__aw__submit_tasks ──
        add_pre(
            "submit_tasks_task_session_denied",
            "mcp__aw__submit_tasks",
            {"tasks": [{"title": "x"}]},
            trigger="task:abc",
            tool_use_id="tu-submit-task",
        )
        add_pre(
            "submit_tasks_chat_unavailable",
            "submit_tasks",
            {"tasks": []},
            trigger="chat",
            tool_use_id="tu-submit-chat",
        )
        add_pre(
            "submit_tasks_background_intercepted",
            "submit_tasks",
            {
                "batch_id": "golden-batch",
                "tasks": [{"task_id": "golden-task-1", "title": "Do", "description": "d"}],
            },
            trigger="background",
            tool_use_id="tu-submit-bg",
            divergence="submit_tasks_intercepted",
        )

        # ── File guards + truncation markers ──
        add_pre(
            "write_protected_denied",
            "Write",
            {"file_path": p("animas", "alice", "IDENTITY.md"), "content": "new"},
            tool_use_id="tu-write-protected",
        )
        add_pre(
            "edit_outside_write_roots_denied",
            "Edit",
            {
                "file_path": "/tmp/animaworks-golden-outside.md",
                "old_string": "a",
                "new_string": "b",
            },
            tool_use_id="tu-edit-outside",
        )
        add_pre(
            "write_truncation_marker_denied",
            "Write",
            {
                "file_path": p("animas", "alice", "knowledge", "note.md"),
                "content": "partial\n[Page: lines 1–10 of 20. Next: offset=10]\n",
            },
            tool_use_id="tu-write-truncation",
        )
        add_pre(
            "edit_truncation_marker_denied",
            "Edit",
            {
                "file_path": p("animas", "alice", "knowledge", "note.md"),
                "old_string": "A" * 250,
                "new_string": "starts [Truncated: showing 1 more]\n",
            },
            tool_use_id="tu-edit-truncation",
        )
        add_pre(
            "write_allowed",
            "Write",
            {
                "file_path": p("animas", "alice", "knowledge", "note.md"),
                "content": "hello",
            },
            tool_use_id="tu-write-ok",
        )
        add_pre(
            "edit_allowed",
            "Edit",
            {
                "file_path": p("animas", "alice", "knowledge", "note.md"),
                "old_string": "old text",
                "new_string": "new text",
            },
            tool_use_id="tu-edit-ok",
        )

        # ── Read/Grep/Glob output guards ──
        note = p("animas", "alice", "knowledge", "note.md")
        add_pre("read_default_limit", "Read", {"file_path": note}, tool_use_id="tu-read-default")
        add_pre(
            "read_explicit_limit",
            "Read",
            {"file_path": note, "offset": 5, "limit": 10},
            tool_use_id="tu-read-explicit",
        )
        add_pre(
            "read_null_limit",
            "Read",
            {"file_path": note, "limit": None},
            tool_use_id="tu-read-null",
        )
        add_pre(
            "read_denied_internal_cache",
            "Read",
            {"file_path": p("animas", "alice", ".codex_home", "auth.json")},
            tool_use_id="tu-read-denied",
        )
        add_pre(
            "read_denied_root",
            "Read",
            {"file_path": "/tmp/animaworks-golden-denied/secret.md"},
            tool_use_id="tu-read-denied-root",
        )
        add_pre(
            "grep_default_head_limit",
            "Grep",
            {"pattern": "needle", "path": p("animas", "alice")},
            tool_use_id="tu-grep-default",
        )
        add_pre(
            "grep_explicit_head_limit",
            "Grep",
            {"pattern": "needle", "head_limit": 5},
            tool_use_id="tu-grep-explicit",
        )
        add_pre(
            "glob_default_head_limit",
            "Glob",
            {"pattern": "*.md"},
            tool_use_id="tu-glob-default",
        )
        add_pre(
            "glob_null_head_limit",
            "Glob",
            {"pattern": "*.md", "head_limit": None},
            tool_use_id="tu-glob-null",
        )

        # ── Bash guard + output wrapper ──
        add_pre(
            "bash_wrapped_allow",
            "Bash",
            {"command": "echo hello", "description": "say hi"},
            tool_use_id="tu-bash-allow",
        )
        add_pre(
            "bash_empty_command_original",
            "Bash",
            {"command": ""},
            tool_use_id="tu-bash-empty",
        )
        add_pre(
            "bash_denied_by_policy",
            "Bash",
            {"command": "docker run nginx"},
            tool_use_id="tu-bash-deny",
        )

        # ── Unmatched tool: generic activity summary/args ──
        add_pre(
            "other_tool_generic_log",
            "WebSearch",
            {"query": "hello", "extra": {"n": 1, "b": True, "s": "it's"}},
            tool_use_id="tu-other",
        )

        # ── Heartbeat soft timeout state + reminder ──
        add_pre(
            "heartbeat_soft_timeout_warn",
            "Read",
            {"file_path": note},
            trigger="heartbeat",
            session_type="heartbeat",
            tool_use_id="tu-hb-warn",
            timeout=300,
            state_group="hb-warn",
            state_elapsed=400.0,
        )
        add_pre(
            "heartbeat_after_warn_continues",
            "WebSearch",
            {"query": "after warn"},
            trigger="heartbeat",
            session_type="heartbeat",
            tool_use_id="tu-hb-after",
            timeout=300,
            state_group="hb-warn",
            state_elapsed=400.0,
        )
        add_pre(
            "heartbeat_timeout_zero_no_warn",
            "WebSearch",
            {"query": "zero timeout"},
            trigger="heartbeat",
            session_type="heartbeat",
            tool_use_id="tu-hb-zero",
            timeout=0,
            state_group="hb-zero",
            state_elapsed=400.0,
        )

        # ── PostToolUse knowledge frontmatter ──
        add_post(
            "post_write_knowledge",
            "Write",
            {"file_path": note, "content": "# Note\n\nBody text\n"},
            tool_use_id="tu-post-write",
        )
        add_post(
            "post_edit_knowledge",
            "Edit",
            {
                "file_path": p("animas", "alice", "knowledge", "other.md"),
                "old_string": "Other body",
                "new_string": "Other body edited",
            },
            tool_use_id="tu-post-edit",
        )
        add_post(
            "post_write_missing_knowledge",
            "Write",
            {
                "file_path": p("animas", "alice", "knowledge", "missing.md"),
                "content": "---\nversion: 1\n---\n\nx\n",
            },
            tool_use_id="tu-post-missing",
        )
        add_post(
            "post_write_no_frontmatter",
            "Write",
            {
                "file_path": p("animas", "alice", "knowledge", "no_fm.md"),
                "content": "# No frontmatter\n\nunchanged\n",
            },
            tool_use_id="tu-post-nofm",
        )
        add_post(
            "post_write_nonknowledge",
            "Write",
            {"file_path": p("shared", "public.md"), "content": "changed\n"},
            tool_use_id="tu-post-nonknowledge",
        )
        add_post(
            "post_edit_nonmd",
            "Edit",
            {
                "file_path": p("animas", "alice", "knowledge", "plain.txt"),
                "old_string": "unchanged",
                "new_string": "changed",
            },
            tool_use_id="tu-post-nonmd",
        )
        add_post(
            "post_bash_ignored",
            "Bash",
            {"command": "echo ignored"},
            tool_use_id="tu-post-bash",
        )

        log_path = anima / "activity_log" / "2026-04-05.jsonl"
        activity: list[Any] = []
        if log_path.exists():
            for line in log_path.read_text(encoding="utf-8").splitlines():
                if line.strip():
                    activity.append(normalize(json.loads(line), str(work)))

        frontmatter: dict[str, str | None] = {}
        for rel in FRONTMATTER_PATHS:
            target = data / rel
            frontmatter[rel] = (
                normalize(target.read_text(encoding="utf-8"), str(work))
                if target.exists()
                else None
            )

        golden = {
            "fixed_iso": FIXED_ISO,
            "cases": cases,
            "activity": activity,
            "frontmatter": frontmatter,
        }
        out_path = expected_dir / "golden.json"
        out_path.write_text(
            json.dumps(golden, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        print(f"wrote {out_path}: {len(cases)} cases, {len(activity)} activity entries")


if __name__ == "__main__":
    main()
