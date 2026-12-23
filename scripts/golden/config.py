#!/usr/bin/env python3
"""Generate v1 config default/schema + load_model_config golden outputs.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/found/scripts/golden/config.py <fixture-root>
"""
from __future__ import annotations

import json
import os
import shutil
import sys
from pathlib import Path

from core.config.model_config import load_model_config
from core.config.schemas import AnimaWorksConfig


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: config.py <fixture-root>")
    root = Path(sys.argv[1])
    root.mkdir(parents=True, exist_ok=True)

    write_json(root / "v1_defaults.json", AnimaWorksConfig().model_dump(mode="json"))

    # ── Standard fixture ─────────────────────────────────────
    data = root / "data"
    if data.exists():
        shutil.rmtree(data)
    data.mkdir(parents=True)
    config = {
        "locale": "ja",
        "system": {"mode": "server", "timezone": "Asia/Tokyo"},
        "credentials": {
            "anthropic": {"type": "api_key", "api_key": "sk-test", "base_url": None},
            "openai": {"type": "api_key", "keys": {"k": "v"}, "base_url": "https://example.test/v1"},
            "ollama": {"type": "local_llm", "base_url": "http://localhost:11434"},
        },
        "animas": {
            "alice": {
                "supervisor": "boss",
                "company": "acme",
                "speciality": "default-speciality",
                "model": "claude-sonnet-5-5",
                "enabled": True,
                "heartbeat_enabled": True,
                "token_budget_monthly": 500,
                "aliases": ["alice-old"],
            },
            "bob": {
                "supervisor": "alice",
                "speciality": "support",
                "heartbeat_enabled": False,
                "token_budget_monthly": 250,
            },
            "carol": {"model": "claude-sonnet-5-5"},
        },
        "anima_defaults": {
            "model": "claude-sonnet-5-5",
            "credential": "anthropic",
            "max_tokens": 4096,
            "heartbeat_interval_minutes": 45,
        },
        "model_modes": {"claude-*": "A", "openai/*": "C"},
        "heartbeat": {"interval_minutes": 20},
    }
    write_json(data / "config.json", config)
    status = {
        "alice": {
            "model": "openai/gpt-5",
            "credential": "openai",
            "execution_mode": "C",
            "background_model": "gpt-5-mini",
            "background_credential": "openai",
            "thinking_effort": "high",
            "background_thinking_effort": "low",
            "voice_thinking_effort": "medium",
            "fallback_model": "openai/gpt-5-mini",
            "fallback_models": ["claude-sonnet-5-5"],
            "mode_s_auth": "api",
            "max_turns": 12,
            "context_threshold": 0.6,
            "context_absolute_ceiling": 0.8,
            "task_compaction_tokens": 1234,
            "task_compaction_max": 3,
            "max_session_age_hours": 12.5,
            "conversation_history_threshold": 0.4,
            "heartbeat_interval_minutes": 15,
            "role": "manager",
            "enabled": True,
            "company": "acme",
            "extra_mcp_servers": {"x": {"command": "echo"}},
            "speciality": "ops",
            "supervisor": "boss",
            "token_budget_monthly": 1000,
        },
        "bob": {
            "heartbeat_enabled": False,
            "token_budget_monthly": None,
            "speciality": None,
        },
        "carol": {
            "credential": "missing-cred",
        },
        "dave": {
            "enabled": False,
            "max_turns": 3,
            "role": "manager",
        },
    }
    animas_dir = data / "animas"
    for name in ("alice", "bob", "carol", "dave"):
        anima_dir = animas_dir / name
        anima_dir.mkdir(parents=True)
        if name in status:
            write_json(anima_dir / "status.json", status[name])

    results = {}
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data.resolve())
    for name in ("alice", "bob", "carol", "dave"):
        anima_dir = animas_dir / name
        try:
            mc = load_model_config(anima_dir)
            results[name] = {"model_config": mc.model_dump(mode="json")}
        except Exception as exc:
            results[name] = {"error": str(exc.args[0]) if exc.args else str(exc)}

    # ── Local LLM role-preset fixture ────────────────────────
    local_data = root / "local_data"
    if local_data.exists():
        shutil.rmtree(local_data)
    local_data.mkdir(parents=True)
    local_config = {
        "credentials": {
            "ollama": {"type": "local_llm", "base_url": "http://localhost:11434"},
        },
        "anima_defaults": {"credential": "ollama"},
        "local_llm": {
            "base_url": "http://localhost:11434",
            "default_model": "ollama/qwen2.5-coder:14b",
            "presets": {"general": "ollama/glm4:9b", "coding": "ollama/qwen2.5-coder:14b"},
            "role_presets": {
                "engineer": "coding",
                "general": "general",
                "manager": "coding",
            },
        },
    }
    write_json(local_data / "config.json", local_config)
    local_animas = local_data / "animas"
    for name, role in (("eve", "manager"), ("frank", "general"), ("grace", "unknown")):
        anima_dir = local_animas / name
        anima_dir.mkdir(parents=True)
        write_json(anima_dir / "status.json", {"role": role})
    os.environ["ANIMAWORKS_DATA_DIR"] = str(local_data.resolve())
    for name in ("eve", "frank", "grace"):
        try:
            mc = load_model_config(local_animas / name)
            results[f"local_{name}"] = {"model_config": mc.model_dump(mode="json")}
        except Exception as exc:
            results[f"local_{name}"] = {"error": str(exc.args[0]) if exc.args else str(exc)}
    write_json(root / "model_config_golden.json", results)


if __name__ == "__main__":
    main()
