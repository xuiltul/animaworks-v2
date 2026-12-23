#!/usr/bin/env python3
"""Generate normalized v1 golden responses for the asset-generation routes.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
      scripts/golden/web_assets_a2b.py tests/fixtures/rt/web_assets_a2b

Every case starts from a fresh copy of the committed seed DATA. The fake
``ImageGenPipeline`` is deterministic and talks to no real provider. The script
never writes HOME, sets ``ANIMAWORKS_DATA_DIR`` to its own temporary DATA before
importing v1 core, and cleans up its temporary tree in ``finally``.
"""
from __future__ import annotations

import asyncio
import base64
import json
import os
import re
import shutil
import sys
import tempfile
from datetime import datetime
from pathlib import Path

sys.dont_write_bytecode = True

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))

if len(sys.argv) != 2:
    raise SystemExit("usage: web_assets_a2b.py <fixture-dir>")
OUT = Path(sys.argv[1]).resolve()
if OUT.name != "web_assets_a2b":
    raise SystemExit(f"fixture directory must be named 'web_assets_a2b': {OUT}")
SEED = OUT / "seed"
if not (SEED / "data").is_dir():
    raise SystemExit(f"missing seed data: {SEED / 'data'}")

PNG_BASE = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR42mM8IafBwMDAxMDAwMDAAAANcgESO67NxQAAAABJRU5ErkJggg=="
)
SLACK_AVATAR_BYTES = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAgAAAAIACAIAAAB7GkOtAAAFnElEQVR42u3VMQEAMAjAsDEh3PhXgSw88JJI6NPorAfAPV8CAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAMAAADAAAAwAAAMAAAA5AAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAAAAwAAAMADAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAHYGQ4gFDqz/ffgAAAAASUVORK5CYII="
)
FAKE_FAIL_TEXT = "fake step failure"
ANIMATIONS = ["idle", "sitting", "waving", "talking"]
EXPRESSIONS = ["neutral", "smile", "laugh", "troubled", "surprised", "thinking", "embarrassed"]
IMPORTANT_HEADERS = ["content-type", "retry-after"]

CURRENT_DATA: Path | None = None
CURRENT_KIND = ""
CURRENT_CALLS: list[dict] = []
CURRENT_EVENTS: list[dict] = []
_ORIGINAL_RESOLVE = None
_ORIGINAL_EXTRACT = None


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def prep_entry(rel: str, data: bytes) -> dict:
    return {"path": rel, "body_b64": b64(data)}


def request(method: str, target: str, payload=None) -> dict:
    if payload is None:
        data = b""
    else:
        data = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    return {
        "method": method,
        "target": target,
        "body_b64": b64(data),
        "content_type": "application/json",
    }


def normalize_path_string(value: str) -> str:
    if not value or CURRENT_DATA is None:
        return value
    prefix = str(CURRENT_DATA)
    if value == prefix:
        return "<DATA>"
    if value.startswith(prefix + os.sep):
        return "<DATA>" + value[len(prefix):]
    return value.replace(prefix, "<DATA>")


def normalize_value(value):
    if isinstance(value, str):
        return normalize_path_string(value)
    if isinstance(value, list):
        return [normalize_value(item) for item in value]
    if isinstance(value, dict):
        return {key: normalize_value(item) for key, item in value.items()}
    return value


def normalize_event(event: dict) -> dict:
    normalized = normalize_value(event)
    text = json.dumps(normalized, ensure_ascii=False, separators=(",", ":"))
    text = re.sub(r"\?v=\d+", "?v=<TS>", text)
    return json.loads(text)


def record_call(step: str, anima_dir: Path, options: dict, image_config) -> None:
    CURRENT_CALLS.append(
        {
            "step": step,
            "anima_dir": normalize_path_string(str(anima_dir)),
            "options": normalize_value(options),
            "image_config": normalize_value(image_config),
        }
    )


