#!/usr/bin/env python3
"""Generate v1 streaming-cycle goldens with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/stream2/scripts/golden/cycle_stream.py \
    /Users/user/dev/animaworks-v2-feat/stream2/tests/fixtures/rt/cycle_stream

Five fake-executor scenarios are captured as the raw JSON lines v1 yields from
``AgentCore.run_cycle_streaming``: text only, thinking then text, tool chunks
then text, a terminal agent error without fallback, and a terminal error that
swaps to a fallback model.  Every file the run created or modified under DATA
is also stored as raw text under ``<out-dir>/<case>/<DATA-relative-path>`` with
the temp DATA path replaced by ``<DATA>`` (longest path first).

Two engine-level golden cases are also captured from v1's real Claude SDK
stream processor and real LiteLLM Mode A executor:

* ``claude_context`` drives ``process_stream_messages`` with a fixed SDK
  ``StreamEvent``/AssistantMessage/UserMessage/ResultMessage sequence (two
  ``message_start`` events with cache tokens, text, a tool, and a result),
  writing the yielded chunks as ``claude_context.jsonl``, the equivalent CLI
  JSONL input as ``claude_context.sdk.jsonl``, and the raw session measurement
  file under ``claude_context/<DATA-relative-path>``.
* ``litellm_streaming`` and ``litellm_blocking`` run ``LiteLLMExecutor`` with a
  fake ``acompletion`` at the thresholds; streaming chunks are written as
  ``litellm_streaming.jsonl`` (the done chunk carries the streaming outcome),
  blocking's normalized ``ExecutionResult`` is written as
  ``litellm_blocking.jsonl`` with one outcome line, and its raw short-term
  handoff files are written under ``litellm_blocking/<DATA-relative-path>``.

Timestamps in the engine-level written files are masked as
``<TIMESTAMP>`` so runs are deterministic.  Every case is generated twice in
independent temp dirs and must match byte-for-byte before anything is written.
The script does not touch HOME.

The script refuses output paths whose last component is not ``cycle_stream``
or that contain ``..``.
"""
from __future__ import annotations

import asyncio
import json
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

EXPECTED = "cycle_stream"
CASES = ("text", "thinking", "tool", "terminal_error", "fallback")
FROZEN_EPOCH_MS = int(pt.FIXED.timestamp() * 1000) / 1000.0
RUN_VALUES = {
    "timestamp": "<TIMESTAMP>",
    "duration_ms": 0,
    "request_id": "<REQUEST_ID>",
    "tool_session_id": "<TOOL_SESSION_ID>",
}


def normalize_chunk(chunk: dict) -> dict:
    """Replace only per-run values so independent temp dirs match byte-for-byte."""
    if chunk.get("type") == "cycle_done":
        cycle_result = chunk.get("cycle_result")
        if isinstance(cycle_result, dict):
            for key, value in RUN_VALUES.items():
                if key in cycle_result:
                    cycle_result[key] = value
    return chunk


