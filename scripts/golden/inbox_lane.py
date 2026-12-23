#!/usr/bin/env python3
"""Generate v1 inbox-lane goldens with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/inboxlane/scripts/golden/inbox_lane.py \
    /Users/user/dev/animaworks-v2-feat/inboxlane/tests/fixtures/rt/inbox_lane

Thirteen scenarios are generated on the same frozen-time fixture: answered,
empty_response, cycle_error, retry_limit, board_mention, delegation_states,
delegation_missing, defer_self_notice, self_notice_only, overflow,
stale_retries, external_senders, and external_auto_reply.  The synthetic DATA
lives in throwaway temp directories (removed on exit); only normalized expected
outputs are written under ``<fixture-dir>/expected/<scenario>``.  The scenarios
are generated twice in independent temp dirs and must match byte-for-byte before
anything is written.

The script refuses fixture paths whose last component is not ``inbox_lane`` or
that contain ``..``.
"""
from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
from pathlib import Path

# Python's set iteration order is hash-dependent; the v1 inbox prompt and
# activity log render senders in set order.  Re-exec with a fixed hash seed so
# the order is deterministic and matches Rust's BTreeSet order (kaito, mika,
# sora) for the fixture sender comprehension.
if os.environ.get("PYTHONHASHSEED") != "8":
    os.environ["PYTHONHASHSEED"] = "8"
    os.execv(sys.executable, [sys.executable, *sys.argv])

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import prompt_triggers as pt

EXPECTED = "expected"
DELEGATION_TASK_IDS = {
    "done": "aaaaaaaaaaaa",
    "cancelled": "bbbbbbbbbbbb",
    "in_progress": "cccccccccccc",
    "pending": "dddddddddddd",
}
MISSING_TASK_ID = "eeeeeeeeeeee"
NEW_SCENARIOS = (
    "delegation_states",
    "delegation_missing",
    "defer_self_notice",
    "self_notice_only",
    "overflow",
    "stale_retries",
    "external_senders",
    "external_auto_reply",
)
TEXT_SCENARIOS = ("answered", "board_mention", *NEW_SCENARIOS)
EPISODE_SCENARIOS = (
    "delegation_states",
    "delegation_missing",
    "external_senders",
)
OVERFLOW_RAW_SCENARIOS = ("overflow", "stale_retries")
SCENARIOS = (
    "answered",
    "empty_response",
    "cycle_error",
    "retry_limit",
    "board_mention",
    *NEW_SCENARIOS,
)
KEPT_AFTER_OVERFLOW = 10
STALE_SEED_COUNT = 3
OVERFLOW_MESSAGE_COUNT = 12
STALE_READ_COUNT = 4


def normalize_paths(text: str, paths: list[tuple[str, str]]) -> str:
    for raw, replacement in sorted(paths, key=lambda pair: len(pair[0]), reverse=True):
        text = text.replace(raw, replacement)
    return text