class FakeImageGenPipeline:
    """Deterministic stand-in matching ``tests/fixtures/rt/web_assets_a2b/fake_worker.py``."""

    def __init__(self, anima_dir: Path, config=None) -> None:
        self._anima_dir = Path(anima_dir)
        self._assets_dir = self._anima_dir / "assets"
        self._record_config = config.model_dump(mode="json") if config is not None else None
        style = config.image_style if config is not None else "realistic"
        self._is_realistic = style == "realistic"

    def _filename(self, key: str, expression: str | None = None) -> str:
        if expression is not None:
            suffix = "_realistic" if self._is_realistic else ""
            if expression == "neutral":
                return f"avatar_bustup{suffix}.png"
            return f"avatar_bustup_{expression}{suffix}.png"
        if self._is_realistic:
            realistic = {
                "fullbody": "avatar_fullbody_realistic.png",
                "bustup": "avatar_bustup_realistic.png",
                "icon": "icon_realistic.png",
            }
            if key in realistic:
                return realistic[key]
        anime = {
            "fullbody": "avatar_fullbody.png",
            "bustup": "avatar_bustup.png",
            "icon": "icon.png",
            "chibi": "avatar_chibi.png",
            "pixel": "pixel_sheet.png",
            "3d": "avatar_chibi.glb",
            "rigging": "avatar_chibi_rigged.glb",
        }
        return anime[key]

    def _write(self, filename: str) -> Path:
        self._assets_dir.mkdir(parents=True, exist_ok=True)
        path = self._assets_dir / filename
        marker = f"FAKE:{self._anima_dir.name}/assets/{filename}".encode("utf-8")
        path.write_bytes(PNG_BASE + marker)
        return path

    def _failure_text(self) -> str | None:
        marker = self._anima_dir / ".fake_fail"
        if marker.exists():
            return marker.read_text(encoding="utf-8").strip()
        return None

    def generate_bustup_expression(
        self,
        reference_image: bytes | None = None,
        expression: str = "neutral",
        skip_existing: bool = False,
        is_from_fullbody: bool = False,
        **kwargs,
    ):
        record_call(
            "generate_expression",
            self._anima_dir,
            {
                "expression": expression,
                "reference_image_b64": b64(reference_image or b""),
            },
            self._record_config,
        )
        failure = self._failure_text()
        if failure is not None:
            self._assets_dir.mkdir(parents=True, exist_ok=True)
            return None
        return self._write(self._filename("bustup", expression))

    def generate_all(self, **kwargs):
        from core.integrations._image_pipeline import PipelineResult

        kind = CURRENT_KIND
        options: dict = {}
        if kind == "remake_preview":
            options["prompt"] = kwargs.get("prompt")
            options["negative_prompt"] = kwargs.get("negative_prompt", "")
            options["skip_existing"] = kwargs.get("skip_existing", False)
            options["steps"] = kwargs.get("steps")
            options["seed"] = kwargs.get("seed")
            vibe = kwargs.get("vibe_image")
            face = kwargs.get("face_reference_image")
            if vibe is not None:
                options["vibe_image_b64"] = b64(vibe)
            if face is not None:
                options["face_reference_image_b64"] = b64(face)
            if vibe is not None or face is not None:
                options["vibe_strength"] = kwargs.get("vibe_strength")
                options["vibe_info_extracted"] = kwargs.get("vibe_info_extracted")
            options["num_inference_steps"] = kwargs.get("num_inference_steps")
        else:
            options["prompt"] = kwargs.get("prompt")
            options["negative_prompt"] = kwargs.get("negative_prompt", "")
            options["skip_existing"] = kwargs.get("skip_existing", True)
            options["steps"] = kwargs.get("steps")

        record_call(kind, self._anima_dir, options, self._record_config)
        failure = self._failure_text()
        if failure is not None:
            self._assets_dir.mkdir(parents=True, exist_ok=True)
            return PipelineResult(errors=[failure])

        steps = options["steps"]
        if steps is None:
            steps = (
                ["fullbody", "bustup", "icon", "pixel"]
                if self._is_realistic
                else ["fullbody", "bustup", "icon", "chibi", "pixel", "3d", "rigging", "animations"]
            )
        steps = list(steps)

        if kind == "remake_preview":
            callback = kwargs.get("fullbody_step_callback")
            if callback is not None:
                callback(0, 1)
                callback(1, 1)
        elif kind == "remake_cascade":
            callback = kwargs.get("progress_callback")
            if callback is not None:
                for step in steps:
                    callback(step, "generating", 0)
                    callback(step, "completed", 100)

        result = PipelineResult()
        if "fullbody" in steps:
            result.fullbody_path = self._write(self._filename("fullbody"))
        elif (self._assets_dir / self._filename("fullbody")).exists():
            result.fullbody_path = self._assets_dir / self._filename("fullbody")
        if "bustup" in steps:
            neutral = self._write(self._filename("bustup", "neutral"))
            result.bustup_paths["neutral"] = neutral
            result.bustup_path = neutral
            for expr in EXPRESSIONS:
                if expr == "neutral":
                    continue
                result.bustup_paths[expr] = self._write(self._filename("bustup", expr))
        if "icon" in steps:
            result.icon_path = self._write(self._filename("icon"))
        if "chibi" in steps:
            result.chibi_path = self._write(self._filename("chibi"))
        if "pixel" in steps:
            result.pixel_sheet_path = self._write(self._filename("pixel"))
        if "3d" in steps:
            result.model_path = self._write(self._filename("3d"))
        if "rigging" in steps:
            result.rigged_model_path = self._write(self._filename("rigging"))
        if "animations" in steps:
            for anim in ANIMATIONS:
                filename = f"anim_{anim}.glb"
                result.animation_paths[anim] = self._write(filename)
        return result


