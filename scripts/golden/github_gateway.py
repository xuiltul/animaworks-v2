#!/usr/bin/env python3
"""Generate GitHub gateway golden snapshots from the v1 implementation.

Run from the v1 checkout so ``core`` resolves:

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/gw/scripts/golden/github_gateway.py

The script uses a synthetic temporary DATA dir, a deterministic advancing
microsecond clock, and a controllable debounce sleep. It writes
``tests/fixtures/rt/gateways/github/golden.json`` in the Rust checkout.
"""
from __future__ import annotations

import asyncio
import json
import os
import tempfile
from datetime import datetime, timedelta, timezone
from pathlib import Path
from types import SimpleNamespace

GW_ROOT = Path(__file__).resolve().parents[2]
OUT_PATH = GW_ROOT / "tests/fixtures/rt/gateways/github/golden.json"
FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))
REPO = "acme/demo"
SHA1 = "1111111111111111111111111111111111111111"
SHA2 = "2222222222222222222222222222222222222222"
SHA3 = "3333333333333333333333333333333333333333"


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def repo_obj() -> dict:
    return {"full_name": REPO, "name": "demo", "owner": {"login": "acme"}}


def pr_obj(number: int, title: str, sha: str, author: str, body: str) -> dict:
    return {
        "number": number,
        "title": title,
        "body": body,
        "draft": False,
        "head": {"sha": sha, "ref": f"feature-{number}"},
        "user": {"login": author},
        "html_url": f"https://github.com/{REPO}/pull/{number}",
    }


def pr_event(action: str, number: int, title: str, sha: str, author: str, body: str) -> dict:
    return {
        "action": action,
        "number": number,
        "repository": repo_obj(),
        "pull_request": pr_obj(number, title, sha, author, body),
        "sender": {"login": author},
    }


def review_event(author: str, body: str, state: str = "COMMENTED") -> dict:
    return {
        "action": "submitted",
        "repository": repo_obj(),
        "pull_request": pr_obj(101, "Add login flow", SHA1, "alice", "pr body"),
        "review": {
            "id": 9001,
            "user": {"login": author},
            "body": body,
            "state": state,
            "html_url": f"https://github.com/{REPO}/pull/101#pullrequestreview-9001",
        },
    }


def issue_comment_event(
    author: str, body: str, comment_id: int = 9002
) -> dict:
    return {
        "action": "created",
        "repository": repo_obj(),
        "issue": {
            "number": 101,
            "title": "Add login flow",
            "pull_request": {"url": f"https://api.github.com/repos/{REPO}/pulls/101"},
        },
        "comment": {
            "id": comment_id,
            "user": {"login": author},
            "body": body,
            "html_url": f"https://github.com/{REPO}/pull/101#issuecomment-{comment_id}",
        },
    }


def review_comment_event(author: str, body: str, comment_id: int = 9003) -> dict:
    return {
        "action": "created",
        "repository": repo_obj(),
        "pull_request": {
            "number": 101,
            "title": "Add login flow",
            "head": {"sha": SHA1},
        },
        "comment": {
            "id": comment_id,
            "user": {"login": author},
            "body": body,
            "html_url": f"https://github.com/{REPO}/pull/101#discussion_r{comment_id}",
        },
    }


def workflow_event() -> dict:
    return {
        "action": "completed",
        "repository": repo_obj(),
        "workflow_run": {
            "id": 77,
            "name": "CI Tests",
            "conclusion": "failure",
            "head_sha": SHA1,
            "html_url": f"https://github.com/{REPO}/actions/runs/77",
            "pull_requests": [
                {"number": 101, "head": {"sha": SHA1}},
                {"number": 103, "head": {"sha": SHA3}},
            ],
        },
    }


def build_steps() -> list[dict]:
    return [
        {
            "name": "ping",
            "event": "ping",
            "payload": {"zen": "Keep it logically awesome.", "hook_id": 1},
            "flush": True,
        },
        {
            "name": "pr_opened_notified",
            "event": "pull_request",
            "payload": pr_event(
                "opened",
                101,
                "Add login flow",
                SHA1,
                "alice",
                "<!-- review -->\nSummary line\n_You are interacting with an AI system._\nDetails 日本語",
            ),
            "flush": True,
        },
        {
            "name": "pr_opened_pending_hold",
            "event": "pull_request",
            "payload": pr_event(
                "opened", 102, "Fix cache bug", SHA2, "bob", "Initial attempt"
            ),
            "flush": False,
            "hold": True,
        },
        {
            "name": "pr_synchronize_within_window",
            "event": "pull_request",
            "payload": pr_event(
                "synchronize",
                102,
                "Fix cache bug v2",
                SHA3,
                "bob",
                "Updated attempt\nwith more detail",
            ),
            "flush": True,
            "release": True,
        },
        {
            "name": "review_submitted",
            "event": "pull_request_review",
            "payload": review_event(
                "carol", "Looks good\nPlease add test <!-- hidden -->"
            ),
            "flush": True,
        },
        {
            "name": "issue_comment",
            "event": "issue_comment",
            "payload": issue_comment_event("dave", "Issue comment body"),
            "flush": True,
        },
        {
            "name": "pr_review_comment",
            "event": "pull_request_review_comment",
            "payload": review_comment_event("erin", "Review comment body"),
            "flush": True,
        },
        {
            "name": "workflow_run_failure",
            "event": "workflow_run",
            "payload": workflow_event(),
            "flush": True,
        },
        {
            "name": "bot_noise_dropped",
            "event": "issue_comment",
            "payload": issue_comment_event(
                "dependabot[bot]", "Review thread resolved.", comment_id=9004
            ),
            "flush": True,
        },
        {
            "name": "configured_bot_dropped",
            "event": "pull_request_review",
            "payload": review_event("code-review-bot", "Automated review"),
            "flush": True,
        },
        {
            "name": "pr_closed",
            "event": "pull_request",
            "payload": pr_event(
                "closed", 101, "Add login flow", SHA1, "alice", "closed body"
            ),
            "flush": True,
        },
    ]