def write_json(path: Path, value, indent: int = 2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def done_chunk(
    full_text: str,
    *,
    num_turns: int = 1,
    session_id: str = "sess-fake",
    tool_call_records: list[dict] | None = None,
    stop_kind: str = "normal",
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


def script_text() -> list[dict]:
    return [
        {"type": "text_delta", "text": "Hello"},
        {"type": "text_delta", "text": " world"},
        done_chunk("Hello world", num_turns=2, session_id="sess-text"),
    ]


def script_thinking() -> list[dict]:
    return [
        {"type": "thinking_start"},
        {"type": "thinking_delta", "text": "Let me "},
        {"type": "thinking_delta", "text": "think."},
        {"type": "thinking_end"},
        {"type": "text_delta", "text": "Answer."},
        done_chunk("Answer.", num_turns=1, session_id="sess-thinking"),
    ]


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


def script_fallback(self_model: str) -> list[dict]:
    if self_model == "claude-opus-4-6":
        return script_terminal_error()
    return [
        {"type": "text_delta", "text": "Recovered."},
        done_chunk("Recovered.", num_turns=1, session_id="sess-fallback"),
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


class FakeToolHandler:
    """Expose the active runtime session's tool id like the v1 handler."""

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


def snapshot_files(root: Path) -> dict[str, bytes]:
    return {
        path.relative_to(root).as_posix(): path.read_bytes()
        for path in root.rglob("*")
        if path.is_file()
    }


def normalize_written_text(text: str, data: Path, ids: list[str]) -> str:
    paths = sorted({str(data.resolve()), str(data)}, key=len, reverse=True)
    for path in paths:
        text = text.replace(path, "<DATA>")
    text = re.sub(
        r'"session_id": "<MagicMock[^"]*">"',
        '"session_id": "<TOOL_SESSION_ID>"',
        text,
    )
    for raw, placeholder in ids:
        if raw:
            text = text.replace(raw, placeholder)
    return text


async def capture_case(case: str) -> tuple[str, dict[str, str]]:
    from core.agent.agent_core import AgentCore
    from core.schemas import ModelConfig
    from core.tooling.handler import active_session_type

    with tempfile.TemporaryDirectory(prefix=f"rt_cycle_stream_{case}_") as tmp:
        data = pt.build_fixture(Path(tmp))
        configure_fixture(data)
        pt.setup_runtime(data)
        # v1 runs an anima's cycles in its runner child, whose env names the anima
        # (core/runtime/task_runner_supervisor.py: ANIMAWORKS_ANIMA_NAME); the rate guard
        # records it as `updated_by`.
        os.environ["ANIMAWORKS_ANIMA_NAME"] = pt.ANIMA
        anima_dir = data / "animas" / pt.ANIMA

        model_config = ModelConfig(
            model="claude-opus-4-6" if case == "fallback" else "claude-sonnet-4-6",
            api_key="test-key",
            credential="anthropic",
            context_threshold=0.50,
            resolved_mode="S",
            fallback_models=["s:claude-sonnet-4-6"] if case == "fallback" else [],
        )
        memory = MagicMock()
        memory.read_permissions.return_value = ""
        memory.anima_dir = anima_dir
        messenger = MagicMock()
        with patch("core.agent.agent_core.ToolHandler", FakeToolHandler):
            agent = AgentCore(anima_dir, memory, model_config, messenger)

        if case == "text":
            script = script_text
        elif case == "thinking":
            script = script_thinking
        elif case == "tool":
            script = script_tool
        elif case == "terminal_error":
            script = script_terminal_error
        else:
            script = None

        def make_executor(config=None, script=script):
            if script is not None:
                return FakeExecutor(config or model_config, script)
            return FakeExecutor(
                config or model_config,
                lambda: script_fallback((config or model_config).model),
            )

        agent._executor = make_executor(model_config)
        agent._create_executor = make_executor
        agent._tool_handler.set_active_session_type = lambda st: active_session_type.set(st)

        before = snapshot_files(data)
        chunks: list[dict] = []
        raw_ids = None
        with (
            patch(
                "core.agent.priming.build_system_prompt",
                return_value="SYSTEM mode=s trigger=chat",
            ),
            patch(
                "core.prompt.builder.inject_shortterm",
                side_effect=lambda sp, _stm: sp,
            ),
            patch("time.time", return_value=FROZEN_EPOCH_MS),
        ):
            async for chunk in agent.run_cycle_streaming(
                "stream test prompt",
                trigger="chat",
                thread_id="default",
            ):
                if chunk.get("type") == "cycle_done" and raw_ids is None:
                    raw_ids = dict(chunk.get("cycle_result") or {})
                chunks.append(normalize_chunk(chunk))
        lines = [
            json.dumps(chunk, ensure_ascii=False, separators=(",", ":"))
            for chunk in chunks
        ]
        ids = []
        if isinstance(raw_ids, dict):
            ids = [
                (str(raw_ids.get("tool_session_id") or ""), "<TOOL_SESSION_ID>"),
                (str(raw_ids.get("request_id") or ""), "<REQUEST_ID>"),
                (str(raw_ids.get("session_id") or ""), "<SESSION_ID>"),
            ]
        after = snapshot_files(data)
        written: dict[str, str] = {}
        for rel in sorted(after):
            if rel in before and before[rel] == after[rel]:
                continue
            text = after[rel].decode("utf-8")
            written[rel] = normalize_written_text(text, data, ids)
        return ("\n".join(lines) + "\n").encode("utf-8"), written


TIMESTAMP_FIELD_RE = re.compile(
    r'"(timestamp|created_at|updated_at)": "[^"]*"'
)


def mask_timestamps(text: str) -> str:
    text = TIMESTAMP_FIELD_RE.sub(r'"\1": "<TIMESTAMP>"', text)
    return re.sub(r"(時刻: )[^\n]+", r"\1<TIMESTAMP>", text)


def engine_written_text(text: str, data: Path) -> str:
    return mask_timestamps(normalize_written_text(text, data, []))


def claude_sequence() -> tuple[list[dict], list[dict]]:
    """Fixed SDK messages and the equivalent Claude CLI JSONL lines."""
    from claude_agent_sdk import (
        AssistantMessage,
        ResultMessage,
        StreamEvent,
        TextBlock,
        ToolResultBlock,
        ToolUseBlock,
        UserMessage,
    )

    session_id = "sess-golden"
    usage_first = {
        "input_tokens": 5000,
        "output_tokens": 1,
        "cache_creation_input_tokens": 1000,
        "cache_read_input_tokens": 2000,
    }
    usage_second = {
        "input_tokens": 7000,
        "output_tokens": 1,
        "cache_creation_input_tokens": 500,
        "cache_read_input_tokens": 4000,
    }
    usage_result = {
        "input_tokens": 11500,
        "output_tokens": 20,
        "cache_creation_input_tokens": 1500,
        "cache_read_input_tokens": 6000,
    }
    tool_id = "tool-1"
    tool_name = "Read"
    tool_input = {"file_path": "/x"}

    stream_events = [
        {"type": "message_start", "message": {"usage": usage_first}},
        {
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""},
        },
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "First pass"},
        },
        {"type": "content_block_stop", "index": 0},
        {
            "type": "content_block_start",
            "index": 1,
            "content_block": {
                "type": "tool_use",
                "id": tool_id,
                "name": tool_name,
                "input": {},
            },
        },
        {
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": json.dumps(tool_input)},
        },
        {"type": "content_block_stop", "index": 1},
        {"type": "message_start", "message": {"usage": usage_second}},
        {
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""},
        },
        {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "Second pass"},
        },
        {"type": "content_block_stop", "index": 0},
    ]

    messages: list[dict] = []
    raw_lines: list[dict] = []
    for index, event in enumerate(stream_events):
        messages.append(
            StreamEvent(uuid=f"event-{index}", session_id=session_id, event=event)
        )
        raw_lines.append(
            {"type": "stream_event", "session_id": session_id, "event": event}
        )
        if event["type"] == "content_block_stop" and event["index"] == 1:
            messages.append(
                AssistantMessage(
                    content=[
                        ToolUseBlock(id=tool_id, name=tool_name, input=tool_input)
                    ],
                    model="claude-sonnet-4-6",
                )
            )
            raw_lines.append(
                {
                    "type": "assistant",
                    "session_id": session_id,
                    "message": {
                        "content": [
                            {
                                "type": "tool_use",
                                "id": tool_id,
                                "name": tool_name,
                                "input": tool_input,
                            }
                        ],
                        "model": "claude-sonnet-4-6",
                    },
                }
            )
            messages.append(
                UserMessage(
                    content=[
                        ToolResultBlock(
                            tool_use_id=tool_id, content="hello", is_error=False
                        )
                    ]
                )
            )
            raw_lines.append(
                {
                    "type": "user",
                    "session_id": session_id,
                    "message": {
                        "content": [
                            {
                                "type": "tool_result",
                                "tool_use_id": tool_id,
                                "content": "hello",
                                "is_error": False,
                            }
                        ]
                    },
                }
            )

    messages.append(
        AssistantMessage(content=[TextBlock(text="Second pass")], model="claude-sonnet-4-6")
    )
    raw_lines.append(
        {
            "type": "assistant",
            "session_id": session_id,
            "message": {
                "content": [{"type": "text", "text": "Second pass"}],
                "model": "claude-sonnet-4-6",
            },
        }
    )
    messages.append(
        ResultMessage(
            subtype="success",
            duration_ms=10,
            duration_api_ms=8,
            is_error=False,
            num_turns=2,
            session_id=session_id,
            stop_reason="end_turn",
            total_cost_usd=0.0,
            usage=usage_result,
            result="First pass\nSecond pass",
        )
    )
    raw_lines.append(
        {
            "type": "result",
            "subtype": "success",
            "is_error": False,
            "duration_ms": 10,
            "duration_api_ms": 8,
            "num_turns": 2,
            "session_id": session_id,
            "stop_reason": "end_turn",
            "total_cost_usd": 0.0,
            "usage": usage_result,
            "result": "First pass\nSecond pass",
        }
    )
    return messages, raw_lines


