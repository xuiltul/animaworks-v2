#!/usr/bin/env python3
"""Generate external-tasks golden fixtures with v1 collector code.

Usage:
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/extask/scripts/golden/external_tasks.py \
    /Users/user/dev/animaworks-v2-feat/extask/tests/fixtures/rt/system/external_tasks

Every source's HTTP/CLI boundary is replaced with canned data; no network,
real tokens, or real home files are touched. The script runs a successful
four-source cycle and a second cycle where GitHub succeeds, Slack fails auth,
Chatwork fails /my/tasks, and Gmail's token file is missing. The second
cycle's ``previous`` is the first snapshot, verifying carry-over.
"""
from __future__ import annotations

import json
import os
import sqlite3
import sys
import tempfile
import urllib.parse
from datetime import datetime
from pathlib import Path

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

WORKSPACE_ROOT = Path(__file__).resolve().parents[2]

NOW_MAIN = "2026-12-19T20:00:00+00:00"
NOW_FAILURE = "2026-12-19T20:05:00+00:00"
FIXED_NOW = datetime.fromisoformat(NOW_MAIN)
FIXED_NOW_FAILURE = datetime.fromisoformat(NOW_FAILURE)

# Synthetic epoch timestamps (all in December 2026, inside the 7-day window).
SLACK_MENTION_TS = "1797336000.000100"  # 2026-12-15T12:00:00.000100+00:00 (decays)
SLACK_DM_TS = "1797577200.000100"  # 2026-12-18T07:00:00.000100+00:00
SLACK_CLOSED_TS = "1797235200.000200"  # 2026-12-14T08:00:00.000200+00:00
SLACK_CLOSED_THREAD = "1797235100.000000"  # 2026-12-14T07:58:20+00:00
SLACK_OLD_TS = "1796893200.000100"  # 2026-12-10T09:00:00.000100+00:00

CHATWORK_TASK_LIMIT = 1797238800  # 2026-12-14T09:00:00+00:00 (decays)
CHATWORK_MENTION_SEND = 1797249600  # 2026-12-14T12:00:00+00:00 (decays)
CHATWORK_DM_SEND = 1797616800  # 2026-12-18T18:00:00+00:00
CHATWORK_CLOSED_SEND = 1797235200  # 2026-12-14T08:00:00+00:00
CHATWORK_REPLY_SEND = 1797238800  # 2026-12-14T09:00:00+00:00
CHATWORK_TOALL_SEND = 1797577200  # 2026-12-18T07:00:00+00:00
CHATWORK_OLD_SEND = 1796893200  # 2026-12-10T09:00:00+00:00

ALLOWED_HEADER_NAMES = {"accept", "authorization", "content-type", "x-chatworktoken"}

REQUESTS: list[dict[str, str | list[str]]] = []
STATE = {"fail_slack": False, "fail_chatwork": False}


def record_request(
    method: str,
    path: str,
    *,
    query: str = "",
    body: str = "",
    header_names: list[str] | None = None,
) -> None:
    REQUESTS.append(
        {
            "method": method,
            "path": path,
            "query": query,
            "body": body,
            "header_names": sorted(header_names or []),
        }
    )


def write_exact(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2), encoding="utf-8")


