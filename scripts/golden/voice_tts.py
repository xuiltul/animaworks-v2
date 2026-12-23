#!/usr/bin/env python3
"""Generate VO1 voice TTS/text-helper golden fixtures from v1.

Usage:
    PYTHONDONTWRITEBYTECODE=1 /Users/user/dev/animaworks/.venv/bin/python \
        scripts/golden/voice_tts.py tests/fixtures/rt/voice_tts

Runs v1 providers against a local fake HTTP server.  No real TTS service is
contacted; the data dir, vault, config.json, and anima status files live in a
temporary work directory removed in ``finally``.  Transport headers that vary
between HTTP clients (host/content-length/connection/accept-encoding/user-agent)
are omitted from recorded headers; API key headers are recorded as sent (they
are fixed test values).  Fake server origins in v1 error text are normalized to
``http://voice-tts.test`` so fixtures are byte-identical across runs and HOMEs.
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
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

V1_ROOT = Path(os.environ.get("ANIMAWORKS_V1_ROOT", "/Users/user/dev/animaworks"))
NORMALIZED_ORIGIN = "http://voice-tts.test"
TEMP_ROOT = Path(tempfile.mkdtemp(prefix="voice-tts-golden-"))
WORK_DATA = TEMP_ROOT / "data"
ANIMAS_DIR = WORK_DATA / "animas"
os.environ["ANIMAWORKS_DATA_DIR"] = str(WORK_DATA)
os.environ.pop("ANIMAWORKS_ABCONFIG_PATH", None)
for _env_name in ("GEMINI_API_KEY", "ELEVENLABS_API_KEY", "GOLDEN_MISSING_ENV"):
    os.environ.pop(_env_name, None)

sys.path.insert(0, str(V1_ROOT))

from core.config.io import invalidate_cache  # noqa: E402
from core.config.schemas import (  # noqa: E402
    ElevenLabsVoiceConfig,
    GeminiTTSVoiceConfig,
    IrodoriConfig,
    SileroConfig,
    StyleBertVits2Config,
    VoiceConfig,
    VoicevoxConfig,
)
from core.config.vault import VaultManager, invalidate_vault_cache  # noqa: E402
from core.voice import emotion_style, sentence_splitter, tts_elevenlabs, tts_gemini  # noqa: E402
from core.voice.tts_base import TTSConfig, TTSSynthesisError  # noqa: E402
from core.voice.tts_elevenlabs import ElevenLabsTTS  # noqa: E402
from core.voice.tts_factory import create_tts_provider  # noqa: E402
from core.voice.tts_gemini import GeminiTTS  # noqa: E402
from core.voice.tts_irodori import IrodoriTTS  # noqa: E402
from core.voice.tts_sbv2 import StyleBertVits2TTS  # noqa: E402
from core.voice.tts_silero import SileroTTS  # noqa: E402
from core.voice.tts_voicevox import VoicevoxTTS  # noqa: E402
from core.voice.voice_config import (  # noqa: E402
    load_per_anima_voice,
    load_per_anima_voice_front,
)

VAULT_GEMINI_KEY = "golden-gemini-vault-key"
ENV_GEMINI_KEY = "golden-gemini-env-key"
ENV_ELEVEN_KEY = "golden-eleven-env-key"
CONFIG_ELEVEN_KEY = "golden-eleven-config-key"
PROVIDER_CLASSES = {
    "voicevox": VoicevoxTTS,
    "gemini": GeminiTTS,
    "elevenlabs": ElevenLabsTTS,
    "style_bert_vits2": StyleBertVits2TTS,
    "silero": SileroTTS,
    "irodori": IrodoriTTS,
}
PROVIDER_BASE_SUFFIX = {
    "gemini": "/v1beta",
    "elevenlabs": "/v1",
}
VOLATILE_HEADERS = {
    "host",
    "content-length",
    "connection",
    "accept-encoding",
    "user-agent",
}


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode("ascii")


def pattern_bytes(seed: str, length: int) -> bytes:
    encoded = seed.encode("utf-8")
    return bytes((encoded[i % len(encoded)] + i * 7 + 1) % 256 for i in range(length))


def pcm_bytes(seed: str, length: int) -> bytes:
    return pattern_bytes(seed, length)


def wav_bytes(pcm: bytes, rate: int) -> bytes:
    """Build the same 44-byte PCM16 mono WAV header Python's wave writes."""
    data_len = len(pcm)
    return (
        b"RIFF"
        + (36 + data_len).to_bytes(4, "little")
        + b"WAVE"
        + b"fmt "
        + (16).to_bytes(4, "little")
        + (1).to_bytes(2, "little")
        + (1).to_bytes(2, "little")
        + rate.to_bytes(4, "little")
        + (rate * 2).to_bytes(4, "little")
        + (2).to_bytes(2, "little")
        + (16).to_bytes(2, "little")
        + b"data"
        + data_len.to_bytes(4, "little")
        + pcm
    )