def inbox_snapshot(data: Path) -> dict:
    result: dict[str, list[dict]] = {}
    inbox = data / "shared" / "inbox"
    if not inbox.exists():
        return result
    for anima_dir in sorted(p for p in inbox.iterdir() if p.is_dir()):
        messages = []
        for path in sorted(anima_dir.glob("*.json")):
            message = json.loads(path.read_text(encoding="utf-8"))
            message.pop("id", None)
            message.pop("thread_id", None)
            message.pop("timestamp", None)
            messages.append(message)
        if messages:
            result[anima_dir.name] = messages
    return result


async def main() -> None:
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
    with tempfile.TemporaryDirectory(prefix="animaworks-gw-golden-") as temp:
        data = Path(temp)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        (data / "shared").mkdir(parents=True)
        write_json(data / "animas/rin/status.json", {"company": "alpha"})
        write_json(data / "config.json", {"version": 1, "locale": "ja"})

        # Imports happen after setting ANIMAWORKS_DATA_DIR so paths resolve to
        # the synthetic temp dir rather than real machine state.
        import core.schemas as schemas
        import core.messaging.messenger as messenger_mod
        import server.gateways.github_gateway as github_mod
        from core.config.schemas import GitHubWebhookConfig

        clock_state = {"n": 0}

        def tick():
            value = FIXED + timedelta(microseconds=clock_state["n"])
            clock_state["n"] += 1
            return value

        schemas.now_local = tick
        messenger_mod.now_local = tick

        real_asyncio = asyncio
        hold = {"hold": False, "event": None}
        shim = SimpleNamespace(
            CancelledError=real_asyncio.CancelledError,
            create_task=real_asyncio.create_task,
            to_thread=real_asyncio.to_thread,
            gather=real_asyncio.gather,
            current_task=real_asyncio.current_task,
        )

        async def fake_sleep(_seconds):
            if hold["hold"]:
                await hold["event"].wait()
            else:
                await real_asyncio.sleep(0)

        shim.sleep = fake_sleep
        github_mod.asyncio = shim

        config = GitHubWebhookConfig(
            enabled=True,
            repos=[REPO],
            dispatcher_anima="rin",
            bot_login="code-review-bot",
            reviewer_login="reviewer-bot",
            quiet_seconds=180.0,
            drop_bot_noise=True,
        )
        shared_dir = data / "shared"
        state_file = shared_dir / github_mod.STATE_FILENAME
        manager = github_mod.GitHubWebhookManager(
            config=config, shared_dir=shared_dir, state_file=state_file
        )
        await manager.start()

        async def flush_debounce() -> None:
            for _ in range(10):
                tasks = list(manager._debounce_tasks.values())
                if not tasks:
                    break
                await real_asyncio.gather(*tasks, return_exceptions=True)
                await real_asyncio.sleep(0)

        out_steps = []
        for step in build_steps():
            if step.get("hold"):
                hold["hold"] = True
                hold["event"] = real_asyncio.Event()
            if step.get("release"):
                hold["hold"] = False
                if hold["event"] is not None:
                    hold["event"].set()
            await manager.handle_event(step["event"], step["payload"])
            if step.get("hold"):
                # Let the debounce task enter fake_sleep and park on the gate.
                await real_asyncio.sleep(0)
                await real_asyncio.sleep(0)
            if step.get("flush", True):
                await flush_debounce()
            state_raw = state_file.read_text(encoding="utf-8") if state_file.exists() else None
            out_steps.append(
                {
                    "name": step["name"],
                    "event": step["event"],
                    "payload": step["payload"],
                    "flush": step.get("flush", True),
                    "state_raw": state_raw,
                    "inbox": inbox_snapshot(data),
                }
            )

        write_json(
            OUT_PATH,
            {
                "config": config.model_dump(),
                "steps": out_steps,
            },
        )
        print(f"wrote {OUT_PATH} ({len(out_steps)} steps)")


if __name__ == "__main__":
    asyncio.run(main())
