#!/usr/bin/env python3
"""Golden for the pure functions of v1 core/llm/oneshot.py (kwargs, key check, realm, names).

Usage (from the v1 checkout, with its venv):
    PYTHONDONTWRITEBYTECODE=1 .venv/bin/python <this script> <fixture-dir>

<fixture-dir> must be .../helper_oneshot; the script writes only <fixture-dir>/golden.json.
Each case writes a synthetic config.json into a fresh temp DATA dir, sets a synthetic
environment (no real keys), and calls the v1 functions. The temp dir is removed at the end.
"""
from __future__ import annotations

import copy
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

if len(sys.argv) != 2:
    raise SystemExit("usage: helper_oneshot.py <fixture-dir>")
OUT = Path(sys.argv[1]).resolve()
if OUT.name != "helper_oneshot":
    raise SystemExit("refusing: <fixture-dir> must be .../helper_oneshot")

WORK = Path(tempfile.mkdtemp(prefix="aw-golden-oneshot-")).resolve()
os.environ["ANIMAWORKS_DATA_DIR"] = str(WORK / "data")
for key in list(os.environ):
    if key.endswith(("_API_KEY", "_AUTH_TOKEN")) or key in ("CREDENTIALS_DIRECTORY", "AZURE_API_VERSION"):
        del os.environ[key]
BASE_ENV = dict(os.environ)

import core.llm.oneshot as oneshot  # noqa: E402
from core.config import io as config_io  # noqa: E402

CONFIGS = {
    "prod_like": {
        "credentials": {
            "codex_login": {"type": "codex_login"},
            "claude_code_login": {"type": "claude_code_login"},
            "vllm-lb": {"api_key": "lb-key", "base_url": "http://lb.invalid/v1"},
            "openai": {"api_key": "sk-openai-config"},
        },
        "consolidation": {"llm_model": "openai/gpt-x", "llm_credential": "vllm-lb"},
        "anima_defaults": {"background_model": "qwen-bg", "background_credential": "vllm-lb"},
        "local_llm": {"base_url": "http://ollama.invalid:11434"},
    },
    "keys_and_bedrock": {
        "credentials": {
            "anthropic": {"api_key": "sk-ant-config"},
            "gemini": {"api_key": "g-config"},
            "ollama": {"base_url": "http://ollama-cred.invalid:11434"},
            "bedrock": {
                "keys": {
                    "aws_access_key_id": "AKIAEXAMPLE",
                    "aws_secret_access_key": "secret-example",
                    "aws_region_name": "us-east-1",
                }
            },
        },
        "consolidation": {"llm_model": "anthropic/claude-sonnet-4", "llm_credential": ""},
        "anima_defaults": {"mode_s_auth": "api"},
    },
    "defaults": {},
    "local_llm_empty": {"local_llm": {"base_url": ""}, "anima_defaults": {"mode_s_auth": ""}},
}
MODELS = [
    "", "openai/gpt-x", "gpt-x", "codex/gpt-6.3-astra", "openai-codex/gpt-y", "claude-opus-5-5",
    "anthropic/claude-sonnet-4", "bedrock/us.anthropic.claude-x", "bedrock/anthropic.claude-z",
    "vertex_ai/claude-y", "ollama/llama3", "qwen-bg", "gemini/gemini-pro", "google/x",
    "azure/gpt-4o", "o3-mini", "gpt-5", "deepseek/deepseek-chat",
]
CREDENTIALS = ["", "vllm-lb", "bedrock", "missing"]
EXTRAS = [None, {}, {"temperature": 0.2, "api_base": "http://extra.invalid/v1"}]
ENVS = {
    "empty": {},
    "keys": {"OPENAI_API_KEY": "sk-openai-env", "ANTHROPIC_AUTH_TOKEN": "tok-env", "GEMINI_API_KEY": "g-env"},
}


def run_case(config: dict, env: dict, model: str, credential: str, extra):
    os.environ.clear()
    os.environ.update(BASE_ENV)
    os.environ.update(env)
    oneshot._credentials_exported = False
    config_io.invalidate_cache()
    if extra is not None:
        kwargs = oneshot.get_memory_llm_kwargs_for_model(model, copy.deepcopy(extra), credential=credential)
    else:
        kwargs = oneshot.get_llm_kwargs_for_model(model, credential=credential)
    lacks = oneshot._litellm_lacks_anthropic_key(kwargs["model"], kwargs)
    return kwargs, lacks


def main() -> None:
    cases = []
    try:
        data = WORK / "data"
        for config_name, config in CONFIGS.items():
            if data.exists():
                shutil.rmtree(data)
            data.mkdir(parents=True)
            (data / "config.json").write_text(json.dumps(config), encoding="utf-8")
            for env_name, env in ENVS.items():
                for model in MODELS:
                    for credential in CREDENTIALS:
                        for extra in EXTRAS:
                            kwargs, lacks = run_case(config, env, model, credential, extra)
                            cases.append({
                                "config": config_name, "env": env_name, "model": model,
                                "credential": credential, "llm_extra": extra,
                                "kwargs": kwargs, "lacks_anthropic_key": lacks,
                            })
            config_io.invalidate_cache()
            realm = oneshot._mode_s_realm()
            cases.append({"config": config_name, "mode_s_realm": realm})
        names = []
        for model in MODELS:
            kwargs = {"temperature": 0.5}
            oneshot._sanitize_temperature_for_model(model, kwargs)
            names.append({
                "model": model,
                "is_codex": oneshot._is_codex_model(model),
                "is_anthropic": oneshot._is_anthropic_model(model),
                "structured_output": oneshot.supports_structured_output(model),
                "strip_provider_prefix": oneshot._strip_provider_prefix(model),
                "sanitized_kwargs": kwargs,
            })
        out = {"configs": CONFIGS, "envs": ENVS, "cases": cases, "names": names}
        (OUT / "golden.json").write_text(
            json.dumps(out, ensure_ascii=False, indent=1, sort_keys=True) + "\n", encoding="utf-8"
        )
    finally:
        shutil.rmtree(WORK, ignore_errors=True)


main()
