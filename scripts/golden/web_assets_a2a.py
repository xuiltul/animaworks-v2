#!/usr/bin/env python3
"""Generate normalized v1 golden responses for the media proxy and asset extra routes.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_assets_a2a.py tests/fixtures/rt/web_assets_a2a

Every case starts from a fresh copy of the committed seed DATA. Media-proxy cases talk to a
local 127.0.0.1 HTTP server only. v1 refuses local HTTP targets, so the script applies the same
test-only local-HTTP allowance that the Rust replay enables on its per-App state. The script
never writes HOME and cleans up its temporary tree in ``finally``.
"""
from __future__ import annotations

import asyncio
import base64
import json
import os
import shutil
import sys
import tempfile
import threading
import time as real_time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import quote, unquote

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "rt" / "web_assets_a2a"
SEED = FIXTURE / "seed"
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))

if len(sys.argv) != 2:
    raise SystemExit("usage: web_assets_a2a.py <out-dir>")
OUT = Path(sys.argv[1])
if OUT.name != "web_assets_a2a":
    raise SystemExit(f"output directory must be named 'web_assets_a2a': {OUT}")

PNG = b"\x89PNG\r\n\x1a\n" + b"golden-png-payload"
JPEG = b"\xff\xd8\xff" + b"golden-jpeg-payload"
HUGE = PNG + b"x" * 1024
TEXT = b"not an image"
BAD_PAYLOAD = b"not-an-image"
HOST = "127.0.0.1:18500"
ORIGIN = f"http://{HOST}"
LOCAL_CLIENT = "127.0.0.1"

SERVER_PATHS = {
    "/png": (200, "image/png", PNG),
    "/jpeg": (200, "image/jpeg", JPEG),
    "/nonimage": (200, "text/plain", TEXT),
    "/badpayload": (200, "image/png", BAD_PAYLOAD),
    "/mismatch": (200, "image/png", JPEG),
    "/huge": (200, "image/png", HUGE),
    "/upstream404": (404, "text/plain", b"missing"),
}


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):  # noqa: A002
        pass

    def do_GET(self):  # noqa: N802
        if self.path.startswith("/slow"):
            real_time.sleep(0.4)
            status, content_type, body = 200, "image/png", PNG
        elif self.path.startswith("/redirect") or self.path == "/loop":
            locations = {
                "/loop": "/loop",
                "/redirect-nolocation": None,
                "/redirect-private": "https://10.0.0.1/a.png",
                "/redirect-disallowed": "https://8.8.8.8/a.png",
            }
            location = locations.get(self.path, "/png")
            self.send_response(302)
            if location is not None:
                self.send_header("Location", location)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        else:
            status, content_type, body = SERVER_PATHS.get(
                self.path, (404, "text/plain", b"not found")
            )
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except BrokenPipeError:
            pass


def write_bytes(root: Path, rel: str, data: bytes) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def prep_entry(rel: str, data: bytes) -> dict:
    return {"path": rel, "body_b64": b64(data)}


def multipart_bytes(desc: dict) -> bytes:
    boundary = desc["boundary"].encode("ascii")
    chunks: list[bytes] = []
    if desc.get("include_file", True):
        if "file_b64" in desc:
            file_data = base64.b64decode(desc["file_b64"])
        else:
            file_data = bytes([desc["fill_byte"]]) * int(desc["file_size"])
        filename = desc["filename"].encode("utf-8")
        content_type = desc.get("file_content_type", "application/octet-stream")
        chunks.append(
            b"--"
            + boundary
            + b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\""
            + filename
            + b"\"\r\nContent-Type: "
            + content_type.encode("ascii")
            + b"\r\n\r\n"
            + file_data
            + b"\r\n"
        )
    style = desc.get("image_style")
    if style is not None:
        chunks.append(
            b"--"
            + boundary
            + b"\r\nContent-Disposition: form-data; name=\"image_style\"\r\n\r\n"
            + style.encode("utf-8")
            + b"\r\n"
        )
    chunks.append(b"--" + boundary + b"--\r\n")
    return b"".join(chunks)


