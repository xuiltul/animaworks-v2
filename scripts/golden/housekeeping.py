#!/usr/bin/env python3
"""Generate S2a housekeeping golden fixtures with v1 code.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/sysjobs/scripts/golden/housekeeping.py \
    /Users/user/dev/animaworks-v2-feat/sysjobs/tests/fixtures/rt/system/housekeeping

The spec describes a synthetic tree relative to real "now":
  - `{D-4}` renders the ISO date today-4 in paths/content/targets.
  - `{C-4}` renders the compact YYYYMMDD date today-4.
  - `age_hours` sets mtime/utime to now - age_hours.
  - `size` creates a sparse file of that byte length.
The golden result dict and sorted surviving file/symlink list normalize dates
back to `{D+n}` / `{C+n}` tokens so the Rust test can rebuild the tree relative
to its own clock.
"""
from __future__ import annotations

import asyncio
import json
import os
import re
import sys
import tempfile
from datetime import date, timedelta
from pathlib import Path

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

from core.memory.maintenance import housekeeping  # noqa: E402
from core.time_utils import now_local, today_local  # noqa: E402

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]
TOKEN_RE = re.compile(r"\{([DC])([+-]\d+)\}")
ISO_DATE_RE = re.compile(r"\d{4}-\d{2}-\d{2}")
COMPACT_DATE_RE = re.compile(r"(?<!\d)(\d{8})(?!\d)")

S2A_RULES = [
    "prompt_logs",
    "daemon_log",
    "anima_logs",
    "frontend_logs",
    "cron_logs",
    "shortterm",
    "curator_reports",
    "task_results",
    "runtime_tmp",
    "backup_dirs",
    "codex_execution_logs",
]

S2B_RULES = [
    "codex_sessions",
    "codex_tmp",
    "anima_scratch",
    "shared_worktrees",
    "anima_runtime_artifacts",
    "taskboard_stale",
    "suppressed_messages",
    "sdk_bash_injection",
    "archive_superseded",
    "archive_versions",
    "shared_inbox",
]

ALL_RULES = S2A_RULES + S2B_RULES


def render_token(kind: str, offset: int, today: date) -> str:
    day = today + timedelta(days=offset)
    return day.isoformat() if kind == "D" else day.strftime("%Y%m%d")


def render_text(text: str, today: date) -> str:
    return TOKEN_RE.sub(
        lambda match: render_token(
            match.group(1), int(match.group(2)), today
        ),
        text,
    )


def offset_token(kind: str, offset: int) -> str:
    return f"{{{kind}+{offset}}}" if offset >= 0 else f"{{{kind}{offset}}}"


def normalize_path(path: str, today: date) -> str:
    def replace_iso(match: re.Match[str]) -> str:
        parsed = date.fromisoformat(match.group(0))
        offset = (parsed - today).days
        if abs(offset) <= 3650:
            return offset_token("D", offset)
        return match.group(0)

    def replace_compact(match: re.Match[str]) -> str:
        raw = match.group(1)
        try:
            parsed = date(int(raw[0:4]), int(raw[4:6]), int(raw[6:8]))
        except ValueError:
            return raw
        offset = (parsed - today).days
        if abs(offset) <= 3650:
            return offset_token("C", offset)
        return raw

    text = ISO_DATE_RE.sub(replace_iso, path)
    text = COMPACT_DATE_RE.sub(replace_compact, text)
    return text


