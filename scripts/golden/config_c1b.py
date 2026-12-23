#!/usr/bin/env python3
"""Generate the v1 golden for the C1b config auth/Discord/reload routes.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/config_c1b.py tests/fixtures/rt/config_c1b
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
    raise SystemExit("usage: config_c1b.py <fixture-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "config_c1b":
    raise SystemExit(f"fixture directory must be named 'config_c1b': {OUT}")

if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def write_text(path: Path, text: str, mode: int | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    if mode is not None:
        path.chmod(mode)


def make_fake_bins() -> None:
    fake = OUT / "seed" / "fake"
    if fake.exists():
        shutil.rmtree(fake)
    bin_dir = fake / "bin"
    empty_bin = fake / "empty_bin"
    home_empty = fake / "homes" / "empty"
    home_logged = fake / "homes" / "logged"
    for d in (bin_dir, empty_bin, home_empty, home_logged):
        d.mkdir(parents=True, exist_ok=True)
    # git keeps no empty directory: a clean clone must still have these two.
    for d in (empty_bin, home_empty):
        (d / "keep.txt").write_text("", encoding="utf-8")
    write_text(
        bin_dir / "claude",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'claude 1.0'; exit 0; fi\nexit 1\n",
        0o755,
    )
    write_text(
        bin_dir / "codex",
        "#!/bin/sh\n"
        "if [ \"$1\" = \"--help\" ]; then echo 'codex help'; exit 0; fi\n"
        "if [ \"$1\" = \"login\" ] && [ \"$2\" = \"status\" ]; then\n"
        "  if [ -f \"$HOME/.codex/auth.json\" ]; then echo 'Logged in'; exit 0; fi\n"
        "  echo 'Not logged in'; exit 0\n"
        "fi\n"
        "exit 1\n",
        0o755,
    )
    write_text(home_logged / ".codex" / "auth.json", '{"token":"fake"}\n')


def make_seed_data(data: Path) -> None:
    from core.config.schemas import AnimaWorksConfig

    config = AnimaWorksConfig().model_dump(mode="json")
    config["locale"] = "ja"
    config["setup_complete"] = False
    config["system"] = {"mode": "server", "timezone": "Asia/Tokyo"}
    config["credentials"] = {
        "anthropic": {
            "type": "api_key",
            "api_key": "sk-existing",
            "keys": {"extra": "v"},
            "base_url": "https://anthropic.example",
        },
        "openai": {
            "type": "api_key",
            "api_key": "",
            "keys": {"k": "v"},
            "base_url": "https://example.test/v1",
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
            "supervisor": None,
            "company": None,
            "speciality": "support",
            "model": None,
            "heartbeat_enabled": False,
            "token_budget_monthly": 250,
            "aliases": [],
        },
    }
    config["anima_defaults"] = AnimaWorksConfig().anima_defaults.model_dump(mode="json")
    config["anima_defaults"]["model"] = "claude-sonnet-5-5"
    config["anima_defaults"]["credential"] = "anthropic"
    config["anima_defaults"]["max_tokens"] = 4096
    config["model_modes"] = {"claude-*": "A", "openai/*": "C"}
    config["heartbeat"] = AnimaWorksConfig().heartbeat.model_dump(mode="json")
    config["heartbeat"]["interval_minutes"] = 20
    config["activity_level"] = 100
    config["activity_schedule"] = []
    config["external_messaging"] = AnimaWorksConfig().external_messaging.model_dump(mode="json")
    config["external_messaging"]["discord"].update({
        "enabled": True,
        "guild_id": "guild-1",
        "channel_members": {"100": ["alice"], "200": []},
        "board_mapping": {"100": "board-a"},
    })
    canonical = AnimaWorksConfig.model_validate(config).model_dump(mode="json")
    write_json(data / "config.json", canonical)

    for name, enabled in (("alice", True), ("bob", False), ("carol", True)):
        adir = data / "animas" / name
        write_text(adir / "IDENTITY.md", f"# {name}\n")
        write_json(adir / "status.json", {"enabled": enabled})

    write_text(
        data / "animas/.bootstrap_retries.json",
        json.dumps({"alice": 2, "carol": 1}, indent=2, ensure_ascii=True),
    )
    write_text(
        data / "run/discord_thread_map.json",
        json.dumps(
            {
                "m1": {"anima": "alice", "ts": 4102444800},
                "m2": {"anima": "carol", "ts": 4102444800},
                "m3": {"anima": "alice", "ts": 1},
            },
            indent=2,
            ensure_ascii=True,
        ),
    )
    write_text(
        data / "run/discord_webhooks.json",
        json.dumps(
            {"ch1": {"id": "w1", "token": "tok"}},
            indent=2,
            ensure_ascii=True,
        ),
    )


CASES: list[dict] = [
    {
        "name": "anthropic_get_initial",
        "method": "GET",
        "path": "/api/settings/anthropic-auth",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_get_env_key",
        "method": "GET",
        "path": "/api/settings/anthropic-auth",
        "body": None,
        "env": {"ANTHROPIC_API_KEY": "sk-from-env"},
        "fake": {"claude": True, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_api_key",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": "api_key", "api_key": "  sk-new-anthropic  "},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_missing_key",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": "api_key", "api_key": "   "},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_bad_mode",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": "other", "api_key": "sk"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_login_without_cli",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": "claude_code_login", "api_key": ""},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_login_with_cli",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": "  claude_code_login  ", "api_key": "ignored"},
        "env": {},
        "fake": {"claude": True, "codex": False, "home": "empty"},
    },
    {
        "name": "anthropic_put_wrong_type",
        "method": "PUT",
        "path": "/api/settings/anthropic-auth",
        "body": {"auth_mode": 3, "api_key": []},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_get_initial",
        "method": "GET",
        "path": "/api/settings/openai-auth",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_put_api_key",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "api_key", "api_key": "sk-new-openai"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_put_missing_key",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "api_key", "api_key": ""},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_put_bad_mode",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "other", "api_key": "sk"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_put_codex_without_cli",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "codex_login", "api_key": ""},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "openai_put_codex_not_logged_in",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "codex_login", "api_key": ""},
        "env": {},
        "fake": {"claude": False, "codex": True, "home": "empty"},
    },
    {
        "name": "openai_put_codex_logged_in",
        "method": "PUT",
        "path": "/api/settings/openai-auth",
        "body": {"auth_mode": "codex_login", "api_key": "ignored"},
        "env": {},
        "fake": {"claude": False, "codex": True, "home": "logged"},
    },
    {
        "name": "discord_get_channel_members",
        "method": "GET",
        "path": "/api/discord/channel-members",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_replace",
        "method": "PUT",
        "path": "/api/discord/channel-members/100",
        "body": {"members": [" bob ", "alice", "bob"]},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_remove",
        "method": "PUT",
        "path": "/api/discord/channel-members/100",
        "body": {"members": []},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_new",
        "method": "PUT",
        "path": "/api/discord/channel-members/300",
        "body": {"members": ["alice"]},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_unknown",
        "method": "PUT",
        "path": "/api/discord/channel-members/100",
        "body": {"members": ["alice", "zed", "bob"]},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_bad_list",
        "method": "PUT",
        "path": "/api/discord/channel-members/100",
        "body": {"members": ["alice", 3]},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_not_list",
        "method": "PUT",
        "path": "/api/discord/channel-members/100",
        "body": {"members": "alice"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_put_channel_members_encoded_slash",
        "method": "PUT",
        "path": "/api/discord/channel-members/a%2Fb",
        "body": {"members": ["alice"]},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
    },
    {
        "name": "discord_channels_no_guild",
        "method": "GET",
        "path": "/api/discord/channels",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "discord": {"no_guild": True, "recorded": []},
    },
    {
        "name": "discord_channels_missing_token",
        "method": "GET",
        "path": "/api/discord/channels",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "discord": {"recorded": []},
    },
    {
        "name": "discord_channels_success",
        "method": "GET",
        "path": "/api/discord/channels",
        "body": None,
        "env": {"DISCORD_BOT_TOKEN": "fake-token"},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "discord": {
            "result": [
                {"id": "100", "name": "general", "type": 0, "parent_id": "cat1"},
                {"id": "voice", "name": "vc", "type": 2},
                {"id": "200", "name": "random", "type": 0, "parent_id": None},
                {"id": 300, "name": "nums", "type": 0, "parent_id": 5},
                {"id": "400", "type": 0},
            ],
            "recorded": [],
        },
    },
    {
        "name": "discord_channels_error",
        "method": "GET",
        "path": "/api/discord/channels",
        "body": None,
        "env": {"DISCORD_BOT_TOKEN": "fake-token"},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "discord": {"error": "Discord API error 500: boom", "recorded": []},
    },
    {
        "name": "reload_new_refresh_removed",
        "method": "POST",
        "path": "/api/system/reload",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": ["alice", "ghost"],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "reload_busy_anima",
        "method": "POST",
        "path": "/api/system/reload",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": ["alice", "ghost"],
            "busy": {"alice": {"status": "working", "active_label": "Task X"}},
            "sidecar": {
                "alice": {
                    "is_busy": True,
                    "lanes": ["background-worker:1:t1"],
                    "status": "working",
                    "active_label": "Task X",
                }
            },
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "reload_bootstrap_anima",
        "method": "POST",
        "path": "/api/system/reload",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": ["alice"],
            "busy": {},
            "sidecar": {},
            "bootstrapping": ["alice"],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "reload_streaming_anima",
        "method": "POST",
        "path": "/api/system/reload",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": ["alice"],
            "busy": {"alice": {"status": "busy", "active_label": ""}},
            "sidecar": {
                "alice": {
                    "is_busy": True,
                    "lanes": ["conversation:thread-1"],
                    "status": "busy",
                }
            },
            "bootstrapping": [],
            "streaming": ["alice"],
            "manager": False,
        },
    },
    {
        "name": "reload_disabled_not_added",
        "method": "POST",
        "path": "/api/system/reload",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "hot_reload_slack_ok",
        "method": "POST",
        "path": "/api/system/hot-reload/slack",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "slack_result": {
                "status": "ok",
                "added": ["alice"],
                "removed": [],
                "active_handlers": 1,
            },
        },
    },
    {
        "name": "hot_reload_slack_no_manager",
        "method": "POST",
        "path": "/api/system/hot-reload/slack",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "hot_reload_credentials_ok",
        "method": "POST",
        "path": "/api/system/hot-reload/credentials",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "credentials_result": {
                "status": "ok",
                "slack": {"status": "skipped", "reason": "no_manager"},
                "zoom": {"status": "skipped", "reason": "no_manager"},
            },
        },
    },
    {
        "name": "hot_reload_credentials_no_manager",
        "method": "POST",
        "path": "/api/system/hot-reload/credentials",
        "body": None,
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "rewrite_refs_ok",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": {"source": "alice", "target": "bob"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "manager_result": {
                "config": {"status": "ok", "animas_count": 2},
                "credentials": {"status": "ok"},
                "slack": {"status": "skipped", "reason": "no_manager"},
                "zoom": {"status": "skipped", "reason": "no_manager"},
                "animas": {"status": "skipped", "reason": "no_supervisor"},
            },
            "discord_gateway": True,
            "github_gateway": True,
        },
    },
    {
        "name": "rewrite_refs_config_error",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": {"source": "alice", "target": "bob"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "manager_result": {
                "config": {"status": "ok", "animas_count": 2},
                "credentials": {"status": "ok"},
                "slack": {"status": "ok"},
                "zoom": {"status": "error", "error": "boom"},
                "animas": {"status": "skipped", "reason": "no_supervisor"},
            },
        },
    },
    {
        "name": "rewrite_refs_no_manager",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": {"source": "alice", "target": "bob"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": False,
        },
    },
    {
        "name": "rewrite_refs_same_name",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": {"source": "alice", "target": "alice"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "manager_result": {"config": {"status": "ok"}},
            "discord_gateway": True,
            "github_gateway": True,
        },
    },
    {
        "name": "rewrite_refs_bad_name",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": {"source": "Alice", "target": "bob"},
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "manager_result": {"config": {"status": "ok"}},
            "discord_gateway": True,
            "github_gateway": True,
        },
    },
    {
        "name": "rewrite_refs_invalid_json",
        "method": "POST",
        "path": "/api/system/rewrite-runtime-refs",
        "body": None,
        "raw_body": "{bad",
        "env": {},
        "fake": {"claude": False, "codex": False, "home": "empty"},
        "runtime": {
            "names": [],
            "busy": {},
            "sidecar": {},
            "bootstrapping": [],
            "streaming": [],
            "manager": True,
            "manager_result": {"config": {"status": "ok"}},
            "discord_gateway": True,
            "github_gateway": True,
        },
    },
]

RAW_FILES = [
    "config.json",
    "animas/.bootstrap_retries.json",
    "run/discord_thread_map.json",
    "run/discord_webhooks.json",
]


def raw_files(data: Path) -> dict[str, str]:
    out = {}
    for rel in RAW_FILES:
        path = data / rel
        if path.is_file():
            out[rel] = path.read_text(encoding="utf-8")
    return out


def configure_case_env(fake: dict, env_spec: dict, seed_fake: Path, case_fake) -> None:
    os.environ.pop("ANTHROPIC_API_KEY", None)
    os.environ.pop("OPENAI_API_KEY", None)
    os.environ.pop("ANIMAWORKS_CLAUDE_CLI", None)
    os.environ.pop("ANIMAWORKS_CODEX_PATH", None)
    os.environ.pop("CODEX_PATH", None)
    os.environ.pop("DISCORD_BOT_TOKEN", None)
    for key, value in env_spec.items():
        os.environ[key] = value
    os.environ["HOME"] = str(seed_fake / "homes" / fake["home"])
    os.environ["PATH"] = str(seed_fake / "empty_bin")
    os.environ["USERPROFILE"] = str(seed_fake / "homes" / fake["home"])
    case_fake["claude"] = str(seed_fake / "bin" / "claude") if fake["claude"] else ""
    case_fake["codex"] = str(seed_fake / "bin" / "codex") if fake["codex"] else ""


def run() -> None:
    work = Path(tempfile.mkdtemp(prefix="animaworks-config-c1b-golden-")).resolve()
    try:
        data = work / "data"
        data.mkdir(parents=True, exist_ok=True)
        OUT.mkdir(parents=True, exist_ok=True)
        make_fake_bins()
        seed_fake = (OUT / "seed" / "fake").resolve()
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        make_seed_data(data)

        from fastapi import APIRouter, FastAPI
        from fastapi.testclient import TestClient

        from core.config.io import invalidate_cache
        from core.i18n import t
        from server.routes.config_routes import create_config_router
        import core.platform.claude_code as claude_code
        import core.platform.codex as codex

        case_fake = {"claude": "", "codex": ""}
        claude_code._iter_claude_candidates = lambda: [case_fake["claude"]] if case_fake["claude"] else []
        codex._iter_codex_candidates = lambda: [case_fake["codex"]] if case_fake["codex"] else []

        from server.routes.system import create_system_router
        from core.platform.atomic_io import atomic_write_json

        import core.integrations._discord_client as discord_adapter
        current = {"spec": {}, "recorded": [], "runtime": {}}

        class FakeDiscordClient:
            def __init__(self, token=None):
                current["recorded"].append({"call": "init", "token": token})

            def get_guild_channels(self, guild_id):
                current["recorded"].append(
                    {"call": "get_guild_channels", "guild_id": guild_id}
                )
                spec = current["spec"]
                if spec.get("error"):
                    raise Exception(spec["error"])
                return spec.get("result", [])

            def close(self):
                current["recorded"].append({"call": "close"})

        discord_adapter.DiscordClient = FakeDiscordClient

        class FakeSupervisor:
            def __init__(self, data_dir: Path, spec: dict):
                self._data_dir = data_dir
                self._bootstrapping = set(spec.get("bootstrapping", []))
                self._busy = spec.get("busy", {})
                retries_path = data_dir / "animas/.bootstrap_retries.json"
                try:
                    loaded = json.loads(retries_path.read_text(encoding="utf-8"))
                    self._bootstrap_retry_counts = loaded if isinstance(loaded, dict) else {}
                except Exception:
                    self._bootstrap_retry_counts = {}

            def is_bootstrapping(self, name: str) -> bool:
                return name in self._bootstrapping

            async def send_request(self, name, method="get_status", params=None, timeout=3.0):
                value = self._busy.get(name)
                if value is None:
                    return {"status": "", "active_label": ""}
                return dict(value)

            def _save_bootstrap_retries(self) -> None:
                atomic_write_json(
                    self._data_dir / "animas/.bootstrap_retries.json",
                    self._bootstrap_retry_counts,
                    indent=2,
                    ensure_ascii=True,
                    trailing_newline=False,
                )

            async def start_anima(self, name):
                current["recorded"].append({"call": "start_anima", "name": name})

            async def stop_anima(self, name):
                current["recorded"].append({"call": "stop_anima", "name": name})

            async def restart_anima(self, name):
                current["recorded"].append({"call": "restart_anima", "name": name})

        class FakeStream:
            status = "streaming"

        class FakeStreamRegistry:
            def __init__(self, names):
                self._names = set(names)

            def get_active(self, name, thread_id=None):
                return FakeStream() if name in self._names else None

        class FakeReloadManager:
            def __init__(self, spec: dict):
                self._spec = spec

            async def reload_all(self):
                current["recorded"].append({"call": "reload_all"})
                return self._spec.get(
                    "manager_result",
                    {
                        "config": {"status": "ok"},
                        "credentials": {"status": "ok"},
                        "slack": {"status": "skipped", "reason": "no_manager"},
                        "zoom": {"status": "skipped", "reason": "no_manager"},
                        "animas": {"status": "skipped", "reason": "no_supervisor"},
                    },
                )

            async def reload_slack(self):
                current["recorded"].append({"call": "reload_slack"})
                return self._spec.get("slack_result", {"status": "ok"})

            async def reload_credentials(self):
                current["recorded"].append({"call": "reload_credentials"})
                return self._spec.get("credentials_result", {"status": "ok"})

        class FakeGateway:
            def __init__(self, label: str):
                self._label = label

            def reload(self):
                current["recorded"].append({"call": f"{self._label}_gateway.reload"})
                return None

        app = FastAPI()
        app.state.supervisor = None
        app.state.stream_registry = FakeStreamRegistry([])
        app.state.anima_names = []
        app.state.animas_dir = data / "animas"
        app.state.shared_dir = data
        app.state.reload_manager = None
        app.state.discord_gateway_manager = None
        app.state.github_gateway_manager = None
        api = APIRouter(prefix="/api")
        api.include_router(create_config_router())
        api.include_router(create_system_router())
        app.include_router(api)
        client = TestClient(app)

        seed = OUT / "seed" / "data"
        if seed.exists():
            shutil.rmtree(seed)
        shutil.copytree(data, seed)

        cases_out = []
        for case in CASES:
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(seed, data)
            invalidate_cache()
            codex.get_codex_executable.cache_clear()
            configure_case_env(case.get("fake", {}), case.get("env", {}), seed_fake, case_fake)
            current["spec"] = case.get("discord", {})
            current["recorded"] = []
            runtime = case.get("runtime")
            current["runtime"] = runtime or {}
            app.state.supervisor = None
            app.state.stream_registry = FakeStreamRegistry([])
            app.state.anima_names = []
            app.state.reload_manager = None
            app.state.discord_gateway_manager = None
            app.state.github_gateway_manager = None
            if runtime is not None:
                app.state.supervisor = FakeSupervisor(data, runtime)
                app.state.stream_registry = FakeStreamRegistry(runtime.get("streaming", []))
                app.state.anima_names = list(runtime.get("names", []))
                if runtime.get("manager"):
                    app.state.reload_manager = FakeReloadManager(runtime)
                if runtime.get("discord_gateway"):
                    app.state.discord_gateway_manager = FakeGateway("discord")
                if runtime.get("github_gateway"):
                    app.state.github_gateway_manager = FakeGateway("github")
                import core.messaging.discord_webhooks as discord_webhooks
                discord_webhooks._instance = None
            if case.get("discord", {}).get("no_guild"):
                from core.config.io import load_config
                cfg = load_config()
                cfg.external_messaging.discord.guild_id = ""
                from core.config.schemas import AnimaWorksConfig
                write_json(data / "config.json", AnimaWorksConfig.model_validate(cfg.model_dump(mode="json")).model_dump(mode="json"))
                invalidate_cache()
            headers = {}
            content = None
            if "raw_body" in case:
                headers["Content-Type"] = "application/json"
                content = case["raw_body"]
            elif case["body"] is not None:
                headers["Content-Type"] = "application/json"
                content = json.dumps(case["body"], ensure_ascii=False)
            resp = client.request(
                case["method"],
                case["path"],
                headers=headers,
                content=content,
                follow_redirects=False,
            )
            cases_out.append({
                "name": case["name"],
                "method": case["method"],
                "path": case["path"],
                "body": case["body"],
                "env": case.get("env", {}),
                "fake": case.get("fake", {}),
                "discord": case.get("discord"),
                "runtime": runtime,
                "status": resp.status_code,
                "response_body": resp.content.decode("utf-8"),
                "files": raw_files(data),
                "recorded": current["recorded"],
            })

        write_json(
            OUT / "golden.json",
            {
                "seed": "tests/fixtures/rt/config_c1b/seed/data",
                "cases": cases_out,
            },
        )
        print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    run()