def call_asgi(app, method: str, target: str, body: bytes, headers: list[tuple[bytes, bytes]]):
    path_part, _, query = target.partition("?")
    decoded_path = unquote(path_part)
    messages: list[dict] = []
    body_sent = False

    async def receive():
        nonlocal body_sent
        if not body_sent:
            body_sent = True
            return {"type": "http.request", "body": body, "more_body": False}
        await asyncio.Event().wait()

    async def send(message):
        messages.append(message)

    scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": method,
        "scheme": "http",
        "path": decoded_path,
        "raw_path": path_part.encode("utf-8"),
        "root_path": "",
        "query_string": query.encode("utf-8"),
        "headers": [
            (b"host", HOST.encode("ascii")),
            (b"user-agent", b"testclient"),
            (b"accept", b"*/*"),
        ]
        + headers,
        "server": ("127.0.0.1", 18500),
        "client": (LOCAL_CLIENT, 50000),
        "state": {},
    }

    async def run():
        await app(scope, receive, send)

    asyncio.run(run())
    start = next(m for m in messages if m["type"] == "http.response.start")
    response_headers: dict[str, str] = {}
    for key, value in start.get("headers", []):
        response_headers[key.decode("latin-1").lower()] = value.decode("latin-1")
    response_body = b"".join(
        m.get("body", b"") for m in messages if m["type"] == "http.response.body"
    )
    return start["status"], response_headers, response_body


def tree(root: Path):
    base = root.resolve()
    dirs: list[str] = []
    files: list[dict] = []
    for dirpath, dirnames, filenames in os.walk(base / "animas"):
        dirnames.sort()
        dirs.append(str(Path(dirpath).relative_to(base)))
        for filename in sorted(filenames):
            path = Path(dirpath) / filename
            files.append(
                {
                    "path": str(path.relative_to(base)),
                    "body_b64": b64(path.read_bytes()),
                }
            )
    dirs.sort()
    files.sort(key=lambda item: item["path"])
    return dirs, files


IMPORTANT_HEADERS = (
    "content-type",
    "cache-control",
    "x-content-type-options",
    "retry-after",
    "location",
)


def execute_case(app, case: dict, data: Path, port: int) -> dict:
    # Each case starts from a fresh copy of the committed seed DATA.
    if data.exists():
        shutil.rmtree(data)
    shutil.copytree(SEED / "data", data)
    (data / "shared").mkdir(parents=True, exist_ok=True)
    for item in case["prepare"]:
        write_bytes(data, item["path"], base64.b64decode(item["body_b64"]))

    responses: list[dict] = []
    for req in case["requests"]:
        target = req["target"].replace("<HTTP_PORT>", str(port))
        body = b""
        headers = [(b"x-forwarded-for", req["xff"].encode("ascii"))]
        if "multipart" in req:
            desc = req["multipart"]
            body = multipart_bytes(desc)
            headers.append(
                (
                    b"content-type",
                    f"multipart/form-data; boundary={desc['boundary']}".encode("ascii"),
                )
            )
        if req["method"] not in ("GET", "HEAD"):
            headers.append((b"origin", ORIGIN.encode("ascii")))
        status, response_headers, response_body = call_asgi(
            app, req["method"], target, body, headers
        )
        data_prefix = str(data).encode("utf-8")
        normalized_body = response_body.replace(data_prefix, b"<DATA>")
        normalized_headers = {
            key: response_headers[key].replace(str(data), "<DATA>")
            for key in IMPORTANT_HEADERS
            if key in response_headers
        }
        responses.append(
            {
                "status": status,
                "headers": normalized_headers,
                "body_b64": b64(normalized_body),
            }
        )
    dirs, files = tree(data)
    return {
        "id": case["id"],
        "section": case["section"],
        "prepare": case["prepare"],
        "requests": case["requests"],
        "responses": responses,
        "dirs": dirs,
        "files": files,
    }


