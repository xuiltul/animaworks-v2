#!/usr/bin/env python3
"""Generate the v1 frontmatter startup migration/repair golden.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/srv2b1/scripts/golden/frontmatter_startup.py \
    /Users/user/dev/animaworks-v2-feat/srv2b1/tests/fixtures/rt/frontmatter_startup

The fixture contains a `seed/` tree and receives `expected/counts.json` plus the
raw text of every file under `knowledge/` and `procedures/` after the four v1
calls. Everything is run against a throwaway temp DATA dir that is removed in a
``finally`` around the whole of ``main``; ``ANIMAWORKS_DATA_DIR`` is pointed at
it before v1 ``core`` is imported.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

JST = timezone(timedelta(hours=9))
FIXED_MTIME_DT = datetime(2026, 1, 2, 3, 4, 5, tzinfo=JST)
# Sub-second on purpose: v1 keeps the rounded microseconds of the float st_mtime.
FIXED_MTIME_NS = int(FIXED_MTIME_DT.timestamp()) * 1_000_000_000 + 123_456_789
FIXED_NOW_ISO = datetime(2026, 1, 2, 4, 5, 6, tzinfo=JST).isoformat()
EXPECTED = "expected"


def set_mtimes(root: Path) -> None:
    for path in sorted(root.rglob("*")):
        if path.is_file():
            os.utime(path, ns=(FIXED_MTIME_NS, FIXED_MTIME_NS))


def write_expected(anima_dir: Path, expected_dir: Path, counts: dict[str, int]) -> None:
    expected_dir.mkdir(parents=True, exist_ok=True)
    files_dir = expected_dir / "files"
    shutil.rmtree(files_dir, ignore_errors=True)
    (expected_dir / "counts.json").write_text(
        json.dumps(counts, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    for sub in ("knowledge", "procedures"):
        directory = anima_dir / sub
        if not directory.exists():
            continue
        for path in sorted(directory.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(anima_dir).as_posix()
            out = files_dir / rel
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_bytes(path.read_bytes())


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: frontmatter_startup.py <fixture-dir>")
    raw = Path(sys.argv[1])
    resolved = raw.resolve()
    if ".." in raw.parts or resolved.name != "frontmatter_startup":
        raise SystemExit("fixture dir must be named frontmatter_startup and contain no '..'")
    seed_dir = resolved / "seed"
    if not (seed_dir / "animas" / "alice").is_dir():
        raise SystemExit(f"missing seed anima under {seed_dir}")

    tmp_root = Path(tempfile.mkdtemp(prefix="rt_frontmatter_startup_"))
    try:
        data = tmp_root / "data"
        data.mkdir(parents=True)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        shutil.copytree(seed_dir, data, dirs_exist_ok=True)
        anima_dir = data / "animas" / "alice"
        set_mtimes(anima_dir)

        import core.memory.frontmatter as frontmatter_mod
        import core.time_utils as time_utils
        from core.memory.frontmatter import FrontmatterService

        time_utils.configure_timezone("Asia/Tokyo")
        frozen_now = lambda: FIXED_NOW_ISO  # noqa: E731
        frontmatter_mod.now_iso = frozen_now
        time_utils.now_iso = frozen_now

        svc = FrontmatterService(
            anima_dir,
            anima_dir / "knowledge",
            anima_dir / "procedures",
        )
        # The ensure calls write files (resetting their mtime); re-freeze every
        # file mtime before the repair phase so the golden is deterministic.
        counts = {
            "ensure_procedure": svc.ensure_procedure_frontmatter(),
        }
        set_mtimes(anima_dir)
        counts["ensure_knowledge"] = svc.ensure_knowledge_frontmatter()
        set_mtimes(anima_dir)
        counts["repair_knowledge"] = svc.repair_knowledge_frontmatter()
        set_mtimes(anima_dir)
        counts["repair_procedure"] = svc.repair_procedure_frontmatter()
        write_expected(anima_dir, resolved / EXPECTED, counts)
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    main()
