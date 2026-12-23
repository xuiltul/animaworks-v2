#!/usr/bin/env python3
"""Generate VO3c-1b voice front golden fixtures from v1.

Usage:
    ANIMAWORKS_V1_DIR=/Users/user/dev/animaworks \
        /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/voice_front_b.py tests/fixtures/rt/voice_front_b

Covers `FrontConversation` prompt construction, delegation notes, stream_turn
tool/defer/record/drain behavior, ask_anima concurrency/results/failure/withdraw,
append_conversation_turns params, and stream_full_agent params/items over
temporary directories, with fake supervisor/lane doubles. No real model,
network, credentials, HOME config, or `.env` is consulted.
"""
from __future__ import annotations

import asyncio
import atexit
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

sys.dont_write_bytecode = True

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR")
    or os.environ.get("ANIMAWORKS_V1_ROOT")
    or "/Users/user/dev/animaworks"
)
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

# v1 core must never see the real DATA dir: give it an empty one of our own before import.
DATA_TMP = Path(tempfile.mkdtemp(prefix="voice-front-b-golden-data-"))
os.environ["ANIMAWORKS_DATA_DIR"] = str(DATA_TMP)
os.environ.pop("ANIMAWORKS_ABCONFIG_PATH", None)
atexit.register(lambda: shutil.rmtree(DATA_TMP, ignore_errors=True))

from core.prompt.builder import build_voice_front_prompt  # noqa: E402
from core.voice.front import meeting_leave_tool  # noqa: E402
from core.voice.front_conversation import FrontConversation  # noqa: E402


def write_json(path: Path, value) -> None:
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


class FakeResponse:
    def __init__(self, *, done: bool = False, result=None, chunk: str | None = None):
        self.done = done
        self.result = result
        self.chunk = chunk


class FakeLane:
    def __init__(self, responses: list[list[str]]):
        self.responses = [list(resp) for resp in responses]
        self.calls: list[dict] = []
        self.reset_count = 0

    def reset_turn(self) -> None:
        self.reset_count += 1

    async def stream(
        self,
        turn_text: str,
        *,
        tools,
        tool_executor,
        tool_executors,
        keep_history,
        max_tokens,
        temperature,
    ):
        call = {
            "turn_text": turn_text,
            "tools": [schema["function"]["name"] for schema in tools],
            "tool_executors": sorted(tool_executors.keys()),
            "keep_history": keep_history,
            "max_tokens": max_tokens,
            "temperature": temperature,
        }
        if "会議を抜けて" in turn_text:
            call["tool_result"] = tool_executors["meeting_leave"]({"room": "A"})
        self.calls.append(call)
        for delta in self.responses.pop(0):
            yield delta


class FakeHandle:
    state = SimpleNamespace(value="running")

    def is_alive(self) -> bool:
        return True


class FakeSupervisor:
    def __init__(self):
        self.processes = {"aoi": FakeHandle()}
        self.started = asyncio.Event()
        self.release = asyncio.Event()
        self.withdraw_started = asyncio.Event()
        self.withdraw_release = asyncio.Event()
        self.send_requests: list[dict] = []
        self.stream_requests: list[dict] = []

    async def send_request(self, anima_name: str, method: str, params: dict):
        self.send_requests.append(
            {"anima_name": anima_name, "method": method, "params": params}
        )
        return {"status": "saved"}

    async def send_request_stream(
        self, *, anima_name: str, method: str, params: dict, timeout: float
    ):
        self.stream_requests.append(
            {
                "anima_name": anima_name,
                "method": method,
                "params": params,
                "timeout": timeout,
            }
        )
        message = params.get("message", "")
        if method == "process_message" and params.get("voice_mode") is False:
            if "待機" in message:
                self.started.set()
                await self.release.wait()
                yield FakeResponse(
                    done=True,
                    result={"cycle_result": {"summary": "調査が完了しました"}},
                )
            elif "取り消す" in message:
                self.withdraw_started.set()
                await self.withdraw_release.wait()
                yield FakeResponse(
                    done=True,
                    result={"cycle_result": {"summary": "取り消された"}},
                )
            elif "二つ目" in message:
                yield FakeResponse(
                    chunk=json.dumps(
                        {
                            "type": "cycle_done",
                            "cycle_result": {"summary": "二つ目の結果"},
                        },
                        ensure_ascii=False,
                    )
                )
            elif "失敗" in message:
                raise RuntimeError("boom")
            else:
                yield FakeResponse(
                    done=True,
                    result={"cycle_result": {"summary": "調査が完了しました"}},
                )
        else:
            yield FakeResponse(
                chunk=json.dumps(
                    {"type": "text_delta", "text": "声"}, ensure_ascii=False
                )
            )
            yield FakeResponse(
                done=True,
                result={"cycle_result": {"summary": "声"}},
            )