def build_runtime(tmp: Path) -> None:
    os.environ["ANIMAWORKS_DATA_DIR"] = str(tmp / "data")
    os.environ["ANIMAWORKS_CHATWORK_API_TOKEN__owner"] = "synthetic-chatwork-token"
    os.environ["CHATWORK_API_TOKEN__owner"] = "synthetic-chatwork-token"
    os.environ["SLACK_BOT_TOKEN"] = "synthetic-slack-token"
    os.environ["GMAIL_CLIENT_ID"] = "synthetic-client-id"
    os.environ["GMAIL_CLIENT_SECRET"] = "synthetic-client-secret"
    os.environ.pop("ANIMAWORKS_SLACK_CACHE_DIR", None)
    os.environ.pop("ANIMAWORKS_CHATWORK_CACHE_DIR", None)

    data_dir = tmp / "data"
    (data_dir / "shared").mkdir(parents=True, exist_ok=True)
    write_exact(data_dir / "config.json", {})

    # Slack cache fixture.
    slack_cache = data_dir / "cache" / "slack"
    slack_cache.mkdir(parents=True, exist_ok=True)
    slack_db = sqlite3.connect(slack_cache / "messages.db")
    slack_db.executescript(
        """
        CREATE TABLE channels (
            channel_id TEXT PRIMARY KEY,
            name TEXT,
            type TEXT,
            is_member INTEGER DEFAULT 0,
            updated_at TEXT
        );
        CREATE TABLE users (
            user_id TEXT PRIMARY KEY,
            name TEXT,
            real_name TEXT,
            is_bot INTEGER DEFAULT 0,
            updated_at TEXT
        );
        CREATE TABLE messages (
            channel_id TEXT,
            ts TEXT,
            user_id TEXT,
            user_name TEXT,
            text TEXT,
            thread_ts TEXT,
            reply_count INTEGER DEFAULT 0,
            ts_epoch REAL,
            send_time_jst TEXT,
            PRIMARY KEY (channel_id, ts)
        );
        """
    )
    slack_db.executemany(
        "INSERT INTO channels VALUES (?, ?, ?, ?, ?)",
        [
            ("C1", "general", "public_channel", 1, "2026-12-18T00:00:00+09:00"),
            ("D1", None, "im", 1, "2026-12-18T00:00:00+09:00"),
        ],
    )
    slack_db.executemany(
        "INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            (
                "C1",
                SLACK_MENTION_TS,
                "U2",
                "Bob",
                "  <@U1> check\n  deploy  ",
                None,
                0,
                float(SLACK_MENTION_TS),
                "2026-12-15 21:00",
            ),
            (
                "C1",
                SLACK_CLOSED_TS,
                "U2",
                "Bob",
                "<@U1> already answered",
                SLACK_CLOSED_THREAD,
                0,
                float(SLACK_CLOSED_TS),
                "2026-12-14 17:00",
            ),
            (
                "C1",
                SLACK_CLOSED_THREAD,
                "U2",
                "Bob",
                "thread root",
                None,
                1,
                float(SLACK_CLOSED_THREAD),
                "2026-12-14 16:58",
            ),
            (
                "C1",
                "1797235300.000000",
                "U1",
                "Bot",
                "done",
                SLACK_CLOSED_THREAD,
                0,
                1797235300.0,
                "2026-12-14 17:01",
            ),
            (
                "C1",
                SLACK_OLD_TS,
                "U2",
                "Bob",
                "<@U1> old question",
                None,
                0,
                float(SLACK_OLD_TS),
                "2026-12-10 18:00",
            ),
            (
                "D1",
                SLACK_DM_TS,
                "U2",
                "Bob",
                "hello privately",
                None,
                0,
                float(SLACK_DM_TS),
                "2026-12-18 16:00",
            ),
            (
                "D1",
                "1700000000.000100",
                "U2",
                "Bob",
                "very old dm",
                None,
                0,
                1700000000.0001,
                "2023-11-15 09:13",
            ),
        ],
    )
    slack_db.commit()
    slack_db.close()

    # Chatwork cache fixture (identity_map missing -> /me is called twice).
    chatwork_cache = data_dir / "cache" / "chatwork"
    chatwork_db_dir = chatwork_cache / "999"
    chatwork_db_dir.mkdir(parents=True, exist_ok=True)
    chatwork_db = sqlite3.connect(chatwork_db_dir / "messages.db")
    chatwork_db.executescript(
        """
        CREATE TABLE rooms (
            room_id TEXT PRIMARY KEY,
            name TEXT,
            type TEXT,
            updated_at TEXT
        );
        CREATE TABLE messages (
            message_id TEXT,
            room_id TEXT,
            account_id TEXT,
            account_name TEXT,
            body TEXT,
            send_time INTEGER,
            send_time_jst TEXT,
            PRIMARY KEY (room_id, message_id)
        );
        """
    )
    chatwork_db.executemany(
        "INSERT INTO rooms VALUES (?, ?, ?, ?)",
        [
            ("101", "Ops", "group", "2026-12-18T00:00:00+09:00"),
            ("202", "Bob", "direct", "2026-12-18T00:00:00+09:00"),
        ],
    )
    chatwork_db.executemany(
        "INSERT INTO messages VALUES (?, ?, ?, ?, ?, ?, ?)",
        [
            (
                "m-mention-1",
                "101",
                "222",
                "Alice",
                "[To:999]\ncheck パスワード: abcd12345",
                CHATWORK_MENTION_SEND,
                "2026-12-14 21:00",
            ),
            (
                "m-closed",
                "101",
                "222",
                "Alice",
                "[To:999]\nclosed",
                CHATWORK_CLOSED_SEND,
                "2026-12-14 17:00",
            ),
            (
                "m-reply",
                "101",
                "999",
                "Owner",
                "done",
                CHATWORK_REPLY_SEND,
                "2026-12-14 17:01",
            ),
            (
                "m-toall",
                "101",
                "222",
                "Alice",
                "[To:999]\n[toall] announce",
                CHATWORK_TOALL_SEND,
                "2026-12-18 16:00",
            ),
            (
                "m-old",
                "101",
                "222",
                "Alice",
                "[To:999]\nold",
                CHATWORK_OLD_SEND,
                "2026-12-10 18:00",
            ),
            (
                "m-dm-1",
                "202",
                "333",
                "Bob",
                "dm question",
                CHATWORK_DM_SEND,
                "2026-12-19 03:00",
            ),
        ],
    )
    chatwork_db.commit()
    chatwork_db.close()

    # Gmail synthetic saved token (expired so refresh is exercised).
    gmail_token = tmp / "home" / ".animaworks" / "credentials" / "gmail" / "token.json"
    gmail_token.parent.mkdir(parents=True, exist_ok=True)
    write_exact(
        gmail_token,
        {
            "token": "old-synthetic-access-token",
            "refresh_token": "synthetic-refresh-token",
            "token_uri": "https://oauth2.googleapis.com/token",
            "client_id": "synthetic-client-id",
            "client_secret": "synthetic-client-secret",
            "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
            "expiry": "2026-12-19T19:00:00Z",
        },
    )


