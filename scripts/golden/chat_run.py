#!/usr/bin/env python3
"""Generate deterministic v1 chat runtime goldens (`process_message_stream`/`process_greet`).

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/chat_run.py tests/fixtures/rt/chat_run

The output directory must be named ``chat_run`` or contain ``..`` is refused.
Each case runs on a synthetic DATA tree in a temporary directory removed in
``finally``, frozen clocks, and a fake executor.  Stream cases record the v1
chunk lines as compact JSON under ``<out-dir>/<case>.jsonl``; greet cases
record the returned dict under ``<out-dir>/<case>.json``.  Every file created
or modified under DATA is stored as raw text under ``<out-dir>/<case>/<rel>``
with the temporary DATA path replaced by ``<DATA>`` (longest path first).
Per-run ids are replaced by fixed placeholders.  Two independent runs must
match byte-for-byte before anything is written.
"""
from __future__ import annotations

import asyncio
import json
import shutil
import os
import re
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import prompt_triggers as pt

EXPECTED = "chat_run"
ANIMA = pt.ANIMA
FROZEN_EPOCH_MS = int(pt.FIXED.timestamp() * 1000) / 1000.0
STREAM_CASES = ("plain", "tool", "terminal_error", "files")
GREET_CASES = ("greet_visit", "greet_first")
CASES = STREAM_CASES + GREET_CASES


