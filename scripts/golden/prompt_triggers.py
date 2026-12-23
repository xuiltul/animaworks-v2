#!/usr/bin/env python3
"""Generate v1 inbox prompt goldens with frozen time.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/puser/scripts/golden/prompt_triggers.py \
    /Users/user/dev/animaworks-v2-feat/puser/tests/fixtures/rt/triggers
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
import sys
import sqlite3
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import MagicMock, patch

FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
FIXED_ISO = FIXED.isoformat()


class _FrozenDateTime(datetime):
    @classmethod
    def now(cls, tz=None):
        return FIXED if tz is None else FIXED.astimezone(tz)


ANIMA = "hana"
SHARED_INBOX_IDS = [
    "20260102_010000_000001",
    "20260102_010000_000002",
    "20260102_010000_000003",
    "20260102_010000_000004",
    "20260102_010000_000005",
    "20260102_010000_000006",
    "20260102_010000_000007",
    "20260102_010000_000008",
    "20260102_010000_000009",
    "20260102_010000_000010",
    "20260102_010000_000011",
    "20260102_010000_000012",
    "20260102_010000_000013",
    "20260102_010000_000014",
    "20260102_010000_000015",
    "20260102_010000_000016",
]
DELEGATION_TASK_ID = "a1b2c3d4e5f6"
THREAD_ID = "thr-hana-1"
FULL_TASK_ID = "333333333333"
SIBLING_TASK_ID = "444444444444"
FULL_DEP_ID = "d1e2f3a4b5c6"
FULL_DEP_RESULT = "先行タスクの結果: 集計データを shared/data.csv に保存した。"
FULL_TASK_PAYLOAD = {
    "task_type": "llm",
    "task_id": FULL_TASK_ID,
    "title": "週次レポートを作成する",
    "description": "収集した進捗をもとに週次レポートを作成し、内容を確認する",
    "context": "前回のレポートは docs/weekly.md に保存済み",
    "acceptance_criteria": [
        "進捗の要点がまとまっている",
        "docs/weekly.md が更新されている",
    ],
    "constraints": [
        "既存の構成を保つ",
        "外部に送信しない",
    ],
    "file_paths": [
        "docs/weekly.md",
        "reports/2026-01-02.md",
    ],
    "submitted_by": "kaito",
    "submitted_at": "2026-01-02T02:00:00+09:00",
    "reply_to": "kaito",
    "working_directory": "/work/fixture-project",
    "depends_on": [FULL_DEP_ID],
}
CHAT_PLAIN_CONTENT = "今日の進捗を共有してください"
CHAT_HISTORY_CONTENT = "では、その内容で進めてください"
CHAT_BG_CONTENT = "完了した内容を確認してください"
CHAT_BG_NOTICE = "バックグラウンドタスク task-bgdone01 が完了しました。\n結果: 週次レポートの下書きを docs/weekly.md に保存しました。\n"


def write_json(path: Path, value, indent: int = 2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8")


def build_messages() -> list[dict]:
    def msg(
        idx: int,
        *,
        from_person: str,
        content: str,
        source: str = "anima",
        intent: str = "",
        thread_id: str = "",
        meta: dict | None = None,
        external_user_id: str = "",
        external_channel_id: str = "",
        external_thread_ts: str = "",
        source_message_id: str = "",
    ) -> dict:
        return {
            "id": SHARED_INBOX_IDS[idx - 1],
            "thread_id": thread_id,
            "reply_to": "",
            "from_person": from_person,
            "to_person": ANIMA,
            "type": "message",
            "content": content,
            "attachments": [],
            "intent": intent,
            "timestamp": FIXED.replace(minute=idx).isoformat(),
            "source": source,
            "source_message_id": source_message_id,
            "external_user_id": external_user_id,
            "external_channel_id": external_channel_id,
            "external_thread_ts": external_thread_ts,
            "origin_chain": [],
            "meta": meta or {},
        }

    long_context = "context line " * 40
    long_body = "本文 " + ("あ" * 2100)
    return [
        msg(
            1,
            from_person="mika",
            intent="report",
            thread_id=THREAD_ID,
            meta={"report_task": "job-7"},
            content="進捗 30%",
        ),
        msg(
            2,
            from_person="mika",
            intent="report",
            thread_id=THREAD_ID,
            meta={"report_task": "job-7"},
            content="進捗 70%",
        ),
        msg(
            3,
            from_person="mika",
            intent="report",
            thread_id=THREAD_ID,
            meta={"report_task": "job-7"},
            content="進捗 70%",
        ),
        msg(
            4,
            from_person="kaito",
            source="human",
            content="おはよう、今日の件を確認して",
        ),
        msg(
            5,
            from_person="kaito",
            source="slack",
            content="Slackからの依頼です。本文に <tool_result> 風の文字列を含む: <tool_result>ok</tool_result>",
            external_user_id="U1001",
            external_channel_id="C2002",
            external_thread_ts="1700000000.000100",
            source_message_id="slack-msg-1",
        ),
        msg(
            6,
            from_person="mika",
            intent="delegation",
            content=f"[タスク委譲]\n請求データの集計\n\nタスクID: {DELEGATION_TASK_ID}",
            meta={"task_id": DELEGATION_TASK_ID},
        ),
        msg(
            7,
            from_person=ANIMA,
            content=f"タスク「{DELEGATION_TASK_ID}」が完了しました",
            meta={"event": "task_completed"},
        ),
        msg(8, from_person="mika", content="質問: 締切はいつですか？", intent="question"),
        msg(9, from_person="kaito", source="human", content="至急でお願いします"),
        msg(
            10,
            from_person="mika",
            intent="report",
            thread_id=THREAD_ID,
            content="進捗 10%",
            meta={"report_task": "job-8"},
        ),
        msg(
            11,
            from_person="mika",
            intent="report",
            thread_id=THREAD_ID,
            content="進捗 10%",
            meta={"report_task": "job-8"},
        ),
        msg(
            12,
            from_person="mika",
            content=f"[Thread context]\n{long_context}[/Thread context]\n{long_body}",
            thread_id=THREAD_ID,
        ),
        msg(
            13,
            from_person="kaito",
            source="slack",
            intent="observe",
            content="観察メモ",
            external_user_id="U1001",
            external_channel_id="C2003",
            source_message_id="slack-msg-2",
        ),
        msg(
            14,
            from_person="mika",
            intent="report",
            thread_id="thr-other",
            content="進捗 20%",
            meta={"report_task": "job-8"},
        ),
        msg(15, from_person="kaito", source="human", content="確認ありがとう"),
        msg(16, from_person="sora", content="別件の連絡です"),
    ]


def build_fixture(root: Path) -> Path:
    data = root / "data"
    if data.exists():
        shutil.rmtree(data)
    for d in (
        data / "animas" / ANIMA / "state",
        data / "animas" / ANIMA / "episodes",
        data / "animas" / ANIMA / "knowledge",
        data / "animas" / ANIMA / "procedures",
        data / "animas" / ANIMA / "skills",
        data / "animas" / ANIMA / "shortterm",
        data / "animas" / ANIMA / "activity_log",
        data / "animas" / ANIMA / "state" / "pending" / "processing",
        data / "animas" / ANIMA / "state" / "pending" / "failed",
        data / "animas" / ANIMA / "state" / "task_results",
        data / "shared" / "inbox" / ANIMA,
        data / "shared" / "users",
        data / "shared" / "channels",
        data / "company",
        data / "common_skills",
        data / "common_knowledge",
        data / "tmp" / "attachments",
    ):
        d.mkdir(parents=True, exist_ok=True)

    write_json(
        data / "config.json",
        {
            "version": 1,
            "locale": "ja",
            "system": {"mode": "server", "log_level": "DEBUG", "timezone": "Asia/Tokyo"},
            "credentials": {
                "anthropic": {"api_key": "", "base_url": None},
                "openai": {"api_key": "", "base_url": None},
                "ollama": {"api_key": "", "base_url": "http://localhost:11434"},
            },
            "anima_defaults": {
                "model": "claude-sonnet-4-6",
                "max_tokens": 1024,
                "credential": "anthropic",
                "context_threshold": 0.50,
                "conversation_history_threshold": 0.30,
            },
            "animas": {ANIMA: {}, "mika": {}, "sora": {}},
            # v1 defaults to four roots under the real HOME; keep the goldens independent of it.
            "skills": {"external_roots": []},
            "external_messaging": {
                "slack": {"enabled": True, "auto_response": False},
                "discord": {"enabled": True, "auto_response": False},
                "chatwork": {"enabled": True},
            },
        },
    )
    anima = data / "animas" / ANIMA
    (anima / "IDENTITY.md").write_text("# Hana\nSynthetic test anima.", encoding="utf-8")
    (anima / "AGENTS.md").write_text("Test injection", encoding="utf-8")
    (anima / "permissions.md").write_text("", encoding="utf-8")
    (anima / "state" / "current_state.md").write_text("status: idle\n", encoding="utf-8")
    (anima / "state" / "pending.md").write_text("", encoding="utf-8")
    write_json(
        anima / "status.json",
        {
            "model": "claude-sonnet-4-6",
            "context_threshold": 0.50,
            "conversation_history_threshold": 0.30,
        },
        indent=2,
    )
    (data / "company" / "vision.md").write_text("# Company Vision\nTest company.", encoding="utf-8")

    for message in build_messages():
        write_json(
            data / "shared" / "inbox" / ANIMA / f"{message['id']}.json",
            message,
        )
    return data


def add_trigger_fixture(data: Path) -> None:
    """Add heartbeat, cron, dialogue, initiative, and activity fixture inputs."""
    anima = data / "animas" / ANIMA

    heartbeat_base = (
        "# ハートビート設定\n\n"
        "## 目標\n"
        "- 未読メッセージを確認する\n"
        "- 進行中の依頼を前進させる\n\n"
        "## 活動時間\n"
        "09:00-18:00\n\n"
        "## 変化の材料\n"
        "digest_command: `echo delta-report`\n\n"
        "## 運用メモ\n"
    )
    heartbeat_filler = "".join(
        f"- メモ {i:03d}: 状況確認と更新の手順を記録する\n" for i in range(240)
    )
    (anima / "HEARTBEAT.md").write_text(
        heartbeat_base + heartbeat_filler, encoding="utf-8"
    )

    state_lines = ["status: working\n"]
    state_lines.extend(
        f"- 作業メモ {i:03d}: 現在の状況と次の確認事項を記録するための長い行\n"
        for i in range(420)
    )
    (anima / "state" / "current_state.md").write_text(
        "".join(state_lines), encoding="utf-8"
    )

    write_json(
        anima / "state" / "conversation.json",
        {
            "anima_name": ANIMA,
            "turns": [
                {
                    "role": "human",
                    "content": "進捗を確認したいです",
                    "timestamp": "2026-01-02T02:45:00+09:00",
                    "tool_records": [],
                },
                {
                    "role": "assistant",
                    "content": "現在の進捗は50%です。引き続き対応します。",
                    "timestamp": "2026-01-02T02:46:00+09:00",
                    "tool_records": [],
                },
            ],
        },
    )

    initiatives = [
        {
            "ts": "2026-01-01T09:00:00+09:00",
            "op": "open",
            "id": "ini-wait",
            "objective": "外部確認の返答を待つ",
            "evidence": "確認依頼を送付済み",
            "trigger": "返答が届いたら着手",
            "next_step": "返答内容を確認する",
        },
        {
            "ts": "2026-01-01T09:30:00+09:00",
            "op": "state",
            "id": "ini-wait",
            "state": "waiting",
        },
        {
            "ts": "2026-01-01T10:00:00+09:00",
            "op": "open",
            "id": "ini-open",
            "objective": "週次レポートを完成させる",
            "evidence": "素材が揃っている",
            "trigger": "定期タスクの次回実行",
            "next_step": "本文を確認する",
        },
        {
            "ts": "2026-01-01T11:00:00+09:00",
            "op": "step",
            "id": "ini-open",
            "step": "構成を確認した",
            "artifacts": ["docs/weekly.md"],
            "next_step": "本文を確認する",
        },
        {
            "ts": "2026-01-01T12:00:00+09:00",
            "op": "evaluate",
            "id": "ini-open",
            "verdict": "accepted",
            "note": "方向性は妥当",
            "source": "review",
            "by": "reviewer",
        },
    ]
    ledger_path = anima / "state" / "initiatives.jsonl"
    ledger_path.write_text(
        "".join(json.dumps(event, ensure_ascii=False) + "\n" for event in initiatives),
        encoding="utf-8",
    )

    cron_log_dir = anima / "state" / "cron_logs"
    cron_log_dir.mkdir(parents=True, exist_ok=True)
    cron_rows = [
        {
            "timestamp": "2026-01-02T01:30:00+09:00",
            "task": "daily_report",
            "event": "fired",
        },
        {
            "timestamp": "2026-01-02T01:40:00+09:00",
            "task": "daily_report",
            "summary": "レポートを作成した",
            "duration_ms": 1200,
            "skill_rejections": [],
        },
        {
            "timestamp": "2026-01-02T02:00:00+09:00",
            "task": "sync_docs",
            "event": "failed",
            "exit_code": 2,
            "reason": "command exited with 2",
            "schedule": "0 2 * * *",
        },
        {
            "timestamp": "2026-01-02T02:30:00+09:00",
            "task": "sync_docs",
            "event": "skipped",
            "reason": "already running",
        },
    ]
    (cron_log_dir / "2026-01-02.jsonl").write_text(
        "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in cron_rows),
        encoding="utf-8",
    )

    skill_dir = anima / "skills" / "weekly-report"
    skill_dir.mkdir(parents=True, exist_ok=True)
    (skill_dir / "SKILL.md").write_text(
        "---\n"
        "name: weekly-report\n"
        "description: 週次レポートを作成する\n"
        "trust_level: trusted\n"
        "---\n"
        "## 手順\n"
        "1. 収集した進捗を整理する\n"
        "2. レポート本文を確認する\n",
        encoding="utf-8",
    )


def create_activity(data: Path) -> None:
    """Write deterministic activity entries through the v1 ActivityLogger."""
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    from core.config import invalidate_cache
    import core.activity.logger as activity_logger
    from core.activity.logger import ActivityLogger

    invalidate_cache()
    freeze_time()
    previous_sink = activity_logger._LIVE_EVENT_SINK
    activity_logger.set_live_event_sink(lambda _payload: None)
    logger = ActivityLogger(data / "animas" / ANIMA)
    entries = [
        (
            "2026-01-01T23:00:00+09:00",
            "heartbeat_start",
            {"summary": "前日のハートビート開始"},
        ),
        (
            "2026-01-02T01:00:00+09:00",
            "heartbeat_start",
            {"summary": "前回のハートビート開始"},
        ),
        (
            "2026-01-02T01:30:00+09:00",
            "message_received",
            {
                "from_person": "mika",
                "summary": "進捗共有",
                "content": "進捗 50% です",
                "channel": "chat",
            },
        ),
        (
            "2026-01-02T01:40:00+09:00",
            "message_received",
            {
                "from_person": "kaito",
                "summary": "人間からの依頼",
                "content": "週次レポートの確認をお願いします",
                "channel": "chat",
                "origin": "human",
                "meta": {"from_type": "human"},
            },
        ),
        (
            "2026-01-02T01:45:00+09:00",
            "human_reply",
            {
                "from_person": "kaito",
                "to_person": ANIMA,
                "summary": "確認了解",
                "content": "確認ありがとう",
                "channel": "chat",
            },
        ),
        (
            "2026-01-02T02:00:00+09:00",
            "cron_executed",
            {
                "summary": "定時タスク daily_report を実行",
                "meta": {"task_name": "daily_report", "status": "ok"},
            },
        ),
        (
            "2026-01-02T02:10:00+09:00",
            "message_sent",
            {
                "from_person": ANIMA,
                "to_person": "mika",
                "summary": "進捗確認の返信",
                "content": "確認しました",
                "channel": "chat",
            },
        ),
        (
            "2026-01-02T02:20:00+09:00",
            "human_notify",
            {
                "to_person": "kaito",
                "summary": "完了通知を送信",
                "content": "レポートを更新しました",
                "via": "call_human",
            },
        ),
        (
            "2026-01-02T02:25:00+09:00",
            "model_fallback",
            {
                "summary": "モデルフォールバック",
                "meta": {"primary": "claude-sonnet-4-6", "fallback": "claude-haiku-4-5"},
            },
        ),
        (
            FIXED_ISO,
            "heartbeat_start",
            {"summary": "現在のハートビート開始"},
        ),
    ]
    try:
        for timestamp, event_type, fields in entries:
            activity_logger.now_iso = lambda ts=timestamp: ts
            logger.log(event_type, **fields)
    finally:
        activity_logger.now_iso = lambda: FIXED_ISO
        activity_logger.set_live_event_sink(previous_sink)
    for lock_file in (data / "animas" / ANIMA / "activity_log").glob("*.lock"):
        lock_file.unlink()


def create_tasks(data: Path) -> None:
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    from core.config import invalidate_cache
    from core.tasks.queue import TaskQueueManager

    invalidate_cache()
    freeze_time()
    manager = TaskQueueManager(data / "animas" / ANIMA)
    manager.add_task(
        source="anima",
        original_instruction="請求データを集計する",
        assignee=ANIMA,
        summary="請求データの集計",
        task_id=DELEGATION_TASK_ID,
        meta={"executor": "taskexec"},
        status="pending",
    )
    manager.add_task(
        source="anima",
        original_instruction="返信を待つ（スレッド一致）",
        assignee=ANIMA,
        summary="スレッド一致の待ちタスク",
        task_id="111111111111",
        meta={"waiting_for": {"kind": "message", "ref": f"thread:{THREAD_ID}"}},
        status="pending",
    )
    manager.add_task(
        source="anima",
        original_instruction="返信を待つ（相手名一致）",
        assignee=ANIMA,
        summary="相手名一致の待ちタスク",
        task_id="222222222222",
        meta={"waiting_for": {"kind": "message", "ref": "sora"}},
        status="pending",
    )



def _sql_literal(value) -> str:
    if value is None:
        return "NULL"
    if isinstance(value, bool):
        return "1" if value else "0"
    if isinstance(value, int):
        return str(value)
    return "'" + str(value).replace("'", "''") + "'"


def write_p3_task_sql(base_data: Path, sql_path: Path) -> None:
    """Create the P3-only task rows (full task + in-progress sibling) as SQL."""
    os.environ["ANIMAWORKS_DATA_DIR"] = str(base_data)
    from core.tasks.queue import TaskQueueManager

    with tempfile.TemporaryDirectory(prefix="rt_triggers_p3sql_") as tmp:
        data = Path(tmp) / "data"
        shutil.copytree(base_data, data)
        setup_runtime(data)
        anima_dir = data / "animas" / ANIMA
        manager = TaskQueueManager(anima_dir)
        manager.submit(FULL_TASK_PAYLOAD, source="human")
        manager.add_task(
            source="anima",
            original_instruction="別の並列タスクの検証を進める",
            assignee=ANIMA,
            summary="請求データの検証",
            task_id=SIBLING_TASK_ID,
            meta={"executor": "taskexec"},
            status="in_progress",
        )
        db = data / "shared" / "taskboard.sqlite3"
        with sqlite3.connect(db) as conn:
            rows = conn.execute(
                "SELECT anima,task_id,entry_json,input_json,ready,current_attempt,archived "
                "FROM tasks WHERE anima=? AND task_id IN (?,?) ORDER BY task_id",
                (ANIMA, FULL_TASK_ID, SIBLING_TASK_ID),
            ).fetchall()
        conn.close()
    lines = []
    for row in rows:
        values = ", ".join(_sql_literal(value) for value in row)
        lines.append(
            "INSERT INTO tasks(anima,task_id,entry_json,input_json,ready,current_attempt,archived) "
            f"VALUES({values});"
        )
    sql_path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def apply_p3_task_sql(data: Path) -> None:
    sql_path = data / "shared" / "taskboard_p3.sql"
    if not sql_path.is_file():
        raise RuntimeError(f"missing P3 task board SQL: {sql_path}")
    db = data / "shared" / "taskboard.sqlite3"
    with sqlite3.connect(db) as conn:
        conn.executescript(sql_path.read_text(encoding="utf-8"))
    conn.close()


async def capture_task_case(data: Path, golden_dir: Path, case: str) -> None:
    from core.tasks.pending_executor import PendingTaskExecutor
    from core.tasks.queue import TaskQueueManager

    setup_runtime(data)
    dp = make_digital_anima(data)
    anima_dir = data / "animas" / ANIMA
    manager = TaskQueueManager(anima_dir)
    completed_results: dict[str, str] | None = None
    if case == "task__full":
        apply_p3_task_sql(data)
        task_desc = manager.store.get_input(ANIMA, FULL_TASK_ID)
        if not isinstance(task_desc, dict):
            raise RuntimeError("full task input missing")
        completed_results = {FULL_DEP_ID: FULL_DEP_RESULT}
    else:
        row = manager.get_task_by_id(DELEGATION_TASK_ID)
        if row is None:
            raise RuntimeError("basic board row missing")
        task_desc = {
            "task_id": row.task_id,
            "title": row.summary,
            "description": row.original_instruction,
        }

    captured: list[str] = []
    agent = dp._agent_for_lane("background")

    async def fake_run_cycle_streaming(prompt, trigger="manual", **kwargs):
        captured.append(prompt)
        yield {
            "type": "cycle_done",
            "cycle_result": {
                "trigger": trigger,
                "action": "responded",
                "summary": "Completed task",
                "duration_ms": 100,
            },
        }

    agent.run_cycle_streaming = fake_run_cycle_streaming
    executor = PendingTaskExecutor(dp, ANIMA, anima_dir, asyncio.Event())
    await executor._run_llm_task_under_agent_session_context(task_desc, completed_results)
    if len(captured) != 1:
        raise RuntimeError(f"expected exactly one task prompt for {case}, got {len(captured)}")
    golden_dir.mkdir(parents=True, exist_ok=True)
    (golden_dir / f"{case}.txt").write_text(captured[0], encoding="utf-8")


async def capture_chat_case(
    data: Path,
    golden_dir: Path,
    case: str,
    content: str,
    *,
    with_history: bool,
    bg_notice: str | None,
) -> None:
    anima_dir = data / "animas" / ANIMA
    if not with_history:
        conversation = anima_dir / "state" / "conversation.json"
        if conversation.exists():
            conversation.unlink()
    if bg_notice is not None:
        bg_dir = anima_dir / "state" / "background_notifications"
        bg_dir.mkdir(parents=True, exist_ok=True)
        (bg_dir / "task-bgdone01.md").write_text(bg_notice, encoding="utf-8")

    setup_runtime(data)
    dp = make_digital_anima(data)
    captured: list[str] = []

    async def fake_run_cycle_streaming(prompt, trigger="manual", **kwargs):
        captured.append(prompt)
        yield {
            "type": "cycle_done",
            "cycle_result": {
                "trigger": trigger,
                "action": "responded",
                "summary": "Chat reply",
                "duration_ms": 100,
            },
        }

    dp.agent.run_cycle_streaming = fake_run_cycle_streaming
    await dp.process_message(content, from_person="kaito")
    if len(captured) != 1:
        raise RuntimeError(f"expected exactly one chat prompt for {case}, got {len(captured)}")
    golden_dir.mkdir(parents=True, exist_ok=True)
    (golden_dir / f"{case}.txt").write_text(captured[0], encoding="utf-8")


def freeze_time() -> None:
    import core.activity.logger as activity_logger
    import core.anima.digital_anima as digital_anima
    import core.anima.heartbeat as heartbeat_mod
    import core.anima.inbox as inbox_mod
    import core.messaging.messenger as messenger_mod
    import core.platform.state_writer as state_writer
    import core.schemas as schemas
    import core.tasks.board.tasks as task_board_tasks
    import core.tasks.pending_executor as pending_executor_mod
    import core.tasks.queue as task_queue
    import core.time_utils as time_utils

    for mod in (
        time_utils,
        schemas,
        digital_anima,
        heartbeat_mod,
        inbox_mod,
        messenger_mod,
        activity_logger,
        state_writer,
        task_queue,
        task_board_tasks,
    ):
        if hasattr(mod, "now_local"):
            mod.now_local = lambda: FIXED
        if hasattr(mod, "now_iso"):
            mod.now_iso = lambda: FIXED_ISO
        if hasattr(mod, "today_local"):
            mod.today_local = lambda: FIXED.date()
    pending_executor_mod.datetime = _FrozenDateTime
    schemas.Message.model_fields["id"].default_factory = (
        lambda: FIXED.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: FIXED
    schemas.Message.model_rebuild(force=True)


def setup_runtime(data: Path) -> None:
    os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
    from core.config import invalidate_cache
    from core.paths import _prompt_cache

    invalidate_cache()
    _prompt_cache.clear()
    freeze_time()


def make_digital_anima(data: Path):
    from core.tooling.handler import active_session_type

    def _mock_agent() -> MagicMock:
        agent = MagicMock()
        agent.background_manager = None
        agent.execution_mode = "s"
        agent._tool_handler = MagicMock()
        return agent

    with patch("core.anima.digital_anima.AgentCore") as mock_agent_cls:
        mock_agent_cls.side_effect = lambda *args, **kwargs: _mock_agent()
        from core.anima.digital_anima import DigitalAnima

        anima_dir = data / "animas" / ANIMA
        shared_dir = data / "shared"
        dp = DigitalAnima(anima_dir, shared_dir)

    for lane_agent in [dp.agent, *dp._lane_agents.values()]:
        lane_agent.anima_dir = anima_dir
        lane_agent.model_config = dp.model_config
        lane_agent.reset_reply_tracking = MagicMock()
        lane_agent.reset_posted_channels = MagicMock()
        lane_agent.replied_to = set()
        lane_agent._tool_handler.set_active_session_type = lambda st: active_session_type.set(st)
        lane_agent._tool_handler.posted_channels_for = MagicMock(return_value=[])
    return dp


async def capture_prompt(data: Path, golden_dir: Path) -> None:
    setup_runtime(data)
    dp = make_digital_anima(data)
    captured: list[str] = []

    agent = dp._agent_for_lane("inbox")

    async def fake_run_cycle_streaming(prompt, trigger="manual", **kwargs):
        captured.append(prompt)
        yield {
            "type": "cycle_done",
            "cycle_result": {
                "trigger": trigger,
                "action": "responded",
                "summary": "Processed messages",
                "duration_ms": 100,
            },
        }

    agent.run_cycle_streaming = fake_run_cycle_streaming
    await dp.process_inbox_message()

    if len(captured) != 1:
        raise RuntimeError(f"expected exactly one captured prompt, got {len(captured)}")
    overflow_dir = data / "animas" / ANIMA / "state" / "overflow_inbox"
    overflow_files = sorted(p.name for p in overflow_dir.glob("*.md")) if overflow_dir.exists() else []
    if len(overflow_files) != 5:
        raise RuntimeError(f"expected 5 overflow files, got {overflow_files}")

    golden_dir.mkdir(parents=True, exist_ok=True)
    (golden_dir / "inbox__mixed.txt").write_text(captured[0], encoding="utf-8")


async def capture_heartbeat_case(
    data: Path, golden_dir: Path, case: str, heartbeat_context: dict | None
) -> list[str]:
    setup_runtime(data)
    dp = make_digital_anima(data)
    parts = await dp._build_heartbeat_prompt(heartbeat_context)
    prompt_text = "\n\n".join(parts)
    dp._enforce_state_size_limit()

    anima = data / "animas" / ANIMA
    archived: list[str] = []
    archive_dir = anima / "archive" / "heartbeat"
    if archive_dir.is_dir():
        for path in sorted(archive_dir.iterdir()):
            if path.is_file() and path.name.startswith("HEARTBEAT.md."):
                archived.append(path.relative_to(anima).as_posix())
    episode = anima / "episodes" / f"{FIXED.date().isoformat()}.md"
    if episode.is_file():
        archived.append(episode.relative_to(anima).as_posix())

    golden_dir.mkdir(parents=True, exist_ok=True)
    (golden_dir / f"{case}.txt").write_text(prompt_text, encoding="utf-8")
    return sorted(archived)


def capture_cron_case(
    data: Path,
    golden_dir: Path,
    case: str,
    task_name: str,
    description: str,
    command_output: str | None,
    skills: list[str] | None,
) -> None:
    setup_runtime(data)
    dp = make_digital_anima(data)
    prompt_text = dp._build_cron_prompt(
        task_name,
        description,
        command_output=command_output,
        skills=skills,
    )
    golden_dir.mkdir(parents=True, exist_ok=True)
    (golden_dir / f"{case}.txt").write_text(prompt_text, encoding="utf-8")

def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: prompt_triggers.py <fixture-root>")
    root = Path(sys.argv[1]).resolve()
    data = build_fixture(root)
    add_trigger_fixture(data)
    create_tasks(data)
    create_activity(data)
    # *.sqlite3 is gitignored: keep a SQL dump in the fixture and let the Rust test rebuild it.
    import sqlite3

    db = data / "shared" / "taskboard.sqlite3"
    with sqlite3.connect(db) as conn:
        dump = "\n".join(conn.iterdump()) + "\n"
    conn.close()
    (data / "shared" / "taskboard.sql").write_text(dump, encoding="utf-8")
    write_p3_task_sql(data, data / "shared" / "taskboard_p3.sql")
    golden_dir = root / "golden"

    def fresh_copy(tmp_root: str) -> Path:
        tmp_data = Path(tmp_root) / "data"
        shutil.copytree(data, tmp_data)
        return tmp_data

    with tempfile.TemporaryDirectory(prefix="rt_triggers_") as tmp:
        asyncio.run(capture_prompt(fresh_copy(tmp), golden_dir))

    heartbeat_cases = [
        ("heartbeat__plain", None),
        (
            "heartbeat__wake",
            {
                "wake": {
                    "kind": "self",
                    "reason": "未完了タスクの確認",
                    "due_at": FIXED_ISO,
                }
            },
        ),
        (
            "heartbeat__digest",
            {
                "wake": {"kind": "interval", "minutes": 30},
                "digest_command": {
                    "command": "echo delta-report",
                    "exit_code": 0,
                    "output": "delta-report",
                    "stderr": "",
                    "changed": True,
                    "checked_at": FIXED_ISO,
                    "unchanged_since": FIXED_ISO,
                },
            },
        ),
    ]
    archived_by_case: dict[str, list[str]] = {}
    for case, context in heartbeat_cases:
        with tempfile.TemporaryDirectory(prefix="rt_triggers_") as tmp:
            archived_by_case[case] = asyncio.run(
                capture_heartbeat_case(fresh_copy(tmp), golden_dir, case, context)
            )
    distinct_archived = {tuple(paths) for paths in archived_by_case.values()}
    if len(distinct_archived) != 1:
        raise RuntimeError(f"heartbeat archive paths differ by case: {archived_by_case}")
    write_json(golden_dir / "heartbeat__archived.json", list(next(iter(distinct_archived))))

    cron_cases = [
        (
            "cron__plain",
            "daily_report",
            "今日のレポートを作成する",
            None,
            None,
        ),
        (
            "cron__command",
            "daily_report",
            "前段コマンドの出力を確認して要約する",
            "command line 1\ncommand line 2",
            None,
        ),
        (
            "cron__skills",
            "weekly_report",
            "週次レポートのスキルを使って確認する",
            None,
            ["weekly-report"],
        ),
    ]
    for case, task_name, description, command_output, skills in cron_cases:
        with tempfile.TemporaryDirectory(prefix="rt_triggers_") as tmp:
            capture_cron_case(
                fresh_copy(tmp),
                golden_dir,
                case,
                task_name,
                description,
                command_output,
                skills,
            )

    for case in ("task__basic", "task__full"):
        with tempfile.TemporaryDirectory(prefix="rt_triggers_") as tmp:
            asyncio.run(capture_task_case(fresh_copy(tmp), golden_dir, case))

    chat_cases = [
        ("chat__plain", CHAT_PLAIN_CONTENT, False, None),
        ("chat__history", CHAT_HISTORY_CONTENT, True, None),
        ("chat__bg_notice", CHAT_BG_CONTENT, False, CHAT_BG_NOTICE),
    ]
    for case, content, with_history, bg_notice in chat_cases:
        with tempfile.TemporaryDirectory(prefix="rt_triggers_") as tmp:
            asyncio.run(
                capture_chat_case(
                    fresh_copy(tmp),
                    golden_dir,
                    case,
                    content,
                    with_history=with_history,
                    bg_notice=bg_notice,
                )
            )


if __name__ == "__main__":
    main()