def _spec_entries() -> list[dict]:
    entries: list[dict] = []

    def add(path: str, **kw) -> None:
        entries.append({"path": path, **kw})

    # prompt_logs
    add("animas/alpha/prompt_logs/{D-5}.jsonl", age_hours=120, size=10)
    add("animas/alpha/prompt_logs/{D-1}.jsonl", age_hours=24, size=11)
    add("animas/alpha/prompt_logs/{D-5}.txt", age_hours=120, size=12)
    add("animas/beta/prompt_logs/{D-4}.jsonl", age_hours=96, size=13)
    add("animas/beta/prompt_logs/{D-3}.jsonl", age_hours=72, size=14)

    # daemon_log
    daemon_size = 52 * 1024 * 1024
    add("logs/server-daemon.log", age_hours=1, size=daemon_size)
    add("logs/server-daemon.log.1", age_hours=48, size=100)
    add("logs/server-daemon.log.3", age_hours=48, size=20)
    add("logs/server-daemon.log.5", age_hours=48, size=21)
    add("logs/server-daemon.log.6", age_hours=48, size=22)

    # anima_logs
    add("logs/animas/alpha/current.log", kind="symlink", target="{D-5}.log")
    add("logs/animas/alpha/{D-5}.log", age_hours=1, size=100)
    add("logs/animas/alpha/stderr.log", age_hours=1000, size=90)
    add("logs/animas/alpha/{D-40}.log", age_hours=1, size=10)
    add("logs/animas/alpha/old_mtime.log", age_hours=960, size=20)
    add("logs/animas/alpha/new.log", age_hours=1, size=30)
    add("logs/animas/beta/current.log", content="{D-5}.log\n", age_hours=1)
    add("logs/animas/beta/{D-5}.log", age_hours=1, size=10)
    add("logs/animas/beta/oldbig.log", age_hours=2, size=150 * 1024 * 1024)
    add("logs/animas/beta/newbig.log", age_hours=1, size=60 * 1024 * 1024)

    # frontend_logs
    add("logs/frontend/frontend.jsonl", age_hours=1, size=1000)
    add("logs/frontend/frontend.jsonl.{C-1}", age_hours=1000, size=101)
    add("logs/frontend/{C-2}.jsonl", age_hours=1000, size=102)
    add("logs/frontend/frontend.jsonl.{C-3}", age_hours=1000, size=103)
    add("logs/frontend/{C-4}.jsonl", age_hours=1000, size=104)
    add("logs/frontend/frontend.jsonl.{C-5}", age_hours=1000, size=105)
    add("logs/frontend/{C-6}.jsonl", age_hours=1000, size=106)
    add("logs/frontend/frontend.jsonl.{C-7}", age_hours=1000, size=107)
    add("logs/frontend/{C-8}.jsonl", age_hours=1000, size=108)
    add("logs/frontend/frontend.jsonl.{C-9}", age_hours=1000, size=109)
    add("logs/frontend/garbage.log", age_hours=1000, size=50)
    add("logs/frontend/frontend.jsonl.notes", age_hours=1000, size=51)

    # cron_logs
    add("animas/alpha/state/cron_logs/{D-15}.jsonl", age_hours=1, size=10)
    add("animas/alpha/state/cron_logs/{D-14}.jsonl", age_hours=1000, size=11)
    add("animas/alpha/state/cron_logs/{D-1}.jsonl", age_hours=1000, size=12)
    add("animas/alpha/state/cron_logs/zzz.jsonl", age_hours=1000, size=13)
    add("animas/beta/state/cron_logs/{D-20}.jsonl", age_hours=1, size=14)

    # curator_reports
    add("animas/alpha/state/skill_curator/report-{D-31}.json", age_hours=1, size=20)
    add("animas/alpha/state/skill_curator/report-{D-30}.json", age_hours=1000, size=21)
    add("animas/alpha/state/skill_curator/report-{D-29}.json", age_hours=1000, size=22)
    add("animas/beta/state/skill_curator/report-{D-40}.json", age_hours=1, size=23)
    add("animas/beta/state/skill_curator/other-{D-40}.json", age_hours=1000, size=24)

    # task_results
    add("animas/alpha/state/task_results/old.md", age_hours=192, size=20)
    add("animas/alpha/state/task_results/new.md", age_hours=144, size=21)
    add("animas/alpha/state/task_results/old.txt", age_hours=1000, size=22)
    add("animas/beta/state/task_results/ancient.md", age_hours=200, size=23)
    add("animas/beta/state/task_results/recent.md", age_hours=24, size=24)

    # shortterm
    add("animas/alpha/shortterm/chat/thread_old/old.jsonl", age_hours=240, size=15)
    add("animas/alpha/shortterm/chat/thread_session/session_state.json",
        content='{"original_prompt": " do this ", "accumulated_response": "did it", "notes": "note"}',
        age_hours=240)
    add("animas/alpha/shortterm/chat/thread_session/keep.txt", age_hours=24, size=16)
    add("animas/alpha/shortterm/chat/thread_empty/session_state.json",
        content="{}", age_hours=240)
    add("animas/alpha/shortterm/chat/thread_protected/current_session_1.json",
        age_hours=24, size=17)
    add("animas/alpha/shortterm/chat/thread_protected/old.json", age_hours=240, size=18)
    add("animas/alpha/shortterm/chat/archive/old_arch.json", age_hours=744, size=19)
    add("animas/alpha/shortterm/chat/archive/new_arch.json", age_hours=696, size=20)
    add("animas/alpha/shortterm/chat/thread_arch/archive/old_inner.json",
        age_hours=744, size=21)
    add("animas/alpha/shortterm/chat/thread_arch/archive/new_inner.json",
        age_hours=696, size=22)
    add("animas/alpha/shortterm/heartbeat/old.json", age_hours=240, size=23)
    add("animas/alpha/shortterm/heartbeat/new.json", age_hours=24, size=24)
    add("animas/alpha/shortterm/heartbeat/streaming_journal.jsonl",
        age_hours=240, size=25)
    add("animas/alpha/shortterm/cron/old.json", age_hours=240, size=26)
    add("animas/alpha/shortterm/cron/new.json", age_hours=24, size=27)
    add("animas/alpha/shortterm/inbox/old.json", age_hours=240, size=28)
    add("animas/alpha/shortterm/inbox/new.json", age_hours=24, size=29)
    add("animas/alpha/shortterm/task/old.json", age_hours=240, size=30)
    add("animas/alpha/shortterm/task/new.json", age_hours=24, size=31)
    add("animas/beta/shortterm/chat/t1/session_state.json",
        content="not json", age_hours=240)
    add("animas/beta/shortterm/chat/t2/session_state.json",
        content="{}", age_hours=24)
    add("animas/beta/shortterm/chat/t3/keep.json", age_hours=24, size=32)

    # runtime_tmp
    add("tmp/old_file.tmp", age_hours=360, size=10)
    add("tmp/new_file.tmp", age_hours=24, size=20)
    add("tmp/.hidden_old", age_hours=480, size=30)
    add("tmp/link", kind="symlink", target="new_file.tmp")
    add("tmp/old_dir", kind="dir", age_hours=360)
    add("tmp/old_dir/sub", kind="dir", age_hours=360)
    add("tmp/old_dir/sub/file", age_hours=360, size=40)
    add("tmp/empty_old_dir", kind="dir", age_hours=480)
    add("tmp/dir_with_new", kind="dir", age_hours=240)
    add("tmp/dir_with_new/file", age_hours=480, size=50)
    add("tmp/dir_old_child_new", kind="dir", age_hours=360)
    add("tmp/dir_old_child_new/file", age_hours=240, size=60)
    add("tmp/attachments", kind="dir", age_hours=480)
    add("tmp/attachments/old_in_attachments", age_hours=480, size=70)
    add("tmp/attachments/new_in_attachments", age_hours=24, size=80)
    add("tmp/skill_hub", kind="dir", age_hours=480)
    add("tmp/skill_hub/old_hub", age_hours=480, size=90)
    add("tmp/skill_hub/new_hub", age_hours=24, size=91)

    # backup_dirs
    add("animas/alpha/assets_backup_old", kind="dir", age_hours=2400)
    add("animas/alpha/assets_backup_old/file.bin", age_hours=1, size=50)
    add("animas/alpha/assets_backup_new", kind="dir", age_hours=240)
    add("animas/alpha/assets_backup_new/file.bin", age_hours=1, size=55)
    add("animas/alpha/notbackup_old", kind="dir", age_hours=2400)
    add("animas/alpha/notbackup_old/file.bin", age_hours=1, size=60)
    add("animas/alpha/file_backup_link", kind="symlink", target="assets_backup_new")
    add("animas/beta/data_backup_1", kind="dir", age_hours=2280)
    add("animas/beta/data_backup_1/sub/file.bin", age_hours=1, size=70)

    # codex_execution_logs
    add("animas/alpha/.codex_home/logs_2.sqlite",
        age_hours=1, size=201 * 1024 * 1024)
    add("animas/alpha/.codex_home/logs_2.sqlite-wal", age_hours=1, size=11)
    add("animas/alpha/.codex_home/logs_2.sqlite-shm", age_hours=1, size=22)
    add("animas/alpha/.codex_home/other.txt", age_hours=1, size=5)
    add("animas/beta/.codex_home/logs_2.sqlite",
        age_hours=1, size=200 * 1024 * 1024)
    add("animas/beta/.codex_home/logs_2.sqlite-wal", age_hours=1, size=33)
    add("animas/gamma/.codex_home/logs_2.sqlite",
        age_hours=1, size=300 * 1024 * 1024)
    return entries