def write_json(path: Path, value, indent: int = 2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def done_chunk(
    full_text: str,
    *,
    num_turns: int = 1,
    session_id: str = "sess-fake",
    tool_call_records: list[dict] | None = None,
    trigger: str = "message:alice",
    action: str = "responded",
    stop_kind: str = "normal",
    reason: str = "",
    fallback_safe: bool = False,
) -> dict:
    return {
        "type": "done",
        "full_text": full_text,
        "result_message": SimpleNamespace(num_turns=num_turns, session_id=session_id),
        "replied_to_from_transcript": set(),
        "tool_call_records": tool_call_records or [],
        "stop_kind": stop_kind,
        "truncated": False,
        "session_rotation_pending": False,
    }


def script_text(text: str, *, session_id: str = "sess-chat") -> callable:
    def make() -> list[dict]:
        return [
            {"type": "text_delta", "text": text},
            done_chunk(text, num_turns=2, session_id=session_id),
        ]

    return make


def script_tool() -> list[dict]:
    record = {
        "tool_name": "Read",
        "tool_id": "tool-1",
        "input_summary": "{'file_path': '/x'}",
        "result_summary": "hello",
        "is_error": False,
    }
    return [
        {"type": "tool_start", "tool_name": "Read", "tool_id": "tool-1"},
        {"type": "tool_detail", "tool_id": "tool-1", "tool_name": "Read", "detail": "/x"},
        {"type": "tool_end", "tool_id": "tool-1", "tool_name": "Read"},
        {"type": "text_delta", "text": "The file says hi."},
        done_chunk(
            "The file says hi.",
            num_turns=2,
            session_id="sess-tool",
            tool_call_records=[record],
        ),
    ]


def script_terminal_error() -> list[dict]:
    return [
        {
            "type": "error",
            "terminal": True,
            "message": "API Error: 529 overloaded",
            "reason": "overloaded",
            "usage": {},
            "tool_call_records": [],
        }
    ]


class FakeExecutor:
    """Only the executor boundary AgentCore's streaming cycle uses."""

    def __init__(self, model_config, script):
        from core.schemas import ModelConfig

        self._model_config = model_config
        self.supports_streaming = True
        self.tracks_sdk_session_state = False
        self.saves_threshold_shortterm = False
        self.wants_structured_history = False
        self.script = script
        self.cleared: list[tuple[str, str]] = []
        assert isinstance(self._model_config, ModelConfig)

    def prepare_tracker(self, tracker, system_prompt, prompt) -> None:
        return None

    def clear_session(self, trigger: str, thread_id: str = "default") -> None:
        self.cleared.append((trigger, thread_id))

    async def execute_streaming(self, *args, **kwargs):
        for chunk in self.script():
            yield chunk

    async def execute(
        self,
        prompt: str,
        system_prompt: str = "",
        tracker=None,
        shortterm=None,
        trigger: str = "",
        images=None,
        prior_messages=None,
        thread_id: str = "default",
    ):
        from core.execution.base import ExecutionResult

        chunks = self.script()
        done = chunks[-1]
        return ExecutionResult(
            text=done.get("full_text", ""),
            result_message=done.get("result_message"),
            tool_call_records=list(done.get("tool_call_records", [])),
        )


def configure_fixture(data: Path) -> None:
    config_path = data / "config.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    config["credentials"]["anthropic"]["api_key"] = "test-key"
    config["server"] = {
        "stream_checkpoint_enabled": True,
        "stream_retry_max": 2,
        "stream_retry_delay_s": 0.0,
    }
    write_json(config_path, config)


def freeze_time() -> None:
    pt.freeze_time()
    import core.anima.messaging as messaging_mod
    import core.memory.conversation.streaming_journal as journal_mod

    messaging_mod.now_local = lambda: pt.FIXED
    messaging_mod.today_local = lambda: pt.FIXED.date()
    journal_mod.now_local = lambda: pt.FIXED


def snapshot_files(root: Path) -> dict[str, bytes]:
    return {
        rel: (root / rel).read_bytes()
        for rel in sorted(
            path.relative_to(root).as_posix()
            for path in root.rglob("*")
            if path.is_file()
        )
        # v1 and Rust ActivityLogger write random uuid names under run/events.
        if not rel.startswith("run/events/")
        # v1 process lifecycle busy sidecar (pid/time) is not chat runtime state.
        and not (rel.startswith("run/animas/") and rel.endswith(".busy.json"))
    }


def normalize_written_text(text: str, data: Path, ids: list[tuple[str, str]]) -> str:
    paths = sorted({str(data.resolve()), str(data)}, key=len, reverse=True)
    for path in paths:
        text = text.replace(path, "<DATA>")
    text = re.sub(
        r'("request_id"\s*:\s*")[0-9a-f]{12,32}(")',
        r'\1<REQUEST_ID>\2',
        text,
    )
    text = re.sub(
        r'("tool_session_id"\s*:\s*")[0-9a-f]{12,32}(")',
        r'\1<TOOL_SESSION_ID>\2',
        text,
    )
    text = re.sub(
        r'("session_id"\s*:\s*")[0-9a-f]{12,32}(")',
        r'\1<SESSION_ID>\2',
        text,
    )
    text = re.sub(
        r'"session_id": "<MagicMock[^"]*">"',
        '"session_id": "<TOOL_SESSION_ID>"',
        text,
    )
    for raw, placeholder in ids:
        if raw:
            text = text.replace(raw, placeholder)
    return text


def normalize_chunk(chunk: dict) -> dict:
    if chunk.get("type") == "cycle_done":
        cycle_result = chunk.get("cycle_result")
        if isinstance(cycle_result, dict):
            for key, value in {
                "timestamp": "<TIMESTAMP>",
                "duration_ms": 0,
                "request_id": "<REQUEST_ID>",
                "tool_session_id": "<TOOL_SESSION_ID>",
            }.items():
                if key in cycle_result:
                    cycle_result[key] = value
    return chunk


def build_agent(data: Path, script):
    from core.agent.agent_core import AgentCore
    from core.config.model_config import effective_model_key

    # Keep the real DigitalAnima shell (memory/messenger/activity/locks), but
    # install the AgentCore with the scripted executor used by cycle_stream.
    dp = _make_digital_anima(data)
    anima_dir = data / "animas" / ANIMA
    model_config = dp.model_config
    memory = dp.memory
    messenger = dp.messenger

    class FakeToolHandler:
        def __init__(self, *args, **kwargs):
            self._runtime_session = None

        def bind_runtime_session(self, ctx):
            self._runtime_session = ctx

        @property
        def session_id(self):
            if self._runtime_session is None:
                return ""
            return self._runtime_session.tool_session_id

        def __getattr__(self, name):
            return MagicMock()

    with patch("core.agent.agent_core.ToolHandler", FakeToolHandler):
        agent = AgentCore(anima_dir, memory, model_config, messenger)
        agent._tool_handler = FakeToolHandler()
    dp.agent = agent
    dp._lane_agents["chat"] = agent
    def make_executor(config=None):
        return FakeExecutor(config or model_config, script)
    agent._executor = make_executor(model_config)
    agent._create_executor = make_executor
    return dp


def _make_digital_anima(data: Path):
    from core.anima.digital_anima import DigitalAnima

    anima_dir = data / "animas" / ANIMA
    shared_dir = data / "shared"
    return DigitalAnima(anima_dir, shared_dir)


async def capture_case(case: str) -> tuple[bytes, bytes, dict[str, str]]:
    from core.tooling.handler import active_session_type

    with tempfile.TemporaryDirectory(prefix=f"rt_chat_run_{case}_") as tmp:
        data = pt.build_fixture(Path(tmp))
        configure_fixture(data)
        pt.setup_runtime(data)
        freeze_time()
        os.environ["ANIMAWORKS_ANIMA_NAME"] = ANIMA

        trigger = "message:alice"
        if case == "plain" or case == "files":
            script = script_text("Hello world")
        elif case == "tool":
            script = script_tool
        elif case == "terminal_error":
            script = script_terminal_error
        elif case == "greet_visit":
            trigger = "greet:user"
            script = script_text("Welcome.")
        elif case == "greet_first":
            trigger = "greet:first_meeting"
            script = script_text("Welcome.")
        else:
            raise AssertionError(case)

        dp = build_agent(data, script)
        dp.agent._tool_handler.set_active_session_type = lambda st: active_session_type.set(st)
        dp.agent._tool_handler.set_session_origin = MagicMock()
        dp.agent.drain_notifications = lambda: iter(())

        before = snapshot_files(data)
        system_prompt = f"SYSTEM mode=s trigger={trigger}"
        if case in GREET_CASES:
            mode = "first_meeting" if case == "greet_first" else "visit"
            with (
                patch("core.agent.priming.build_system_prompt", return_value=system_prompt),
                patch("core.prompt.builder.inject_shortterm", side_effect=lambda sp, _stm: sp),
                patch("time.time", return_value=FROZEN_EPOCH_MS),
            ):
                result = await dp.process_greet(mode=mode, user_name="alice")
            payload = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
            json_bytes = payload.encode("utf-8")
            jsonl_bytes = b""
        else:
            kwargs: dict = {"thread_id": "default", "from_person": "alice", "source": "human"}
            if case == "files":
                content = "shown input"
                display_message = "shown input"
                files = [
                    {
                        "name": "report.txt",
                        "path": "attachments/report.txt",
                        "bytes": 12,
                    }
                ]
                kwargs.update(
                    content=content,
                    display_message=display_message,
                    files=files,
                )
            else:
                kwargs.update(content="chat input", from_person="alice", source="human")
            chunks: list[dict] = []
            raw_ids: dict | None = None
            content = kwargs.pop("content")
            with (
                patch("core.agent.priming.build_system_prompt", return_value=system_prompt),
                patch("core.prompt.builder.inject_shortterm", side_effect=lambda sp, _stm: sp),
                patch("time.time", return_value=FROZEN_EPOCH_MS),
            ):
                async for chunk in dp.process_message_stream(content, **kwargs):
                    if chunk.get("type") == "cycle_done" and raw_ids is None:
                        raw_ids = dict(chunk.get("cycle_result") or {})
                    chunks.append(normalize_chunk(chunk))
            lines = [
                json.dumps(chunk, ensure_ascii=False, separators=(",", ":"))
                for chunk in chunks
            ]
            jsonl_bytes = ("\n".join(lines) + "\n").encode("utf-8")
            json_bytes = b""

        ids = []
        if case not in GREET_CASES and isinstance(raw_ids, dict):
            ids = [
                (str(raw_ids.get("tool_session_id") or ""), "<TOOL_SESSION_ID>"),
                (str(raw_ids.get("request_id") or ""), "<REQUEST_ID>"),
                (str(raw_ids.get("session_id") or ""), "<SESSION_ID>"),
            ]
        elif case in GREET_CASES:
            pass
        after = snapshot_files(data)
        written: dict[str, str] = {}
        for rel in sorted(after):
            if rel in before and before[rel] == after[rel]:
                continue
            text = after[rel].decode("utf-8")
            written[rel] = normalize_written_text(text, data, ids)
        return jsonl_bytes, json_bytes, written


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: chat_run.py <out-dir>")
    out_dir = Path(sys.argv[1])
    if ".." in out_dir.parts or out_dir.name != EXPECTED:
        raise SystemExit(
            f"refusing output path {out_dir}: last component must be {EXPECTED!r} and no '..'"
        )

    first = {case: asyncio.run(capture_case(case)) for case in CASES}
    second = {case: asyncio.run(capture_case(case)) for case in CASES}
    for case in CASES:
        if first[case] != second[case]:
            raise SystemExit(f"case {case} is not deterministic across independent temp dirs")

    # Start from an empty fixture so a file or directory an earlier run wrote cannot linger.
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True)
    for case in CASES:
        jsonl_bytes, json_bytes, written = first[case]
        if case in STREAM_CASES:
            (out_dir / f"{case}.jsonl").write_bytes(jsonl_bytes)
        else:
            (out_dir / f"{case}.json").write_bytes(json_bytes)
        for rel, text in written.items():
            target = out_dir / case / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(text, encoding="utf-8")
    print(f"wrote {len(CASES)} cases to {out_dir}")


if __name__ == "__main__":
    main()
