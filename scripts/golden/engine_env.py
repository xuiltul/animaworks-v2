#!/usr/bin/env python3
"""Generate golden engine/MCP environment maps from the v1 Python builders.

Usage (from the Rust worktree):
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/engine_env.py <out-dir>

The generator builds a synthetic AnimaWorks data tree and HOME, puts a fake
``gh`` and a fake ``codex --help`` executable on PATH, then calls the v1 env
builders directly (no engine process, no network, no real gh):

* Mode C: ``CodexSetupMixin._build_env`` / ``_build_mcp_env``; the engine env
  is merged onto the inherited process env like ``openai_codex`` does.
* Mode S: ``SDKOptionsMixin._build_env`` / ``_build_mcp_env``; the engine env
  is merged onto the inherited process env like the Claude Agent SDK does.
* Mode A: ``handler_exec._build_command_env`` (already starts from
  ``os.environ.copy()``) and ``mcp_env.build_mcp_env``.
* Modes X and Y: ``CLIStreamExecutor._cli_env`` (the shared base of the Grok
  and Antigravity engines, ``core/execution/cli_stream.py:67-75``) and
  ``mcp_env.build_mcp_env``. Their engine-specific additions (Grok's
  ``GROK_SANDBOX`` / ``GROK_CLAUDE_SKILLS_ENABLED``, agy's ``GEMINI_API_KEY``)
  are covered by the Rust engine tests.

Per-run values (request/tool session ids, auth tokens, synthetic roots and
paths) are replaced by stable tokens so Rust can compare normalized maps.
"""
from __future__ import annotations

import argparse
import contextlib
import json
import os
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks")).resolve()
V1_VENV_SITE = V1_ROOT / ".venv" / "lib" / "python3.12" / "site-packages"
for path in (str(V1_ROOT), str(V1_VENV_SITE)):
    if path not in sys.path:
        sys.path.insert(0, path)

import core.paths
import core.execution.mcp_env as mcp_env
from core.execution.cli_stream import CLIStreamExecutor
from core.execution.engines.claude._sdk_options import SDKOptionsMixin
from core.execution.engines.codex import setup as codex_setup
from core.execution.engines.codex.setup import CodexSetupMixin
from core.execution.session import board_reply
from core.execution.session.session_context import RuntimeSessionContext, runtime_session_scope
from core.execution.session.session_types import resolve_runtime_session_type
from core.tooling.handler_exec import _build_command_env as build_litellm_command_env

# The golden fixture records the v1 checkout path as <PROJECT>, and the actual
# launcher directory as <LAUNCHER>, in addition to the requested <DATA>/<HOME>.
core.paths.PROJECT_DIR = V1_ROOT
mcp_env.PROJECT_DIR = V1_ROOT

MODES = ("C", "S", "A", "X", "Y")
TRIGGERS = ("chat", "heartbeat", "task:t1", "message:bob", "cron:daily")
THREAD_ID = "thread-1"

INTERNAL_AUTH_TOKEN = "golden-internal-auth"
GH_TOKEN = "ghp_golden_placeholder_cyc2"
TASK_TOKEN = "task-golden-token"
TASK_IDENTITY = {
    "anima": "alice",
    "task_id": "t1",
    "token": TASK_TOKEN,
}
BOARD_CHANNELS = frozenset({"classified", "general"})
RUN_TRIGGERS = (
    {
        "id": "msg-1",
        "from": "bob",
        "type": "message",
        "thread_id": "thread-1",
        "board_channel": "general",
    },
    {
        "id": "msg-2",
        "from": "carol",
    },
)
SERVER_URL = "http://golden.local:18500"
CODE_MODEL = SimpleNamespace(
    model="codex/gpt-5",
    api_key=None,
    api_key_env="OPENAI_API_KEY",
    api_base_url=None,
    credential_type="codex_login",
    extra_keys={},
    mode_s_auth=None,
    max_tokens=8192,
    thinking=None,
    extra_mcp_servers={},
)
CLAUDE_MODEL = SimpleNamespace(
    model="anthropic/claude-opus-4-6",
    api_key=None,
    api_key_env="ANTHROPIC_API_KEY",
    api_base_url=None,
    credential_type=None,
    extra_keys={},
    mode_s_auth="max",
    max_tokens=8192,
    thinking=None,
    extra_mcp_servers={},
)


class GoldenCodexExecutor(CodexSetupMixin):
    def __init__(self, model_config, anima_dir: Path) -> None:
        self._model_config = model_config
        self._anima_dir = anima_dir
        self._codex_home = anima_dir / ".codex_home"

    def _resolve_api_key(self):
        return None


class GoldenClaudeExecutor(SDKOptionsMixin):
    def __init__(self, model_config, anima_dir: Path) -> None:
        self._model_config = model_config
        self._anima_dir = anima_dir
        self._task_cwd = None
        self._hb_soft_timeout_s = 30

    def _has_subordinates(self) -> bool:
        return False

    def _resolve_api_key(self):
        return None


@contextlib.contextmanager
def controlled_process_env(env: dict[str, str]):
    """Expose only the synthetic environment while calling v1 builders."""
    saved = dict(os.environ)
    os.environ.clear()
    os.environ.update(env)
    try:
        yield
    finally:
        os.environ.clear()
        os.environ.update(saved)


