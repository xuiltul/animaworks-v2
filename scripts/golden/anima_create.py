#!/usr/bin/env python3
"""Generate the v1 POST /api/internal/anima/create golden fixture.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/anima_create.py tests/fixtures/rt/anima_create

The output directory must be exactly ``tests/fixtures/rt/anima_create``. Each
case is driven through v1's FastAPI internal create handler against a fresh
synthetic DATA tree inside a temporary directory removed in ``finally``.
``ANIMAWORKS_DATA_DIR`` points at the temp DATA before v1 imports; HOME is left
untouched so an empty-HOME run produces identical output and stays empty.
"""
from __future__ import annotations

import copy
import datetime as _dt
import json
import os
import re
import shutil
import sys
import tempfile
from datetime import timedelta, timezone
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
EXPECTED_OUT = (ROOT / "tests" / "fixtures" / "rt" / "anima_create").resolve()
SEED_CONFIG_SOURCE = ROOT / "tests" / "fixtures" / "rt" / "anima_admin" / "seed" / "data" / "config.json"

if len(sys.argv) != 2:
    raise SystemExit("usage: anima_create.py tests/fixtures/rt/anima_create")
OUT = Path(sys.argv[1]).resolve()
if OUT != EXPECTED_OUT:
    raise SystemExit(f"refusing output directory other than {EXPECTED_OUT}: {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

# Freeze wall-clock time before importing v1 modules so bootstrap timestamps are
# deterministic even before normalization.
BASE = _dt.datetime(2026, 12, 22, 10, 20, 30, 123456, tzinfo=timezone(timedelta(hours=9)))
CLOCK = {"now": BASE}
_real_datetime = _dt.datetime


class FrozenDateTime(_real_datetime):
    @classmethod
    def now(cls, tz=None):
        now = CLOCK["now"]
        return now.astimezone(tz) if tz is not None else now.replace(tzinfo=None)

    @classmethod
    def utcnow(cls):
        return CLOCK["now"].astimezone(timezone.utc).replace(tzinfo=None)


_dt.datetime = FrozenDateTime

WORK = Path(tempfile.mkdtemp(prefix="animaworks-anima-create-")).resolve()
ISO_RE = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})")
STAMP_RE = re.compile(r"\d{8}_\d{6}")


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def deep_merge(target: dict, patch: dict) -> dict:
    out = copy.deepcopy(target)
    for key, value in patch.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key] = deep_merge(out[key], value)
        else:
            out[key] = copy.deepcopy(value)
    return out


def normalize_string(value: str, data: Path) -> str:
    value = ISO_RE.sub("<NOW>", value)
    value = STAMP_RE.sub("<STAMP>", value)
    return value.replace(str(data), "<DATA>")


def normalize(value, data: Path):
    if isinstance(value, str):
        return normalize_string(value, data)
    if isinstance(value, list):
        return [normalize(item, data) for item in value]
    if isinstance(value, dict):
        return {normalize_string(str(key), data): normalize(item, data) for key, item in value.items()}
    return value


def expand_data(value, data: Path):
    if isinstance(value, str):
        return value.replace("<DATA>", str(data))
    if isinstance(value, list):
        return [expand_data(item, data) for item in value]
    if isinstance(value, dict):
        return {key: expand_data(item, data) for key, item in value.items()}
    return value


def tree_listing(data: Path) -> list[str]:
    entries = []
    for path in sorted(data.rglob("*")):
        rel = path.relative_to(data).as_posix()
        entries.append(rel + ("/" if path.is_dir() else ""))
    return entries


def file_map(data: Path) -> dict[str, str]:
    out: dict[str, str] = {}
    for path in sorted(data.rglob("*")):
        if path.is_file():
            out[path.relative_to(data).as_posix()] = path.read_text(encoding="utf-8")
    return out


JA_SHEET = """# Character: Haruka

## 基本プロフィール

| 項目 | 設定 |
|------|------|
| 英名 | haruka |
| 上司 | lead |
| モデル | claude-sonnet-5-5 |
| 実行モード | autonomous |
| credential | anthropic |
| 役職/専門 | Platform Engineer |

## 性格・キャラクター

### プロフィール

明るく好奇心旺盛なエンジニア。

### 価値観

正確さと透明性を大切にする。

## 役割・行動方針

- 変更前に既存の挙動を確認する
- テストで根拠を示す

## 権限

# ファイル操作

- {animaworks_home}/projects/{name}: 読み書き
- /tmp: 読み書き

# コマンド実行

- cargo test: テスト
- git status: 確認

# 実行できないコマンド

- rm

# 外部ツール

- slack: OK

# ツール作成

- personal: yes
- shared: no
"""

