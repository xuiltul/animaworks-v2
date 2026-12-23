#!/usr/bin/env python3
"""One-shot v1 ImageGenPipeline worker for the Rust asset-generation routes.

Reads one JSON request from stdin and writes one JSON result to stdout.

Request shape::

    {
      "step": "generate" | "generate_expression" | "regenerate_step" |
              "remake_preview" | "remake_cascade" |
              "resolve_prompt" | "extract_prompt" | "update_slack_avatar",
      "anima_dir": "/abs/path/to/DATA/animas/<name>",
      "options": {...},
      "image_config": {...} | null
    }

The v1 root is supplied through ``ANIMAWORKS_V1_DIR`` and put on ``sys.path``;
``ANIMAWORKS_DATA_DIR`` was set by the Rust runner to the server's DATA so v1
load_config/get_credential read the same config and vault as the server.
"""
from __future__ import annotations

import asyncio
import base64
import json
import os
import sys
from pathlib import Path


def _decode_bytes(value: str | None) -> bytes | None:
    if value is None:
        return None
    return base64.b64decode(value)


def _run_pipeline_step(step: str, anima_dir: Path, options: dict, config, pipeline_cls):
    if step == "generate_expression":
        pipeline = pipeline_cls(anima_dir, config=config)
        path = pipeline.generate_bustup_expression(
            reference_image=_decode_bytes(options.get("reference_image_b64")) or b"",
            expression=options["expression"],
            skip_existing=False,
        )
        return {"path": str(path) if path is not None else None}

    pipeline = pipeline_cls(anima_dir) if config is None else pipeline_cls(anima_dir, config=config)
    if step == "remake_preview":
        progress = []
        fullbody_progress = []

        def on_progress(step_name: str, status: str, pct: int) -> None:
            progress.append({"step": step_name, "status": status, "pct": pct})

        def on_fullbody(current: int, total: int) -> None:
            fullbody_progress.append({"current": current, "total": total})

        kwargs = {
            "prompt": options.get("prompt") or "",
            "negative_prompt": options.get("negative_prompt", ""),
            "skip_existing": bool(options.get("skip_existing", False)),
            "steps": options.get("steps"),
            "seed": options.get("seed"),
            "fullbody_step_callback": on_fullbody,
            "progress_callback": on_progress,
        }
        vibe = _decode_bytes(options.get("vibe_image_b64"))
        if vibe is not None:
            kwargs["vibe_image"] = vibe
        face = _decode_bytes(options.get("face_reference_image_b64"))
        if face is not None:
            kwargs["face_reference_image"] = face
        if options.get("vibe_strength") is not None:
            kwargs["vibe_strength"] = options["vibe_strength"]
        if options.get("vibe_info_extracted") is not None:
            kwargs["vibe_info_extracted"] = options["vibe_info_extracted"]
        if options.get("num_inference_steps") is not None:
            kwargs["num_inference_steps"] = options["num_inference_steps"]
    else:
        progress = []
        fullbody_progress = []

        def on_progress(step_name: str, status: str, pct: int) -> None:
            progress.append({"step": step_name, "status": status, "pct": pct})

        kwargs = {
            "prompt": options.get("prompt") or "",
            "negative_prompt": options.get("negative_prompt", ""),
            "skip_existing": bool(options.get("skip_existing", True)),
        }
        if options.get("steps") is not None:
            kwargs["steps"] = options["steps"]
        kwargs["progress_callback"] = on_progress
        if step == "remake_cascade":
            kwargs["progress_callback"] = on_progress

    result = pipeline.generate_all(**kwargs)
    return {
        "pipeline": result.to_dict(),
        "progress": progress,
        "fullbody_progress": fullbody_progress,
    }


def _handle(req: dict) -> dict:
    step = req["step"]
    anima_dir = Path(req["anima_dir"])
    options = req.get("options") or {}
    config_data = req.get("image_config")

    if step == "resolve_prompt":
        from core.anima.asset_reconciler import _resolve_prompt

        prompt = _resolve_prompt(anima_dir, style=options.get("style", "anime"))
        return {"prompt": prompt}

    if step == "extract_prompt":
        from core.anima.asset_reconciler import _extract_prompt

        prompt = asyncio.run(
            _extract_prompt(
                anima_dir,
                style=options.get("style", "anime"),
                synthesize=bool(options.get("synthesize", True)),
            )
        )
        return {"prompt": prompt}

    if step == "update_slack_avatar":
        from server.routes.assets import _update_slack_avatar

        updated = _update_slack_avatar(options["name"], Path(options["assets_dir"]))
        return {"updated": bool(updated)}

    if step == "low_vram":
        try:
            import torch as _torch

            if _torch.cuda.is_available():
                free_vram, _ = _torch.cuda.mem_get_info()
                return {"low_vram": free_vram < 7 * 1024**3}
        except Exception:
            pass
        return {"low_vram": False}

    if step in {"import_as_is", "resize_vibe"}:
        import io as _io

        from PIL import Image as _Img

        img = _Img.open(_io.BytesIO(base64.b64decode(options["image_b64"]))).convert("RGB")
        style = options.get("style", "anime")
        if step == "import_as_is":
            max_w, max_h = (512, 768) if style == "realistic" else (512, 512)
            img.thumbnail((max_w, max_h), _Img.LANCZOS)
        else:
            target_w, target_h = (512, 768) if style == "realistic" else (512, 512)
            img = img.resize((target_w, target_h), _Img.LANCZOS)
        buf = _io.BytesIO()
        img.save(buf, format="PNG", optimize=True)
        return {"image_b64": base64.b64encode(buf.getvalue()).decode("ascii")}

    from core.config.models import ImageGenConfig
    from core.integrations.image_gen import ImageGenPipeline

    config = ImageGenConfig.model_validate(config_data) if config_data is not None else None
    return _run_pipeline_step(step, anima_dir, options, config, ImageGenPipeline)


def main() -> None:
    out = sys.stdout
    payload: dict
    try:
        raw = sys.stdin.read()
        request = json.loads(raw)
        # v1 modules may write incidental text to stdout; keep the protocol clean.
        sys.stdout = sys.stderr
        result = _handle(request)
        payload = {"ok": True, "result": result}
    except Exception as exc:  # noqa: BLE001 - report any v1 failure to the Rust runner
        payload = {"ok": False, "error": str(exc)}
    finally:
        sys.stdout = out
    out.write(json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n")
    out.flush()


if __name__ == "__main__":
    main()
