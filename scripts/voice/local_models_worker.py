#!/usr/bin/env python3
"""Persistent local-model worker for the Rust voice STT port.

Runs inside the v1 venv (``$ANIMAWORKS_V1_DIR/.venv/bin/python``) with v1 on
``sys.path``. Protocol is line-delimited JSON on stdin/stdout; diagnostics go
to stderr only.

Requests:
  {"id": 1, "op": "transcribe", "pcm16_b64": "...", "sample_rate": 16000,
   "language": "ja"|null, "vad_filter": true, "model": "...",
   "device": "...", "compute_type": "...", "initial_prompt": "..."}
  {"id": 2, "op": "vad", "pcm16_b64": "..."|"pcm_f32_b64": "...",
   "sample_rate": 16000}

Success:
  {"id": 1, "ok": true, "result": {...}}
  {"id": 2, "ok": true, "result": {"probability": 0.0}}
Error:
  {"id": 1, "ok": false, "error": "message"}
"""

from __future__ import annotations

import base64
import json
import os
import sys
import time

sys.dont_write_bytecode = True

V1_DIR = os.environ.get("ANIMAWORKS_V1_DIR")
if V1_DIR and V1_DIR not in sys.path:
    sys.path.insert(0, V1_DIR)

SAMPLES_PER_FRAME = 512

_whisper_instance = None
_whisper_config = None
_vad_runner = None


def _handle_transcribe(req: dict):
    global _whisper_instance, _whisper_config

    audio = base64.b64decode(req.get("pcm16_b64") or "")
    model = req.get("model") or "large-v3-turbo"
    device = req.get("device") or "auto"
    compute_type = req.get("compute_type") or "default"
    language = req.get("language")
    vad_filter = req.get("vad_filter", True)
    sample_rate = int(req.get("sample_rate") or 16000)
    initial_prompt = req.get("initial_prompt")
    config = (model, device, compute_type)

    from core.voice import stt as stt_module

    if _whisper_instance is None or _whisper_config != config:
        instance = stt_module.VoiceSTT(
            model_name=model,
            device=device,
            compute_type=compute_type,
            language=None,
        )
        started = time.perf_counter()
        instance._ensure_model()
        elapsed = time.perf_counter() - started
        print(
            "local_models_worker: loaded whisper model "
            f"{model!r} device={device!r} compute_type={compute_type!r} "
            f"in {elapsed:.3f}s",
            file=sys.stderr,
            flush=True,
        )
        _whisper_instance = instance
        _whisper_config = config

    return _whisper_instance.transcribe_buffer(
        audio,
        sample_rate=sample_rate,
        language=language,
        vad_filter=bool(vad_filter),
        initial_prompt=initial_prompt,
    )


class _VadRunner:
    """Mirrors v1 TurnDetector's Silero VAD model loading/probability calls."""

    def __init__(self):
        self._loaded = False
        self._np = None
        self._model = None
        self._api = None
        self._state = None
        self._session = None
        self._context_size = 0
        self._context = None
        self._h = None
        self._c = None

    @staticmethod
    def _zero_state(np, shape):
        dimensions = [
            int(dim) if isinstance(dim, int) and dim > 0 else 1
            for dim in shape
        ]
        return np.zeros(dimensions, dtype=np.float32)

    def load(self):
        if self._loaded:
            return
        import numpy as np
        from faster_whisper.vad import get_vad_model

        model = get_vad_model()
        self._np = np
        self._model = model
        self._api = None

        if callable(getattr(model, "get_initial_state", None)):
            self._api = "legacy_stateful"
            self._state = model.get_initial_state(1)
            self._loaded = True
            return

        session = getattr(model, "session", None)
        if session is not None and callable(getattr(session, "run", None)):
            input_specs = {spec.name: spec for spec in session.get_inputs()}
            if {"input", "h", "c"}.issubset(input_specs):
                input_shape = input_specs["input"].shape
                self._context_size = 64
                if input_shape and isinstance(input_shape[-1], int):
                    self._context_size = max(
                        0, int(input_shape[-1]) - SAMPLES_PER_FRAME
                    )
                self._context = np.zeros(
                    (1, self._context_size), dtype=np.float32
                )
                self._h = self._zero_state(np, input_specs["h"].shape)
                self._c = self._zero_state(np, input_specs["c"].shape)
                self._session = session
                self._api = "streaming_onnx"
                self._loaded = True
                return

        self._api = "callable"
        self._loaded = True

    def samples_from_request(self, req: dict):
        np = self._np
        if req.get("pcm_f32_b64") is not None:
            raw = base64.b64decode(req.get("pcm_f32_b64") or "")
            return np.frombuffer(raw, dtype="<f4")
        raw = base64.b64decode(req.get("pcm16_b64") or "")
        return (
            np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
        )

    def probability(self, samples, sample_rate: int) -> float:
        self.load()
        np = self._np
        if self._api == "legacy_stateful":
            output, self._state = self._model(
                samples.reshape(1, -1), self._state, sample_rate
            )
        elif self._api == "streaming_onnx":
            if self._context_size:
                model_input = np.concatenate(
                    (self._context.reshape(-1), samples)
                ).reshape(1, -1)
                self._context = (
                    samples[-self._context_size :].reshape(1, -1).copy()
                )
            else:
                model_input = samples.reshape(1, -1)
            output, self._h, self._c = self._session.run(
                None,
                {"input": model_input, "h": self._h, "c": self._c},
            )
        else:
            output = self._model(
                samples, num_samples=SAMPLES_PER_FRAME
            )
        probability = float(np.asarray(output).reshape(-1)[-1])
        return max(0.0, min(1.0, probability))


def _handle_vad(req: dict):
    global _vad_runner

    if _vad_runner is None:
        _vad_runner = _VadRunner()
    _vad_runner.load()
    samples = _vad_runner.samples_from_request(req)
    sample_rate = int(req.get("sample_rate") or 16000)
    probability = _vad_runner.probability(samples, sample_rate)
    return {"probability": probability}


def main() -> None:
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        req_id = None
        try:
            req = json.loads(line)
            if not isinstance(req, dict):
                raise ValueError("request must be a JSON object")
            req_id = req.get("id")
            op = req.get("op")
            if op == "transcribe":
                result = _handle_transcribe(req)
            elif op == "vad":
                result = _handle_vad(req)
            else:
                raise ValueError(f"unsupported op: {op!r}")
            reply = {"id": req_id, "ok": True, "result": result}
        except Exception as exc:  # noqa: BLE001 - protocol must reply with error
            reply = {"id": req_id, "ok": False, "error": str(exc)}
        sys.stdout.write(json.dumps(reply, ensure_ascii=False) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