def install_github_fake(github_mod) -> None:
    auth = {"returncode": 0, "stdout": "", "stderr": ""}
    prs = [
        {
            "number": 42,
            "title": "Fix login flow",
            "url": "https://github.com/acme/repo-alpha/pull/42",
            "createdAt": "2026-12-18T09:00:00Z",
            "updatedAt": "2026-12-18T10:00:00Z",
            "repository": {"name": "repo-alpha", "nameWithOwner": "acme/repo-alpha"},
        },
        {
            "title": "Missing number PR",
            "repository": {"name": "repo-alpha"},
        },
    ]
    issues = [
        {
            "number": 7,
            "title": "Crash on startup",
            "url": "https://github.com/acme/repo-beta/issues/7",
            "createdAt": "2026-12-09T09:00:00Z",
            "updatedAt": "2026-12-10T09:00:00Z",
            "repository": {"name": "repo-beta"},
        },
        {
            "number": 8,
            "title": "Actually a PR",
            "url": "https://github.com/acme/repo-beta/pull/8",
            "createdAt": "2026-12-18T09:00:00Z",
            "updatedAt": "2026-12-18T10:00:00Z",
            "repository": {"name": "repo-beta"},
        },
        {
            "title": "Missing number issue",
            "repository": {"name": "repo-beta"},
        },
    ]

    def fake_run(cmd, **kwargs):
        args = [str(part) for part in cmd]
        record_request("CLI", " ".join(args), header_names=[])
        if args == ["gh", "auth", "status"]:
            return type("Result", (), auth)()
        if args[:3] == ["gh", "search", "prs"]:
            return type("Result", (), {"returncode": 0, "stdout": json.dumps(prs), "stderr": ""})()
        if args[:3] == ["gh", "search", "issues"]:
            return type("Result", (), {"returncode": 0, "stdout": json.dumps(issues), "stderr": ""})()
        raise RuntimeError(f"unexpected gh invocation: {args}")

    github_mod.subprocess.run = fake_run