async def capture_claude_context() -> tuple[str, str, dict[str, str]]:
    from core.execution.base import TokenUsage
    from core.execution.engines.claude._sdk_stream import (
        StreamingContext,
        StreamingState,
        process_stream_messages,
    )
    from core.prompt.context import ContextTracker

    class FakeClient:
        def __init__(self, messages):
            self.messages = messages
            self.query_input = None

        async def query(self, query_input):
            self.query_input = query_input

        async def receive_messages(self):
            for message in self.messages:
                yield message

    with tempfile.TemporaryDirectory(prefix="rt_cycle_stream_claude_context_") as tmp:
        data = pt.build_fixture(Path(tmp))
        write_json(
            data / "models.json",
            {"claude-sonnet-4-6": {"context_window": 200000}},
        )
        pt.setup_runtime(data)
        anima_dir = data / "animas" / pt.ANIMA
        tracker = ContextTracker(
            model="claude-sonnet-4-6",
            threshold=0.50,
            absolute_ceiling=0.75,
            anima_dir=anima_dir,
            session_type="chat",
            thread_id="default",
        )
        messages, raw_lines = claude_sequence()
        ctx = StreamingContext(
            prompt="stream test prompt",
            images=[],
            session_stats={"total_result_bytes": 0},
            tracker=tracker,
            session_type="chat",
            model="claude-sonnet-4-6",
            anima_dir=anima_dir,
            cw_overrides={},
            check_interrupted=lambda: False,
            thread_id="default",
        )
        state = StreamingState(usage_acc=TokenUsage())
        client = FakeClient(messages)
        chunks: list[dict] = []
        async for chunk in process_stream_messages(
            client, ctx, state, update_context_tracker=True
        ):
            chunks.append(chunk)
        measurement = anima_dir / "state" / "current_session_chat.json"
        if not measurement.exists():
            raise RuntimeError("v1 Claude tracker did not persist measurement file")
        written = {
            "animas/" + pt.ANIMA + "/state/current_session_chat.json": engine_written_text(
                measurement.read_text(encoding="utf-8"), data
            )
        }
    chunk_text = (
        "\n".join(
            json.dumps(chunk, ensure_ascii=False, separators=(",", ":"))
            for chunk in chunks
        )
        + "\n"
    )
    sdk_text = (
        "\n".join(
            json.dumps(line, ensure_ascii=False, separators=(",", ":"))
            for line in raw_lines
        )
        + "\n"
    )
    return chunk_text, sdk_text, written


