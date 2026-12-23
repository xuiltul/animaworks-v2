#!/usr/bin/env python3
"""Generate v1 face-thumbnail fixtures for the W1d Rust port.

Usage:
    /Users/user/dev/animaworks/.venv/bin/python scripts/golden/face_thumbs.py \
        tests/fixtures/rt/face_thumbs

The target directory must be named ``face_thumbs``. Deterministic source PNGs
(mode P, RGBA and RGB at 64x80 and 300x400) and crop configs are drawn in a
resolved temporary directory, v1's ``_face_source``, ``_face_crop_config`` and
``_resolve_face_thumbnail`` are executed for each case, and the seed, v1 WebP
thumbnails and ``cases.json`` are written to the fixture directory.
"""
from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw


def fail(message: str) -> None:
    raise SystemExit(message)


if len(sys.argv) != 2:
    fail("usage: face_thumbs.py <fixture-dir>")

raw_fixture = Path(sys.argv[1])
if ".." in raw_fixture.parts:
    fail("fixture path must not contain '..'")
fixture = raw_fixture.resolve()
if fixture.name != "face_thumbs":
    fail("fixture directory must be named face_thumbs")
if fixture.exists() and not fixture.is_dir():
    fail("fixture path exists and is not a directory")

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

from server.routes.assets import (  # noqa: E402
    _face_crop_config,
    _face_source,
    _resolve_face_thumbnail,
)

VALID_CROP = {
    "anime": {"x": 0.2, "y": 0.05, "w": 0.6},
    "realistic": {"x": 0.3, "y": 0.1, "w": 0.55},
}
CLAMPED_CROP = {
    "anime": {"x": 0.85, "y": 0.3, "w": 0.7},
}
INVALID_CROP = {
    "anime": {"x": 1.2, "y": -0.1, "w": 0.7},
    "realistic": {"x": 0.3, "y": 0.1, "w": 0.0},
}