def main() -> None:
    if str(V1_ROOT) not in sys.path:
        sys.path.insert(0, str(V1_ROOT))

    work = Path(tempfile.mkdtemp(prefix="animaworks-web-assets-a2a-golden-")).resolve()
    data = work / "data"
    server = None
    try:
        shutil.copytree(SEED / "data", data)
        (data / "shared").mkdir(parents=True, exist_ok=True)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

        server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
        server.daemon_threads = True
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        from uvicorn.middleware.proxy_headers import ProxyHeadersMiddleware  # noqa: E402
        from core.config.io import invalidate_cache  # noqa: E402
        from core.infra import startup_progress  # noqa: E402
        from server.app import create_app  # noqa: E402
        from server.routes import media_proxy as media_proxy_module  # noqa: E402
        from urllib.parse import urlparse  # noqa: E402

        original_validate = media_proxy_module._validate_proxy_target

        def validate_with_local_http(url: str, config):
            parsed = urlparse(url)
            if parsed.scheme.lower() == "http" and parsed.hostname == "127.0.0.1":
                return url
            return original_validate(url, config)

        media_proxy_module._validate_proxy_target = validate_with_local_http
        # Freeze rate-limit monotonic time so Retry-After is deterministic (window=60 -> "60").
        media_proxy_module.time = SimpleNamespace(monotonic=lambda: 1000.0)

        invalidate_cache()
        app = create_app(data / "animas", data / "shared")
        startup_progress.set_phase("ready", detail="test")
        app = ProxyHeadersMiddleware(app, trusted_hosts="127.0.0.1,::1")

        def proxy_request(url_path: str, xff: str) -> dict:
            if url_path.startswith("http://") or url_path.startswith("https://"):
                actual_url = url_path
            else:
                actual_url = f"http://127.0.0.1:{port}{url_path}"
            actual_target = f"/api/media/proxy?url={quote(actual_url, safe='')}"
            recorded_target = actual_target.replace(
                f"127.0.0.1%3A{port}", "127.0.0.1%3A<HTTP_PORT>"
            )
            return {"method": "GET", "target": recorded_target, "xff": xff}

        def upload_request(name: str, desc: dict) -> dict:
            return {
                "method": "POST",
                "target": f"/api/animas/{name}/assets/upload-fullbody",
                "xff": "203.0.113.40",
                "multipart": desc,
            }

        def remake_request(method: str, name: str, xff: str) -> dict:
            return {
                "method": method,
                "target": f"/api/animas/{name}/assets/remake-preview",
                "xff": xff,
            }

        boundary = "----animaworks-golden-boundary"
        upload_png = b"\x89PNG\r\n\x1a\n" + b"uploaded-png-data"
        upload_not_image = b"not-an-image-upload"
        preview_prepare = [
            prep_entry("animas/alice/assets/_preview_a.png", b"preview-a"),
            prep_entry("animas/alice/assets/_preview_b.png", b"preview-b"),
            prep_entry("animas/alice/assets/avatar_fullbody.png", b"current-body"),
            prep_entry("animas/alice/assets_backup_001/avatar_fullbody.png", b"old-body-1"),
            prep_entry("animas/alice/assets_backup_002/avatar_fullbody.png", b"old-body-2"),
            prep_entry("animas/alice/assets_backup_002/extra.txt", b"keep-extra"),
            prep_entry("animas/alice/assets_backup_002/_preview_old.png", b"old-preview"),
        ]
        delete_prepare = preview_prepare + [
            prep_entry("animas/alice/assets/drop_me.txt", b"drop"),
            prep_entry("animas/alice/assets/_preview_c.png", b"preview-c"),
        ]

        cases = [
            # ── media proxy ──────────────────────────────────────────────────────
            {
                "id": "proxy-ok-png",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/png", "203.0.113.21")],
            },
            {
                "id": "proxy-ok-jpeg",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/jpeg", "203.0.113.22")],
            },
            {
                "id": "proxy-redirect",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/redirect", "203.0.113.23")],
            },
            {
                "id": "proxy-redirect-loop",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/loop", "203.0.113.33")],
            },
            {
                "id": "proxy-redirect-nolocation",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/redirect-nolocation", "203.0.113.34")],
            },
            {
                "id": "proxy-redirect-private",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/redirect-private", "203.0.113.35")],
            },
            {
                "id": "proxy-redirect-disallowed",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/redirect-disallowed", "203.0.113.36")],
            },
            {
                "id": "proxy-invalid-host",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("https://", "203.0.113.37")],
            },
            {
                "id": "proxy-empty-url",
                "section": "proxy",
                "prepare": [],
                "requests": [
                    {"method": "GET", "target": "/api/media/proxy?url=", "xff": "203.0.113.38"}
                ],
            },
            {
                "id": "proxy-missing-url",
                "section": "proxy",
                "prepare": [],
                "requests": [
                    {"method": "GET", "target": "/api/media/proxy", "xff": "203.0.113.39"}
                ],
            },
            {
                "id": "proxy-non-image",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/nonimage", "203.0.113.24")],
            },
            {
                "id": "proxy-invalid-payload",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/badpayload", "203.0.113.25")],
            },
            {
                "id": "proxy-content-type-mismatch",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/mismatch", "203.0.113.26")],
            },
            {
                "id": "proxy-too-large",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/huge", "203.0.113.27")],
            },
            {
                "id": "proxy-disallowed-host",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("https://8.8.8.8/a.png", "203.0.113.28")],
            },
            {
                "id": "proxy-private-ip",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("https://10.0.0.1/a.png", "203.0.113.29")],
            },
            {
                "id": "proxy-bad-scheme",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("http://8.8.8.8/a.png", "203.0.113.30")],
            },
            {
                "id": "proxy-upstream-404",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/upstream404", "203.0.113.31")],
            },
            {
                "id": "proxy-timeout",
                "section": "proxy",
                "prepare": [],
                "requests": [proxy_request("/slow", "203.0.113.32")],
            },
            {
                "id": "proxy-rate-limit",
                "section": "proxy",
                "prepare": [],
                "requests": [
                    proxy_request("/png", "203.0.113.50"),
                    proxy_request("/png", "203.0.113.50"),
                    proxy_request("/png", "203.0.113.50"),
                ],
            },
            # ── upload ───────────────────────────────────────────────────────────
            {
                "id": "upload-ok",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "alice",
                        {
                            "boundary": boundary,
                            "include_file": True,
                            "filename": "upload.png",
                            "file_b64": b64(upload_png),
                            "file_content_type": "image/png",
                            "image_style": None,
                        },
                    )
                ],
            },
            {
                "id": "upload-ok-realistic",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "alice",
                        {
                            "boundary": boundary,
                            "include_file": True,
                            "filename": "upload.jpg",
                            "file_b64": b64(JPEG),
                            "file_content_type": "image/jpeg",
                            "image_style": "realistic",
                        },
                    )
                ],
            },
            {
                "id": "upload-not-image",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "alice",
                        {
                            "boundary": boundary,
                            "include_file": True,
                            "filename": "upload.txt",
                            "file_b64": b64(upload_not_image),
                            "file_content_type": "text/plain",
                            "image_style": None,
                        },
                    )
                ],
            },
            {
                "id": "upload-too-large",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "alice",
                        {
                            "boundary": boundary,
                            "include_file": True,
                            "filename": "large.png",
                            "file_size": 20 * 1024 * 1024 + 1,
                            "fill_byte": 120,
                            "file_content_type": "application/octet-stream",
                            "image_style": None,
                        },
                    )
                ],
            },
            {
                "id": "upload-no-field",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "alice",
                        {
                            "boundary": boundary,
                            "include_file": False,
                            "image_style": "anime",
                        },
                    )
                ],
            },
            {
                "id": "upload-unknown-anima",
                "section": "upload",
                "prepare": [],
                "requests": [
                    upload_request(
                        "ghost",
                        {
                            "boundary": boundary,
                            "include_file": True,
                            "filename": "upload.png",
                            "file_b64": b64(upload_png),
                            "file_content_type": "image/png",
                            "image_style": None,
                        },
                    )
                ],
            },
            # ── remake preview ───────────────────────────────────────────────────
            {
                "id": "remake-get-no-preview",
                "section": "remake",
                "prepare": [],
                "requests": [remake_request("GET", "alice", "203.0.113.60")],
            },
            {
                "id": "remake-get-with-preview",
                "section": "remake",
                "prepare": preview_prepare,
                "requests": [remake_request("GET", "alice", "203.0.113.61")],
            },
            {
                "id": "remake-delete-no-preview",
                "section": "remake",
                "prepare": [],
                "requests": [remake_request("DELETE", "bob", "203.0.113.62")],
            },
            {
                "id": "remake-delete-with-preview",
                "section": "remake",
                "prepare": delete_prepare,
                "requests": [remake_request("DELETE", "alice", "203.0.113.63")],
            },
        ]

        cases_out = []
        for case in cases:
            media_proxy_module._PROXY_RATE_LIMIT_BUCKETS.clear()
            invalidate_cache()
            cases_out.append(execute_case(app, case, data, port))

        OUT.mkdir(parents=True, exist_ok=True)
        (OUT / "golden.json").write_text(
            json.dumps(
                {
                    "fixture": "tests/fixtures/rt/web_assets_a2a",
                    "cases": cases_out,
                },
                ensure_ascii=False,
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        print(f"wrote {len(cases_out)} cases to {OUT / 'golden.json'}")
    finally:
        if server is not None:
            server.shutdown()
            server.server_close()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
