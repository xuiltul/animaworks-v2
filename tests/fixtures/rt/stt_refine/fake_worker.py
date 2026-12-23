#!/usr/bin/env python3
"""Stdlib-only fake STT refine worker used by the Rust stt_refine tests.

The request text selects the reply mode so the tests need no v1 import, no
Ollama and no environment changes.
"""
import json
import sys
import time


def main():
    raw = sys.stdin.read()
    try:
        request = json.loads(raw)
    except Exception:
        request = {}
    mode = request.get("text", "")

    if mode == "timeout":
        time.sleep(60)
    if mode == "nonzero":
        sys.exit(7)
    if mode == "malformed":
        sys.stdout.write("not-json\n")
        sys.stdout.flush()
        return
    if mode == "error":
        payload = {"ok": False, "error": "refine failed: boom"}
    elif mode == "missing_text":
        payload = {"ok": True}
    else:
        payload = {
            "ok": True,
            "refined_text": "refined:%s|%s" % (request.get("text"), request.get("language")),
        }
    sys.stdout.write(json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


if __name__ == "__main__":
    main()