def make_conversation(
    *,
    supervisor: FakeSupervisor,
    animas_dir: Path,
    channel: str = "web",
    emotion_style: str = "emoji",
    latin_ok: bool = False,
    thread_id: str | None = None,
    delegation_note: str | None = None,
    on_delegation=None,
    on_ask_anima=None,
) -> FrontConversation:
    return FrontConversation(
        anima_name="aoi",
        supervisor=supervisor,
        front_model="local-model",
        front_api_base="",
        animas_dir=animas_dir,
        thread_id=thread_id,
        prompt_style="web",
        channel=channel,
        emotion_style=emotion_style,
        latin_ok=latin_ok,
        delegation_note=delegation_note,
        ipc_timeout=2.0,
        on_delegation=on_delegation,
        on_ask_anima=on_ask_anima,
    )


async def collect_stream_turn(conversation: FrontConversation, text: str, **kwargs) -> dict:
    deltas = []
    async for delta in conversation.stream_turn(text, from_person="human", **kwargs):
        deltas.append(delta)
    return {
        "deltas": deltas,
        "last_full_text": conversation.last_full_text,
        "last_emotion": conversation.last_emotion,
        "last_completed": conversation.last_completed,
        "last_drained_ids": list(conversation.last_drained_delegation_ids),
    }


async def collect_full_agent(conversation: FrontConversation, text: str, **kwargs) -> list[dict]:
    items = []
    async for response in conversation.stream_full_agent(text, **kwargs):
        if getattr(response, "done", False):
            items.append({"done": response.result})
        elif getattr(response, "chunk", None) is not None:
            items.append({"chunk": response.chunk})
    return items


async def build_workflow(animas_dir: Path) -> dict:
    supervisor = FakeSupervisor()
    lane = FakeLane(
        [
            ["退室します"],
            ["こん", 'にちは <!-- emotion: {"emotion": "smile"} -->'],
            ["結果", "です"],
        ]
    )
    callbacks = {"delegation": 0, "ask_anima": 0}

    def on_delegation():
        callbacks["delegation"] += 1

    def on_ask_anima():
        callbacks["ask_anima"] += 1

    conversation = make_conversation(
        supervisor=supervisor,
        animas_dir=animas_dir,
        on_delegation=on_delegation,
        on_ask_anima=on_ask_anima,
    )
    conversation.set_lane(lane)
    conversation.add_tool(
        meeting_leave_tool(), lambda args: f"left:{args.get('room', '')}"
    )

    tool_turn = await collect_stream_turn(
        conversation, "会議を抜けて", record=True, max_tokens=123, temperature=0.4
    )
    tool_turn["lane_call"] = lane.calls[-1]

    greeting_turn = await collect_stream_turn(
        conversation, "こんにちは", record=True, keep_history=False
    )
    greeting_turn["lane_call"] = lane.calls[-1]

    first_ack = conversation.ask_anima("待機して長い依頼 " + "あ" * 90)
    await supervisor.started.wait()
    concurrent_ack = conversation.ask_anima("次の依頼")
    concurrency = {
        "first_ack": first_ack,
        "concurrent_ack": concurrent_ack,
        "job_counter": conversation.delegation_job_counter,
        "job_ids": list(conversation.delegation_jobs),
        "has_pending": conversation.has_pending_delegations(),
        "has_result": conversation.has_delegation_results(),
        "has_unreported": conversation.has_unreported_delegations(),
    }

    supervisor.release.set()
    await conversation.wait_delegation_done()
    drain_turn = await collect_stream_turn(
        conversation, "結果を教えて", defer_record=True
    )
    drain_turn["lane_call"] = lane.calls[-1]
    await conversation.record_pending_turn()

    report_prompt = conversation.delegation_report_prompt("結果")
    conversation.mark_delegation_results_reported([1])
    after_report = {
        "has_unreported": conversation.has_unreported_delegations(),
        "has_result": conversation.has_delegation_results(),
    }

    second_ack = conversation.ask_anima("二つ目の依頼")
    await conversation.wait_delegation_done()
    second_result = conversation.drain_delegation_results()
    conversation.mark_delegation_results_reported([2])
    after_second_report = {
        "has_unreported": conversation.has_unreported_delegations(),
        "has_result": conversation.has_delegation_results(),
    }

    failure_ack = conversation.ask_anima("失敗して")
    await conversation.wait_delegation_done()
    failure_result = conversation.drain_delegation_results()
    conversation.mark_delegation_results_reported([3])
    after_failure_report = {
        "has_unreported": conversation.has_unreported_delegations(),
        "has_result": conversation.has_delegation_results(),
    }

    withdraw_ack = conversation.ask_anima("取り消す依頼")
    await supervisor.withdraw_started.wait()
    withdrawn = conversation.withdraw_delegations_after(2)
    await asyncio.sleep(0)
    withdraw_state = {
        "ack": withdraw_ack,
        "after_2": withdrawn,
        "job_ids": list(conversation.delegation_jobs),
        "has_pending": conversation.has_pending_delegations(),
        "has_result": conversation.has_delegation_results(),
        "has_unreported": conversation.has_unreported_delegations(),
    }
    supervisor.withdraw_release.set()
    await asyncio.sleep(0)
    withdraw_state["job_ids_after_settle"] = list(conversation.delegation_jobs)

    append_before = len(supervisor.send_requests)
    await conversation.record_conversation(
        "ユーザー", "応答", "mika", record_user=False
    )
    record_user_false = supervisor.send_requests[append_before]

    full_agent_items = await collect_full_agent(
        conversation,
        "こんにちは",
        from_person="human",
        extra_params={"intent": "chat", "custom": 1},
        ipc_timeout=42.5,
    )
    full_agent_call = supervisor.stream_requests[-1]

    phone_supervisor = FakeSupervisor()
    phone_conversation = make_conversation(
        supervisor=phone_supervisor,
        animas_dir=animas_dir,
        channel="phone",
        emotion_style="audio_tags",
        latin_ok=True,
        thread_id="thread-xyz",
    )
    phone_items = await collect_full_agent(
        phone_conversation,
        "こんにちは",
        from_person="mika",
    )
    phone_call = phone_supervisor.stream_requests[-1]

    return {
        "tool_turn": tool_turn,
        "greeting_turn": greeting_turn,
        "lane_calls": lane.calls,
        "lane_reset_count": lane.reset_count,
        "append_calls": supervisor.send_requests,
        "stream_requests": supervisor.stream_requests,
        "concurrency": concurrency,
        "drain_turn": drain_turn,
        "report_prompt": report_prompt,
        "after_report": after_report,
        "second_ack": second_ack,
        "second_result": second_result,
        "after_second_report": after_second_report,
        "failure_ack": failure_ack,
        "failure_result": failure_result,
        "after_failure_report": after_failure_report,
        "withdraw": withdraw_state,
        "record_user_false": record_user_false,
        "full_agent": {
            "params": full_agent_call["params"],
            "timeout": full_agent_call["timeout"],
            "items": full_agent_items,
        },
        "phone_full_agent": {
            "params": phone_call["params"],
            "timeout": phone_call["timeout"],
            "items": phone_items,
        },
        "callbacks": callbacks,
    }