MODEL = "openai/deepseek-v4.1-flash-1017"
CREDENTIAL = "openai-proxy"
GOLDEN_PROMPT = "Hello golden."
GOLDEN_SYSTEM = "You are a test anima."


def configure_litellm_fixture(data: Path) -> None:
    config_path = data / "config.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    config["credentials"][CREDENTIAL] = {
        "type": "api_key",
        "api_key": "test-key",
        "base_url": "http://golden.test/v1",
    }
    config["anima_defaults"]["model"] = MODEL
    config["anima_defaults"]["credential"] = CREDENTIAL
    config["animas"][pt.ANIMA]["model"] = MODEL
    config["animas"][pt.ANIMA]["credential"] = CREDENTIAL
    write_json(config_path, config)
    write_json(
        data / "models.json",
        {MODEL: {"context_window": 200000}},
    )


class StubToolHandler:
    _human_notifier = None
    _min_trust_seen = 2

    def __getattr__(self, name):
        return MagicMock()


class StubMemory:
    pass


async def capture_litellm_streaming() -> tuple[str, dict[str, str]]:
    from core.execution.engines.litellm.executor import LiteLLMExecutor
    from core.prompt.context import ContextTracker
    from core.schemas import ModelConfig
    import litellm

    async def fake_completion(**kwargs):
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
                "usage": {
                    "prompt_tokens": 160000,
                    "completion_tokens": 1,
                    "cache_read_input_tokens": 2000,
                    "cache_creation_input_tokens": 1000,
                },
            }

        return stream_chunks()

    with tempfile.TemporaryDirectory(prefix="rt_cycle_stream_litellm_stream_") as tmp:
        data = pt.build_fixture(Path(tmp))
        configure_litellm_fixture(data)
        pt.setup_runtime(data)
        anima_dir = data / "animas" / pt.ANIMA
        model_config = ModelConfig(
            model=MODEL,
            api_key="test-key",
            credential=CREDENTIAL,
            api_base_url="http://golden.test/v1",
            context_threshold=0.50,
            context_absolute_ceiling=0.75,
            resolved_mode="A",
        )
        tracker = ContextTracker(
            model=MODEL,
            threshold=0.50,
            absolute_ceiling=0.75,
            anima_dir=anima_dir,
            session_type="chat",
            thread_id="default",
        )
        before = snapshot_files(data)
        with patch("litellm.acompletion", fake_completion):
            executor = LiteLLMExecutor(
                model_config,
                anima_dir,
                tool_handler=StubToolHandler(),
                tool_registry=[],
                memory=StubMemory(),
            )
            chunks = []
            async for chunk in executor.execute_streaming(
                system_prompt=GOLDEN_SYSTEM,
                prompt=GOLDEN_PROMPT,
                tracker=tracker,
                trigger="chat",
            ):
                chunks.append(chunk)
        after = snapshot_files(data)
        written = {}
        for rel in sorted(after):
            if rel in before and before[rel] == after[rel]:
                continue
            written[rel] = engine_written_text(
                after[rel].decode("utf-8"), data
            )
    lines = (
        "\n".join(
            json.dumps(chunk, ensure_ascii=False, separators=(",", ":"))
            for chunk in chunks
        )
        + "\n"
    )
    return lines, written