def install_slack_fake() -> None:
    import slack_sdk.web.base_client as slack_base

    def fake_perform(self, *, url, args):
        parsed = urllib.parse.urlparse(url)
        path = parsed.path
        headers = {str(k).lower() for k in (args.get("headers") or {})}
        header_names = sorted(name for name in headers if name in ALLOWED_HEADER_NAMES)
        params = args.get("params") or {}
        body = urllib.parse.urlencode(params) if params else ""
        if params:
            if "content-type" not in header_names:
                header_names = sorted([*header_names, "content-type"])
        record_request("POST", path, query="", body=body, header_names=header_names)
        if path == "/api/auth.test":
            if STATE["fail_slack"]:
                payload = {"ok": False, "error": "invalid_auth"}
            else:
                payload = {"ok": True, "user_id": "U1", "user": "bot"}
            return {"status": 200, "headers": {}, "body": json.dumps(payload)}
        if path == "/api/conversations.info":
            payload = {
                "ok": True,
                "channel": {"id": "D1", "name": "", "is_im": True, "user": "U2"},
            }
            return {"status": 200, "headers": {}, "body": json.dumps(payload)}
        if path == "/api/users.info":
            payload = {
                "ok": True,
                "user": {
                    "id": "U2",
                    "name": "bob",
                    "real_name": "Bob Real",
                    "profile": {"display_name": "Bob"},
                },
            }
            return {"status": 200, "headers": {}, "body": json.dumps(payload)}
        raise RuntimeError(f"unexpected Slack path: {path}")

    slack_base.BaseClient._perform_urllib_http_request = fake_perform


def install_chatwork_fake() -> None:
    import requests

    class FakeResponse:
        def __init__(self, status_code: int, payload):
            self.status_code = status_code
            self._payload = payload
            self.headers: dict[str, str] = {}
            self.text = "" if payload is None else json.dumps(payload)

        def json(self):
            return self._payload

        def raise_for_status(self) -> None:
            if self.status_code >= 400:
                raise requests.HTTPError(f"HTTP {self.status_code}")

    def fake_request(self, method, url, **kwargs):
        parsed = urllib.parse.urlparse(url)
        params = kwargs.get("params")
        query = parsed.query
        if params:
            encoded = urllib.parse.urlencode(params)
            query = f"{query}&{encoded}" if query else encoded
        body = kwargs.get("data") or ""
        if isinstance(body, dict):
            body = urllib.parse.urlencode(body)
        if not isinstance(body, str):
            body = str(body)
        headers = {str(k).lower() for k in (self.headers or {})}
        headers.update(str(k).lower() for k in (kwargs.get("headers") or {}))
        header_names = sorted(name for name in headers if name in ALLOWED_HEADER_NAMES)
        record_request(method, parsed.path, query=query, body=body, header_names=header_names)
        if parsed.path == "/v2/my/tasks":
            if STATE["fail_chatwork"]:
                return FakeResponse(500, {"error": "boom"})
            payload = [
                {
                    "task_id": "t-open-1",
                    "room": {"room_id": 101, "name": "Ops"},
                    "body": "Restart [info] server",
                    "limit_time": CHATWORK_TASK_LIMIT,
                    "message_id": "m-open-1",
                },
                {
                    "task_id": "t-open-2",
                    "room": {"room_id": 102},
                    "body": "[To:999] no room name",
                    "created_at": "2026-12-18T09:00:00+00:00",
                },
                {
                    "task_id": None,
                    "room": {"room_id": 103, "name": "Ignored"},
                    "body": "missing task id",
                },
            ]
            return FakeResponse(200, payload)
        if parsed.path == "/v2/me":
            return FakeResponse(200, {"account_id": 999, "name": "Owner"})
        raise RuntimeError(f"unexpected Chatwork path: {parsed.path}")

    requests.Session.request = fake_request