def build_golden(anima_dir: Path) -> dict:
    anima_dir.mkdir(parents=True, exist_ok=True)
    (anima_dir / "IDENTITY.md").write_text("identity line 1\nidentity line 2\n", encoding="utf-8")
    (anima_dir / "SOUL.md").write_text("soul line\n", encoding="utf-8")
    (anima_dir / "specialty_prompt.md").write_text("specialty line\n", encoding="utf-8")

    prompt_cases = []
    for label, target, channel, emotion_style in [
        ("web_emoji", anima_dir, "web", "emoji"),
        ("phone_emoji", anima_dir, "phone", "emoji"),
        ("web_audio_tags", anima_dir, "web", "audio_tags"),
        ("missing_web_emoji", anima_dir.parent / "missing", "web", "emoji"),
    ]:
        prompt_cases.append(
            {
                "label": label,
                "channel": channel,
                "emotion_style": emotion_style,
                "system_prompt": build_voice_front_prompt(
                    target,
                    anima_name="aoi",
                    channel=channel,
                    emotion_style=emotion_style,
                ),
            }
        )

    notes_supervisor = FakeSupervisor()
    notes = {
        "web_default": make_conversation(
            supervisor=notes_supervisor, animas_dir=anima_dir.parent
        ).delegation_note,
        "phone_default": make_conversation(
            supervisor=notes_supervisor, animas_dir=anima_dir.parent, channel="phone"
        ).delegation_note,
        "custom": make_conversation(
            supervisor=notes_supervisor,
            animas_dir=anima_dir.parent,
            delegation_note="custom note",
        ).delegation_note,
    }

    workflow = asyncio.run(build_workflow(anima_dir.parent))
    return {
        "prompt_cases": prompt_cases,
        "delegation_notes": notes,
        "workflow": workflow,
    }


def main() -> int:
    if len(sys.argv) != 2:
        print(
            "usage: scripts/golden/voice_front_b.py <fixture-dir>",
            file=sys.stderr,
        )
        return 2
    out_dir = Path(sys.argv[1]).resolve()
    if out_dir.name != "voice_front_b":
        print(
            f"fixture dir must be named voice_front_b: {out_dir}",
            file=sys.stderr,
        )
        return 2
    temp_dir = Path(tempfile.mkdtemp(prefix="voice-front-b-golden-"))
    anima_dir = Path(tempfile.mkdtemp(prefix="voice-front-b-anima-"))
    try:
        outputs = {"golden.json": build_golden(anima_dir)}
        for name, value in outputs.items():
            write_json(temp_dir / name, value)
        out_dir.mkdir(parents=True, exist_ok=True)
        for name in outputs:
            shutil.copyfile(temp_dir / name, out_dir / name)
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        shutil.rmtree(anima_dir, ignore_errors=True)
        if DATA_TMP.name.startswith("voice-front-b-golden-data-"):
            shutil.rmtree(DATA_TMP, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