def draw_rgb(width: int, height: int, phase: int) -> Image.Image:
    gradient = Image.new("RGB", (width, height))
    pixels = gradient.load()
    for y in range(height):
        for x in range(width):
            r = min(255, 70 + x * 90 // max(1, width - 1) + phase * 5)
            g = min(255, 65 + y * 80 // max(1, height - 1) + phase * 3)
            b = min(255, 85 + (x + y) * 70 // max(1, width + height - 2) + phase * 4)
            pixels[x, y] = (r, g, b)
    scale = 4
    img = gradient.resize(
        (width * scale, height * scale), Image.Resampling.BICUBIC
    )
    draw = ImageDraw.Draw(img)
    w, h = img.size
    draw.rectangle(
        [w // 8, h // 8, w // 2, h // 2],
        fill=(min(255, 115 + phase * 4), 135 + phase * 2, 150),
    )
    draw.ellipse(
        [w // 2, h // 3, w * 7 // 8, h * 7 // 8],
        fill=(150, 130 + phase * 5, min(255, 170 + phase * 3)),
    )
    draw.line(
        [0, h - 1, w - 1, 0],
        fill=(120 + phase * 3, 155, 160),
        width=max(1, min(w, h) // 96),
    )
    return img.resize((width, height), Image.Resampling.LANCZOS)


def draw_rgba(width: int, height: int, phase: int) -> Image.Image:
    img = draw_rgb(width, height, phase).convert("RGBA")
    alpha = Image.new("L", (width, height))
    pixels = alpha.load()
    for y in range(height):
        for x in range(width):
            pixels[x, y] = min(
                255,
                185
                + x * 35 // max(1, width - 1)
                + y * 25 // max(1, height - 1)
                + phase * 2,
            )
    img.putalpha(alpha)
    return img


def draw_palette(width: int, height: int, phase: int) -> Image.Image:
    rgb = draw_rgb(width, height, phase)
    return rgb.quantize(colors=64, method=Image.Quantize.MEDIANCUT)


def save_source(path: Path, mode: str, width: int, height: int, phase: int) -> None:
    if mode == "RGB":
        draw_rgb(width, height, phase).save(path, format="PNG")
    elif mode == "RGBA":
        draw_rgba(width, height, phase).save(path, format="PNG")
    elif mode == "P":
        draw_palette(width, height, phase).save(path, format="PNG")
    else:
        fail(f"unsupported mode: {mode}")


def write_json(path: Path, data: object) -> None:
    path.write_text(
        json.dumps(data, indent=2, sort_keys=True, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )


work = Path(tempfile.mkdtemp(prefix="animaworks-face-thumbs-")).resolve()
try:
    seed_assets = work / "seed" / "assets"
    seed_assets.mkdir(parents=True)

    sources = [
        ("avatar_bustup.png", "RGB", 300, 400, 1),
        ("avatar_bustup_smile.png", "RGBA", 300, 400, 2),
        ("avatar_bustup_thinking.png", "P", 64, 80, 3),
        ("avatar_bustup_realistic.png", "RGBA", 300, 400, 4),
        ("icon.png", "RGB", 64, 80, 5),
    ]
    for filename, mode, width, height, phase in sources:
        save_source(seed_assets / filename, mode, width, height, phase)

    write_json(seed_assets / "face_crop.json", VALID_CROP)
    write_json(seed_assets / "face_crop_clamped.json", CLAMPED_CROP)
    write_json(seed_assets / "face_crop_invalid.json", INVALID_CROP)

    cases_spec = [
        ("neutral_default_s", "neutral", "anime", "S", None),
        ("neutral_default_m", "neutral", "anime", "M", None),
        ("emotion_smile_s", "smile", "anime", "S", "face_crop.json"),
        ("icon_fallback_m", "surprised", "anime", "M", None),
        ("realistic_style_m", "neutral", "realistic", "M", "face_crop.json"),
        ("invalid_crop_s", "neutral", "anime", "S", "face_crop_invalid.json"),
        ("clamped_x_m", "neutral", "anime", "M", "face_crop_clamped.json"),
        ("palette_source_s", "thinking", "anime", "S", None),
    ]

    fixture.mkdir(parents=True, exist_ok=True)
    fixture_seed = fixture / "seed" / "assets"
    fixture_thumbs = fixture / "thumbs"
    fixture_seed.mkdir(parents=True, exist_ok=True)
    fixture_thumbs.mkdir(parents=True, exist_ok=True)

    for path in sorted(seed_assets.iterdir()):
        (fixture_seed / path.name).write_bytes(path.read_bytes())

    cases = []
    for case_id, emotion, style, size, crop_source in cases_spec:
        case_assets = work / "cases" / case_id / "assets"
        case_assets.mkdir(parents=True)
        for path in sorted(seed_assets.iterdir()):
            if path.name.endswith(".png"):
                (case_assets / path.name).write_bytes(path.read_bytes())
        if crop_source is not None:
            (case_assets / "face_crop.json").write_bytes(
                (seed_assets / crop_source).read_bytes()
            )

        source = _face_source(case_assets, emotion, style)
        if source is None:
            fail(f"no source for {case_id}")
        crop_x, crop_y, crop_w = _face_crop_config(case_assets, style)
        with Image.open(source) as original:
            width, height = original.size
        if source.name.startswith("avatar_bustup"):
            side = max(1, min(round(crop_w * width), width, height))
            left = max(0, min(round(crop_x * width), width - side))
            top = max(0, min(round(crop_y * height), height - side))
        else:
            side = min(width, height)
            left = (width - side) // 2
            top = (height - side) // 2

        thumb = _resolve_face_thumbnail(source, case_assets, emotion, style, size)
        if not thumb.is_file():
            fail(f"v1 did not create a thumbnail for {case_id}")
        with Image.open(thumb) as thumb_image:
            output_size = [thumb_image.width, thumb_image.height]

        thumb_rel = f"thumbs/{case_id}.webp"
        (fixture / thumb_rel).write_bytes(thumb.read_bytes())
        cases.append(
            {
                "id": case_id,
                "emotion": emotion,
                "style": style,
                "size": size,
                "crop_source": crop_source,
                "source": source.name,
                "crop_config": [crop_x, crop_y, crop_w],
                "box": {"left": left, "top": top, "side": side},
                "output_size": output_size,
                "thumb": thumb_rel,
            }
        )

    write_json(fixture / "cases.json", {"cases": cases})
finally:
    shutil.rmtree(work)

print(f"wrote {len(cases)} cases to {fixture}")