def install_gmail_fake(gmail_mod, tmp: Path) -> None:
    import core.integrations.gmail as gmail_client_mod
    import google.oauth2._client as oauth_client
    import googleapiclient.http as gapi_http

    gmail_client_mod._DEFAULT_CREDENTIALS_DIR = (
        tmp / "home" / ".animaworks" / "credentials" / "gmail"
    )
    gmail_client_mod._DEFAULT_MCP_TOKEN_PATH = (
        tmp / "home" / ".mcp-cache" / "workspace-mcp" / "token.json"
    )

    list_payload = {
        "messages": [
            {"id": "msg-1", "threadId": "thread-1"},
            {"id": "msg-2", "threadId": "thread-2"},
            {"id": "msg-3", "threadId": "thread-3"},
        ]
    }
    details = {
        "msg-1": {
            "id": "msg-1",
            "threadId": "thread-1",
            "payload": {
                "headers": [
                    {"name": "From", "value": "Alice Smith <alice@example.com>"},
                    {"name": "To", "value": "owner@example.com"},
                    {"name": "Subject", "value": "Quarterly report"},
                    {"name": "Date", "value": "Fri, 18 Dec 2026 09:00:00 +0000"},
                ]
            },
        },
        "msg-2": {
            "id": "msg-2",
            "threadId": "thread-2",
            "payload": {
                "headers": [
                    {"name": "From", "value": "bob@example.com"},
                    {"name": "To", "value": "owner@example.com"},
                    {"name": "Date", "value": "Thu, 17 Dec 2026 08:30:00 -0500"},
                ]
            },
        },
        "msg-3": {"id": "msg-3", "threadId": "thread-3"},
    }

    def fake_token_endpoint(request, token_uri, body, *args, **kwargs):
        parsed = urllib.parse.urlparse(token_uri)
        encoded = urllib.parse.urlencode(body)
        record_request(
            "POST",
            parsed.path,
            query=parsed.query,
            body=encoded,
            header_names=["content-type"],
        )
        return (
            True,
            {
                "access_token": "fresh-synthetic-access-token",
                "expires_in": 3600,
                "token_type": "Bearer",
            },
            None,
        )

    oauth_client._token_endpoint_request_no_throw = fake_token_endpoint

    def fake_execute(self, http=None, num_retries=0):
        uri = self.uri
        parsed = urllib.parse.urlparse(uri)
        path = parsed.path
        query = parsed.query
        body = "" if self.body is None else self.body
        if isinstance(body, bytes):
            body = body.decode("utf-8")
        header_names = ["accept", "authorization"]
        record_request("GET", path, query=query, body=body, header_names=header_names)
        if path.endswith("/messages"):
            return list_payload
        if path.endswith("/messages/msg-1"):
            return details["msg-1"]
        if path.endswith("/messages/msg-2"):
            return details["msg-2"]
        if path.endswith("/messages/msg-3"):
            return details["msg-3"]
        raise RuntimeError(f"unexpected Gmail path: {path}")

    gapi_http.HttpRequest.execute = fake_execute


def run_case(previous, now: datetime, label: str, output_root: Path) -> object:
    from core.config.schemas import ExternalTasksConfig
    from core.tasks.external.collector import collect_all

    REQUEST_START = len(REQUESTS)
    snapshot = collect_all(ExternalTasksConfig(), previous, now)
    requests_this_case = REQUESTS[REQUEST_START:]
    suffix = "" if label == "main" else "_failure"
    write_exact(output_root / f"snapshot{suffix}.json", snapshot.model_dump())
    write_exact(output_root / f"requests{suffix}.json", requests_this_case)
    return snapshot


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: external_tasks.py <fixture-output-dir>")
    output_root = Path(sys.argv[1]).resolve()
    output_root.mkdir(parents=True, exist_ok=True)

    temp_base = WORKSPACE_ROOT / "target"
    temp_base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="extask-golden-", dir=temp_base) as temp:
        tmp = Path(temp)
        build_runtime(tmp)

        import core.tasks.external.sources.chatwork as chatwork_mod
        import core.tasks.external.sources.github as github_mod
        import core.tasks.external.sources.gmail as gmail_mod
        import core.tasks.external.sources.slack  # noqa: F401

        install_github_fake(github_mod)
        install_slack_fake()
        install_chatwork_fake()
        install_gmail_fake(gmail_mod, tmp)

        main_snapshot = run_case(
            __import__("core.tasks.external.models", fromlist=["Snapshot"]).Snapshot(),
            FIXED_NOW,
            "main",
            output_root,
        )

        STATE["fail_slack"] = True
        STATE["fail_chatwork"] = True
        token_path = tmp / "home" / ".animaworks" / "credentials" / "gmail" / "token.json"
        token_path.unlink()
        run_case(main_snapshot, FIXED_NOW_FAILURE, "failure", output_root)

    print(f"wrote external tasks fixtures to {output_root}")


if __name__ == "__main__":
    main()