def read_text(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def file_names(directory: Path) -> list[str]:
    if not directory.is_dir():
        return []
    return sorted(
        entry.name for entry in directory.iterdir() if entry.is_file()
    )


def seed_retry_counts(data: Path, anima: Path) -> None:
    """Seed the presented messages at the retry limit.

    On this call the 10 seeded non-delegation files would increment from 3 to
    4 (> _MAX_INBOX_RETRIES); one of them is a deferred self-task notice that is
    archived before the retry counter runs, so 9 are force-archived.  The 5
    overflowed messages increment to 1 and are presented to the fake model,
    which returns an empty response again.
    """
    inbox_dir = data / "shared" / "inbox" / pt.ANIMA
    files = sorted(inbox_dir.glob("*.json"))
    messages = [json.loads(p.read_text(encoding="utf-8")) for p in files]
    non_critical = [
        p for p, msg in zip(files, messages) if msg.get("intent") != "delegation"
    ]
    kept = non_critical[:KEPT_AFTER_OVERFLOW]
    counts = {p.name: STALE_SEED_COUNT for p in kept}
    counts_path = anima / "state" / "inbox_read_counts.json"
    counts_path.parent.mkdir(parents=True, exist_ok=True)
    counts_path.write_text(
        json.dumps(counts, ensure_ascii=False, separators=(",", ":")),
        encoding="utf-8",
    )


def seed_stale_retry_counts(data: Path) -> None:
    """Seed one scenario inbox message over v1's retry limit."""
    inbox_dir = data / "shared" / "inbox" / pt.ANIMA
    first = sorted(inbox_dir.glob("*.json"))[0]
    counts_path = data / "animas" / pt.ANIMA / "state" / "inbox_read_counts.json"
    counts_path.parent.mkdir(parents=True, exist_ok=True)
    counts_path.write_text(
        json.dumps(
            {first.name: STALE_READ_COUNT},
            ensure_ascii=False,
            separators=(",", ":"),
        ),
        encoding="utf-8",
    )


def enable_slack_auto_response(data: Path) -> None:
    """Turn on Slack auto_response in the fixture config before runtime setup."""
    config_path = data / "config.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    config["external_messaging"]["slack"]["auto_response"] = True
    write_json(config_path, config)


def seed_board_mention(data: Path) -> None:
    """Seed an inbox board_mention the way v1's board writer sends one.

    Mirrors ``core/messaging/board_fanout.py``: the message content carries the
    legacy ``[board_reply:channel=...,from=...]`` prefix, the localized mention
    body, and the board_channel/board_post_id metadata.  ``setup_runtime`` has
    already frozen time, so Messenger generates a deterministic message id.
    """
    from core.i18n import t
    from core.messaging.messenger import Messenger

    channel = "general"
    content = f"[board_reply:channel={channel},from=mika]\n" + t(
        "handler.board_mention_content",
        from_name="mika",
        channel=channel,
        text="ボードでメンションされました",
    )
    Messenger(data / "shared", "mika").send(
        to=pt.ANIMA,
        content=content,
        msg_type="board_mention",
        meta={"board_channel": channel, "board_post_id": "post-board-mention-1"},
        from_person="mika",
        source="anima",
        skip_logging=True,
    )


def seed_delegation_tasks(data: Path) -> None:
    """Seed the four delegation task states through v1's TaskQueueManager."""
    from core.tasks.queue import TaskQueueManager

    manager = TaskQueueManager(data / "animas" / pt.ANIMA)
    for status, task_id in DELEGATION_TASK_IDS.items():
        initial = "in_progress" if status == "in_progress" else "pending"
        manager.add_task(
            source="anima",
            original_instruction=f"委譲タスク {status}",
            assignee=pt.ANIMA,
            summary=f"{status} task",
            task_id=task_id,
            meta={"executor": "taskexec"},
            status=initial,
        )
        if status in ("done", "cancelled"):
            manager.update_status(task_id, status)


def inbox_message(
    idx: int,
    *,
    from_person: str,
    content: str,
    source: str = "anima",
    intent: str = "",
    meta: dict | None = None,
    external_user_id: str = "",
    external_channel_id: str = "",
    external_thread_ts: str = "",
    source_message_id: str = "",
) -> dict:
    return {
        "id": f"20260102_020000_{idx:06d}",
        "thread_id": "",
        "reply_to": "",
        "from_person": from_person,
        "to_person": pt.ANIMA,
        "type": "message",
        "content": content,
        "attachments": [],
        "intent": intent,
        "timestamp": pt.FIXED.replace(hour=2, minute=idx).isoformat(),
        "source": source,
        "source_message_id": source_message_id,
        "external_user_id": external_user_id,
        "external_channel_id": external_channel_id,
        "external_thread_ts": external_thread_ts,
        "origin_chain": [],
        "meta": meta or {},
    }


def scenario_messages(scenario: str) -> list[dict]:
    if scenario == "delegation_states":
        done = DELEGATION_TASK_IDS["done"]
        cancelled = DELEGATION_TASK_IDS["cancelled"]
        in_progress = DELEGATION_TASK_IDS["in_progress"]
        pending = DELEGATION_TASK_IDS["pending"]
        return [
            inbox_message(
                1,
                from_person="mika",
                intent="delegation",
                content=f"[タスク委譲]\n完了したタスクの連絡\n\nタスクID: {done}",
                meta={"task_id": done},
            ),
            inbox_message(
                2,
                from_person="mika",
                intent="delegation",
                content=f"[タスク委譲]\nキャンセルされたタスクの連絡\n\nタスクID: {cancelled}",
                meta={"task_id": cancelled},
            ),
            inbox_message(
                3,
                from_person="mika",
                intent="delegation",
                content=f"[タスク委譲]\n進行中のタスクの連絡\n\nタスクID: {in_progress}",
            ),
            inbox_message(
                4,
                from_person="mika",
                intent="delegation",
                content=(
                    f"[タスク委譲]\n待機中のタスクの連絡\n\nタスクID: {pending}\n"
                    + "詳細: "
                    + "あ" * 1200
                ),
                meta={"task_id": pending},
            ),
            inbox_message(
                5,
                from_person="kaito",
                source="human",
                content="通常会話のメッセージです",
            ),
        ]
    if scenario == "delegation_missing":
        return [
            inbox_message(
                1,
                from_person="mika",
                intent="delegation",
                content=(
                    f"[タスク委譲]\n未登録タスクの連絡\n\nタスクID: {MISSING_TASK_ID}"
                ),
                meta={"task_id": MISSING_TASK_ID},
            ),
            inbox_message(
                2,
                from_person="mika",
                intent="delegation",
                content="[タスク委譲]\nタスクIDのない委譲",
            ),
        ]
    if scenario == "defer_self_notice":
        return [
            inbox_message(
                1,
                from_person="kaito",
                source="slack",
                content="Slackからの依頼です。",
                external_user_id="U1001",
                external_channel_id="C2002",
                external_thread_ts="1700000000.000100",
                source_message_id="slack-msg-1",
            ),
            inbox_message(
                2,
                from_person="hana",
                content="タスク「aaaaaaaaaaaa」が完了しました。",
                meta={"event": "task_completed"},
            ),
            inbox_message(
                3,
                from_person="hana",
                content=(
                    "[Thread context]\ncontext line\n[/Thread context]\n"
                    "タスク「bbbbbbbbbbbb」が完了しました。"
                ),
            ),
        ]
    if scenario == "self_notice_only":
        return [
            inbox_message(
                1,
                from_person="hana",
                content="タスク「aaaaaaaaaaaa」が完了しました。",
                meta={"event": "task_completed"},
            ),
            inbox_message(
                2,
                from_person="hana",
                content="タスク「bbbbbbbbbbbb」が完了しました。",
            ),
        ]
    if scenario == "overflow":
        return [
            inbox_message(
                idx,
                from_person="mika",
                content=f"溢れテストメッセージ {idx}",
            )
            for idx in range(1, OVERFLOW_MESSAGE_COUNT + 1)
        ]
    if scenario == "stale_retries":
        return [
            inbox_message(
                1,
                from_person="mika",
                content="再試行上限を超えた古い未読です。",
            ),
            inbox_message(
                2,
                from_person="kaito",
                source="human",
                content="まだ処理できる新しい未読です。",
            ),
        ]
    if scenario == "external_senders":
        return [
            inbox_message(
                1,
                from_person="kaito",
                source="slack",
                content="Slackからの依頼です。",
                external_user_id="U1001",
                external_channel_id="C2002",
                external_thread_ts="1700000000.000100",
                source_message_id="slack-msg-1",
            ),
            inbox_message(
                2,
                from_person="kaito",
                source="slack",
                intent="observe",
                content="Slackの観察メモです。",
                external_user_id="U1001",
                external_channel_id="C2003",
                source_message_id="slack-msg-2",
            ),
            inbox_message(
                3,
                from_person="kaito",
                source="chatwork",
                content="Chatworkからの依頼です。",
                external_channel_id="room-123",
                source_message_id="chatwork-msg-1",
            ),
            inbox_message(
                4,
                from_person="kaito",
                source="discord",
                content="Discordからの依頼です。",
                external_user_id="D1001",
                external_channel_id="discord-channel-1",
                source_message_id="discord-msg-1",
            ),
            inbox_message(
                5,
                from_person="kaito",
                source="human",
                content="人間からの依頼です。",
            ),
            inbox_message(
                6,
                from_person="mika",
                source="anima",
                content="エージェントからの連絡です。",
            ),
        ]
    if scenario == "external_auto_reply":
        return [
            inbox_message(
                1,
                from_person="kaito",
                source="slack",
                content="Slackからの依頼です。",
                external_user_id="U1001",
                external_channel_id="C2002",
                external_thread_ts="1700000000.000100",
                source_message_id="slack-msg-1",
            ),
        ]
    raise ValueError(f"unknown scenario: {scenario}")


def seed_scenario_inbox(data: Path, scenario: str) -> None:
    """Replace the trigger fixture inbox with the scenario's minimal messages."""
    inbox_dir = data / "shared" / "inbox" / pt.ANIMA
    for path in inbox_dir.glob("*.json"):
        path.unlink()
    for message in scenario_messages(scenario):
        write_json(inbox_dir / f"{message['id']}.json", message)


def run_scenario(scenario: str) -> dict[str, bytes]:
    tmp = tempfile.TemporaryDirectory(prefix=f"rt_inbox_lane_{scenario}_")
    try:
        tmp_root = Path(tmp.name).resolve()
        data = pt.build_fixture(tmp_root)
        pt.add_trigger_fixture(data)
        pt.create_tasks(data)
        pt.create_activity(data)
        anima = data / "animas" / pt.ANIMA
        if scenario == "retry_limit":
            seed_retry_counts(data, anima)
        if scenario == "external_auto_reply":
            enable_slack_auto_response(data)
        pt.setup_runtime(data)
        if scenario == "board_mention":
            seed_board_mention(data)
        elif scenario in NEW_SCENARIOS:
            if scenario == "delegation_states":
                seed_delegation_tasks(data)
            seed_scenario_inbox(data, scenario)
            if scenario == "stale_retries":
                seed_stale_retry_counts(data)

        from core.memory.conversation import streaming_journal as streaming_journal_mod
        from core.schemas import CycleResult

        # StreamingJournal imports now_local by value before freeze_time patches
        # time_utils, so pin its timestamps to the same frozen clock.
        streaming_journal_mod.now_local = lambda: pt.FIXED
        captured_journal: list[str] = []
        original_close_fd = streaming_journal_mod.StreamingJournal._close_fd

        def capture_close_fd(self) -> None:
            original_close_fd(self)
            # finalize() closes the fd after writing the done event and before
            # deleting the journal, so read the full transcript here.
            try:
                if self._journal_path.exists():
                    captured_journal.append(
                        self._journal_path.read_text(encoding="utf-8")
                    )
            except OSError:
                pass

        streaming_journal_mod.StreamingJournal._close_fd = capture_close_fd

        dp = pt.make_digital_anima(data)
        inbox_agent = dp._agent_for_lane("inbox")
        captured: list[dict] = []

        async def fake_run_cycle_streaming(
            prompt,
            trigger="manual",
            thread_id="default",
            **kwargs,
        ):
            from core.execution.session.board_reply import (
                board_reply_channels_env,
                run_triggers_env,
            )

            captured.append(
                {
                    "trigger": trigger,
                    "thread_id": thread_id,
                    "model": getattr(inbox_agent.model_config, "model", None),
                    "prompt": prompt,
                    # What v1 exports to the engine for this run (contextvars set by
                    # process_inbox_message, read by workspace_env/session_context).
                    "env": {**board_reply_channels_env(), **run_triggers_env()},
                }
            )
            if scenario == "cycle_error":
                raise RuntimeError("synthetic provider failure")
                yield  # pragma: no cover - makes this an async generator
            if scenario in TEXT_SCENARIOS:
                yield {"type": "text_delta", "text": "Inbox synthetic cycle"}
                yield {
                    "type": "cycle_done",
                    "cycle_result": {
                        "trigger": trigger,
                        "action": "responded",
                        "summary": "Inbox synthetic cycle",
                        "duration_ms": 100,
                    },
                }
            else:
                # empty_response and retry_limit: no text, empty summary.
                yield {
                    "type": "cycle_done",
                    "cycle_result": {
                        "trigger": trigger,
                        "action": "responded",
                        "summary": "",
                        "duration_ms": 100,
                    },
                }

        inbox_agent.run_cycle_streaming = fake_run_cycle_streaming

        result = asyncio.run(dp.process_inbox_message())
        if len(captured) != 1:
            raise RuntimeError(
                f"{scenario}: expected exactly one captured prompt, got {len(captured)}"
            )
        if len(captured_journal) != 1:
            raise RuntimeError(
                f"{scenario}: expected exactly one finalized journal, got {len(captured_journal)}"
            )

        capture = captured[0]
        outputs: dict[str, bytes] = {}
        outputs["prompt.txt"] = capture["prompt"].encode("utf-8")
        outputs["cycle_env.txt"] = "".join(
            f"{key}={value}\n" for key, value in capture["env"].items()
        ).encode("utf-8")
        outputs["result.json"] = (
            json.dumps(
                {
                    "trigger": result.trigger,
                    "thread_id": capture["thread_id"],
                    "model": capture["model"],
                    "action": result.action,
                    "stop_kind": result.stop_kind,
                    "summary": result.summary,
                },
                indent=2,
                ensure_ascii=False,
            )
            + "\n"
        ).encode("utf-8")
        outputs["journal.jsonl"] = "".join(captured_journal).encode("utf-8")

        activity_paths = sorted((anima / "activity_log").glob("*.jsonl"))
        outputs["activity.jsonl"] = "".join(
            read_text(path) or "" for path in activity_paths
        ).encode("utf-8")

        inbox_dir = data / "shared" / "inbox" / pt.ANIMA
        outputs["inbox.txt"] = (
            "\n".join(file_names(inbox_dir)) + ("\n" if file_names(inbox_dir) else "")
        ).encode("utf-8")
        processed = file_names(inbox_dir / "processed")
        outputs["processed.txt"] = (
            "\n".join(processed) + ("\n" if processed else "")
        ).encode("utf-8")
        overflow = file_names(anima / "state" / "overflow_inbox")
        outputs["overflow.txt"] = (
            "\n".join(overflow) + ("\n" if overflow else "")
        ).encode("utf-8")
        if scenario in OVERFLOW_RAW_SCENARIOS:
            overflow_dir = anima / "state" / "overflow_inbox"
            for name in overflow:
                text = read_text(overflow_dir / name)
                if text is not None:
                    outputs[f"state/overflow_inbox/{name}"] = text.encode("utf-8")

        state_files = {
            "state/inbox_read_counts.json": anima
            / "state"
            / "inbox_read_counts.json",
        }
        for rel, path in state_files.items():
            text = read_text(path)
            if text is not None:
                outputs[rel] = text.encode("utf-8")

        reads_dir = data / "shared" / "reads" / "board"
        if reads_dir.is_dir():
            for path in sorted(reads_dir.glob("*.json")):
                text = read_text(path)
                if text is not None:
                    outputs[f"shared/reads/board/{path.name}"] = text.encode("utf-8")

        if scenario in EPISODE_SCENARIOS:
            episode_path = anima / "episodes" / f"{pt.FIXED.date().isoformat()}.md"
            text = read_text(episode_path)
            if text is None:
                raise RuntimeError(f"{scenario}: expected episode file")
            outputs[f"episodes/{episode_path.name}"] = text.encode("utf-8")

        paths = [
            (str(anima.resolve()), "<ANIMA>"),
            (str((data / "shared").resolve()), "<SHARED>"),
            (str(data.resolve()), "<DATA>"),
            (str(tmp_root), "<TMP>"),
            (str(anima), "<ANIMA>"),
            (str(data / "shared"), "<SHARED>"),
            (str(data), "<DATA>"),
        ]
        text_outputs: dict[str, bytes] = {}
        for rel, raw in outputs.items():
            try:
                text = raw.decode("utf-8")
            except UnicodeDecodeError:
                text_outputs[rel] = raw
                continue
            text_outputs[rel] = normalize_paths(text, paths).encode("utf-8")
        return text_outputs
    finally:
        tmp.cleanup()


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: inbox_lane.py <fixture-dir>")
    raw = Path(sys.argv[1])
    if ".." in raw.parts:
        raise SystemExit(f"fixture path must not contain '..': {raw}")
    if raw.name != "inbox_lane":
        raise SystemExit(f"fixture directory must end with 'inbox_lane': {raw}")
    root = raw.resolve()

    first = {scenario: run_scenario(scenario) for scenario in SCENARIOS}
    second = {scenario: run_scenario(scenario) for scenario in SCENARIOS}
    if first != second:
        for scenario in SCENARIOS:
            if first[scenario] != second[scenario]:
                names = sorted(set(first[scenario]) | set(second[scenario]))
                for name in names:
                    if first[scenario].get(name) != second[scenario].get(name):
                        raise SystemExit(
                            f"non-deterministic output: {scenario}/{name}"
                        )
        raise SystemExit("non-deterministic scenario output")

    for scenario in SCENARIOS:
        out_dir = root / EXPECTED / scenario
        out_dir.mkdir(parents=True, exist_ok=True)
        for rel, raw_bytes in first[scenario].items():
            (out_dir / rel).parent.mkdir(parents=True, exist_ok=True)
            (out_dir / rel).write_bytes(raw_bytes)
    print(f"wrote {len(SCENARIOS)} scenarios under {root / EXPECTED}")


if __name__ == "__main__":
    main()
