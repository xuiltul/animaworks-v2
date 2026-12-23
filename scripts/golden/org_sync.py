#!/usr/bin/env python3
"""Generate the v1 org-sync golden fixtures.

Usage (from the v1 repo so its venv python is used):

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \\
    .venv/bin/python \\
    /Users/user/dev/animaworks-v2-feat/srv2b/scripts/golden/org_sync.py \\
    <fixture-root>/org_sync

The fixture root must be named ``org_sync``.  Each case builds a synthetic
DATA tree (``config.json`` + ``animas/``) in a temporary directory, saves the
pre-sync tree under ``seed/<case>/``, runs v1
``core.org.org_sync.sync_org_structure`` on the temporary tree, and writes
the raw resulting ``config.json`` to ``expected/<case>/config.json`` and the
returned dict to ``expected/<case>/result.json``.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
V1_PYTHON = V1_ROOT / ".venv/bin/python"
if V1_PYTHON.is_file() and os.environ.get("ORG_SYNC_VENV_PYTHON") != "1":
    os.environ["ORG_SYNC_VENV_PYTHON"] = "1"
    os.execv(str(V1_PYTHON), [str(V1_PYTHON), *sys.argv])
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


IDENTITY_EMPTY = "# Identity\n\n## Organization\n\n| Field | Value |\n|---|---|\n"


def identity_with_supervisor(name: str) -> str:
    return (
        "# Identity\n\n## Organization\n\n"
        "| Field | Value |\n|---|---|\n"
        f"| 上司 | {name} |\n"
    )


def status(supervisor: str | None = None, company: str | None = None) -> dict:
    data: dict = {}
    if supervisor is not None:
        data["supervisor"] = supervisor
    if company is not None:
        data["company"] = company
    return data


def anima_identity(supervisor: str | None = None, company: str | None = None) -> dict:
    d: dict = {"IDENTITY.md": IDENTITY_EMPTY}
    if supervisor is not None or company is not None:
        d["status.json"] = json.dumps(
            status(supervisor, company), indent=2, ensure_ascii=False
        ) + "\n"
    return d


def cases() -> dict[str, dict]:
    """Return case name -> synthetic DATA definition."""
    return {
        "add": {
            "config": {
                "animas": {
                    "existing": {"supervisor": None, "company": "acme"},
                }
            },
            "animas": {
                "existing": anima_identity(),
                "status_child": anima_identity(
                    supervisor="existing", company="acme"
                ),
                "identity_child": {
                    "IDENTITY.md": identity_with_supervisor("existing"),
                },
            },
        },
        "update": {
            "config": {
                "animas": {
                    "sup_changed": {
                        "supervisor": "old_boss",
                        "company": "acme",
                    },
                    "co_changed": {
                        "supervisor": "boss",
                        "company": "old_co",
                    },
                }
            },
            "animas": {
                "sup_changed": anima_identity(
                    supervisor="new_boss", company="acme"
                ),
                "co_changed": anima_identity(
                    supervisor="boss", company="new_co"
                ),
            },
        },
        "unchanged": {
            "config": {
                "animas": {
                    "a": {"supervisor": "boss", "company": "acme"},
                }
            },
            "animas": {
                "a": anima_identity(supervisor="boss", company="acme"),
            },
        },
        "prune": {
            "config": {
                "animas": {
                    "keep_nodir": {"supervisor": "boss", "company": "acme"},
                    "no_identity": {
                        "supervisor": "boss",
                        "company": "acme",
                    },
                    "present": {"supervisor": "boss", "company": "acme"},
                }
            },
            "dirs": ["animas/no_identity"],
            "animas": {
                "present": anima_identity(supervisor="boss", company="acme"),
            },
        },
        "cycle": {
            "config": {
                "animas": {
                    "a": {"supervisor": "old_a", "company": "acme"},
                    "b": {"supervisor": "old_b", "company": "beta"},
                }
            },
            "animas": {
                "a": anima_identity(supervisor="b", company="new_a"),
                "b": anima_identity(supervisor="a", company="new_b"),
            },
        },
        "non-dir": {
            "config": {
                "animas": {
                    "real": {"supervisor": "boss", "company": "acme"},
                }
            },
            "animas": {
                "real": anima_identity(supervisor="boss", company="acme"),
            },
            "files": {"animas/plain.txt": "not a directory\n"},
        },
        "empty": {
            "config": {
                "animas": {
                    "ghost": {"supervisor": "boss", "company": "acme"},
                }
            },
        },
        "company": {
            "config": {
                "animas": {
                    "blank": {"supervisor": "boss", "company": "old_co"},
                    "config_only": {
                        "supervisor": "boss",
                        "company": "config_co",
                    },
                }
            },
            "animas": {
                "blank": anima_identity(supervisor="boss", company=""),
                "config_only": anima_identity(supervisor="boss"),
            },
        },
        "unknown": {
            "config": {
                "legacy_top": {"nested": [1, 2, 3]},
                "another_unknown": "keep-me",
                "animas": {
                    "a": {
                        "supervisor": "old",
                        "company": "acme",
                        "legacy_anima_key": {"nested": True},
                        "custom_flag": "yes",
                    }
                },
            },
            # An empty animas directory makes v1 return before loading/writing
            # config, so the unknown keys stay in the file (v1's model_dump
            # would otherwise drop any key not in its Pydantic schema).
            "dirs": ["animas"],
        },
    }


def deep_merge(base: dict, overrides: dict) -> dict:
    for key, value in overrides.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict):
            deep_merge(base[key], value)
        else:
            base[key] = value
    return base


def build_data(data: Path, spec: dict, base_config: dict) -> None:
    data.mkdir(parents=True, exist_ok=True)
    config = deep_merge(json.loads(json.dumps(base_config)), spec["config"])
    write_json(data / "config.json", config)
    animas_dir = data / "animas"
    if spec.get("dirs") or spec.get("animas"):
        animas_dir.mkdir(parents=True, exist_ok=True)
    for rel in spec.get("dirs", []):
        (data / rel).mkdir(parents=True, exist_ok=True)
    for name, files in spec.get("animas", {}).items():
        anima_dir = animas_dir / name
        anima_dir.mkdir(parents=True, exist_ok=True)
        for filename, content in files.items():
            write_text(anima_dir / filename, content)
    # git drops empty directories, so a clean checkout would lose them: give each one a
    # keep.txt. Org sync skips plain files under animas/, so the result is the same.
    for path in sorted(data.rglob("*"), reverse=True):
        if path.is_dir() and not path.is_symlink() and not any(path.iterdir()):
            write_text(path / "keep.txt", "Keeps this directory in git.\n")
    for rel, content in spec.get("files", {}).items():
        write_text(data / rel, content)


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: org_sync.py <fixture-root named org_sync>")
    root = Path(sys.argv[1])
    if root.name != "org_sync":
        raise SystemExit(f"fixture root must be named org_sync, got {root.name!r}")

    temp_root = Path(tempfile.mkdtemp(prefix="org_sync_golden_"))
    try:
        # The v1 import must happen after ANIMAWORKS_DATA_DIR points at our temp dir.
        os.environ["ANIMAWORKS_DATA_DIR"] = str(temp_root.resolve())
        from core.config.schemas import AnimaWorksConfig  # noqa: E402
        from core.org.org_sync import sync_org_structure  # noqa: E402

        base_config = AnimaWorksConfig().model_dump(mode="json")
        root.mkdir(parents=True, exist_ok=True)
        for name in ("seed", "expected"):
            target = root / name
            if target.exists():
                shutil.rmtree(target)
            target.mkdir(parents=True)
        for case_name, spec in cases().items():
            data = temp_root / case_name / "data"
            build_data(data, spec, base_config)
            shutil.copytree(data, root / "seed" / case_name)

            result = sync_org_structure(data / "animas", data / "config.json")

            expected = root / "expected" / case_name
            expected.mkdir(parents=True)
            raw_config = (data / "config.json").read_text(encoding="utf-8")
            (expected / "config.json").write_text(raw_config, encoding="utf-8")
            write_json(expected / "result.json", result)
    finally:
        shutil.rmtree(temp_root)


if __name__ == "__main__":
    main()