def _rule_spec_entries() -> dict[str, list[dict]]:
    entries: dict[str, list[dict]] = {}

    def add(rule: str, path: str, **kw) -> None:
        entries.setdefault(rule, []).append({"path": path, **kw})

    # codex_sessions
    add("codex_sessions", "animas/alpha/.codex_home/sessions/old_root.jsonl",
        age_hours=200, size=10)
    add("codex_sessions", "animas/alpha/.codex_home/sessions/sub/old_nested.jsonl",
        age_hours=200, size=12)
    add("codex_sessions", "animas/alpha/.codex_home/sessions/new.jsonl",
        age_hours=24, size=14)
    add("codex_sessions", "animas/beta/.codex_home/sessions/real_old.jsonl",
        age_hours=200, size=16)
    add("codex_sessions", "animas/beta/.codex_home/sessions/link.jsonl",
        kind="symlink", target="real_old.jsonl")
    add("codex_sessions", "animas/gamma/.codex_home/sessions/old_only.jsonl",
        age_hours=200, size=18)

    # codex_tmp
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/old_file.txt",
        age_hours=13, size=20)
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/new_file.txt",
        age_hours=1, size=22)
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/old_dir/old_child.txt",
        age_hours=13, size=24)
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/old_dir", kind="dir",
        age_hours=13)
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/.hidden_old",
        age_hours=13, size=5)
    add("codex_tmp", "animas/alpha/.codex_home/.tmp/link.txt",
        kind="symlink", target="new_file.txt")
    add("codex_tmp", "animas/alpha/.codex_home/tmp/old_tmp_file.txt",
        age_hours=13, size=26)
    add("codex_tmp", "animas/beta/.codex_home/tmp/new_only.txt",
        age_hours=1, size=28)

    # anima_scratch
    add("anima_scratch", "animas/alpha/scratch/old_file.txt",
        age_hours=48, size=10)
    add("anima_scratch", "animas/alpha/scratch/old_dir/old_child.txt",
        age_hours=48, size=20)
    add("anima_scratch", "animas/alpha/scratch/old_dir", kind="dir",
        age_hours=48)
    add("anima_scratch", "animas/alpha/scratch/new_file.txt",
        age_hours=1, size=5)
    add("anima_scratch", "animas/alpha/scratch/new_dir/old_child.txt",
        age_hours=48, size=6)
    add("anima_scratch", "animas/alpha/scratch/link.txt",
        kind="symlink", target="new_file.txt")
    add("anima_scratch", "animas/alpha/scratch/in_use_scratch/old.txt",
        age_hours=48, size=7)
    add("anima_scratch", "animas/alpha/scratch/in_use_scratch", kind="dir",
        age_hours=48)
    add("anima_scratch", "animas/alpha/scratch/deep/a/b/c/new_deep.txt",
        age_hours=1, size=7)
    for p in [
        "animas/alpha/scratch/deep",
        "animas/alpha/scratch/deep/a",
        "animas/alpha/scratch/deep/a/b",
        "animas/alpha/scratch/deep/a/b/c",
    ]:
        add("anima_scratch", p, kind="dir", age_hours=48)
    add("anima_scratch", "animas/beta/scratch/old.txt",
        age_hours=48, size=3)

    # shared_worktrees
    add("shared_worktrees", "companies/acme/shared/worktrees/old_company/old.txt",
        age_hours=48, size=11)
    add("shared_worktrees", "companies/acme/shared/worktrees/old_company",
        kind="dir", age_hours=48)
    add("shared_worktrees", "shared/worktrees/old_shared/old.txt",
        age_hours=48, size=12)
    add("shared_worktrees", "shared/worktrees/old_shared", kind="dir",
        age_hours=48)
    add("shared_worktrees",
        "companies/acme/shared/worktrees/outside_link",
        kind="symlink", target="../../../../shared/worktrees/old_shared")
    add("shared_worktrees", "shared/worktrees/new_tree/new.txt",
        age_hours=1, size=4)
    add("shared_worktrees", "shared/worktrees/with_new_child/old.txt",
        age_hours=48, size=13)
    add("shared_worktrees", "shared/worktrees/with_new_child/new.txt",
        age_hours=1, size=2)
    add("shared_worktrees", "shared/worktrees/with_new_child", kind="dir",
        age_hours=48)
    add("shared_worktrees", "shared/worktrees/Example-Repo-debug7/old.txt",
        age_hours=48, size=14)
    add("shared_worktrees", "shared/worktrees/Example-Repo-debug7",
        kind="dir", age_hours=48)
    add("shared_worktrees",
        "shared/worktrees/permanent/.rig-permanent-do-not-delete",
        age_hours=48, size=1)
    add("shared_worktrees", "shared/worktrees/permanent/old.txt",
        age_hours=48, size=15)
    add("shared_worktrees", "shared/worktrees/permanent", kind="dir",
        age_hours=48)
    add("shared_worktrees", "shared/worktrees/in_use_wt/old.txt",
        age_hours=48, size=16)
    add("shared_worktrees", "shared/worktrees/in_use_wt", kind="dir",
        age_hours=48)
    add("shared_worktrees", "shared/worktrees/alias_target/old.txt",
        age_hours=48, size=17)
    add("shared_worktrees", "shared/worktrees/alias_target", kind="dir",
        age_hours=48)
    add("shared_worktrees", "shared/worktrees/alias_link",
        kind="symlink", target="alias_target")
    add("shared_worktrees", "shared/worktrees/not_a_dir.txt",
        age_hours=48, size=3)

    # anima_runtime_artifacts
    add("anima_runtime_artifacts",
        "animas/alpha/tmp_gitdirs/old_artifact/old.txt",
        age_hours=360, size=10)
    add("anima_runtime_artifacts",
        "animas/alpha/tmp_gitdirs/old_artifact", kind="dir", age_hours=360)
    add("anima_runtime_artifacts",
        "animas/alpha/tmp_gitdirs/old_dir_empty", kind="dir", age_hours=360)
    add("anima_runtime_artifacts",
        "animas/alpha/tmp_gitdirs/new_artifact/new.txt",
        age_hours=1, size=5)
    add("anima_runtime_artifacts",
        "animas/alpha/tmp_gitdirs/.hidden_old",
        age_hours=360, size=4)
    add("anima_runtime_artifacts", "animas/alpha/logs/old_local.log",
        age_hours=744, size=21)
    add("anima_runtime_artifacts", "animas/alpha/logs/sub/old_nested.log",
        age_hours=744, size=22)
    add("anima_runtime_artifacts", "animas/alpha/logs/new_local.log",
        age_hours=24, size=23)
    add("anima_runtime_artifacts", "animas/alpha/logs/link.log",
        kind="symlink", target="new_local.log")
    add("anima_runtime_artifacts", "animas/beta/logs/old_beta.log",
        age_hours=744, size=24)
    add("anima_runtime_artifacts",
        "animas/beta/tmp_gitdirs/old_beta/old.txt",
        age_hours=360, size=25)
    add("anima_runtime_artifacts",
        "animas/beta/tmp_gitdirs/old_beta", kind="dir", age_hours=360)

    # taskboard_stale
    add("taskboard_stale", "animas/alpha/state/current_state.md",
        age_hours=49, content="working notes\n")
    add("taskboard_stale", "animas/beta/state/current_state.md",
        age_hours=49, content="old notes\n")
    add("taskboard_stale", "animas/gamma/state/current_state.md",
        age_hours=49, content="status: idle\n")
    add("taskboard_stale", "animas/delta/state/current_state.md",
        age_hours=1, content="fresh notes\n")
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/stale.json",
        age_hours=1, content='{"status":"running","created_at":1}')
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/fresh.json",
        age_hours=1,
        content='{"status":"running","created_at":4102444800.0}')
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/done.json",
        age_hours=1, content='{"status":"done","created_at":1}')
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/bad.json",
        age_hours=1, content='{"status":"running","created_at":"bad"}')
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/invalid.json",
        age_hours=1, content="not json")
    add("taskboard_stale",
        "animas/alpha/state/background_tasks/array.json",
        age_hours=1, content="[]")
    add("taskboard_stale",
        "animas/beta/state/background_tasks/stale2.json",
        age_hours=1, content='{"status":"running","created_at":1}')

    # suppressed_messages
    add("suppressed_messages",
        "animas/alpha/state/suppressed_messages.jsonl",
        age_hours=1, size=(10 * 1024 * 1024) + 10)
    add("suppressed_messages",
        "animas/alpha/state/suppressed_messages.jsonl.1",
        age_hours=1, size=100)
    add("suppressed_messages",
        "animas/alpha/state/suppressed_messages.jsonl.5",
        age_hours=1, size=105)
    add("suppressed_messages",
        "animas/alpha/state/suppressed_messages.jsonl.6",
        age_hours=1, size=106)
    add("suppressed_messages",
        "animas/beta/suppressed_messages.jsonl",
        age_hours=1, content="small")
    add("suppressed_messages",
        "shared/nested/suppressed_messages.jsonl",
        age_hours=1, size=(10 * 1024 * 1024) + 20)

    # sdk_bash_injection
    add("sdk_bash_injection", "logs/sdk_bash_injection.jsonl",
        age_hours=1, size=(10 * 1024 * 1024) + 30)
    add("sdk_bash_injection", "logs/sdk_bash_injection.jsonl.1",
        age_hours=1, size=101)
    add("sdk_bash_injection", "logs/sdk_bash_injection.jsonl.5",
        age_hours=1, size=102)
    add("sdk_bash_injection", "logs/sdk_bash_injection.jsonl.6",
        age_hours=1, size=103)
    add("sdk_bash_injection", "logs/nested/sdk_bash_injection.jsonl",
        age_hours=1, size=(10 * 1024 * 1024) + 40)

    # archive_superseded
    add("archive_superseded", "animas/alpha/archive/superseded/old.md",
        age_hours=240, size=10)
    add("archive_superseded", "animas/alpha/archive/superseded/new.md",
        age_hours=1, size=11)
    add("archive_superseded", "animas/alpha/archive/superseded/subdir",
        kind="dir", age_hours=240)
    add("archive_superseded", "animas/alpha/archive/superseded/subdir/old.txt",
        age_hours=240, size=12)
    add("archive_superseded", "animas/beta/archive/superseded/other.txt",
        age_hours=240, size=13)

    # archive_versions
    for version in range(1, 8):
        add("archive_versions",
            f"animas/alpha/archive/versions/doc_v{version}_{{C-30}}_000000.md",
            age_hours=1, size=20 + version)
    for version in range(1, 4):
        add("archive_versions",
            f"animas/alpha/archive/versions/note_v{version}_{{C-30}}_000000.txt",
            age_hours=1, size=30 + version)
    add("archive_versions", "animas/beta/archive/versions/other_v1_{C-30}_000000.md",
        age_hours=1, size=40)

    # shared_inbox
    add("shared_inbox", "shared/inbox/alpha/pending_old.json",
        age_hours=30,
        content='{"id":"pending-old","from_person":"beta","to_person":"alpha","content":"old","source":"anima"}')
    add("shared_inbox", "shared/inbox/alpha/human_old.json",
        age_hours=30,
        content='{"id":"human-old","from_person":"human","to_person":"alpha","content":"old","source":"human"}')
    add("shared_inbox", "shared/inbox/alpha/delegation_old.json",
        age_hours=30,
        content='{"id":"delegation-old","from_person":"beta","to_person":"alpha","content":"old","source":"anima","intent":"delegation"}')
    add("shared_inbox", "shared/inbox/alpha/fresh.json",
        age_hours=1,
        content='{"id":"fresh","from_person":"beta","to_person":"alpha","content":"fresh","source":"anima"}')
    add("shared_inbox", "shared/inbox/alpha/malformed.json",
        age_hours=1, content="not json")
    add("shared_inbox", "shared/inbox/beta/expired/old_expired.json",
        age_hours=200,
        content='{"id":"old-expired","from_person":"beta","to_person":"beta","content":"old","source":"anima"}')
    add("shared_inbox", "shared/inbox/beta/expired/new_expired.json",
        age_hours=24,
        content='{"id":"new-expired","from_person":"beta","to_person":"beta","content":"new","source":"anima"}')
    add("shared_inbox", "shared/inbox/beta/processed/old_processed.json",
        age_hours=744,
        content='{"id":"old-processed","from_person":"beta","to_person":"beta","content":"old","source":"anima"}')
    add("shared_inbox", "shared/inbox/beta/processed/new_processed.json",
        age_hours=24,
        content='{"id":"new-processed","from_person":"beta","to_person":"beta","content":"new","source":"anima"}')
    add("shared_inbox", "shared/inbox/beta/quarantine/old_quar.json",
        age_hours=744,
        content='{"id":"old-quar","from_person":"beta","to_person":"beta","content":"old","source":"anima"}')
    add("shared_inbox", "shared/inbox/beta/quarantine/new_quar.json",
        age_hours=24,
        content='{"id":"new-quar","from_person":"beta","to_person":"beta","content":"new","source":"anima"}')
    add("shared_inbox", "shared/inbox/gamma", kind="dir")
    add("shared_inbox", "shared/inbox/.hidden/old.json",
        age_hours=30,
        content='{"id":"hidden","from_person":"beta","to_person":"hidden","content":"old","source":"anima"}')
    add("shared_inbox", "shared/inbox/not_a_dir.txt",
        age_hours=30, content="x")

    return entries