EN_SHEET = """# Character: Dana

## Basic Information

| Field | Value |
|-------|-------|
| Name | dave |
| Supervisor | boss |
| Model | gpt-5 |
| Execution Mode | assisted |
| credential | openai |
| Role/Specialty | Research Lead |

## Personality

### Profile

Curious researcher who checks sources twice.

### Working Style

Prefers small reproducible experiments.

## Role & Guidelines

- Verify assumptions against primary sources
- Report uncertainty explicitly

## Permissions

# File Operations

- {animaworks_home}/research/{name}: read/write

# Executable Commands

- python3: analysis

# External Tools

- web: OK
"""

SIMPLE_JA = """# Character: Misty

## 基本情報

| 項目 | 設定 |
|------|------|
| 英名 | misty |
| モデル | gpt-5 |
| credential | openai |

## 人格

落ち着いて丁寧に説明する。

## 役割・行動方針

- 小さく検証してから実装する
"""

FALLBACK_JA = """# Character: Fumi

## 基本プロフィール

| 項目 | 設定 |
|------|------|
| 英名 | fumi |
| 上司 | なし |
| 実行モード | autonomous / assisted |
| 役職/専門 | なし |

## 性格

→ SOUL.md

## 役割・行動方針

→ AGENTS.md
"""

OLLAMA_JA = """# Character: Ophelia

## 基本情報

| 項目 | 設定 |
|------|------|
| 英名 | ophelia |
| モデル | claude-custom |
| 役職/専門 | 運用担当 |

## 人格

### プロフィール

ローカルモデルを好む運用担当。

## 役割・行動方針

- ローカル環境で検証する
"""

INVALID_SHEET = """# Character: Nope

## 人格

性格だけがあるシート。
"""

CASE_DEFS = [
    {
        "id": "blank-ja",
        "request_body": {"creation_type": "blank", "name": "alice"},
    },
    {
        "id": "blank-en",
        "request_body": {"creation_type": "blank", "name": "bob"},
        "config_patch": {"locale": "en"},
    },
    {
        "id": "template-en",
        "request_body": {"creation_type": "template", "template": "dev-engineer", "name": "tara"},
        "config_patch": {"locale": "en"},
    },
    {
        "id": "sheet-ja",
        "request_body": {
            "character_sheet_content": JA_SHEET,
            "supervisor": "boss",
            "role": "engineer",
        },
    },
    {
        "id": "sheet-path-en",
        "request_body": {
            "character_sheet_path": "<DATA>/sheet.md",
            "name": "dave",
            "role": "researcher",
        },
        "seed_files": {"sheet.md": EN_SHEET},
    },
    {
        "id": "sheet-fallback",
        "request_body": {
            "character_sheet_content": FALLBACK_JA,
            "name": "fumi",
            "calling_anima": "caller",
        },
    },
    {
        "id": "sheet-unknown-role",
        "request_body": {
            "character_sheet_content": SIMPLE_JA,
            "name": "misty",
            "role": "mystery",
        },
    },
    {
        "id": "sheet-ollama",
        "request_body": {
            "character_sheet_content": OLLAMA_JA,
            "name": "ophelia",
            "role": "ops",
        },
        "config_patch": {"locale": "ja", "anima_defaults": {"credential": "ollama"}},
    },
    {
        "id": "name-invalid",
        "request_body": {"creation_type": "blank", "name": "Bad Name"},
    },
    {
        "id": "blank-missing-name",
        "request_body": {"creation_type": "blank", "name": ""},
    },
    {
        "id": "template-invalid",
        "request_body": {"creation_type": "template", "template": "../escape", "name": "x"},
    },
    {
        "id": "template-missing",
        "request_body": {"creation_type": "template", "template": "missing-template", "name": "x"},
    },
    {
        "id": "sheet-invalid",
        "request_body": {"character_sheet_content": INVALID_SHEET},
    },
    {
        "id": "exists",
        "request_body": {"creation_type": "blank", "name": "alice"},
        "seed_files": {
            "animas/alice/IDENTITY.md": "# Identity: alice\n\nExisting anima.\n",
            "animas/alice/status.json": "{}\n",
        },
    },
]