def call_asgi(app, method: str, target: str, body: bytes, content_type: str = "application/json"):
    path_part, _, query = target.partition("?")
    decoded_path = path_part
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
            (b"host", b"127.0.0.1:18500"),
            (b"user-agent", b"testclient"),
            (b"accept", b"*/*"),
        ]
        + [(b"content-type", content_type.encode("latin-1"))],
        "server": ("127.0.0.1", 18500),
        "client": ("127.0.0.1", 50000),
        "state": {},
    }
    return scope, receive, send, messages


class Recorder:
    def __init__(self) -> None:
        self.frames: list[dict] = []

    async def broadcast(self, frame: dict) -> None:
        self.frames.append(json.loads(json.dumps(frame)))


def route_kind(target: str) -> str:
    if target.endswith("/assets/generate"):
        return "generate"
    if target.endswith("/assets/generate-expression"):
        return "generate_expression"
    if target.endswith("/assets/regenerate-step"):
        return "regenerate_step"
    if target.endswith("/assets/remake-preview"):
        return "remake_preview"
    if target.endswith("/assets/remake-confirm"):
        return "remake_cascade"
    return ""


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


def slack_avatars(data: Path) -> dict[str, str]:
    base = data.resolve()
    result: dict[str, str] = {}
    directory = base / "slack-avatars"
    if directory.is_dir():
        for path in sorted(directory.iterdir()):
            if path.is_file():
                result[str(path.relative_to(base))] = b64(path.read_bytes())
    return result