class FakeState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.requests: list[dict] = []
        self.responses: list[dict] = []

    def reset(self, responses: list[dict]) -> None:
        with self.lock:
            self.requests = []
            self.responses = [dict(item) for item in responses]

    def take(self) -> dict:
        with self.lock:
            if not self.responses:
                return {"status": 500, "body_b64": b64(b"fake server: no response queued")}
            return self.responses.pop(0)


STATE = FakeState()


class FakeHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args) -> None:  # noqa: A002
        pass

    def _handle(self) -> None:
        length = int(self.headers.get("Content-Length", "0") or "0")
        body = self.rfile.read(length) if length > 0 else b""
        raw_headers: dict[str, str] = {}
        for key, value in self.headers.items():
            lower = key.lower()
            if lower in VOLATILE_HEADERS:
                continue
            # API keys are fixed test values (config, env and vault each use a different one),
            # so they are recorded as sent: the golden shows which source won.
            raw_headers[lower] = value
        path, _, query = self.path.partition("?")
        record = {
            "method": self.command,
            "path": path,
            "query": query,
            "headers": dict(sorted(raw_headers.items())),
            "body_b64": b64(body),
        }
        with STATE.lock:
            STATE.requests.append(record)
        response = STATE.take()
        data = base64.b64decode(response["body_b64"])
        status = int(response["status"])
        self.send_response(status)
        self.send_header("Content-Type", response.get("content_type", "application/octet-stream"))
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = _handle
    do_POST = _handle
    do_PUT = _handle
    do_DELETE = _handle


def make_voice_config(
    provider: str,
    server_url: str,
    *,
    default_provider: str | None = None,
    front_model: str | None = None,
    front_api_base: str | None = None,
    gemini: dict | None = None,
    elevenlabs: dict | None = None,
) -> VoiceConfig:
    kwargs: dict = {
        "default_tts_provider": default_provider or provider,
        "voicevox": VoicevoxConfig(base_url=server_url),
        "style_bert_vits2": StyleBertVits2Config(base_url=server_url),
        "irodori": IrodoriConfig(base_url=server_url),
        "silero": SileroConfig(base_url=server_url),
        "gemini": GeminiTTSVoiceConfig(**(gemini or {})),
        "elevenlabs": ElevenLabsVoiceConfig(**(elevenlabs or {})),
    }
    if front_model is not None:
        kwargs["front_model"] = front_model
    if front_api_base is not None:
        kwargs["front_api_base"] = front_api_base
    return VoiceConfig(**kwargs)


def provider_snapshot(voice_config: VoiceConfig, provider: str) -> dict:
    attr = provider
    data = getattr(voice_config, attr).model_dump()
    if "base_url" in data:
        data["base_url"] = "<INJECTED>"
    return data


def set_env(env: dict[str, str]) -> None:
    for key in ("GEMINI_API_KEY", "ELEVENLABS_API_KEY", "GOLDEN_MISSING_ENV"):
        os.environ.pop(key, None)
    os.environ.update(env)


def write_config_credentials(credentials: dict | None) -> None:
    path = WORK_DATA / "config.json"
    if credentials is None:
        if path.exists():
            path.unlink()
    else:
        path.write_text(json.dumps({"credentials": credentials}), encoding="utf-8")
    invalidate_cache()


def write_status(anima: str, status_raw: str | None) -> None:
    path = ANIMAS_DIR / anima / "status.json"
    if status_raw is None:
        if path.exists():
            path.unlink()
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(status_raw, encoding="utf-8")


def tts_config_dict(config: TTSConfig) -> dict:
    return {
        "provider": config.provider,
        "voice_id": config.voice_id,
        "speed": config.speed,
        "pitch": config.pitch,
        "extra": config.extra,
    }


def normalize_error(message: str, server_url: str) -> str:
    return message.replace(server_url, NORMALIZED_ORIGIN)


