#!/usr/bin/env python3
"""Capture the Mode A LiteLLM request kwargs/body for a synthetic anima.

Usage (from the elite worktree, using v1's venv):
  PYTHONDONTWRITEBYTECODE=1 ANIMAWORKS_DATA_DIR=... \
    /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/litellm_request.py tests/fixtures/rt/rt-engine-litellm/golden
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
from pathlib import Path
from typing import Any

MODEL = "openai/deepseek-v4.1-flash-1017"
CREDENTIAL = "openai-proxy"
ANIMA = "golden"
SYSTEM_PROMPT = "You are a test anima."
USER_PROMPT = "Hello golden."


def write_json(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def make_fixture(root: Path) -> tuple[Path, Path]:
    if root.exists():
        shutil.rmtree(root)
    data = root / "data"
    anima_dir = data / "animas" / ANIMA
    anima_dir.mkdir(parents=True)
    config = {
        "locale": "ja",
        "system": {"mode": "server", "timezone": "Asia/Tokyo"},
        "credentials": {
            CREDENTIAL: {
                "type": "api_key",
                "api_key": "test-key",
                "base_url": "http://golden.test/v1",
            }
        },
        "animas": {ANIMA: {}},
        "anima_defaults": {
            "model": MODEL,
            "credential": CREDENTIAL,
            "max_tokens": 8192,
        },
        "human_notification": {"enabled": False, "channels": [], "web_ui": False},
    }
    write_json(data / "config.json", config)
    write_json(
        data / "models.json",
        {
            MODEL: {
                "thinking_format": "deepseek",
                "frequency_penalty": 0.5,
                "tool_calling": {
                    "extra_params": {
                        "tool_choice": "auto",
                        "extra_body": {"foo": "bar"},
                    }
                },
            }
        },
    )
    write_json(
        anima_dir / "status.json",
        {"model": MODEL, "credential": CREDENTIAL, "thinking_effort": "high"},
    )
    return data, anima_dir


def normalize_body(kwargs: dict[str, Any]) -> dict[str, Any]:
    """Approximate the OpenAI-compatible HTTP body LiteLLM would send."""
    internal = {"api_key", "api_base", "timeout", "num_retries", "extra_body"}
    body = {k: v for k, v in kwargs.items() if k not in internal}
    model = body.get("model", "")
    if "/" in model:
        body["model"] = model.split("/", 1)[1]
    extra = kwargs.get("extra_body") or {}
    for key, value in extra.items():
        body[key] = value
    if not body.get("stream"):
        body.pop("stream", None)
        body.pop("stream_options", None)
    if not body.get("tools"):
        body.pop("tools", None)
    return body


class StubToolHandler:
    _human_notifier = None
    _min_trust_seen = 2


class StubMemory:
    pass


async def capture(root: Path, data: Path, anima_dir: Path) -> dict[str, Any]:
    from core.config.model_config import load_model_config
    from core.execution.engines.litellm.executor import LiteLLMExecutor
    import litellm

    captured: list[dict[str, Any]] = []

    async def fake_completion(**kwargs: Any) -> Any:
        # Keep only JSON-serializable kwargs (tools/messages are plain JSON).
        captured.append(json.loads(json.dumps(kwargs, ensure_ascii=False)))

        async def stream_chunks():
            yield {
                "choices": [
                    {"delta": {"content": "golden final"}, "finish_reason": None}
                ],
                "usage": None,
            }
            yield {
                "choices": [
                    {"delta": {"content": " answer"}, "finish_reason": "stop"}
                ],
                "usage": None,
            }
            yield {
                "choices": [],
                "usage": {"prompt_tokens": 11, "completion_tokens": 4},
            }

        return stream_chunks()

    litellm.modify_params = True
    litellm.acompletion = fake_completion

    model_config = load_model_config(anima_dir)
    executor = LiteLLMExecutor(
        model_config,
        anima_dir,
        tool_handler=StubToolHandler(),
        tool_registry=[],
        memory=StubMemory(),
    )
    async for _event in executor.execute_streaming(
        system_prompt=SYSTEM_PROMPT,
        prompt=USER_PROMPT,
        tracker=None,
        trigger="chat",
    ):
        pass
    if not captured:
        raise RuntimeError("litellm.acompletion was not called")
    return captured[0]


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: litellm_request.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    data, anima_dir = make_fixture(root)
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    kwargs = asyncio.run(capture(root, data, anima_dir))
    golden = {
        "model": MODEL,
        "trigger": "chat",
        "system_prompt": SYSTEM_PROMPT,
        "user_prompt": USER_PROMPT,
        "litellm_kwargs": kwargs,
        "request_body": normalize_body(kwargs),
    }
    write_json(root / "request_golden.json", golden)


if __name__ == "__main__":
    main()
