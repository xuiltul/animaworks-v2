#!/usr/bin/env python3
"""Generate golden `config.toml` / `hooks.json` files from the v1 Codex setup.

Usage (from the Rust worktree):
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/codex_setup.py

The generator builds a synthetic AnimaWorks data tree in a temporary directory,
runs v1 `CodexSetupMixin._write_codex_config` / `_write_hooks` with a fake HOME
and synthetic `ANIMAWORKS_DATA_DIR`, then rewrites:
  * the temporary fixture root to `{{ROOT}}` (and the v1 source root to `{{V1_ROOT}}`);
  * v1's Python MCP server command/args to `{{RUST_MCP_COMMAND}}` /
    `{{RUST_MCP_ARGS}}` (the Rust engine uses `req.mcp` instead);
  * v1's Python hook command JSON string to `{{RUST_HOOK_COMMAND_JSON}}`
    (the Rust engine points the hook at its own binary's `codex-hook`).
`mcp_env.json` records the ordered v1 MCP environment so the Rust golden test
can pass the same `req.mcp.env` fixture and compare the remaining bytes exactly.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import tempfile
from pathlib import Path
from types import SimpleNamespace

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks")).resolve()
OUT_DIR = Path(__file__).resolve().parent / "codex_setup"
VARIANTS = ("danger", "workspace", "denied")


def _make_fixture(root: Path, variant: str) -> tuple[Path, Path, Path]:
    data = root / "data"
    anima_dir = data / "animas" / "sora"
    home = root / "home"
    anima_dir.mkdir(parents=True)
    home.mkdir(parents=True)
    (root / "bin").mkdir()
    fake_codex = root / "bin" / "codex"
    fake_codex.write_text("#!/bin/sh\nexit 0\n")
    fake_codex.chmod(0o755)
    (data / "companies" / "co" / "shared").mkdir(parents=True)
    (data / "companies" / "co" / "knowledge").mkdir()
    (data / "companies" / "co" / "skills").mkdir()
    if variant == "denied":
        (data / "companies" / "other").mkdir(parents=True)
    (root / "workspace" / ".git").mkdir(parents=True)
    (root / "denied-root").mkdir()
    (data / "config.json").write_text("{}\n")
    (anima_dir / "status.json").write_text(
        json.dumps(
            {
                "company": "co",
                "model": "codex/gpt-5",
                "thinking_effort": "medium",
                "task_compaction_tokens": 1234,
            }
        )
    )
    base_permissions = {
        "version": 1,
        "commands": {"allow_all": True, "allow": [], "deny": []},
        "external_tools": {"allow_all": True, "allow": [], "deny": []},
    }
    if variant == "danger":
        permissions = {**base_permissions, "file_roots": ["/"], "file_roots_denied": []}
    elif variant == "workspace":
        permissions = {
            **base_permissions,
            "file_roots": [str(root / "workspace")],
            "file_roots_denied": [],
        }
    else:
        permissions = {
            **base_permissions,
            "file_roots": ["/"],
            "file_roots_denied": [str(root / "denied-root")],
        }
    (anima_dir / "permissions.json").write_text(json.dumps(permissions))
    return data, anima_dir, home


def _normalize(text: str, root: Path) -> str:
    roots = {str(root), str(root.resolve())}
    for value in sorted(roots, key=len, reverse=True):
        text = text.replace(value, "{{ROOT}}")
    v1_roots = {str(V1_ROOT), str(V1_ROOT.resolve())}
    for value in sorted(v1_roots, key=len, reverse=True):
        text = text.replace(value, "{{V1_ROOT}}")
    return text


def _replace_mcp_block(config: str) -> str:
    pattern = re.compile(
        r'(\[mcp_servers\.aw\]\ncommand = )"[^"\n]*"\nargs = \[[^\n]*\]\n'
    )
    replaced, count = pattern.subn(
        r'\1"{{RUST_MCP_COMMAND}}"\nargs = [{{RUST_MCP_ARGS}}]\n', config, count=1
    )
    if count != 1:
        raise RuntimeError("could not locate [mcp_servers.aw] block in v1 config.toml")
    return replaced


def _replace_hook_command(hooks: str) -> str:
    replaced, count = re.subn(
        r'("command": )"[^"\n]*"', r'\1"{{RUST_HOOK_COMMAND_JSON}}"', hooks, count=1
    )
    if count != 1:
        raise RuntimeError("could not locate hook command in v1 hooks.json")
    return replaced


def generate() -> None:
    sys_path_ready = False
    for variant in VARIANTS:
        with tempfile.TemporaryDirectory(prefix="aw-codex-golden-") as tmp:
            root = Path(tmp)
            data, anima_dir, home = _make_fixture(root, variant)
            os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
            os.environ["HOME"] = str(home)
            os.environ["PATH"] = "/usr/bin:/bin"
            os.environ["ANIMAWORKS_SERVER_URL"] = "http://test.local"
            os.environ.pop("ANIMAWORKS_INTERNAL_AUTH", None)
            if not sys_path_ready:
                import sys

                sys.path.insert(0, str(V1_ROOT))
                sys_path_ready = True
            from core.schemas import ModelConfig
            from core.execution.engines.codex import setup as codex_setup

            fake_codex = root / "bin" / "codex"
            codex_setup.get_codex_executable = lambda: str(fake_codex)
            fixture = SimpleNamespace()
            fixture._model_config = ModelConfig(
                model="codex/gpt-5",
                credential_type="api_key",
                api_key="sk-test",
                api_base_url="https://api.openai.com/v1",
                thinking_effort="medium",
                task_compaction_tokens=1234,
                extra_keys={},
            )
            fixture._anima_dir = anima_dir
            fixture._codex_home = anima_dir / ".codex_home"
            fixture._task_cwd = None
            setup_obj = type(
                "GoldenFixtureSetup",
                (codex_setup.CodexSetupMixin,),
                {},
            )()
            setup_obj.__dict__.update(fixture.__dict__)
            mcp_env = setup_obj._build_mcp_env()
            setup_obj._write_codex_config("system prompt\n")
            setup_obj._write_hooks()
            config = (fixture._codex_home / "config.toml").read_text(encoding="utf-8")
            hooks = (fixture._codex_home / "hooks.json").read_text(encoding="utf-8")
            out = OUT_DIR / variant
            out.mkdir(parents=True, exist_ok=True)
            config = _replace_mcp_block(_normalize(config, root))
            hooks = _replace_hook_command(_normalize(hooks, root))
            (out / "config.toml").write_text(config, encoding="utf-8")
            (out / "hooks.json").write_text(hooks, encoding="utf-8")
            # mcp env is identical across variants apart from `{{ROOT}}`, which is
            # already normalized and re-expanded by the Rust fixture builder.
            env_pairs = [
                [key, _normalize(str(value), root)]
                for key, value in mcp_env.items()
            ]
            (OUT_DIR / "mcp_env.json").write_text(
                json.dumps(env_pairs, indent=2, ensure_ascii=True) + "\n",
                encoding="utf-8",
            )
    print(f"golden files written under {OUT_DIR}")


if __name__ == "__main__":
    generate()