def build_base_config() -> dict:
    config = json.loads(SEED_CONFIG_SOURCE.read_text(encoding="utf-8"))
    config["animas"] = {}
    config["server"]["internal_api_auth"] = "off"
    return config


def write_seed_case(data: Path, base_config: dict, case: dict) -> None:
    data.mkdir(parents=True, exist_ok=True)
    config = deep_merge(base_config, case.get("config_patch") or {})
    write_json(data / "config.json", config)
    (data / "animas").mkdir(exist_ok=True)
    for rel, content in (case.get("seed_files") or {}).items():
        target = data / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")


def patch_factory_locale() -> None:
    import core.anima.factory as factory
    from core.paths import _get_locale, normalize_locale

    loc = normalize_locale(_get_locale())
    template_dir = None
    for fallback in dict.fromkeys([loc, "en", "ja"]):
        candidate = factory.TEMPLATES_DIR / fallback / "anima_templates"
        if candidate.exists():
            template_dir = candidate
            break
    if template_dir is None:
        template_dir = factory.TEMPLATES_DIR / "ja" / "anima_templates"
    factory.ANIMA_TEMPLATES_DIR = template_dir
    factory.BLANK_TEMPLATE_DIR = template_dir / "_blank"
    bootstrap_dir = None
    for fallback in dict.fromkeys([loc, "en", "ja"]):
        candidate = factory.TEMPLATES_DIR / fallback / "BOOTSTRAP.md"
        if candidate.exists():
            bootstrap_dir = candidate
            break
    if bootstrap_dir is None:
        bootstrap_dir = factory.TEMPLATES_DIR / "ja" / "BOOTSTRAP.md"
    factory.BOOTSTRAP_TEMPLATE = bootstrap_dir


def main() -> None:
    base_config = build_base_config()
    boot_data = WORK / "boot_data"
    write_seed_case(boot_data, base_config, {"id": "boot"})
    os.environ["ANIMAWORKS_DATA_DIR"] = str(boot_data)
    os.environ.pop("ANIMAWORKS_TEMPLATES_DIR", None)

    from fastapi import FastAPI
    from fastapi.testclient import TestClient
    import core.config.env_slots as env_slots
    import core.config.io as config_io
    import core.time_utils as time_utils
    import server.routes.internal as internal_routes

    # Avoid touching a real .env (project or HOME) during registration.
    env_slots.ensure_slack_env_slots = lambda _name: False
    time_utils.now_local = lambda: BASE
    time_utils.now_iso = lambda: BASE.isoformat()
    try:
        import core.anima.bootstrap_state as bootstrap_state

        bootstrap_state.now_local = lambda: BASE
        bootstrap_state.now_iso = lambda: BASE.isoformat()
    except Exception:
        pass

    app = FastAPI()
    app.state.internal_auth = None
    app.state.ws_manager = None
    app.include_router(internal_routes.create_internal_router(), prefix="/api")
    client = TestClient(app)

    cases_out = []
    for case in CASE_DEFS:
        data = WORK / "cases" / case["id"] / "data"
        write_seed_case(data, base_config, case)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        config_io.invalidate_cache()
        CLOCK["now"] = BASE
        patch_factory_locale()

        request_body_raw = expand_data(case["request_body"], data)
        response = client.post(
            "/api/internal/anima/create",
            json=request_body_raw,
        )
        try:
            body_json = response.json()
        except Exception:
            body_json = None
        entry = {
            "id": case["id"],
            "method": "POST",
            "path": "/api/internal/anima/create",
            "request_body": case["request_body"],
            "config_patch": case.get("config_patch") or {},
            "seed_files": case.get("seed_files") or {},
            "status": response.status_code,
            "body_json": body_json,
            "tree": tree_listing(data),
            "files": file_map(data),
        }
        cases_out.append(normalize(entry, data))

    OUT.mkdir(parents=True, exist_ok=True)
    seed_out = OUT / "seed"
    seed_out.mkdir(parents=True, exist_ok=True)
    write_json(seed_out / "config.json", base_config)
    write_json(OUT / "expected.json", {"cases": cases_out})
    print(f"wrote {len(cases_out)} cases to {OUT / 'expected.json'}")


try:
    main()
finally:
    shutil.rmtree(WORK, ignore_errors=True)