def _make_fixture(root: Path) -> tuple[Path, Path]:
    data = root / "data"
    home = root / "home"
    anima_dir = data / "animas" / "alice"
    for directory in (anima_dir, home / "bin"):
        directory.mkdir(parents=True, exist_ok=True)
    (data / "config.json").write_text(
        json.dumps(
            {
                "github_identities": {"acme": "cyc2-golden-gh"},
                "mcp": {"trigger_scoped_tools": True},
            }
        )
        + "\n",
        encoding="utf-8",
    )
    (anima_dir / "status.json").write_text('{"company": "acme"}\n', encoding="utf-8")
    (anima_dir / "permissions.md").write_text("", encoding="utf-8")

    fake_codex = home / "bin" / "codex"
    fake_codex.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_codex.chmod(0o755)
    fake_gh = home / "bin" / "gh"
    fake_gh.write_text(
        "#!/bin/sh\n"
        'if [ "$1" = "auth" ] && [ "$2" = "token" ] && [ "$3" = "-u" ] && '
        '[ "$4" = "cyc2-golden-gh" ]; then\n'
        f"  printf '%s\\n' '{GH_TOKEN}'\n"
        "  exit 0\n"
        "fi\n"
        "exit 1\n",
        encoding="utf-8",
    )
    fake_gh.chmod(0o755)

    # v1's Codex env builder repairs this host daemon directory; keep the
    # golden run side-effect free by making the repair a no-op.
    codex_setup._repair_codex_daemon_dir = lambda: None
    return data, home


def _base_env(data: Path, home: Path, trigger: str) -> dict[str, str]:
    env = {
        "PATH": f"{home}/bin:/usr/bin:/bin",
        "HOME": str(home),
        "ANIMAWORKS_DATA_DIR": str(data),
        "ANIMAWORKS_V1_DIR": str(V1_ROOT),
        "ANIMAWORKS_CODEX_PATH": str(home / "bin" / "codex"),
        "ANIMAWORKS_SERVER_URL": SERVER_URL,
        "ANIMAWORKS_INTERNAL_AUTH": INTERNAL_AUTH_TOKEN,
    }
    if trigger.startswith("task:"):
        env["ANIMAWORKS_TASK_IDENTITY"] = json.dumps(TASK_IDENTITY)
    return env


def _normalize_string(value: str, replacements: list[tuple[str, str]]) -> str:
    for old, new in replacements:
        value = value.replace(old, new)
    return value


def _normalize_map(
    env: dict[str, str],
    replacements: list[tuple[str, str]],
) -> dict[str, str]:
    normalized = {}
    for key, value in env.items():
        normalized[key] = _normalize_string(value, replacements)
    return dict(sorted(normalized.items()))


def _build_case(
    mode: str,
    trigger: str,
    data: Path,
    home: Path,
) -> dict[str, dict[str, str]]:
    base_env = _base_env(data, home, trigger)
    anima_dir = data / "animas" / "alice"
    session_type = resolve_runtime_session_type(trigger)
    ctx = RuntimeSessionContext.create(
        session_type=session_type,
        thread_id=THREAD_ID,
        trigger=trigger,
    )
    channels_token = board_reply.suppress_board_fanout_channels.set(BOARD_CHANNELS)
    triggers_token = board_reply.run_triggers.set(RUN_TRIGGERS)
    try:
        with controlled_process_env(base_env), runtime_session_scope(ctx):
            if mode == "C":
                executor = GoldenCodexExecutor(CODE_MODEL, anima_dir)
                engine_env = {**os.environ, **executor._build_env()}
                mcp_server_env = executor._build_mcp_env()
            elif mode == "S":
                executor = GoldenClaudeExecutor(CLAUDE_MODEL, anima_dir)
                engine_env = {**os.environ, **executor._build_env()}
                mcp_server_env = executor._build_mcp_env()
            elif mode == "A":
                engine_env = build_litellm_command_env(anima_dir)
                mcp_server_env = mcp_env.build_mcp_env(anima_dir)
            elif mode in ("X", "Y"):
                engine_env = CLIStreamExecutor._cli_env(SimpleNamespace(_anima_dir=anima_dir))
                mcp_server_env = mcp_env.build_mcp_env(anima_dir)
            else:
                raise ValueError(f"unknown mode: {mode}")
    finally:
        board_reply.run_triggers.reset(triggers_token)
        board_reply.suppress_board_fanout_channels.reset(channels_token)

    launcher_dir = str(Path(sys.executable).resolve().parent)
    replacements = [
        (str(data.resolve()), "<DATA>"),
        (str(data), "<DATA>"),
        (str(home.resolve()), "<HOME>"),
        (str(home), "<HOME>"),
        (str(V1_ROOT), "<PROJECT>"),
        (launcher_dir, "<LAUNCHER>"),
        (ctx.request_id, "<REQUEST_ID>"),
        (ctx.tool_session_id, "<TOOL_SESSION_ID>"),
        (INTERNAL_AUTH_TOKEN, "<INTERNAL_AUTH>"),
        (GH_TOKEN, "<GH_TOKEN>"),
        (TASK_TOKEN, "<TASK_TOKEN>"),
    ]
    # Replace longer paths first (resolved root can contain raw root or vice versa).
    replacements.sort(key=lambda pair: len(pair[0]), reverse=True)
    return {
        "engine_env": _normalize_map(engine_env, replacements),
        "mcp_env": _normalize_map(mcp_server_env, replacements),
    }


def build(out_dir: Path) -> Path:
    out_dir = out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="cyc2-engine-env-") as tmp:
        root = Path(tmp).resolve()
        data, home = _make_fixture(root)
        cases = {}
        for mode in MODES:
            for trigger in TRIGGERS:
                cases[f"{mode}/{trigger}"] = _build_case(mode, trigger, data, home)
    fixture = {"cases": cases}
    payload = json.dumps(fixture, indent=2, ensure_ascii=False, sort_keys=True) + "\n"
    output_path = out_dir / "engine_env.json"
    output_path.write_text(payload, encoding="utf-8")
    return output_path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out_dir", type=Path, help="directory to write engine_env.json into")
    args = parser.parse_args()
    print(build(args.out_dir))


if __name__ == "__main__":
    main()
