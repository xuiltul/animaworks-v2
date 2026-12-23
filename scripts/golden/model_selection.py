#!/usr/bin/env python3
"""Generate v1 model fallback/selection/activity golden outputs.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture>/data .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/cyc1/scripts/golden/model_selection.py <fixture-root>
"""
from __future__ import annotations

import importlib.util
import json
import os
import shutil
import sys
import time
from datetime import datetime
from pathlib import Path

from core.activity.logger import ActivityLogger
from core.config.io import load_config
from core.config.model_config import (
    fallback_event_meta,
    load_model_config,
    resolve_model_selection,
    resolve_unavailable_model_config,
)
from core.execution import busy_probe as busy_mod
from core.execution.fallback_activity import (
    has_partial_execution,
    preflight_fallback_config,
    runtime_fallback_config,
)
from core.llm.guard import rate_guard as rate_guard_mod

FIXED_ISO = "2026-03-01T12:00:00+09:00"
FIXED_TS = datetime.fromisoformat(FIXED_ISO).timestamp()
MODEL_FIELDS = [
    "model",
    "execution_mode",
    "resolved_mode",
    "credential",
    "credential_type",
    "api_key",
    "api_key_env",
    "api_base_url",
    "extra_keys",
    "mode_s_auth",
    "background_credential",
    "background_model",
    "thinking_effort",
    "fallback_models",
    "fallback_model",
]


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def subset(mc) -> dict:
    return {field: getattr(mc, field) for field in MODEL_FIELDS}


class FakeTime:
    def __init__(self) -> None:
        self.current = FIXED_TS
        self.real_monotonic = time.monotonic

    def time(self) -> float:
        return self.current

    def monotonic(self) -> float:
        return self.real_monotonic()


def clear_guard_files(data: Path) -> None:
    shared = data / "shared"
    shared.mkdir(parents=True, exist_ok=True)
    for name in (
        "llm_rate_guard.json",
        "llm_rate_guard_history.jsonl",
        "llm_rate_guard.lock",
    ):
        p = shared / name
        if p.exists():
            p.unlink()


def read_guard_state(data: Path) -> dict:
    p = data / "shared" / "llm_rate_guard.json"
    if not p.exists():
        return {}
    return json.loads(p.read_text(encoding="utf-8"))


def clear_activity(anima_dir: Path) -> None:
    log_dir = anima_dir / "activity_log"
    if log_dir.exists():
        shutil.rmtree(log_dir)


def read_activity(anima_dir: Path) -> list[dict]:
    log_dir = anima_dir / "activity_log"
    if not log_dir.exists():
        return []
    entries: list[dict] = []
    for path in sorted(log_dir.glob("*.jsonl")):
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                entries.append(json.loads(line))
    return entries


def setup_guard(data: Path, cfg, fake_time: FakeTime, scenario: str) -> dict:
    clear_guard_files(data)
    fake_time.current = FIXED_TS
    state_path = data / "shared" / "llm_rate_guard.json"
    guard = rate_guard_mod.LlmRateGuard(config=cfg.llm_rate_guard, path=state_path)
    if scenario == "none":
        pass
    elif scenario == "primary_blocked":
        guard.report_block("openai:codex", 120.0, "rate_limit")
    elif scenario == "two_blocked":
        guard.report_block("openai:codex", 120.0, "rate_limit")
        guard.report_block("openai:api", 60.0, "rate_limit")
    elif scenario == "api_blocked":
        guard.report_block("openai:api", 120.0, "rate_limit")
    elif scenario == "s_blocked":
        guard.report_block("anthropic:api", 120.0, "rate_limit")
    elif scenario == "expired":
        fake_time.current = FIXED_TS - 200.0
        guard.report_block("openai:codex", 100.0, "rate_limit")
        fake_time.current = FIXED_TS
    else:
        raise ValueError(f"unknown guard scenario: {scenario}")
    return read_guard_state(data)


