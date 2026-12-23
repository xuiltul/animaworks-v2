#!/usr/bin/env python3
"""Generate S3 system-jobs golden fixtures with v1 code.

Usage (from the v1 repo, so its venv is available):

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \\
    .venv/bin/python \\
    /Users/user/dev/animaworks-v2-feat/sysjobs/scripts/golden/system_jobs_s3.py \\
    /Users/user/dev/animaworks-v2-feat/sysjobs/tests/fixtures/rt/system/jobs_s3

The fixture is a synthetic DATA tree run at a fixed clock
(``2026-01-02T03:04:05+09:00``), with a fake ``gh`` for initiative
evaluation.  All work trees are temporary and deleted after snapshotting;
paths are relative and no random names are captured in the fixture.

Output:
  spec.json        initial trees, fixed clock, fake gh script, case actions
  expected.json    per-case return values, gh calls, final tree snapshot
"""

from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from datetime import UTC, date, datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

from core.activity.logger import ActivityLogger  # noqa: E402
import core.activity.rotation as rotation_mod  # noqa: E402
from core.anima.initiatives import evaluate_initiatives  # noqa: E402
import core.anima.initiatives as initiatives_mod  # noqa: E402
from core.config.anima_registry import unregister_anima_from_config  # noqa: E402
from core.config.global_permissions import GlobalPermissionsCache  # noqa: E402
from core.config.models import AnimaWorksConfig  # noqa: E402
from core.config.schemas import AnimaModelConfig  # noqa: E402
import core.org.org_sync as org_sync  # noqa: E402
from core.org.org_sync import detect_orphan_animas  # noqa: E402
from server.supervisor._mgr_health import HealthMixin  # noqa: E402
from server.supervisor._mgr_scheduler import SchedulerMixin  # noqa: E402

FIXED_TZ = timezone(timedelta(hours=9))
FIXED_LOCAL = datetime(2026, 1, 2, 3, 4, 5, tzinfo=FIXED_TZ)
FIXED_EPOCH = FIXED_LOCAL.timestamp()
FIXED_ISO = "2026-01-02T03:04:05+09:00"
FIXED_UTC = FIXED_LOCAL.astimezone(UTC)
ARCHIVE_TS = FIXED_UTC.strftime("%Y%m%d_%H%M%S")

GH_FILTER = "{state: .state, state_reason: .state_reason, merged_at: .pull_request.merged_at}"
GH_ENDPOINT_PREFIX = "repos/acme/widget/issues/"