def build_tree(root: Path, spec: dict, today: date, now_ts: float,
               entries: list[dict]) -> None:
    for entry in entries:
        rendered_path = render_text(entry["path"], today)
        path = root / rendered_path
        kind = entry.get("kind", "file")
        if kind == "dir":
            path.mkdir(parents=True, exist_ok=True)
        elif kind == "symlink":
            path.parent.mkdir(parents=True, exist_ok=True)
            target = render_text(entry["target"], today)
            path.symlink_to(target)
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            if "content" in entry:
                path.write_text(render_text(entry["content"], today), encoding="utf-8")
                if "size" in entry:
                    with path.open("r+b") as handle:
                        handle.truncate(int(entry["size"]))
            else:
                with path.open("wb") as handle:
                    handle.truncate(int(entry.get("size", 0)))
    aged = [entry for entry in entries if "age_hours" in entry]
    aged.sort(key=lambda entry: len((root / render_text(entry["path"], today)).parts), reverse=True)
    for entry in aged:
        path = root / render_text(entry["path"], today)
        ts = now_ts - float(entry["age_hours"]) * 3600.0
        os.utime(path, (ts, ts))


def setup_rule_tasks(root: Path, rule_key: str, spec: dict) -> None:
    setup = spec.get("rule_setup", {}).get(rule_key, {})
    tasks = setup.get("tasks", [])
    if not tasks:
        return
    from core.tasks.queue import TaskQueueManager

    for task in tasks:
        anima = task["anima"]
        anima_dir = root / "animas" / anima
        manager = TaskQueueManager(anima_dir)
        manager.add_task(
            source="human",
            original_instruction=task["summary"],
            assignee=anima,
            summary=task["summary"],
            task_id=task["task_id"],
            status="pending",
        )
        if task["status"] != "pending":
            manager.update_status(task["task_id"], task["status"])


