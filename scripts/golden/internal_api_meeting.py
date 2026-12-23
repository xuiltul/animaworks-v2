#!/usr/bin/env python3
"""Generate golden cases for the v1 voice meeting internal routes.

Run from the internal checkout:

  PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
    scripts/golden/internal_api_meeting.py tests/fixtures/rt/internal_api_meeting/golden
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

V1_ROOT = Path("/Users/user/dev/animaworks")
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

SECRET = bytes(range(32))
AUTH_HEADER = "X-AnimaWorks-Internal-Auth"
CONFIG_BASE = {
    "locale": "ja",
    "server": {"internal_api_auth": "enforce"},
    "animas": {},
}


def write_json(path: Path, value, indent=2) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=indent, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: internal_api_meeting.py <fixture-dir>")
    root = Path(sys.argv[1]).resolve()
    if root.name != "golden" or root.parent.name != "internal_api_meeting":
        raise SystemExit(
            "refusing: <fixture-dir> must be .../internal_api_meeting/golden"
        )

    from fastapi import FastAPI
    from fastapi.testclient import TestClient
    import core.config.io as config_io
    import server.routes.internal as internal_routes
    from server.internal_auth import InternalAuth

    auth = InternalAuth(SECRET)
    temp_root = Path(tempfile.mkdtemp(prefix="anima-golden-meeting-")).resolve()
    try:
        data = temp_root / "data"
        data.mkdir(parents=True)
        write_json(data / "config.json", CONFIG_BASE)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)
        config_io.invalidate_cache()

        app = FastAPI()
        app.state.internal_auth = auth
        app.state.ws_manager = None
        app.include_router(internal_routes.create_internal_router(), prefix="/api")
        client = TestClient(app)

        def header_for(caller: str | None) -> dict[str, str]:
            if caller is None:
                return {}
            token = auth.operator_token() if caller == "operator" else auth.token_for_anima(caller)
            return {AUTH_HEADER: token}

        cases: list[dict] = []

        def case(
            name: str,
            path: str,
            *,
            caller: str | None = None,
            mode: str = "enforce",
            json_body=None,
            raw_body: str | None = None,
            content_type: str | None = None,
        ) -> None:
            config = json.loads(json.dumps(CONFIG_BASE))
            config["server"]["internal_api_auth"] = mode
            write_json(data / "config.json", config)
            config_io.invalidate_cache()
            headers = header_for(caller)
            kwargs = {"headers": headers}
            if json_body is not None:
                kwargs["json"] = json_body
            else:
                if raw_body is not None:
                    kwargs["content"] = raw_body.encode("utf-8")
                if content_type is not None:
                    headers["content-type"] = content_type
            response = client.post(path, **kwargs)
            try:
                body_json = response.json()
                raw_text = None
            except Exception:
                body_json = None
                raw_text = response.text
            cases.append(
                {
                    "name": name,
                    "method": "POST",
                    "path": path,
                    "headers": headers,
                    "auth_mode": mode,
                    "json_body": json_body,
                    "raw_body": raw_body,
                    "content_type": content_type,
                    "status": response.status_code,
                    "json": body_json,
                    "text": raw_text,
                }
            )

        chat = "/api/internal/voice/meeting-chat"
        board = "/api/internal/voice/meeting-board"
        leave = "/api/internal/voice/meeting-leave"

        # No auth header (enforce -> middleware 401, log -> route 401).
        case("chat_no_auth", chat, json_body={"text": "hello", "anima": "alpha"})
        case(
            "chat_log_no_auth",
            chat,
            mode="log",
            json_body={"text": "hello", "anima": "alpha"},
        )
        case("board_no_auth", board, json_body={"text": "# board", "anima": "alpha"})
        case(
            "board_log_no_auth",
            board,
            mode="log",
            json_body={"text": "# board", "anima": "alpha"},
        )
        case("leave_no_auth", leave, raw_body="")
        case("leave_log_no_auth", leave, mode="log", raw_body="")

        # Operator without anima -> 400.
        case("chat_operator_no_anima", chat, caller="operator", json_body={"text": "hello"})
        case("board_operator_no_anima", board, caller="operator", json_body={"text": "# board"})
        case(
            "board_markdown_operator_no_anima",
            board,
            caller="operator",
            raw_body="# board",
            content_type="text/markdown",
        )
        case("leave_operator_no_anima", leave, caller="operator", json_body={})

        # Operator naming alpha -> 409 + result body.
        case(
            "chat_operator_alpha",
            chat,
            caller="operator",
            json_body={"text": "hello", "anima": "alpha"},
        )
        case(
            "board_operator_alpha",
            board,
            caller="operator",
            json_body={"text": "# board", "anima": "alpha"},
        )
        case(
            "board_markdown_operator_alpha",
            board + "?anima=alpha",
            caller="operator",
            raw_body="# board",
            content_type="text/markdown",
        )
        case(
            "leave_operator_alpha",
            leave,
            caller="operator",
            json_body={"anima": "alpha"},
        )

        # Anima caller alpha -> 409 + result body.
        case("chat_anima_alpha", chat, caller="alpha", json_body={"text": "hello"})
        case("board_anima_alpha", board, caller="alpha", json_body={"text": "# board"})
        case("leave_anima_alpha", leave, caller="alpha", json_body={})

        # meeting-chat validation (pydantic 422 before auth).
        case("chat_missing_text", chat, caller="operator", json_body={"anima": "alpha"})
        case(
            "chat_no_auth_missing_text",
            chat,
            json_body={"anima": "alpha"},
        )
        case(
            "chat_no_auth_bad_json",
            chat,
            raw_body="{not json",
            content_type="application/json",
        )
        case(
            "chat_text_wrong_type",
            chat,
            caller="operator",
            json_body={"text": 123, "anima": "alpha"},
        )

        # meeting-board JSON content type parse failure -> 422 string detail.
        case(
            "board_json_bad",
            board,
            caller="operator",
            raw_body="not json",
            content_type="application/json",
        )
        case(
            "board_json_charset_bad",
            board,
            caller="operator",
            raw_body="not json",
            content_type="Application/JSON; charset=utf-8",
        )
        case(
            "board_json_missing_text",
            board,
            caller="operator",
            json_body={"anima": "alpha"},
        )
        case(
            "board_markdown_anima_fallback",
            board + "?anima=alpha",
            caller="operator",
            raw_body="# ボード\n\n本文",
            content_type="text/markdown; charset=utf-8",
        )

        # meeting-leave optional body behavior.
        case("leave_empty_operator", leave, caller="operator", raw_body="")
        case("leave_object_operator", leave, caller="operator", json_body={})
        case(
            "leave_null_operator",
            leave,
            caller="operator",
            raw_body="null",
            content_type="application/json",
        )
        case("leave_empty_alpha", leave, caller="alpha", raw_body="")
        case("leave_object_alpha", leave, caller="alpha", json_body={})
        case(
            "leave_null_alpha",
            leave,
            caller="alpha",
            raw_body="null",
            content_type="application/json",
        )
        case(
            "leave_bad_json",
            leave,
            caller="operator",
            raw_body="{not json",
            content_type="application/json",
        )
        case(
            "leave_json_alpha_caller",
            leave,
            caller="alpha",
            json_body={"anima": "beta"},
        )
        case(
            "leave_invalid_anima_type",
            leave,
            caller="operator",
            json_body={"anima": 1},
        )

        client.close()
        write_json(
            root / "golden.json",
            {
                "auth_secret_hex": SECRET.hex(),
                "cases": cases,
            },
        )
    finally:
        shutil.rmtree(temp_root)


if __name__ == "__main__":
    main()
