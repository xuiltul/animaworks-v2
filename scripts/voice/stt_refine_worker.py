#!/usr/bin/env python3
"""One-shot v1 STT refinement worker for the Rust voice session.

Reads one JSON request from stdin::

    {"text": "...", "language": "ja"}

and writes one JSON line to stdout::

    {"ok": true, "refined_text": "..."}
    {"ok": false, "error": "..."}

The v1 root is supplied through the optional project-dir argument, the
``ANIMAWORKS_V1_DIR`` environment variable, or the current working directory,
whichever first contains ``core``. This keeps v1's prompts, Ollama client and
length guard exactly as they are in
``core.integrations.transcribe.refine_with_llm``.
"""
from __future__ import annotations

import json
import os
import sys


def _put_v1_on_sys_path() -> None:
    candidates = []
    if len(sys.argv) > 1:
        candidates.append(sys.argv[1])
    env_dir = os.environ.get("ANIMAWORKS_V1_DIR")
    if env_dir:
        candidates.append(env_dir)
    candidates.append(os.getcwd())
    for candidate in candidates:
        if candidate and os.path.isdir(os.path.join(candidate, "core")):
            if candidate not in sys.path:
                sys.path.insert(0, candidate)
            return


def main() -> None:
    out = sys.stdout
    payload: dict
    try:
        raw = sys.stdin.read()
        request = json.loads(raw)
        _put_v1_on_sys_path()
        # v1 modules may write incidental text to stdout; keep the protocol clean.
        sys.stdout = sys.stderr
        from core.integrations.transcribe import refine_with_llm

        refined = refine_with_llm(request["text"], language=request.get("language"))
        payload = {"ok": True, "refined_text": refined["refined_text"]}
    except Exception as exc:  # noqa: BLE001 - report any v1 failure to the Rust runner
        payload = {"ok": False, "error": str(exc)}
    finally:
        sys.stdout = out
    out.write(json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n")
    out.flush()


if __name__ == "__main__":
    main()