def surviving_files(root: Path, today: date) -> list[str]:
    files: list[str] = []
    for path in root.rglob("*"):
        if path.is_symlink() or path.is_file():
            files.append(normalize_path(path.relative_to(root).as_posix(), today))
    return sorted(files)


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: housekeeping.py <fixture-output-dir>")
    output_root = Path(sys.argv[1]).resolve()
    output_root.mkdir(parents=True, exist_ok=True)
    spec = {
        "entries": _spec_entries(),
        "rules": ALL_RULES,
        "rule_entries": _rule_spec_entries(),
        "rule_setup": {
            "taskboard_stale": {
                "tasks": [
                    {
                        "anima": "alpha",
                        "task_id": "live-task",
                        "summary": "live task",
                        "status": "pending",
                    },
                    {
                        "anima": "beta",
                        "task_id": "stale-task",
                        "summary": "stale task",
                        "status": "done",
                    },
                ]
            }
        },
        "workspace_in_use": [
            "shared/worktrees/in_use_wt",
            "animas/alpha/scratch/in_use_scratch",
        ],
    }
    write_json(output_root / "spec.json", spec)

    today = today_local()
    now_ts = now_local().timestamp()
    temp_base = WORKSPACE_ROOT / "target"
    temp_base.mkdir(parents=True, exist_ok=True)
    for rule_key in ALL_RULES:
        with tempfile.TemporaryDirectory(prefix="hk-golden-", dir=temp_base) as temp:
            root = Path(temp)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(root)
            entries = spec["entries"] + spec["rule_entries"].get(rule_key, [])
            build_tree(root, spec, today, now_ts, entries)
            setup_rule_tasks(root, rule_key, spec)
            in_use = {
                (root / rel).resolve()
                for rel in spec.get("workspace_in_use", [])
            }
            housekeeping._collect_workspace_in_use_paths = lambda: in_use
            results = asyncio.run(
                housekeeping.run_housekeeping(root, only={rule_key})
            )
            if rule_key not in results:
                raise RuntimeError(f"missing result key {rule_key}")
            rule_dir = output_root / "rules" / rule_key
            write_json(rule_dir / "result.json", results[rule_key])
            write_json(rule_dir / "surviving.json", surviving_files(root, today))
    print(f"wrote {output_root} for {len(ALL_RULES)} rules")


if __name__ == "__main__":
    main()