def make_config() -> dict:
    return {
        "locale": "ja",
        "system": {"mode": "server", "timezone": "Asia/Tokyo"},
        "credentials": {
            "anthropic": {"type": "api_key", "api_key": "anth-key", "base_url": None},
            "openai": {"type": "api_key", "keys": {"k": "v"}, "base_url": "https://openai.test/v1"},
            "deepseek": {"type": "api_key", "api_key": "ds-key", "base_url": "http://gateway.test/v1"},
            "grok": {"type": "api_key", "api_key": "grok-key", "base_url": None},
            "google": {"type": "api_key", "api_key": "google-key", "base_url": None},
        },
        "anima_defaults": {
            "model": "claude-sonnet-5-5",
            "credential": "anthropic",
            "background_credential": "deepseek",
            "background_thinking_effort": "high",
        },
        "model_modes": {
            "codex/*": "C",
            "claude-*": "S",
            "grok/*": "X",
            "agy/*": "Y",
            "openai/deepseek-*": "A",
        },
        "heartbeat": {"interval_minutes": 20},
        "llm_rate_guard": {
            "enabled": True,
            "default_block_seconds": 60,
            "max_block_seconds": 600,
            "quota_block_seconds": 1800,
            "max_quota_block_seconds": 14400,
        },
    }


def make_models_json() -> dict:
    return {
        "codex/*": {"mode": "C"},
        "claude-*": {"mode": "S"},
        "grok/*": {"mode": "X"},
        "agy/*": {"mode": "Y"},
        "openai/deepseek-*": {
            "mode": "A",
            "credential": "deepseek",
            "busy_probe": {
                "metrics_url": "http://busy.test/metrics",
                "max_running": 2,
                "max_waiting": 0,
            },
        },
    }


def make_statuses() -> dict:
    return {
        "alice": {
            "model": "codex/gpt-6.1-sol",
            "execution_mode": "C",
            "credential": "openai",
            "fallback_models": [
                "c:codex/gpt-6.1-sol",
                "x:grok/grok-4.7",
                "a:openai/deepseek-v4.1-flash-1017",
                "s:claude-sonnet-5-5",
            ],
            "background_model": "a:openai/deepseek-v4.1-flash-1017",
            "background_credential": "deepseek",
            "thinking_effort": "medium",
            "background_thinking_effort": "high",
        },
        "bob": {
            "model": "codex/gpt-6.1-sol",
            "execution_mode": "C",
            "credential": "openai",
            "fallback_models": [
                "y:agy/gemini-4-neon",
                "x:grok/grok-4.7",
                "a:openai/deepseek-v4.1-flash-1017",
                "s:claude-sonnet-5-5",
            ],
        },
        "carol": {
            "model": "claude-sonnet-5-5",
            "execution_mode": "S",
            "credential": "anthropic",
            "mode_s_auth": "api",
            "fallback_models": [
                "y:agy/gemini-4-neon",
                "a:openai/deepseek-v4.1-flash-1017",
                "c:codex/gpt-6.1-sol",
            ],
        },
        "dave": {
            "model": "openai/deepseek-v4.1-flash-1017",
            "execution_mode": "A",
            "credential": "deepseek",
            "fallback_models": [
                "s:claude-sonnet-5-5",
                "c:codex/gpt-6.1-sol",
            ],
        },
        "frank": {
            "model": "codex/gpt-6.1-sol",
            "execution_mode": "C",
            "credential": "openai",
            "fallback_models": [
                "c:codex/gpt-6.1-sol",
                "x:grok/grok-4.7",
                "y:agy/gemini-4-neon",
            ],
        },
    }