async def capture_litellm_blocking() -> tuple[str, dict[str, str]]:
    from core.execution.engines.litellm.executor import LiteLLMExecutor
    from core.memory.conversation.shortterm import ShortTermMemory
    from core.prompt.context import ContextTracker
    from core.schemas import ModelConfig
    import litellm

    async def fake_completion(**kwargs):
        usage = SimpleNamespace(
            prompt_tokens=160000,
            completion_tokens=1,
            cache_read_input_tokens=2000,
            cache_creation_input_tokens=1000,
        )
        return SimpleNamespace(
            choices=[
                SimpleNamespace(
                    message=SimpleNamespace(content="golden final answer"),
                    finish_reason="stop",
                )
            ],
            usage=usage,
        )

    with tempfile.TemporaryDirectory(prefix="rt_cycle_stream_litellm_block_") as tmp:
        data = pt.build_fixture(Path(tmp))
        configure_litellm_fixture(data)
        pt.setup_runtime(data)
        anima_dir = data / "animas" / pt.ANIMA
        model_config = ModelConfig(
            model=MODEL,
            api_key="test-key",
            credential=CREDENTIAL,
            api_base_url="http://golden.test/v1",
            context_threshold=0.50,
            context_absolute_ceiling=0.75,
            resolved_mode="A",
        )
        tracker = ContextTracker(
            model=MODEL,
            threshold=0.50,
            absolute_ceiling=0.75,
            anima_dir=anima_dir,
            session_type="chat",
            thread_id="default",
        )
        shortterm = ShortTermMemory(anima_dir)
        with patch("litellm.acompletion", fake_completion):
            executor = LiteLLMExecutor(
                model_config,
                anima_dir,
                tool_handler=StubToolHandler(),
                tool_registry=[],
                memory=StubMemory(),
            )
            result = await executor.execute(
                system_prompt=GOLDEN_SYSTEM,
                prompt=GOLDEN_PROMPT,
                tracker=tracker,
                shortterm=shortterm,
                trigger="chat",
            )
        usage = result.usage.to_dict() if result.usage else None
        outcome = {
            "text": result.text,
            "error": result.error,
            "reason": result.reason,
            "truncated": result.truncated,
            "session_rotation_pending": result.session_rotation_pending,
            "usage": usage,
        }
        written = {}
        for rel in (
            f"animas/{pt.ANIMA}/shortterm/chat/session_state.json",
            f"animas/{pt.ANIMA}/shortterm/chat/session_state.md",
        ):
            path = data / rel
            if not path.exists():
                raise RuntimeError(f"v1 blocking short-term file missing: {rel}")
            written[rel] = engine_written_text(path.read_text(encoding="utf-8"), data)
    outcome_text = json.dumps(outcome, ensure_ascii=False, separators=(",", ":")) + "\n"
    return outcome_text, written


