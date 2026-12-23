#!/usr/bin/env python3
"""Made-up 1Password CLI stand-in for the web_vault golden fixture."""
import json
import sys
from pathlib import Path

values = json.loads(Path(__file__).with_name("op_values.json").read_text(encoding="utf-8"))
args = sys.argv[1:]
if args[:1] == ["read"]:
    ref = args[-1]
    value = values.get(ref)
    if not isinstance(value, str):
        sys.stderr.write("made-up item not found\n")
        sys.exit(1)
    sys.stdout.write(value)
    sys.exit(0)
if args[:2] == ["item", "get"]:
    sys.exit(0)
sys.exit(0)