def generate_fixture(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    bin_dir = root / "bin"
    if bin_dir.exists():
        shutil.rmtree(bin_dir)
    bin_dir.mkdir(parents=True)
    claude = bin_dir / "claude"
    claude.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    claude.chmod(0o755)

    data = root / "data"
    if data.exists():
        shutil.rmtree(data)
    data.mkdir(parents=True)
    write_json(data / "config.json", make_config())
    write_json(data / "models.json", make_models_json())
    animas_dir = data / "animas"
    statuses = make_statuses()
    for name, status in statuses.items():
        anima_dir = animas_dir / name
        anima_dir.mkdir(parents=True)
        write_json(anima_dir / "status.json", status)
    clear_guard_files(data)


def install_monkeypatches(fake_time: FakeTime):
    rate_guard_mod.time = fake_time
    import core.activity.logger as activity_logger

    activity_logger.now_iso = lambda: FIXED_ISO
    # Guard activity import path freezes now_iso at module import time.
    for name, mod in list(sys.modules.items()):
        if mod is None or not name.startswith("core."):
            continue
        if getattr(mod, "now_iso", None) is not None and name.endswith(".fallback_activity"):
            mod.now_iso = lambda: FIXED_ISO
    orig_find_spec = importlib.util.find_spec
    orig_which = shutil.which
    return orig_find_spec, orig_which


def run_case(
    root: Path,
    data: Path,
    case: dict,
    fake_time: FakeTime,
    orig_find_spec,
    orig_which,
) -> dict:
    availability = case["availability"]
    busy_answers = case.get("busy", {})
    anima = case.get("anima")
    anima_dir = data / "animas" / anima if anima else None

    # Environment/availability patches matching the Rust context injection.
    fake_time.current = FIXED_TS
    rate_guard_mod._shared_guard = None
    busy_mod._cache.clear()

    def fake_find_spec(name, *args, **kwargs):
        if name == "openai_codex":
            return object() if availability.get("c") else None
        return orig_find_spec(name, *args, **kwargs)

    def fake_which(cmd, *args, **kwargs):
        if cmd == "grok":
            return "/fake/grok" if availability.get("x") else None
        if cmd == "agy":
            return "/fake/agy" if availability.get("y") else None
        return orig_which(cmd, *args, **kwargs)

    importlib.util.find_spec = fake_find_spec
    shutil.which = fake_which

    def fake_fetch_load(url, parse=None):
        answer = busy_answers.get(url)
        if answer is None:
            return None
        return (float(answer[0]), float(answer[1]))

    busy_mod._fetch_load = fake_fetch_load

    initial_guard = setup_guard(data, load_config(), fake_time, case["guard_setup"])
    if anima_dir is not None:
        clear_activity(anima_dir)
    fake_time.current = FIXED_TS
    rate_guard_mod._shared_guard = None
    busy_mod._cache.clear()
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data.resolve())

    try:
        operation = case["operation"]
        result: dict = {}
        if operation == "select":
            base = load_model_config(anima_dir)
            sel = resolve_model_selection(
                base,
                lane=case.get("lane", "chat"),
                requested_model=case.get("requested_model"),
                config=load_config(),
                apply_fallback=case.get("apply_fallback", True),
            )
            result = {
                "effective": subset(sel.effective),
                "primary_model": sel.primary.model,
                "effective_model": sel.effective.model,
                "mode": sel.mode,
                "credential": sel.credential,
                "reason": sel.reason,
                "meta": fallback_event_meta(sel.primary, sel.effective),
            }
        elif operation == "preflight":
            base = load_model_config(anima_dir)
            effective = preflight_fallback_config(anima_dir, base, channel=case["channel"])
            result = {
                "effective": subset(effective),
                "meta": fallback_event_meta(base, effective),
            }
        elif operation == "runtime_sequence":
            primary = load_model_config(anima_dir)
            active = primary
            steps = []
            for step in case["steps"]:
                retry = runtime_fallback_config(
                    anima_dir,
                    primary,
                    active,
                    error_text=step["error_text"],
                    reason=step.get("reason", ""),
                    channel=step["channel"],
                    partial_execution=step.get("partial_execution", False),
                )
                if retry is None:
                    steps.append({"retry": None, "meta": None})
                    break
                steps.append(
                    {
                        "retry": subset(retry),
                        "meta": fallback_event_meta(primary, retry),
                    }
                )
                active = retry
            result = {"steps": steps}
        elif operation == "unavailable":
            base = load_model_config(anima_dir)
            unavailable = frozenset(mode.upper() for mode in case["unavailable_modes"])
            effective = resolve_unavailable_model_config(base, unavailable_modes=unavailable)
            result = {
                "effective": None if effective is None else subset(effective),
                "meta": None if effective is None else fallback_event_meta(base, effective),
            }
        elif operation == "guard_sequence":
            guard = rate_guard_mod.LlmRateGuard(
                config=load_config().llm_rate_guard,
                path=data / "shared" / "llm_rate_guard.json",
            )
            for action in case["guard_actions"]:
                fake_time.current += float(action.get("advance", 0.0))
                guard.report_block(
                    action["provider"],
                    float(action["seconds"]),
                    action["reason"],
                    reset_in_s=action.get("reset_in_s"),
                )
            # Allow the final state to be read by the common snapshot.
            result = {}
        else:
            raise ValueError(f"unknown operation: {operation}")
        return {
            "operation": operation,
            "anima": anima,
            "availability": availability,
            "busy": busy_answers,
            "lane": case.get("lane", "chat"),
            "requested_model": case.get("requested_model"),
            "apply_fallback": case.get("apply_fallback", True),
            "channel": case.get("channel", ""),
            "steps": case.get("steps"),
            "unavailable_modes": case.get("unavailable_modes"),
            "guard_setup": case["guard_setup"],
            "guard_actions": case.get("guard_actions"),
            "initial_guard_state": initial_guard,
            "result": result,
            "activity_entries": [] if anima_dir is None else read_activity(anima_dir),
            "guard_state_after": read_guard_state(data),
        }
    finally:
        importlib.util.find_spec = orig_find_spec
        shutil.which = orig_which


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: model_selection.py <fixture-root>")
    root = Path(sys.argv[1])
    os.environ["ANIMAWORKS_ANIMA_NAME"] = "golden"
    os.environ.pop("ANIMAWORKS_ANIMA_DIR", None)
    os.environ.pop("ANIMAWORKS_CLAUDE_CLI", None)
    os.environ.pop("ANIMAWORKS_CODEX_PATH", None)
    os.environ.pop("CODEX_PATH", None)
    os.environ.pop("ANIMAWORKS_GROK_PATH", None)
    os.environ.pop("GROK_PATH", None)
    os.environ.pop("ANIMAWORKS_AGY_PATH", None)
    os.environ.pop("AGY_PATH", None)

    generate_fixture(root)
    data = root / "data"
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data.resolve())
    os.environ["PATH"] = str((root / "bin").resolve()) + os.pathsep + os.environ.get("PATH", "")

    fake_time = FakeTime()
    orig_find_spec, orig_which = install_monkeypatches(fake_time)

    avail_base = {"a": True, "s": True, "c": True, "x": False, "y": False}
    avail_no_codex = {"a": True, "s": True, "c": False, "x": False, "y": False}
    idle_busy = {"http://busy.test/metrics": [0.0, 0.0]}
    congested_busy = {"http://busy.test/metrics": [2.0, 0.0]}

    specs = [
        ("select_alice_none", {"operation": "select", "anima": "alice", "guard_setup": "none", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_primary_blocked_idle", {"operation": "select", "anima": "alice", "guard_setup": "primary_blocked", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_two_blocked", {"operation": "select", "anima": "alice", "guard_setup": "two_blocked", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_expired", {"operation": "select", "anima": "alice", "guard_setup": "expired", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_busy_skips_to_free", {"operation": "select", "anima": "alice", "guard_setup": "primary_blocked", "availability": avail_base, "busy": congested_busy}),
        ("select_alice_background", {"operation": "select", "anima": "alice", "lane": "background", "guard_setup": "none", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_explicit_s", {"operation": "select", "anima": "alice", "requested_model": "s:claude-sonnet-5-5", "guard_setup": "none", "availability": avail_base, "busy": idle_busy}),
        ("select_alice_no_apply_fallback", {"operation": "select", "anima": "alice", "guard_setup": "primary_blocked", "availability": avail_base, "busy": idle_busy, "apply_fallback": False}),
        ("select_bob_y_first", {"operation": "select", "anima": "bob", "guard_setup": "primary_blocked", "availability": avail_base, "busy": idle_busy}),
        ("select_carol_s_blocked", {"operation": "select", "anima": "carol", "guard_setup": "s_blocked", "availability": avail_base, "busy": idle_busy}),
        ("select_carol_busy_last_resort", {"operation": "select", "anima": "carol", "guard_setup": "s_blocked", "availability": avail_no_codex, "busy": congested_busy}),
        ("select_dave_a_blocked", {"operation": "select", "anima": "dave", "guard_setup": "api_blocked", "availability": avail_base, "busy": idle_busy}),
        ("select_missing_clis_frank", {"operation": "select", "anima": "frank", "guard_setup": "primary_blocked", "availability": avail_no_codex, "busy": idle_busy}),
        ("preflight_alice_blocked", {"operation": "preflight", "anima": "alice", "channel": "chat", "guard_setup": "primary_blocked", "availability": avail_base, "busy": idle_busy}),
        ("preflight_alice_not_blocked", {"operation": "preflight", "anima": "alice", "channel": "heartbeat", "guard_setup": "none", "availability": avail_base, "busy": idle_busy}),
        ("preflight_carol_busy_last_resort", {"operation": "preflight", "anima": "carol", "channel": "chat", "guard_setup": "s_blocked", "availability": avail_no_codex, "busy": congested_busy}),
        (
            "runtime_alice_sequence",
            {
                "operation": "runtime_sequence",
                "anima": "alice",
                "guard_setup": "none",
                "availability": avail_base,
                "busy": idle_busy,
                "steps": [
                    {"error_text": "API Error: 429 rate limit exceeded", "channel": "chat"},
                    {"error_text": "API Error: 503 service is overloaded, try again in 2m", "channel": "chat"},
                ],
            },
        ),
        (
            "runtime_alice_partial",
            {
                "operation": "runtime_sequence",
                "anima": "alice",
                "guard_setup": "none",
                "availability": avail_base,
                "busy": idle_busy,
                "steps": [
                    {"error_text": "API Error: 429 rate limit exceeded", "channel": "chat", "partial_execution": True},
                ],
            },
        ),
        (
            "runtime_alice_carol_busy_retry",
            {
                "operation": "runtime_sequence",
                "anima": "carol",
                "guard_setup": "s_blocked",
                "availability": avail_no_codex,
                "busy": congested_busy,
                "steps": [
                    {"error_text": "API Error: 429 rate limit exceeded", "channel": "chat"},
                ],
            },
        ),
        (
            "unavailable_alice_engine_c",
            {
                "operation": "unavailable",
                "anima": "alice",
                "guard_setup": "none",
                "availability": avail_base,
                "busy": idle_busy,
                "unavailable_modes": ["C"],
            },
        ),
        (
            "unavailable_carol_engine_s",
            {
                "operation": "unavailable",
                "anima": "carol",
                "guard_setup": "none",
                "availability": avail_base,
                "busy": idle_busy,
                "unavailable_modes": ["S"],
            },
        ),
        (
            "guard_quota_sequence",
            {
                "operation": "guard_sequence",
                "anima": None,
                "guard_setup": "none",
                "availability": avail_base,
                "busy": {},
                "guard_actions": [
                    {"provider": "openai:codex", "seconds": 1800.0, "reason": "quota_exhausted"},
                    {"provider": "openai:codex", "seconds": 1800.0, "reason": "quota_exhausted", "advance": 2000.0},
                    {"provider": "openai:codex", "seconds": 1800.0, "reason": "quota_exhausted", "reset_in_s": 10000.0, "advance": 300.0},
                    {"provider": "openai:api", "seconds": 0.0, "reason": "auth"},
                    {"provider": "deepseek:api", "seconds": 0.0, "reason": "model_unavailable"},
                ],
            },
        ),
    ]

    golden = {
        "fixed_now": FIXED_TS,
        "fixed_iso": FIXED_ISO,
        "cases": {},
    }
    for name, spec in specs:
        golden["cases"][name] = run_case(root, data, spec, fake_time, orig_find_spec, orig_which)

    # Leave the synthetic fixture free of per-case mutable activity/guard state.
    for name in make_statuses():
        clear_activity(data / "animas" / name)
    clear_guard_files(data)
    write_json(root / "golden.json", golden)


if __name__ == "__main__":
    main()