async def execute(provider_obj, operation: str, text: str, tts_config: TTSConfig):
    if operation == "synthesize_full":
        return await provider_obj.synthesize_full(text, tts_config)
    if operation == "synthesize":
        chunks = []
        async for chunk in provider_obj.synthesize(text, tts_config):
            chunks.append(chunk)
        return chunks
    if operation == "list_voices":
        return await provider_obj.list_voices()
    if operation == "health_check":
        return await provider_obj.health_check()
    raise ValueError(f"unknown operation: {operation}")


async def run_case(
    fixture: dict,
    server_url: str,
    *,
    name: str,
    provider: str,
    operation: str,
    voice_config: VoiceConfig,
    anima: str,
    text: str,
    responses: list[dict],
    status_raw: str | None = None,
    env: dict[str, str] | None = None,
    config_credentials: dict | None = None,
) -> None:
    write_status(anima, status_raw)
    env = env or {}
    set_env(env)
    write_config_credentials(config_credentials)
    tts_config = load_per_anima_voice(ANIMAS_DIR, anima, voice_config)
    STATE.reset(responses)
    provider_obj = PROVIDER_CLASSES[provider](voice_config)
    result = None
    error = None
    try:
        result = await execute(provider_obj, operation, text, tts_config)
    except TTSSynthesisError as exc:
        error = normalize_error(str(exc), server_url)
    with STATE.lock:
        requests = list(STATE.requests)
        leftovers = list(STATE.responses)
    assert not leftovers, f"{name}: {len(leftovers)} fake responses left over"
    assert len(requests) == len(responses), f"{name}: expected {len(responses)} requests, got {len(requests)}"
    if operation == "synthesize_full" and error is None:
        assert isinstance(result, (bytes, bytearray))
        result_json = {"audio_b64": b64(bytes(result))}
    elif operation == "synthesize" and error is None:
        assert isinstance(result, list)
        result_json = {"chunks_b64": [b64(bytes(chunk)) for chunk in result]}
    elif operation == "list_voices" and error is None:
        result_json = {"voices": result}
    elif operation == "health_check" and error is None:
        result_json = {"healthy": bool(result)}
    else:
        result_json = None
    fixture["provider_cases"].append(
        {
            "name": name,
            "provider": provider,
            "operation": operation,
            "anima": anima,
            "text": text,
            "status_raw": status_raw,
            "voice_config": {
                "default_tts_provider": voice_config.default_tts_provider,
                "front_model": voice_config.front_model,
                "front_api_base": voice_config.front_api_base,
            },
            "provider_config": provider_snapshot(voice_config, provider),
            "tts_config": tts_config_dict(tts_config),
            "env": env,
            "config_credentials": config_credentials,
            "responses": responses,
            "requests": requests,
            "result": result_json,
            "error": error,
        }
    )


