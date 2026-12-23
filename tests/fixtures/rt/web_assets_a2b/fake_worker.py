#!/usr/bin/env python3
"""Stdlib-only fake asset worker used by the Rust golden route test.

Matches the deterministic fake ImageGenPipeline in ``scripts/golden/web_assets_a2b.py``
without importing v1 or PIL. Each pipeline/prompt/slack call is appended to
``<this script>.calls.jsonl`` with the data directory normalized to ``<DATA>``.
"""
import base64
import json
import os
import sys
from pathlib import Path

PNG_BASE = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR42mM8IafBwMDAxMDAwMDAAAANcgESO67NxQAAAABJRU5ErkJggg=="
)
SLACK_AVATAR_BYTES = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAgAAAAIACAIAAAB7GkOtAAAFnElEQVR42u3VMQEAMAjAsDEh3PhXgSw88JJI6NPorAfAPV8CAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAMAAADAAAAwAAAMAAAA5AAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwAAAMAAADAAAAwAAAMADAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAAwDAAAAwAAAMAAADAMAAADAAAAwAAAMAwAAAMAAADAAAHYGQ4gFDqz/ffgAAAAASUVORK5CYII="
)
EXPRESSIONS = ["neutral", "smile", "laugh", "troubled", "surprised", "thinking", "embarrassed"]
ANIMATIONS = ["idle", "sitting", "waving", "talking"]
DATA = os.environ.get("ANIMAWORKS_DATA_DIR", "")
LOG_PATH = Path(__file__).resolve().with_name(Path(__file__).name + ".calls.jsonl")


def normalize(value):
    if isinstance(value, str):
        if value == DATA:
            return "<DATA>"
        prefix = DATA + os.sep
        if value.startswith(prefix):
            return "<DATA>" + value[len(DATA):]
        return value.replace(DATA, "<DATA>")
    if isinstance(value, list):
        return [normalize(item) for item in value]
    if isinstance(value, dict):
        return {key: normalize(item) for key, item in value.items()}
    return value


