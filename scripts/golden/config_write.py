#!/usr/bin/env python3
"""Generate the v1 golden for `PUT /api/system/config/value` and `/wizard`.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/config_write.py tests/fixtures/rt/config_write

Every case starts from the same DATA fixture (two animas, credentials, activity_level
100) and sends one request through v1's FastAPI config router mounted under /api,
with `app.state.supervisor = None`. The raw response, raw config.json text, and every
status.json text under animas/ are recorded. No values are masked.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))

if len(sys.argv) != 2:
    raise SystemExit("usage: config_write.py <fixture-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "config_write":
    raise SystemExit(f"fixture directory must be named 'config_write': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def status_files(data: Path) -> dict[str, str]:
    animas = data / "animas"
    if not animas.is_dir():
        return {}
    paths = sorted(
        (p for p in animas.glob("*/status.json") if p.is_file()),
        key=lambda p: p.relative_to(data).as_posix(),
    )
    return {
        p.relative_to(data).as_posix(): p.read_text(encoding="utf-8")
        for p in paths
    }


def make_seed_data(data: Path) -> None:
    # Import v1 core only after ANIMAWORKS_DATA_DIR points at our temp DATA.
    from core.config.schemas import AnimaWorksConfig

    config = AnimaWorksConfig().model_dump(mode="json")
    config["locale"] = "ja"
    config["system"] = {"mode": "server", "timezone": "Asia/Tokyo"}
    config["credentials"] = {
        "anthropic": {
            "type": "api_key",
            "api_key": "sk-test",
            "keys": {},
            "base_url": None,
        },
        "openai": {
            "type": "api_key",
            "api_key": "",
            "keys": {"k": "v"},
            "base_url": "https://example.test/v1",
        },
        "ollama": {
            "type": "local_llm",
            "api_key": "",
            "keys": {},
            "base_url": "http://localhost:11434",
        },
    }
    config["animas"] = {
        "alice": {
            "supervisor": "bob",
            "company": "acme",
            "speciality": "default-speciality",
            "model": "claude-sonnet-5-5",
            "heartbeat_enabled": True,
            "token_budget_monthly": 500,
            "aliases": ["alice-old"],
        },
        "bob": {
            "supervisor": "alice",
            "company": None,
            "speciality": "support",
            "model": None,
            "heartbeat_enabled": False,
            "token_budget_monthly": 250,
            "aliases": [],
        },
    }
    config["anima_defaults"] = AnimaWorksConfig().anima_defaults.model_dump(
        mode="json"
    )
    config["anima_defaults"]["model"] = "claude-sonnet-5-5"
    config["anima_defaults"]["credential"] = "anthropic"
    config["anima_defaults"]["max_tokens"] = 4096
    config["model_modes"] = {"claude-*": "A", "openai/*": "C"}
    config["heartbeat"] = AnimaWorksConfig().heartbeat.model_dump(mode="json")
    config["heartbeat"]["interval_minutes"] = 20
    config["activity_level"] = 100
    config["activity_schedule"] = []

    canonical = AnimaWorksConfig.model_validate(config).model_dump(mode="json")
    write_json(data / "config.json", canonical)

    alice_status = {
        "model": "claude-sonnet-5-5",
        "fallback_model": None,
        "fallback_models": [],
        "max_tokens": 8192,
        "credential": "anthropic",
        "context_threshold": 0.5,
        "context_absolute_ceiling": 0.75,
        "task_compaction_tokens": 0,
        "task_compaction_max": 6,
        "max_session_age_hours": 24.0,
        "conversation_history_threshold": 0.3,
        "execution_mode": "A",
        "thinking": False,
        "thinking_effort": "high",
        "heartbeat_interval_minutes": 30,
        "heartbeat_enabled": True,
        "max_turns": 12,
        "role": "manager",
        "enabled": True,
        "company": "acme",
        "speciality": "default-speciality",
        "supervisor": "bob",
        "token_budget_monthly": 1000,
        "mode_s_auth": "api",
    }
    bob_status = {
        "model": "claude-sonnet-5-5",
        "credential": "anthropic",
        "heartbeat_enabled": False,
        "token_budget_monthly": 250,
        "role": "general",
        "enabled": True,
        "speciality": "support",
        "supervisor": "alice",
    }
    write_json(data / "animas" / "alice" / "status.json", alice_status)
    write_json(data / "animas" / "bob" / "status.json", bob_status)


CASES: list[tuple[str, str, dict]] = [
    # Plain config keys and scaffolds.
    (
        "plain_locale",
        "/api/system/config/value",
        {"key": "locale", "value": "en"},
    ),
    (
        "nested_credential_scaffold",
        "/api/system/config/value",
        {"key": "credentials.newcred.api_key", "value": "sk-new"},
    ),
    (
        "new_anima_scaffold",
        "/api/system/config/value",
        {"key": "animas.carol.heartbeat_enabled", "value": False},
    ),
    # activity_level.
    (
        "activity_level_ok",
        "/api/system/config/value",
        {"key": "activity_level", "value": 150},
    ),
    (
        "activity_level_out_of_range",
        "/api/system/config/value",
        {"key": "activity_level", "value": 401},
    ),
    (
        "activity_level_bool",
        "/api/system/config/value",
        {"key": "activity_level", "value": True},
    ),
    # activity_schedule (all entries level 100, same as the initial activity_level,
    # so the result does not depend on the wall-clock time).
    (
        "activity_schedule_ok",
        "/api/system/config/value",
        {
            "key": "activity_schedule",
            "value": [{"start": "08:00", "end": "20:00", "level": 100}],
        },
    ),
    (
        "activity_schedule_25_entries",
        "/api/system/config/value",
        {
            "key": "activity_schedule",
            "value": [
                {
                    "start": f"{i % 24:02d}:00",
                    "end": f"{(i + 1) % 24:02d}:00",
                    "level": 100,
                }
                for i in range(25)
            ],
        },
    ),
    (
        "activity_schedule_bad_entry",
        "/api/system/config/value",
        {
            "key": "activity_schedule",
            "value": [{"end": "20:00", "level": 100}],
        },
    ),
    # Every legacy status field.
    (
        "legacy_model",
        "/api/system/config/value",
        {"key": "animas.alice.model", "value": "openai/gpt-6"},
    ),
    (
        "legacy_fallback_model",
        "/api/system/config/value",
        {"key": "animas.alice.fallback_model", "value": "claude-sonnet-5-5"},
    ),
    (
        "legacy_max_tokens",
        "/api/system/config/value",
        {"key": "animas.alice.max_tokens", "value": 4096},
    ),
    (
        "legacy_credential",
        "/api/system/config/value",
        {"key": "animas.alice.credential", "value": "openai"},
    ),
    (
        "legacy_context_threshold",
        "/api/system/config/value",
        {"key": "animas.alice.context_threshold", "value": 0.7},
    ),
    (
        "legacy_context_absolute_ceiling",
        "/api/system/config/value",
        {"key": "animas.alice.context_absolute_ceiling", "value": 0.9},
    ),
    (
        "legacy_task_compaction_tokens",
        "/api/system/config/value",
        {"key": "animas.alice.task_compaction_tokens", "value": 1234},
    ),
    (
        "legacy_task_compaction_max",
        "/api/system/config/value",
        {"key": "animas.alice.task_compaction_max", "value": 3},
    ),
    (
        "legacy_max_session_age_hours",
        "/api/system/config/value",
        {"key": "animas.alice.max_session_age_hours", "value": 12.5},
    ),
    (
        "legacy_conversation_history_threshold",
        "/api/system/config/value",
        {
            "key": "animas.alice.conversation_history_threshold",
            "value": 0.4,
        },
    ),
    (
        "legacy_execution_mode",
        "/api/system/config/value",
        {"key": "animas.alice.execution_mode", "value": "C"},
    ),
    (
        "legacy_thinking",
        "/api/system/config/value",
        {"key": "animas.alice.thinking", "value": True},
    ),
    (
        "legacy_heartbeat_interval",
        "/api/system/config/value",
        {"key": "animas.alice.heartbeat_interval_minutes", "value": 30},
    ),
    (
        "legacy_heartbeat_interval_zero",
        "/api/system/config/value",
        {"key": "animas.alice.heartbeat_interval_minutes", "value": 0},
    ),
    (
        "legacy_heartbeat_interval_1441",
        "/api/system/config/value",
        {
            "key": "animas.alice.heartbeat_interval_minutes",
            "value": 1441,
        },
    ),
    (
        "legacy_supervisor",
        "/api/system/config/value",
        {"key": "animas.alice.supervisor", "value": "alice"},
    ),
    (
        "legacy_speciality",
        "/api/system/config/value",
        {"key": "animas.alice.speciality", "value": "engineering"},
    ),
    (
        "legacy_supervisor_unknown_anima",
        "/api/system/config/value",
        {"key": "animas.ghost.supervisor", "value": "alice"},
    ),
    # Anima name validation, including Python's trailing-newline rule.
    (
        "bad_anima_name",
        "/api/system/config/value",
        {"key": "animas.Bad.model", "value": "openai/gpt-6"},
    ),
    (
        "anima_name_trailing_newline",
        "/api/system/config/value",
        {"key": "animas.alice\n.model", "value": "openai/gpt-6"},
    ),
    # Path and validation errors.
    (
        "empty_key",
        "/api/system/config/value",
        {"key": "", "value": 1},
    ),
    (
        "empty_key_part",
        "/api/system/config/value",
        {"key": "a..b", "value": 1},
    ),
    (
        "value_fails_config_validation",
        "/api/system/config/value",
        {"key": "locale", "value": 123},
    ),
    (
        "missing_key",
        "/api/system/config/value",
        {"value": 1},
    ),
    (
        "non_string_key",
        "/api/system/config/value",
        {"key": 123, "value": 1},
    ),
    # Wizard.
    (
        "wizard_ok",
        "/api/system/config/wizard",
        {
            "credentials": {
                "openai": {
                    "type": "api_key",
                    "api_key": "sk-new",
                    "keys": {},
                    "base_url": None,
                },
                "newcred": {
                    "type": "local_llm",
                    "api_key": "",
                    "keys": {},
                    "base_url": "http://localhost:11434",
                },
            },
            "anima_names": ["alice", "carol"],
            "status_updates": {
                "bob": {"model": "openai/gpt-6", "credential": "openai"},
                "alice": {"model": "claude-sonnet-5-5", "credential": "openai"},
            },
        },
    ),
    (
        "wizard_bad_credential",
        "/api/system/config/wizard",
        {
            "credentials": {
                "bad": {
                    "type": "api_key",
                    "api_key": 42,
                    "keys": {},
                    "base_url": None,
                }
            },
            "anima_names": [],
            "status_updates": {},
        },
    ),
    (
        "wizard_bad_credentials_field_type",
        "/api/system/config/wizard",
        {
            "credentials": "wrong",
            "anima_names": [],
            "status_updates": {},
        },
    ),
    (
        "wizard_bad_anima_names_field_type",
        "/api/system/config/wizard",
        {
            "credentials": {},
            "anima_names": "alice",
            "status_updates": {},
        },
    ),
    (
        "wizard_bad_status_updates_field_type",
        "/api/system/config/wizard",
        {
            "credentials": {},
            "anima_names": [],
            "status_updates": [],
        },
    ),
    (
        "wizard_bad_status_value_field_type",
        "/api/system/config/wizard",
        {
            "credentials": {},
            "anima_names": [],
            "status_updates": {"alice": "wrong"},
        },
    ),
]


def run() -> None:
    work = Path(
        tempfile.mkdtemp(prefix="animaworks-config-write-golden-")
    ).resolve()
    try:
        data = work / "data"
        data.mkdir(parents=True, exist_ok=True)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        make_seed_data(data)

        from fastapi import APIRouter, FastAPI
        from fastapi.testclient import TestClient

        from core.config.io import invalidate_cache
        from server.routes.config_routes import create_config_router

        app = FastAPI()
        app.state.supervisor = None
        api = APIRouter(prefix="/api")
        api.include_router(create_config_router())
        app.include_router(api)
        client = TestClient(app)

        seed = OUT / "seed" / "data"
        if seed.exists():
            shutil.rmtree(seed)
        shutil.copytree(data, seed)

        cases_out = []
        for name, path, body in CASES:
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(seed, data)
            invalidate_cache()
            resp = client.request(
                "PUT",
                path,
                headers={"Content-Type": "application/json"},
                content=json.dumps(body, ensure_ascii=False),
                follow_redirects=False,
            )
            cases_out.append(
                {
                    "name": name,
                    "method": "PUT",
                    "path": path,
                    "body": body,
                    "status": resp.status_code,
                    "response_body": resp.content.decode("utf-8"),
                    "config": (data / "config.json").read_text(encoding="utf-8"),
                    "statuses": status_files(data),
                }
            )

        OUT.mkdir(parents=True, exist_ok=True)
        write_json(
            OUT / "golden.json",
            {
                "seed": "tests/fixtures/rt/config_write/seed/data",
                "cases": cases_out,
            },
        )
        print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    run()