def sse_body(chunks: list[bytes], *, rate: int, extra_lines: list[str] | None = None) -> bytes:
    lines: list[str] = []
    for payload in extra_lines or []:
        lines.append("data: " + payload + "\n")
    for pcm in chunks:
        payload = {
            "candidates": [
                {
                    "content": {
                        "parts": [
                            {
                                "inlineData": {
                                    "mimeType": f"audio/L16;rate={rate}",
                                    "data": b64(pcm),
                                }
                            }
                        ]
                    }
                }
            ]
        }
        lines.append("data: " + json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n")
    return "".join(lines).encode("utf-8")


def response(status: int, body: bytes, content_type: str = "application/octet-stream") -> dict:
    return {"status": status, "body_b64": b64(body), "content_type": content_type}


async def run_main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: voice_tts.py <fixture-dir-name-voice_tts>")
    out_dir = Path(sys.argv[1])
    if out_dir.name != "voice_tts":
        raise SystemExit(f"fixture directory must be named voice_tts, got: {out_dir}")
    out_dir.mkdir(parents=True, exist_ok=True)
    WORK_DATA.mkdir(parents=True, exist_ok=True)
    ANIMAS_DIR.mkdir(parents=True, exist_ok=True)

    # Shared vault fixture: Gemini reads shared/GEMINI_API_KEY when env is unset.
    vault = VaultManager(WORK_DATA)
    vault.generate_key()
    vault.store("shared", "GEMINI_API_KEY", VAULT_GEMINI_KEY)
    invalidate_vault_cache()

    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeHandler)
    server.daemon_threads = True
    port = server.server_address[1]
    server_url = f"http://127.0.0.1:{port}"
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        tts_gemini.API_BASE = server_url + "/v1beta"
        tts_elevenlabs.BASE_URL = server_url + "/v1"

        fixture: dict = {
            "vault_shared": {"GEMINI_API_KEY": VAULT_GEMINI_KEY},
            "provider_cases": [],
            "voice_config_cases": [],
            "sentence_splitter": {"batch": [], "streaming": []},
            "emotion_style": {
                "reads_latin": [],
                "emotion_style_for": [],
                "front_prompt": [],
                "voice_mode_suffix": [],
            },
        }

        # ── per-anima / front config loader cases ─────────────────────────
        default_vc = make_voice_config("voicevox", server_url)
        status_full = json.dumps(
            {
                "voice": {
                    "tts_provider": "gemini",
                    "voice_id": "Leda",
                    "speed": 1.25,
                    "pitch": -0.5,
                    "extra": {"style": "cheerful", "model": "gemini-golden-model"},
                    "front_model": "per-anima-model",
                    "front_api_base": "https://per-anima.example.test/v1",
                }
            },
            ensure_ascii=False,
        )
        status_partial_front = json.dumps(
            {"voice": {"front_model": "partial-front-model"}}, ensure_ascii=False
        )
        status_empty_front = json.dumps(
            {"voice": {"front_model": "", "front_api_base": ""}}, ensure_ascii=False
        )
        status_speed_string = json.dumps(
            {
                "voice": {
                    "tts_provider": "irodori",
                    "voice_id": " v ",
                    "speed": "1.5",
                    "pitch": "0.25",
                    "extra": {"style": "smile", "model": "m"},
                }
            },
            ensure_ascii=False,
        )
        loader_specs = [
            ("missing_status", default_vc, None),
            ("invalid_json", default_vc, "{not json"),
            ("empty_voice", default_vc, '{"voice": {}}'),
            ("non_dict_voice", default_vc, '{"voice": "oops"}'),
            (
                "global_front_defaults",
                make_voice_config(
                    "voicevox",
                    server_url,
                    front_model="global-front-model",
                    front_api_base="https://global-front.example.test/v1",
                ),
                None,
            ),
            ("per_anima_full", default_vc, status_full),
            ("per_anima_partial_front", default_vc, status_partial_front),
            ("per_anima_empty_front", default_vc, status_empty_front),
            ("speed_string", default_vc, status_speed_string),
        ]
        for case_name, voice_config, status_raw in loader_specs:
            anima = "loader"
            write_status(anima, status_raw)
            tts_config = load_per_anima_voice(ANIMAS_DIR, anima, voice_config)
            front_model, front_api_base = load_per_anima_voice_front(
                ANIMAS_DIR, anima, voice_config
            )
            fixture["voice_config_cases"].append(
                {
                    "name": case_name,
                    "anima": anima,
                    "status_raw": status_raw,
                    "voice_config": {
                        "default_tts_provider": voice_config.default_tts_provider,
                        "front_model": voice_config.front_model,
                        "front_api_base": voice_config.front_api_base,
                    },
                    "tts_config": tts_config_dict(tts_config),
                    "front": {"model": front_model, "api_base": front_api_base},
                }
            )

        # ── text helpers ──────────────────────────────────────────────────
        split_inputs = [
            "",
            "こんにちは。元気ですか？はい！",
            "Hello world. How are you? Fine!",
            "「引用です。」と言った。次の文。",
            "絵文字😊付きの文です。次の文🎉！",
            "改行\n次の行。\n\n三行目",
            '<!-- emotion: {"emotion": "smile"} -->こんにちは。次の文！',
            "長い文章。" * 50 + "終わり。",
            "括弧（テスト）。「テスト」？",
            "No punctuation here",
            "   ",
            "記号...！？!!?? 次の文。",
        ]
        for text in split_inputs:
            fixture["sentence_splitter"]["batch"].append(
                {"input": text, "output": sentence_splitter.split_sentences(text)}
            )

        streaming_specs = [
            ["こんにちは。", "元気ですか？", "はい"],
            ["Hello. Wor", "ld! Fine", " day"],
            ["こんにちは。<", "!-", '- emotion: {"emotion": "smile"} --', ">次の文。", "終わり"],
            ["<!-- emotion: {\"emotion\": \"smile\"} -->", "こんにちは。", "次の文"],
            ["", "   ", "\n"],
            [],
            ["長い文章。" * 3, "続き。", "最後"],
        ]
        for chunks in streaming_specs:
            splitter = sentence_splitter.StreamingSentenceSplitter()
            feeds = []
            for chunk in chunks:
                feeds.append({"chunk": chunk, "sentences": splitter.feed(chunk)})
            fixture["sentence_splitter"]["streaming"].append(
                {"feeds": feeds, "flush": splitter.flush()}
            )

        providers_for_style = [
            None,
            "",
            "  ",
            "irodori",
            " Irodori ",
            "gemini",
            "Gemini",
            "elevenlabs",
            "ELEVENLABS",
            "voicevox",
            "style_bert_vits2",
            "silero",
            "unknown",
        ]
        for provider in providers_for_style:
            fixture["emotion_style"]["reads_latin"].append(
                {"provider": provider, "result": emotion_style.reads_latin(provider)}
            )
            fixture["emotion_style"]["emotion_style_for"].append(
                {
                    "provider": provider,
                    "result": emotion_style.emotion_style_for(provider),
                }
            )
        for style in ("emoji", "audio_tags", "none"):
            fixture["emotion_style"]["front_prompt"].append(
                {
                    "style": style,
                    "result": emotion_style.front_prompt_emotion_instruction(style),
                }
            )
        for channel in ("web", "phone"):
            for style in ("emoji", "audio_tags", "none"):
                for latin_ok in (False, True):
                    fixture["emotion_style"]["voice_mode_suffix"].append(
                        {
                            "channel": channel,
                            "emotion_style": style,
                            "latin_ok": latin_ok,
                            "result": emotion_style.voice_mode_suffix(
                                channel=channel, emotion_style=style, latin_ok=latin_ok
                            ),
                        }
                    )

        # ── provider cases ────────────────────────────────────────────────
        per_anima_specs = {
            "voicevox": {
                "voice_id": "1",
                "speed": 1.25,
                "pitch": 0.5,
                "extra": {},
            },
            "gemini": {
                "voice_id": "Leda",
                "speed": 1.2,
                "pitch": -0.5,
                "extra": {"style": "cheerful", "model": "gemini-golden-model"},
            },
            "elevenlabs": {
                "voice_id": "per-anima-voice",
                "speed": 1.3,
                "pitch": 0.75,
                "extra": {"model_id": "golden-eleven-model"},
            },
            "style_bert_vits2": {
                "voice_id": "1:2:Happy",
                "speed": 1.4,
                "pitch": -1.0,
                "extra": {},
            },
            "silero": {
                "voice_id": "aidar",
                "speed": 1.5,
                "pitch": 0.25,
                "extra": {},
            },
            "irodori": {
                "voice_id": "golden-voice",
                "speed": 1.25,
                "pitch": 0.5,
                "extra": {},
            },
        }

        japanese_text = "こんにちは、テストです。"
        error_text = "hello"
        fake_audio = {
            provider: pattern_bytes(provider + "-audio", 64)
            for provider in PROVIDER_CLASSES
        }

        def status_for(provider: str) -> str:
            return json.dumps(
                {"voice": {"tts_provider": provider, **per_anima_specs[provider]}},
                ensure_ascii=False,
            )

        # VOICEVOX
        vv_vc = make_voice_config("voicevox", server_url)
        vv_query = json.dumps(
            {
                "accent_phrases": [],
                "speedScale": 1.0,
                "pitchScale": 0.0,
                "volumeScale": 1.0,
                "outputSamplingRate": 24000,
            },
            ensure_ascii=False,
        ).encode("utf-8")
        vv_responses = [response(200, vv_query), response(200, fake_audio["voicevox"])]
        await run_case(
            fixture, server_url,
            name="voicevox_default_full",
            provider="voicevox", operation="synthesize_full", voice_config=vv_vc,
            anima="default_case", text=japanese_text, responses=vv_responses,
        )
        await run_case(
            fixture, server_url,
            name="voicevox_per_anima_full",
            provider="voicevox", operation="synthesize_full", voice_config=vv_vc,
            anima="per_anima", text=japanese_text, responses=vv_responses,
            status_raw=status_for("voicevox"),
        )
        await run_case(
            fixture, server_url,
            name="voicevox_stream",
            provider="voicevox", operation="synthesize", voice_config=vv_vc,
            anima="default_case", text=japanese_text, responses=vv_responses,
        )
        await run_case(
            fixture, server_url,
            name="voicevox_error_500",
            provider="voicevox", operation="synthesize_full", voice_config=vv_vc,
            anima="default_case", text=error_text,
            responses=[response(500, b"boom")],
        )
        await run_case(
            fixture, server_url,
            name="voicevox_list_voices",
            provider="voicevox", operation="list_voices", voice_config=vv_vc,
            anima="default_case", text="", responses=[
                response(
                    200,
                    json.dumps(
                        [
                            {
                                "name": "Speaker A",
                                "styles": [
                                    {"id": 1, "name": "Normal"},
                                    {"id": 2, "name": "Happy"},
                                ],
                            },
                            {"name": "Speaker B", "styles": []},
                        ],
                        ensure_ascii=False,
                    ).encode("utf-8"),
                )
            ],
        )
        await run_case(
            fixture, server_url,
            name="voicevox_health_true",
            provider="voicevox", operation="health_check", voice_config=vv_vc,
            anima="default_case", text="",
            responses=[response(200, b"0.1.0")],
        )
        await run_case(
            fixture, server_url,
            name="voicevox_health_false",
            provider="voicevox", operation="health_check", voice_config=vv_vc,
            anima="default_case", text="",
            responses=[response(500, b"down")],
        )

        # Gemini
        gemini_default_vc = make_voice_config(
            "gemini",
            server_url,
            gemini={
                "model": "gemini-3.8-flash-tts",
                "api_key_env": "GEMINI_API_KEY",
                "vault_key": "GEMINI_API_KEY",
                "chunk_seconds": 1.0,
            },
        )
        gemini_missing_vc = make_voice_config(
            "gemini",
            server_url,
            gemini={
                "model": "gemini-3.8-flash-tts",
                "api_key_env": "GOLDEN_MISSING_ENV",
                "vault_key": "GOLDEN_MISSING_VAULT",
                "chunk_seconds": 1.0,
            },
        )
        gemini_pcm_default = pcm_bytes("gemini-default", 200)
        gemini_pcm_per_anima = pcm_bytes("gemini-per-anima", 240)
        gemini_sse_default = sse_body(
            [gemini_pcm_default], rate=1000, extra_lines=['{"ping": true}']
        )
        gemini_sse_per_anima = sse_body([gemini_pcm_per_anima], rate=1000)
        await run_case(
            fixture, server_url,
            name="gemini_default_full",
            provider="gemini", operation="synthesize_full", voice_config=gemini_default_vc,
            anima="default_case", text=japanese_text,
            responses=[response(200, gemini_sse_default)],
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_per_anima_full",
            provider="gemini", operation="synthesize_full", voice_config=gemini_default_vc,
            anima="per_anima", text=japanese_text,
            responses=[response(200, gemini_sse_per_anima)],
            status_raw=status_for("gemini"),
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_vault_key_full",
            provider="gemini", operation="synthesize_full", voice_config=gemini_default_vc,
            anima="default_case", text=japanese_text,
            responses=[response(200, gemini_sse_default)],
            env={},
        )
        gemini_stream_chunks = [
            pcm_bytes("gemini-stream-1", 1500),
            pcm_bytes("gemini-stream-2", 1500),
            pcm_bytes("gemini-stream-3", 500),
        ]
        gemini_stream_sse = sse_body(gemini_stream_chunks, rate=1000)
        await run_case(
            fixture, server_url,
            name="gemini_stream",
            provider="gemini", operation="synthesize", voice_config=gemini_default_vc,
            anima="default_case", text=japanese_text,
            responses=[response(200, gemini_stream_sse)],
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_error_500",
            provider="gemini", operation="synthesize_full", voice_config=gemini_default_vc,
            anima="default_case", text=error_text,
            responses=[response(500, b"upstream boom")],
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_missing_key_error",
            provider="gemini", operation="synthesize_full", voice_config=gemini_missing_vc,
            anima="default_case", text=error_text,
            responses=[], env={},
        )
        await run_case(
            fixture, server_url,
            name="gemini_list_voices",
            provider="gemini", operation="list_voices", voice_config=gemini_default_vc,
            anima="default_case", text="",
            responses=[
                response(
                    200,
                    json.dumps(
                        {
                            "voices": [
                                {"id": "voice-1", "display_name": "Voice One"},
                                {"id": "voice-2"},
                            ]
                        },
                        ensure_ascii=False,
                    ).encode("utf-8"),
                )
            ],
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_health_true",
            provider="gemini", operation="health_check", voice_config=gemini_default_vc,
            anima="default_case", text="", responses=[],
            env={"GEMINI_API_KEY": ENV_GEMINI_KEY},
        )
        await run_case(
            fixture, server_url,
            name="gemini_health_false",
            provider="gemini", operation="health_check", voice_config=gemini_missing_vc,
            anima="default_case", text="", responses=[], env={},
        )

        # ElevenLabs
        eleven_default_vc = make_voice_config(
            "elevenlabs",
            server_url,
            elevenlabs={
                "api_key_env": "ELEVENLABS_API_KEY",
                "model_id": "eleven_v4_turbo",
            },
        )
        eleven_missing_vc = make_voice_config(
            "elevenlabs",
            server_url,
            elevenlabs={
                "api_key_env": "GOLDEN_MISSING_ENV",
                "model_id": "eleven_v4_turbo",
            },
        )
        eleven_voices = json.dumps(
            {"voices": [{"voice_id": "golden-voice-1", "name": "Golden Voice"}]},
            ensure_ascii=False,
        ).encode("utf-8")
        eleven_audio = pcm_bytes("eleven-audio", 1000)
        eleven_responses = [response(200, eleven_voices), response(200, eleven_audio)]
        await run_case(
            fixture, server_url,
            name="elevenlabs_default_full",
            provider="elevenlabs", operation="synthesize_full",
            voice_config=eleven_default_vc,
            anima="default_case", text=japanese_text,
            responses=eleven_responses,
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_per_anima_full",
            provider="elevenlabs", operation="synthesize_full",
            voice_config=eleven_default_vc,
            anima="per_anima", text=japanese_text,
            responses=[response(200, eleven_audio)],
            status_raw=status_for("elevenlabs"),
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_config_key_full",
            provider="elevenlabs", operation="synthesize_full",
            voice_config=eleven_default_vc,
            anima="default_case", text=japanese_text,
            responses=eleven_responses,
            env={},
            config_credentials={"elevenlabs": {"type": "api_key", "api_key": CONFIG_ELEVEN_KEY}},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_stream",
            provider="elevenlabs", operation="synthesize",
            voice_config=eleven_default_vc,
            anima="default_case", text=japanese_text,
            responses=eleven_responses,
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        eleven_error_status = json.dumps(
            {"voice": {"tts_provider": "elevenlabs", "voice_id": "error-voice"}},
            ensure_ascii=False,
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_error_500",
            provider="elevenlabs", operation="synthesize_full",
            voice_config=eleven_default_vc,
            anima="error_case", text=error_text,
            responses=[response(500, b"boom")],
            status_raw=eleven_error_status,
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_missing_key_error",
            provider="elevenlabs", operation="synthesize_full",
            voice_config=eleven_missing_vc,
            anima="default_case", text=error_text,
            responses=[], env={},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_list_voices",
            provider="elevenlabs", operation="list_voices",
            voice_config=eleven_default_vc,
            anima="default_case", text="",
            responses=[response(200, eleven_voices)],
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_health_true",
            provider="elevenlabs", operation="health_check",
            voice_config=eleven_default_vc,
            anima="default_case", text="",
            responses=[response(200, eleven_voices)],
            env={"ELEVENLABS_API_KEY": ENV_ELEVEN_KEY},
        )
        await run_case(
            fixture, server_url,
            name="elevenlabs_health_false",
            provider="elevenlabs", operation="health_check",
            voice_config=eleven_missing_vc,
            anima="default_case", text="", responses=[], env={},
        )

        # Style-BERT-VITS2
        sbv2_vc = make_voice_config("style_bert_vits2", server_url)
        sbv2_responses = [response(200, fake_audio["style_bert_vits2"])]
        await run_case(
            fixture, server_url,
            name="sbv2_default_full",
            provider="style_bert_vits2", operation="synthesize_full",
            voice_config=sbv2_vc, anima="default_case", text=japanese_text,
            responses=sbv2_responses,
        )
        await run_case(
            fixture, server_url,
            name="sbv2_per_anima_full",
            provider="style_bert_vits2", operation="synthesize_full",
            voice_config=sbv2_vc, anima="per_anima", text=japanese_text,
            responses=sbv2_responses, status_raw=status_for("style_bert_vits2"),
        )
        await run_case(
            fixture, server_url,
            name="sbv2_stream",
            provider="style_bert_vits2", operation="synthesize",
            voice_config=sbv2_vc, anima="default_case", text=japanese_text,
            responses=sbv2_responses,
        )
        await run_case(
            fixture, server_url,
            name="sbv2_error_500",
            provider="style_bert_vits2", operation="synthesize_full",
            voice_config=sbv2_vc, anima="default_case", text=error_text,
            responses=[response(500, b"boom")],
        )
        await run_case(
            fixture, server_url,
            name="sbv2_list_voices",
            provider="style_bert_vits2", operation="list_voices",
            voice_config=sbv2_vc, anima="default_case", text="",
            responses=[
                response(
                    200,
                    json.dumps(
                        {"models": [{"name": "Model A"}, {"id": "m2"}]},
                        ensure_ascii=False,
                    ).encode("utf-8"),
                )
            ],
        )
        await run_case(
            fixture, server_url,
            name="sbv2_health_true",
            provider="style_bert_vits2", operation="health_check",
            voice_config=sbv2_vc, anima="default_case", text="",
            responses=[response(200, b"{}")],
        )
        await run_case(
            fixture, server_url,
            name="sbv2_health_false",
            provider="style_bert_vits2", operation="health_check",
            voice_config=sbv2_vc, anima="default_case", text="",
            responses=[response(500, b"down")],
        )

        # Silero
        silero_vc = make_voice_config("silero", server_url)
        silero_responses = [response(200, fake_audio["silero"])]
        await run_case(
            fixture, server_url,
            name="silero_default_full",
            provider="silero", operation="synthesize_full",
            voice_config=silero_vc, anima="default_case", text=japanese_text,
            responses=silero_responses,
        )
        await run_case(
            fixture, server_url,
            name="silero_per_anima_full",
            provider="silero", operation="synthesize_full",
            voice_config=silero_vc, anima="per_anima", text=japanese_text,
            responses=silero_responses, status_raw=status_for("silero"),
        )
        await run_case(
            fixture, server_url,
            name="silero_stream",
            provider="silero", operation="synthesize",
            voice_config=silero_vc, anima="default_case", text=japanese_text,
            responses=silero_responses,
        )
        await run_case(
            fixture, server_url,
            name="silero_error_500",
            provider="silero", operation="synthesize_full",
            voice_config=silero_vc, anima="default_case", text=error_text,
            responses=[response(500, b"boom")],
        )
        await run_case(
            fixture, server_url,
            name="silero_list_voices",
            provider="silero", operation="list_voices",
            voice_config=silero_vc, anima="default_case", text="",
            responses=[response(200, b"xenia\naidar\n")],
        )
        await run_case(
            fixture, server_url,
            name="silero_health_true",
            provider="silero", operation="health_check",
            voice_config=silero_vc, anima="default_case", text="",
            responses=[response(200, b"xenia\n")],
        )
        await run_case(
            fixture, server_url,
            name="silero_health_false",
            provider="silero", operation="health_check",
            voice_config=silero_vc, anima="default_case", text="",
            responses=[response(500, b"down")],
        )

        # Irodori
        irodori_vc = make_voice_config("irodori", server_url)
        irodori_responses = [response(200, fake_audio["irodori"])]
        await run_case(
            fixture, server_url,
            name="irodori_default_full",
            provider="irodori", operation="synthesize_full",
            voice_config=irodori_vc, anima="default_case", text=japanese_text,
            responses=irodori_responses,
        )
        await run_case(
            fixture, server_url,
            name="irodori_per_anima_full",
            provider="irodori", operation="synthesize_full",
            voice_config=irodori_vc, anima="per_anima", text=japanese_text,
            responses=irodori_responses, status_raw=status_for("irodori"),
        )
        await run_case(
            fixture, server_url,
            name="irodori_stream",
            provider="irodori", operation="synthesize",
            voice_config=irodori_vc, anima="default_case", text=japanese_text,
            responses=irodori_responses,
        )
        await run_case(
            fixture, server_url,
            name="irodori_error_500",
            provider="irodori", operation="synthesize_full",
            voice_config=irodori_vc, anima="default_case", text=error_text,
            responses=[response(500, b"boom")],
        )
        await run_case(
            fixture, server_url,
            name="irodori_list_voices",
            provider="irodori", operation="list_voices",
            voice_config=irodori_vc, anima="default_case", text="",
            responses=[],
        )
        await run_case(
            fixture, server_url,
            name="irodori_health_true",
            provider="irodori", operation="health_check",
            voice_config=irodori_vc, anima="default_case", text="",
            responses=[response(200, b"ok")],
        )
        await run_case(
            fixture, server_url,
            name="irodori_health_false",
            provider="irodori", operation="health_check",
            voice_config=irodori_vc, anima="default_case", text="",
            responses=[response(500, b"down")],
        )

        # Sanity: v1 factory resolves all names too.
        for provider in PROVIDER_CLASSES:
            created = create_tts_provider(provider, make_voice_config(provider, server_url))
            assert type(created).__name__ == PROVIDER_CLASSES[provider].__name__

        payload = json.dumps(fixture, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
        (out_dir / "golden.json").write_text(payload, encoding="utf-8")
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


async def main() -> None:
    try:
        await run_main()
    finally:
        shutil.rmtree(TEMP_ROOT, ignore_errors=True)


if __name__ == "__main__":
    asyncio.run(main())