def log_call(step, anima_dir, options, image_config):
    record = {
        "step": step,
        "anima_dir": normalize(str(anima_dir)),
        "options": normalize(options or {}),
        "image_config": normalize(image_config),
    }
    with open(LOG_PATH, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n")


def is_realistic(image_config):
    if image_config is None:
        return True
    style = image_config.get("image_style", "realistic") if isinstance(image_config, dict) else "realistic"
    return style == "realistic"


def filename_for(key, realistic, expression=None):
    suffix = "_realistic" if realistic else ""
    if expression is not None:
        if expression == "neutral":
            return "avatar_bustup%s.png" % suffix
        return "avatar_bustup_%s%s.png" % (expression, suffix)
    if realistic and key in ("fullbody", "bustup", "icon"):
        return {
            "fullbody": "avatar_fullbody_realistic.png",
            "bustup": "avatar_bustup_realistic.png",
            "icon": "icon_realistic.png",
        }[key]
    return {
        "fullbody": "avatar_fullbody.png",
        "bustup": "avatar_bustup.png",
        "icon": "icon.png",
        "chibi": "avatar_chibi.png",
        "pixel": "pixel_sheet.png",
        "3d": "avatar_chibi.glb",
        "rigging": "avatar_chibi_rigged.glb",
    }[key]


def write_fake(assets_dir, anima_name, filename):
    assets_dir.mkdir(parents=True, exist_ok=True)
    path = assets_dir / filename
    marker = ("FAKE:%s/assets/%s" % (anima_name, filename)).encode("utf-8")
    path.write_bytes(PNG_BASE + marker)
    return path


def failure_text(anima_dir):
    marker = anima_dir / ".fake_fail"
    if marker.exists():
        return marker.read_text(encoding="utf-8").strip()
    return None


def pipeline_result(realistic, fullbody=None, bustup=None, bustup_expressions=None,
                    icon=None, chibi=None, model=None, rigged_model=None,
                    animations=None, pixel_sheet=None, errors=None):
    return {
        "fullbody": fullbody,
        "bustup": bustup,
        "bustup_expressions": bustup_expressions or {},
        "icon": icon,
        "chibi": chibi,
        "model": model,
        "rigged_model": rigged_model,
        "animations": animations or {},
        "pixel_sheet": pixel_sheet,
        "errors": errors or [],
        "skipped": [],
        "retry_after": None,
        "retryable": False,
    }


def handle(request):
    step = request.get("step")
    anima_dir = Path(request.get("anima_dir") or "")
    options = request.get("options") or {}
    image_config = request.get("image_config")
    assets_dir = anima_dir / "assets"
    anima_name = anima_dir.name

    if step == "low_vram":
        return {"ok": True, "result": {"low_vram": False}}
    if step == "import_as_is":
        return {"ok": True, "result": {"image_b64": options.get("image_b64", "")}}
    if step == "resize_vibe":
        image_b64 = options.get("image_b64", "")
        return {"ok": True, "result": {"image_b64": image_b64}}

    if step == "resolve_prompt":
        log_call("resolve_prompt", anima_dir, options, None)
        style = options.get("style", "anime")
        prompt = None
        if style == "realistic":
            primary = assets_dir / "prompt_realistic.txt"
            fallback = assets_dir / "prompt.txt"
        else:
            primary = assets_dir / "prompt.txt"
            fallback = assets_dir / "prompt_realistic.txt"
        if primary.is_file():
            text = primary.read_text(encoding="utf-8").strip()
            if text:
                prompt = text
        if prompt is None and fallback.is_file():
            text = fallback.read_text(encoding="utf-8").strip()
            if text:
                prompt = text
        return {"ok": True, "result": {"prompt": prompt}}

    if step == "extract_prompt":
        log_call("extract_prompt", anima_dir, options, None)
        return {"ok": True, "result": {"prompt": None}}

    if step == "update_slack_avatar":
        log_call("update_slack_avatar", anima_dir, options, None)
        name = options.get("name", anima_name)
        target_dir = Path(DATA) / "slack-avatars"
        target_dir.mkdir(parents=True, exist_ok=True)
        (target_dir / ("%s.png" % name)).write_bytes(SLACK_AVATAR_BYTES)
        return {"ok": True, "result": {"updated": True}}

    if step == "generate_expression":
        log_call("generate_expression", anima_dir, options, image_config)
        failure = failure_text(anima_dir)
        if failure is not None:
            assets_dir.mkdir(parents=True, exist_ok=True)
            return {"ok": True, "result": {"path": None}}
        realistic = is_realistic(image_config)
        expression = options.get("expression", "neutral")
        path = write_fake(assets_dir, anima_name, filename_for("bustup", realistic, expression))
        return {"ok": True, "result": {"path": str(path)}}

    if step in ("generate", "regenerate_step", "remake_preview", "remake_cascade"):
        log_call(step, anima_dir, options, image_config)
        failure = failure_text(anima_dir)
        if failure is not None:
            assets_dir.mkdir(parents=True, exist_ok=True)
            pipeline = pipeline_result(is_realistic(image_config), errors=[failure])
            return {
                "ok": True,
                "result": {"pipeline": pipeline, "progress": [], "fullbody_progress": []},
            }

        realistic = is_realistic(image_config)
        steps = options.get("steps")
        if steps is None:
            steps = (
                ["fullbody", "bustup", "icon", "pixel"]
                if realistic
                else ["fullbody", "bustup", "icon", "chibi", "pixel", "3d", "rigging", "animations"]
            )
        steps = list(steps)

        progress = []
        fullbody_progress = []
        if step == "remake_preview":
            fullbody_progress = [{"current": 0, "total": 1}, {"current": 1, "total": 1}]
        elif step == "remake_cascade":
            for item in steps:
                progress.append({"step": item, "status": "generating", "pct": 0})
                progress.append({"step": item, "status": "completed", "pct": 100})

        fullbody = None
        bustup = None
        bustup_expressions = {}
        icon = None
        chibi = None
        model = None
        rigged_model = None
        animations = {}
        pixel_sheet = None

        if "fullbody" in steps:
            fullbody = str(write_fake(assets_dir, anima_name, filename_for("fullbody", realistic)))
        else:
            existing = assets_dir / filename_for("fullbody", realistic)
            if existing.is_file():
                fullbody = str(existing)
        if "bustup" in steps:
            neutral = write_fake(
                assets_dir, anima_name, filename_for("bustup", realistic, "neutral")
            )
            bustup = str(neutral)
            bustup_expressions["neutral"] = str(neutral)
            for expression in EXPRESSIONS:
                if expression == "neutral":
                    continue
                path = write_fake(
                    assets_dir, anima_name, filename_for("bustup", realistic, expression)
                )
                bustup_expressions[expression] = str(path)
        if "icon" in steps:
            icon = str(write_fake(assets_dir, anima_name, filename_for("icon", realistic)))
        if "chibi" in steps:
            chibi = str(write_fake(assets_dir, anima_name, filename_for("chibi", realistic)))
        if "pixel" in steps:
            pixel_sheet = str(
                write_fake(assets_dir, anima_name, filename_for("pixel", realistic))
            )
        if "3d" in steps:
            model = str(write_fake(assets_dir, anima_name, filename_for("3d", realistic)))
        if "rigging" in steps:
            rigged_model = str(
                write_fake(assets_dir, anima_name, filename_for("rigging", realistic))
            )
        if "animations" in steps:
            for animation in ANIMATIONS:
                filename = "anim_%s.glb" % animation
                animations[animation] = str(write_fake(assets_dir, anima_name, filename))

        pipeline = pipeline_result(
            realistic,
            fullbody=fullbody,
            bustup=bustup,
            bustup_expressions=bustup_expressions,
            icon=icon,
            chibi=chibi,
            model=model,
            rigged_model=rigged_model,
            animations=animations,
            pixel_sheet=pixel_sheet,
        )
        return {
            "ok": True,
            "result": {
                "pipeline": pipeline,
                "progress": progress,
                "fullbody_progress": fullbody_progress,
            },
        }

    return {"ok": False, "error": "unknown fake worker step: %s" % step}


def main():
    try:
        raw = sys.stdin.read()
        request = json.loads(raw)
        reply = handle(request)
    except Exception as exc:  # pragma: no cover - defensive worker protocol
        reply = {"ok": False, "error": str(exc)}
    sys.stdout.write(json.dumps(reply, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