def write_case_tree(root: Path, setup: dict) -> Path:
    data_dir = root / "data"
    data_dir.mkdir(parents=True)
    for entry in setup.get("dirs", []):
        (data_dir / entry["path"]).mkdir(parents=True, exist_ok=True)
    for entry in setup.get("files", []):
        path = data_dir / entry["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(entry["content"], encoding="utf-8")
    for entry in setup.get("files", []):
        if entry.get("mtime_offset") is not None:
            path = data_dir / entry["path"]
            mtime = FIXED_EPOCH + entry["mtime_offset"]
            os.utime(path, (mtime, mtime))
    for entry in sorted(
        setup.get("dirs", []), key=lambda e: len(Path(e["path"]).parts), reverse=True
    ):
        if entry.get("mtime_offset") is not None:
            path = data_dir / entry["path"]
            mtime = FIXED_EPOCH + entry["mtime_offset"]
            os.utime(path, (mtime, mtime))
    return data_dir


def make_fake_gh(responses: dict[str, dict]) -> str:
    lines = [
        "#!/bin/sh",
        'printf \'%s\\n\' "$*" >> "$GH_CALL_LOG"',
        'case "$2" in',
    ]
    for number in sorted(responses, key=lambda value: int(value)):
        payload = json.dumps(responses[number], ensure_ascii=False, separators=(",", ":"))
        lines.append(
            f"  {GH_ENDPOINT_PREFIX}{number}) printf '%s\\n' '{payload}' ;;"
        )
    lines.extend(["  *) exit 1 ;;", "esac"])
    return "\n".join(lines) + "\n"


def write_fake_gh(root: Path, script: str) -> Path:
    bin_dir = root / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    gh = bin_dir / "gh"
    gh.write_text(script, encoding="utf-8")
    gh.chmod(0o755)
    return bin_dir


def snapshot_tree(data_dir: Path) -> list[dict[str, str]]:
    entries: list[dict[str, str]] = []
    for dirpath, dirnames, filenames in os.walk(data_dir):
        dirnames.sort()
        filenames.sort()
        current = Path(dirpath)
        rel_dir = current.relative_to(data_dir)
        if rel_dir != Path("."):
            entries.append({"kind": "dir", "path": rel_dir.as_posix()})
        for name in filenames:
            path = current / name
            rel = path.relative_to(data_dir).as_posix()
            entries.append(
                {
                    "kind": "file",
                    "path": rel,
                    "content": path.read_text(encoding="utf-8"),
                }
            )
    entries.sort(key=lambda entry: entry["path"])
    return entries


def read_gh_calls(root: Path) -> list[str]:
    log = root / "gh_calls.log"
    if not log.exists():
        return []
    return log.read_text(encoding="utf-8").splitlines()


class SchedulerHost:
    """Minimal host implementing the two members _iter_enabled_animas uses."""

    def __init__(self, animas_dir: Path) -> None:
        self.animas_dir = animas_dir

    read_anima_enabled = staticmethod(HealthMixin.read_anima_enabled)


class FixedDatetime(datetime):
    @classmethod
    def now(cls, tz=None):
        if tz is None:
            return FIXED_LOCAL.replace(tzinfo=None)
        return FIXED_LOCAL.astimezone(tz)


def default_config_with_animas() -> str:
    config = AnimaWorksConfig().model_dump(mode="json")
    config["animas"] = {
        name: AnimaModelConfig().model_dump(mode="json")
        for name in ("trivial", "nontrivial", "young", "normal")
    }
    return json.dumps(config, ensure_ascii=False, indent=2) + "\n"


def permissions_content() -> str:
    return (
        "{\n"
        '  "version": 1,\n'
        '  "injection_patterns": [],\n'
        '  "sdk_bash_injection": {\n'
        '    "mode": "log"\n'
        "  },\n"
        '  "commands": {\n'
        '    "deny": []\n'
        "  }\n"
        "}\n"
    )


def permissions_edited_content() -> str:
    return (
        "{\n"
        '  "version": 1,\n'
        '  "injection_patterns": [],\n'
        '  "sdk_bash_injection": {\n'
        '    "mode": "enforce"\n'
        "  },\n"
        '  "commands": {\n'
        '    "deny": []\n'
        "  }\n"
        "}\n"
    )


def jsonl(events: list[dict]) -> str:
    return "".join(json.dumps(event, ensure_ascii=False) + "\n" for event in events)


def build_cases() -> tuple[list[dict], dict]:
    cases: list[dict] = []

    # 1. Orphan detection: trivial removed, non-trivial archived+removed,
    # young and normal kept, expired archive purged, config unregistered.
    orphan_setup = {
        "dirs": [
            {"path": "animas/trivial", "mtime_offset": -600.0},
            {"path": "animas/nontrivial", "mtime_offset": -600.0},
            {"path": "animas/young", "mtime_offset": -100.0},
            {"path": "animas/normal", "mtime_offset": -10000.0},
            {"path": "animas/_internal", "mtime_offset": -10000.0},
            {
                "path": "archive/orphans/expired_20250101_000000",
                "mtime_offset": -(30 * 86400 + 3600),
            },
        ],
        "files": [
            {"path": "config.json", "content": default_config_with_animas()},
            {
                "path": "animas/trivial/status.json",
                "content": '{"enabled": true}\n',
            },
            {
                "path": "animas/trivial/vectordb/index.sqlite",
                "content": "trivial index\n",
            },
            {
                "path": "animas/nontrivial/IDENTITY.md",
                "content": "未定義\n",
            },
            {
                "path": "animas/nontrivial/state/notes.txt",
                "content": "keep this file\n",
            },
            {
                "path": "animas/nontrivial/episodes/2026-01-01.md",
                "content": "episode body\n",
            },
            {
                "path": "animas/young/status.json",
                "content": '{"enabled": true}\n',
            },
            {
                "path": "animas/normal/IDENTITY.md",
                "content": "# Normal Anima\n",
            },
            {
                "path": "animas/normal/state/notes.json",
                "content": "{}\n",
            },
            {
                "path": "animas/_internal/IDENTITY.md",
                "content": "未定義\n",
            },
            {
                "path": "archive/orphans/expired_20250101_000000/old.txt",
                "content": "expired archive\n",
            },
        ],
    }
    cases.append(
        {
            "name": "orphan",
            "kind": "orphan",
            "setup": orphan_setup,
            "age_threshold_s": 300.0,
        }
    )

    # 2. Permissions integrity: intact / edited restored / deleted restored.
    for action in ("intact", "edited", "deleted"):
        cases.append(
            {
                "name": f"permissions_{action}",
                "kind": "permissions",
                "permissions_action": action,
                "edit_content": permissions_edited_content(),
                "setup": {
                    "dirs": [],
                    "files": [
                        {
                            "path": "permissions.global.json",
                            "content": permissions_content(),
                        }
                    ],
                },
            }
        )

    # 3. Activity log rotation at the fixed date (old deleted, cutoff/new/today kept).
    log_files = {
        "2025-12-23.jsonl": '{"date": "old"}\n',
        "2025-12-26.jsonl": '{"date": "cutoff"}\n',
        "2026-01-01.jsonl": '{"date": "newer"}\n',
        "2026-01-02.jsonl": '{"date": "today"}\n',
        "weird.jsonl": '{"date": "weird"}\n',
    }
    rotation_setup = {
        "dirs": [
            {"path": "animas/alpha/activity_log"},
            {"path": "animas/beta"},
            {"path": "animas/gamma"},
            {"path": "animas/gamma/activity_log"},
        ],
        "files": [
            {
                "path": "config.json",
                "content": json.dumps(
                    {
                        "activity_log": {
                            "rotation_enabled": True,
                            "rotation_mode": "both",
                            "max_size_mb": 1024,
                            "max_file_size_mb": 100,
                            "max_age_days": 7,
                            "rotation_time": "05:00",
                        }
                    },
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n",
            },
            {"path": "animas/beta/status.json", "content": "{}\n"},
            {"path": "animas/gamma/status.json", "content": "{}\n"},
        ]
        + [
            {"path": f"animas/alpha/activity_log/{name}", "content": content}
            for name, content in log_files.items()
        ],
    }
    cases.append(
        {
            "name": "rotation",
            "kind": "rotation",
            "rotation": {
                "mode": "both",
                "max_size_mb": 1024,
                "max_file_size_mb": 100,
                "max_age_days": 7,
            },
            "setup": rotation_setup,
        }
    )

    # 4. Initiative evaluation with fake gh returning open/closed and silence.
    gh_responses = {
        "1": {"state": "open", "state_reason": None, "merged_at": None},
        "2": {
            "state": "closed",
            "state_reason": "completed",
            "merged_at": None,
        },
        "3": {
            "state": "closed",
            "state_reason": "not_planned",
            "merged_at": None,
        },
        "5": {"state": "closed", "state_reason": None, "merged_at": None},
        "6": {"state": "closed", "state_reason": None, "merged_at": None},
        "7": {
            "state": "closed",
            "state_reason": "not_planned",
            "merged_at": None,
        },
        "8": {
            "state": "closed",
            "state_reason": None,
            "merged_at": "2025-12-01T00:00:00Z",
        },
    }
    open_ts = "2025-12-01T00:00:00+09:00"
    step_ts = "2025-12-02T00:00:00+09:00"
    review_ts = "2025-12-03T00:00:00+09:00"

    def url(number: int, kind: str = "issues") -> str:
        return f"https://github.com/acme/widget/{kind}/{number}"

    alpha_events = [
        {"ts": open_ts, "op": "open", "id": "ini-open", "objective": "Open issue"},
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-completed",
            "objective": "Completed issue",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-not-planned",
            "objective": "Not planned issue",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-closed-issue",
            "objective": "Closed issue without reason",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-closed-pr",
            "objective": "Closed unmerged PR",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-merged-pr",
            "objective": "Merged PR",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-multi",
            "objective": "Multiple links",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-review",
            "objective": "Reviewed initiative",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-legacy-silence",
            "objective": "Legacy silence vote",
        },
        {
            "ts": open_ts,
            "op": "open",
            "id": "ini-silence",
            "objective": "Silent initiative",
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-open",
            "step": "issue 1",
            "artifacts": [url(1)],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-completed",
            "step": "issue 2",
            "artifacts": [url(2)],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-not-planned",
            "step": "issue 3",
            "artifacts": [url(3)],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-closed-issue",
            "step": "issue 5",
            "artifacts": [url(5)],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-closed-pr",
            "step": "pull 6",
            "artifacts": [url(6, "pull")],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-merged-pr",
            "step": "pull 8",
            "artifacts": [url(8, "pull")],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-multi",
            "step": "issues 7 and 2",
            "artifacts": [url(7), url(2)],
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-review",
            "step": "issue 2",
            "artifacts": [url(2)],
        },
        {
            "ts": review_ts,
            "op": "evaluate",
            "id": "ini-review",
            "verdict": "rejected",
            "note": "human review",
            "source": "review",
            "by": "reviewer",
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-legacy-silence",
            "step": "issue 2",
            "artifacts": [url(2)],
        },
        {
            "ts": review_ts,
            "op": "evaluate",
            "id": "ini-legacy-silence",
            "verdict": "rejected",
            "note": "old silence vote",
            "source": "no_signal",
            "by": "",
        },
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-silence",
            "step": "no links",
            "artifacts": ["plain text"],
        },
    ]
    zeta_events = [
        {"ts": open_ts, "op": "open", "id": "zeta-silence", "objective": "Quiet"},
        {
            "ts": step_ts,
            "op": "step",
            "id": "zeta-silence",
            "step": "still no links",
            "artifacts": [],
        },
    ]
    skipped_events = [
        {"ts": open_ts, "op": "open", "id": "ini-skipped", "objective": "Skip"},
        {
            "ts": step_ts,
            "op": "step",
            "id": "ini-skipped",
            "step": "closed",
            "artifacts": [url(2)],
        },
    ]
    initiatives_setup = {
        "dirs": [
            {"path": "animas/alpha/state"},
            {"path": "animas/beta/state"},
            {"path": "animas/gamma/state"},
            {"path": "animas/delta/state"},
            {"path": "animas/zeta/state"},
        ],
        "files": [
            {"path": "config.json", "content": "{}\n"},
            {"path": "animas/alpha/IDENTITY.md", "content": "# Alpha\n"},
            {
                "path": "animas/alpha/status.json",
                "content": '{"enabled": true}\n',
            },
            {
                "path": "animas/alpha/state/initiatives.jsonl",
                "content": jsonl(alpha_events),
            },
            {"path": "animas/beta/IDENTITY.md", "content": "# Beta\n"},
            {
                "path": "animas/beta/status.json",
                "content": '{"enabled": false}\n',
            },
            {
                "path": "animas/beta/state/initiatives.jsonl",
                "content": jsonl(skipped_events),
            },
            {"path": "animas/gamma/IDENTITY.md", "content": "# Gamma\n"},
            {
                "path": "animas/gamma/state/initiatives.jsonl",
                "content": jsonl(skipped_events),
            },
            {"path": "animas/delta/status.json", "content": "{}\n"},
            {
                "path": "animas/delta/state/initiatives.jsonl",
                "content": jsonl(skipped_events),
            },
            {"path": "animas/epsilon/IDENTITY.md", "content": "# Epsilon\n"},
            {
                "path": "animas/epsilon/status.json",
                "content": '{"enabled": true}\n',
            },
            {"path": "animas/zeta/IDENTITY.md", "content": "# Zeta\n"},
            {"path": "animas/zeta/status.json", "content": "{}\n"},
            {
                "path": "animas/zeta/state/initiatives.jsonl",
                "content": jsonl(zeta_events),
            },
        ],
    }
    cases.append(
        {
            "name": "initiatives",
            "kind": "initiatives",
            "gh_responses": gh_responses,
            "fake_gh_script": make_fake_gh(gh_responses),
            "setup": initiatives_setup,
        }
    )

    spec = {
        "fixed_clock_local": FIXED_ISO,
        "fixed_epoch": FIXED_EPOCH,
        "archive_timestamp": ARCHIVE_TS,
        "gh_filter": GH_FILTER,
        "cases": cases,
    }
    return cases, spec