def main() -> None:
    global CURRENT_DATA, CURRENT_KIND, _ORIGINAL_RESOLVE, _ORIGINAL_EXTRACT

    work = Path(tempfile.mkdtemp(prefix="animaworks-web-assets-a2b-golden-")).resolve()
    data = work / "data"
    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    try:
        shutil.copytree(SEED / "data", data)
        (data / "shared").mkdir(parents=True, exist_ok=True)
        CURRENT_DATA = data
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

        if str(V1_ROOT) not in sys.path:
            sys.path.insert(0, str(V1_ROOT))

        from core.config.io import invalidate_cache  # noqa: E402
        from core.infra import startup_progress  # noqa: E402
        from core.integrations import image_gen as image_gen_module  # noqa: E402
        from core import time_utils  # noqa: E402
        from core.anima import asset_reconciler  # noqa: E402
        from core.platform import tasks as tasks_module  # noqa: E402
        from server.app import create_app  # noqa: E402
        from server.routes import assets as assets_routes  # noqa: E402

        _ORIGINAL_RESOLVE = asset_reconciler._resolve_prompt
        _ORIGINAL_EXTRACT = asset_reconciler._extract_prompt

        def fake_resolve_prompt(anima_dir, style="anime", **kwargs):
            record_call("resolve_prompt", Path(anima_dir), {"style": style}, None)
            return _ORIGINAL_RESOLVE(anima_dir, style=style)

        async def fake_extract_prompt(anima_dir, style="anime", synthesize=False, **kwargs):
            record_call(
                "extract_prompt",
                Path(anima_dir),
                {"style": style, "synthesize": bool(synthesize)},
                None,
            )
            return await _ORIGINAL_EXTRACT(anima_dir, style=style, synthesize=synthesize)

        def fake_update_slack_avatar(name: str, assets_dir: Path) -> bool:
            assets_path = Path(assets_dir)
            record_call(
                "update_slack_avatar",
                assets_path.parent,
                {"name": name, "assets_dir": str(assets_path)},
                None,
            )
            target_dir = CURRENT_DATA / "slack-avatars"
            target_dir.mkdir(parents=True, exist_ok=True)
            (target_dir / f"{name}.png").write_bytes(SLACK_AVATAR_BYTES)
            return True

        asset_reconciler._resolve_prompt = fake_resolve_prompt
        asset_reconciler._extract_prompt = fake_extract_prompt
        assets_routes._update_slack_avatar = fake_update_slack_avatar
        image_gen_module.ImageGenPipeline = FakeImageGenPipeline
        time_utils.now_local = lambda: datetime(2026, 12, 20, 12, 0, 0)
        tasks_module._background_tasks.clear()

        invalidate_cache()
        app = create_app(data / "animas", data / "shared")
        startup_progress.set_phase("ready", detail="test")
        recorder = Recorder()
        app.state.ws_manager = recorder

        async def drain_tasks():
            while True:
                pending = [task for task in tasks_module._background_tasks if not task.done()]
                if not pending:
                    break
                await asyncio.gather(*pending, return_exceptions=True)
            for _ in range(3):
                await asyncio.sleep(0)

        def execute_request(req: dict):
            global CURRENT_KIND
            body = base64.b64decode(req["body_b64"]) if req.get("body_b64") else b""
            content_type = req.get("content_type", "application/json")
            scope, receive, send, messages = call_asgi(
                app, req["method"], req["target"], body, content_type
            )

            async def run_request():
                await app(scope, receive, send)
                await drain_tasks()

            CURRENT_KIND = route_kind(req["target"])
            recorder.frames.clear()
            CURRENT_CALLS.clear()
            loop.run_until_complete(run_request())
            start = next(m for m in messages if m["type"] == "http.response.start")
            response_headers: dict[str, str] = {}
            for key, value in start.get("headers", []):
                response_headers[key.decode("latin-1").lower()] = value.decode("latin-1")
            response_body = b"".join(
                m.get("body", b"") for m in messages if m["type"] == "http.response.body"
            )
            data_prefix = str(data).encode("utf-8")
            normalized_body = response_body.replace(data_prefix, b"<DATA>")
            normalized_body = re.sub(rb"\?v=\d+", b"?v=<TS>", normalized_body)
            normalized_headers = {
                key: response_headers[key].replace(str(data), "<DATA>")
                for key in IMPORTANT_HEADERS
                if key in response_headers
            }
            events = [normalize_event(frame) for frame in recorder.frames]
            calls = normalize_value(list(CURRENT_CALLS))
            return {
                "status": start["status"],
                "headers": normalized_headers,
                "body_b64": b64(normalized_body),
                "events": events,
                "worker_calls": calls,
            }

        def execute_case(case: dict) -> dict:
            if data.exists():
                shutil.rmtree(data)
            shutil.copytree(SEED / "data", data)
            (data / "shared").mkdir(parents=True, exist_ok=True)
            slack_dir = data / "slack-avatars"
            if slack_dir.exists():
                shutil.rmtree(slack_dir)
            for item in case["prepare"]:
                path = data / item["path"]
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(base64.b64decode(item["body_b64"]))
            tasks_module._background_tasks.clear()
            invalidate_cache()

            responses = [execute_request(req) for req in case["requests"]]
            dirs, files = tree(data)
            return {
                "id": case["id"],
                "section": case["section"],
                "prepare": case["prepare"],
                "requests": case["requests"],
                "responses": responses,
                "dirs": dirs,
                "files": files,
                "slack_avatars": slack_avatars(data),
            }

        real_prompt = b"fixture realistic prompt\n"
        cascade_prompt = b"fixture cascade prompt\n"
        anime_prompt = b"fixture fallback anime prompt\n"
        original_body = b"fixture original realistic fullbody"
        anime_body = b"fixture anime fullbody"
        preview_body = b"fixture fullbody preview"
        fake_fail_prepare = prep_entry("animas/alice/.fake_fail", FAKE_FAIL_TEXT.encode("utf-8"))
        realistic_assets_prepare = [
            prep_entry("animas/alice/assets/avatar_fullbody_realistic.png", original_body),
        ]
        preview_confirm_prepare = [
            prep_entry("animas/alice/assets/avatar_fullbody_realistic.png", original_body),
            prep_entry("animas/alice/assets/prompt_realistic.txt", cascade_prompt),
        ]
        backup_prepare = [
            prep_entry(
                "animas/alice/assets_backup_20261220_120000/avatar_fullbody_realistic.png",
                b"old-realistic-body",
            )
        ]
        confirm_fullbody_prepare = [
            prep_entry("animas/alice/assets/avatar_fullbody_realistic.png", preview_body),
            prep_entry("animas/alice/assets/prompt_realistic.txt", cascade_prompt),
            prep_entry(
                "animas/alice/assets_backup_20261220_120000/avatar_fullbody_realistic.png",
                b"old-realistic-body",
            ),
        ]
        confirm_failure_prepare = confirm_fullbody_prepare + [fake_fail_prepare]

        cases = [
            # ── generate ────────────────────────────────────────────────────────
            {
                "id": "generate-ok",
                "section": "generate",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate",
                        {
                            "prompt": "fixture generate prompt",
                            "steps": ["fullbody", "icon"],
                            "skip_existing": False,
                        },
                    )
                ],
            },
            {
                "id": "generate-validation",
                "section": "generate",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate",
                        {"prompt": 1, "steps": [1], "skip_existing": "maybe"},
                    )
                ],
            },
            {
                "id": "generate-empty-prompt",
                "section": "generate",
                "prepare": [],
                "requests": [
                    request("POST", "/api/animas/alice/assets/generate", {"prompt": ""})
                ],
            },
            {
                "id": "generate-unknown",
                "section": "generate",
                "prepare": [],
                "requests": [
                    request("POST", "/api/animas/nobody/assets/generate", {"prompt": "x"})
                ],
            },
            {
                "id": "generate-step-failure",
                "section": "generate",
                "prepare": [fake_fail_prepare],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate",
                        {"prompt": "fixture fail prompt", "steps": ["fullbody"]},
                    )
                ],
            },
            # ── generate-expression ─────────────────────────────────────────────
            {
                "id": "expression-ok",
                "section": "generate-expression",
                "prepare": [
                    prep_entry("animas/alice/assets/avatar_fullbody.png", anime_body)
                ],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate-expression",
                        {"expression": "smile"},
                    )
                ],
            },
            {
                "id": "expression-validation",
                "section": "generate-expression",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate-expression",
                        {"expression": "happiness"},
                    )
                ],
            },
            {
                "id": "expression-missing-reference",
                "section": "generate-expression",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate-expression",
                        {"expression": "smile"},
                    )
                ],
            },
            {
                "id": "expression-unknown",
                "section": "generate-expression",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/nobody/assets/generate-expression",
                        {"expression": "smile"},
                    )
                ],
            },
            {
                "id": "expression-step-failure",
                "section": "generate-expression",
                "prepare": realistic_assets_prepare + [fake_fail_prepare],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/generate-expression",
                        {"expression": "smile", "image_style": "realistic"},
                    )
                ],
            },
            # ── regenerate-step ─────────────────────────────────────────────────
            {
                "id": "regenerate-ok-bustup",
                "section": "regenerate-step",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/regenerate-step",
                        {
                            "step": "bustup",
                            "prompt": "fixture regen prompt",
                            "negative_prompt": "neg",
                        },
                    )
                ],
            },
            {
                "id": "regenerate-ok-fullbody-resolve",
                "section": "regenerate-step",
                "prepare": [
                    prep_entry("animas/alice/assets/prompt_realistic.txt", anime_prompt)
                ],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/regenerate-step",
                        {"step": "fullbody"},
                    )
                ],
            },
            {
                "id": "regenerate-validation",
                "section": "regenerate-step",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/regenerate-step",
                        {"step": "hair"},
                    )
                ],
            },
            {
                "id": "regenerate-missing-prompt",
                "section": "regenerate-step",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/regenerate-step",
                        {"step": "fullbody"},
                    )
                ],
            },
            {
                "id": "regenerate-unknown",
                "section": "regenerate-step",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/nobody/assets/regenerate-step",
                        {"step": "fullbody", "prompt": "x"},
                    )
                ],
            },
            {
                "id": "regenerate-step-failure",
                "section": "regenerate-step",
                "prepare": [fake_fail_prepare],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/regenerate-step",
                        {"step": "fullbody", "prompt": "fixture fail prompt"},
                    )
                ],
            },
            # ── remake-preview ──────────────────────────────────────────────────
            {
                "id": "preview-ok-default-fallback",
                "section": "remake-preview",
                "prepare": realistic_assets_prepare,
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-preview",
                        {},
                    )
                ],
            },
            {
                "id": "preview-ok-confirm-cascade",
                "section": "remake-preview",
                "prepare": preview_confirm_prepare,
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-preview",
                        {
                            "prompt": "fixture preview prompt",
                            "image_style": "realistic",
                            "seed": 42,
                            "num_inference_steps": 12,
                        },
                    ),
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {
                            "backup_id": "assets_backup_20261220_120000",
                            "image_style": "realistic",
                            "preview_file": "_preview_001_realistic.png",
                        },
                    ),
                ],
            },
            {
                "id": "preview-validation",
                "section": "remake-preview",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-preview",
                        {
                            "vibe_strength": 1.5,
                            "backup_id": "x",
                            "face_reference_url": "http://example.com/a.png",
                            "num_inference_steps": "x",
                        },
                    )
                ],
            },
            {
                "id": "preview-unknown",
                "section": "remake-preview",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/nobody/assets/remake-preview",
                        {"prompt": "x"},
                    )
                ],
            },
            {
                "id": "preview-missing-backup",
                "section": "remake-preview",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-preview",
                        {
                            "prompt": "x",
                            "backup_id": "assets_backup_20261220_120001",
                        },
                    )
                ],
            },
            {
                "id": "preview-step-failure",
                "section": "remake-preview",
                "prepare": realistic_assets_prepare + [fake_fail_prepare],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-preview",
                        {
                            "prompt": "fixture fail prompt",
                            "image_style": "realistic",
                            "num_inference_steps": 200,
                        },
                    )
                ],
            },
            # ── remake-confirm ──────────────────────────────────────────────────
            {
                "id": "confirm-without-preview",
                "section": "remake-confirm",
                "prepare": backup_prepare,
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {
                            "backup_id": "assets_backup_20261220_120000",
                            "image_style": "realistic",
                        },
                    )
                ],
            },
            {
                "id": "confirm-fullbody-only",
                "section": "remake-confirm",
                "prepare": confirm_fullbody_prepare,
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {
                            "backup_id": "assets_backup_20261220_120000",
                            "image_style": "realistic",
                            "fullbody_only": True,
                        },
                    )
                ],
            },
            {
                "id": "confirm-validation-missing",
                "section": "remake-confirm",
                "prepare": [],
                "requests": [
                    request("POST", "/api/animas/alice/assets/remake-confirm", {})
                ],
            },
            {
                "id": "confirm-validation-invalid-backup",
                "section": "remake-confirm",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {"backup_id": "bad"},
                    )
                ],
            },
            {
                "id": "confirm-unknown",
                "section": "remake-confirm",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/nobody/assets/remake-confirm",
                        {"backup_id": "assets_backup_20261220_120000"},
                    )
                ],
            },
            {
                "id": "confirm-backup-not-found",
                "section": "remake-confirm",
                "prepare": [],
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {"backup_id": "assets_backup_20261220_120000"},
                    )
                ],
            },
            {
                "id": "confirm-step-failure",
                "section": "remake-confirm",
                "prepare": confirm_failure_prepare,
                "requests": [
                    request(
                        "POST",
                        "/api/animas/alice/assets/remake-confirm",
                        {
                            "backup_id": "assets_backup_20261220_120000",
                            "image_style": "realistic",
                        },
                    )
                ],
            },
        ]

        output_cases = [execute_case(case) for case in cases]
        OUT.mkdir(parents=True, exist_ok=True)
        OUT.joinpath("golden.json").write_text(
            json.dumps(
                {"fixture": "web_assets_a2b", "cases": output_cases},
                ensure_ascii=False,
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
    finally:
        for task in list(tasks_module._background_tasks if "tasks_module" in locals() else []):
            if not task.done():
                task.cancel()
        loop.close()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