def capture_all() -> dict[str, bytes]:
    outputs: dict[str, bytes] = {}
    for case in CASES:
        chunks, written = asyncio.run(capture_case(case))
        outputs[f"{case}.jsonl"] = chunks
        for rel, text in written.items():
            outputs[f"{case}/{rel}"] = text.encode("utf-8")

    claude_chunks, claude_sdk, claude_written = asyncio.run(capture_claude_context())
    outputs["claude_context.jsonl"] = claude_chunks.encode("utf-8")
    outputs["claude_context.sdk.jsonl"] = claude_sdk.encode("utf-8")
    for rel, text in claude_written.items():
        outputs[f"claude_context/{rel}"] = text.encode("utf-8")

    litellm_chunks, litellm_written = asyncio.run(capture_litellm_streaming())
    outputs["litellm_streaming.jsonl"] = litellm_chunks.encode("utf-8")
    for rel, text in litellm_written.items():
        outputs[f"litellm_streaming/{rel}"] = text.encode("utf-8")

    blocking_outcome, blocking_written = asyncio.run(capture_litellm_blocking())
    outputs["litellm_blocking.jsonl"] = blocking_outcome.encode("utf-8")
    for rel, text in blocking_written.items():
        outputs[f"litellm_blocking/{rel}"] = text.encode("utf-8")
    return outputs


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: cycle_stream.py <out-dir>")
    out_dir = Path(sys.argv[1])
    if ".." in out_dir.parts or out_dir.name != EXPECTED:
        raise SystemExit(
            f"refusing output path {out_dir}: last component must be {EXPECTED!r} and no '..'"
        )

    first = capture_all()
    second = capture_all()
    if first != second:
        changed = sorted(
            key for key in set(first) | set(second) if first.get(key) != second.get(key)
        )
        raise SystemExit(f"golden output is not deterministic across temp dirs: {changed}")

    out_dir.mkdir(parents=True, exist_ok=True)
    for rel, data in first.items():
        target = out_dir / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
    print(f"wrote {len(first)} files to {out_dir}")


if __name__ == "__main__":
    main()