def run_case(case: dict) -> dict:
    kind = case["kind"]
    name = case["name"]
    with tempfile.TemporaryDirectory(prefix=f"s3-{name}-") as tmp:
        root = Path(tmp)
        data_dir = write_case_tree(root, case["setup"])
        fake_gh_env: dict[str, str] = {}
        old_env: dict[str, str | None] = {}
        if kind == "initiatives":
            bin_dir = write_fake_gh(root, case["fake_gh_script"])
            old_path = os.environ.get("PATH", "")
            old_log = os.environ.get("GH_CALL_LOG")
            old_data = os.environ.get("ANIMAWORKS_DATA_DIR")
            os.environ["PATH"] = f"{bin_dir}{os.pathsep}{old_path}"
            os.environ["GH_CALL_LOG"] = str(root / "gh_calls.log")
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data_dir)
            fake_gh_env = {
                "PATH": old_path,
                "GH_CALL_LOG": old_log,
                "ANIMAWORKS_DATA_DIR": old_data,
            }
        try:
            returns = {}
            if kind == "orphan":
                old_time = org_sync.time
                old_datetime = org_sync.datetime
                old_data = os.environ.get("ANIMAWORKS_DATA_DIR")
                org_sync.time = SimpleNamespace(time=lambda: FIXED_EPOCH)
                org_sync.datetime = FixedDatetime
                os.environ["ANIMAWORKS_DATA_DIR"] = str(data_dir)
                try:
                    results = detect_orphan_animas(
                        data_dir / "animas",
                        data_dir / "shared",
                        case["age_threshold_s"],
                    )
                finally:
                    org_sync.time = old_time
                    org_sync.datetime = old_datetime
                    if old_data is None:
                        os.environ.pop("ANIMAWORKS_DATA_DIR", None)
                    else:
                        os.environ["ANIMAWORKS_DATA_DIR"] = old_data
                returns["detect"] = results
            elif kind == "permissions":
                path = data_dir / "permissions.global.json"
                cache = GlobalPermissionsCache()
                cache.load(path, interactive=False)
                action = case["permissions_action"]
                if action == "edited":
                    path.write_text(case["edit_content"], encoding="utf-8")
                elif action == "deleted":
                    path.unlink()
                returns["intact"] = cache.check_integrity()
            elif kind == "rotation":
                old_today = rotation_mod.today_local
                rotation_mod.today_local = lambda: FIXED_LOCAL.date()
                params = case["rotation"]
                try:
                    rotated = ActivityLogger.rotate_all(
                        data_dir / "animas",
                        mode=params["mode"],
                        max_size_mb=params["max_size_mb"],
                        max_file_size_mb=params["max_file_size_mb"],
                        max_age_days=params["max_age_days"],
                    )
                finally:
                    rotation_mod.today_local = old_today
                returns["rotated"] = rotated
            elif kind == "initiatives":
                old_now_iso = initiatives_mod.now_iso
                initiatives_mod.now_iso = lambda: FIXED_ISO
                try:
                    host = SchedulerHost(data_dir / "animas")
                    targets = [
                        (anima_name, anima_dir)
                        for anima_name, anima_dir in SchedulerMixin._iter_enabled_animas(host)
                    ]
                    evaluated: dict[str, dict[str, int]] = {}
                    for anima_name, anima_dir in targets:
                        evaluated[anima_name] = evaluate_initiatives(anima_dir)
                finally:
                    initiatives_mod.now_iso = old_now_iso
                returns["enabled_animas"] = [target[0] for target in targets]
                returns["evaluation"] = evaluated
            snapshot = snapshot_tree(data_dir)
            gh_calls = read_gh_calls(root)
        finally:
            if kind == "initiatives":
                if fake_gh_env["GH_CALL_LOG"] is None:
                    os.environ.pop("GH_CALL_LOG", None)
                else:
                    os.environ["GH_CALL_LOG"] = fake_gh_env["GH_CALL_LOG"]
                if fake_gh_env["ANIMAWORKS_DATA_DIR"] is None:
                    os.environ.pop("ANIMAWORKS_DATA_DIR", None)
                else:
                    os.environ["ANIMAWORKS_DATA_DIR"] = fake_gh_env["ANIMAWORKS_DATA_DIR"]
                os.environ["PATH"] = fake_gh_env["PATH"]
    return {
        "name": name,
        "returns": returns,
        "gh_calls": gh_calls,
        "snapshot": snapshot,
    }


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: system_jobs_s3.py <out-dir>", file=sys.stderr)
        return 2
    out_dir = Path(argv[1]).resolve()
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True)

    cases, spec = build_cases()
    expected = []
    for case in cases:
        expected.append(run_case(case))
    (out_dir / "spec.json").write_text(
        json.dumps(spec, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    (out_dir / "expected.json").write_text(
        json.dumps({"cases": expected}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"wrote {out_dir} ({len(cases)} cases)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
