#!/usr/bin/env python3
"""Generate/verify v1 PyNaCl vault fixtures.

Run from the v1 checkout so `core` is importable:
  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    ANIMAWORKS_DATA_DIR=<fixture> .venv/bin/python \
    /Users/user/dev/animaworks-v2-feat/found/scripts/golden/vault.py generate <fixture>

Verification mode decrypts every value in a Rust-written vault directory:
  ... scripts/golden/vault.py decrypt <dir-with-vault.key-and-vault.json>
"""
from __future__ import annotations

import base64
import json
import os
import sys
from pathlib import Path

from core.config.vault import VaultManager, resolve_vault_references


def write_json(path: Path, data) -> None:
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def generate(fixture: Path) -> None:
    fixture.mkdir(parents=True, exist_ok=True)
    for name in ("vault.key", "vault.json", "vault_meta.json", "vectors.json", "config_refs.json", "resolved_refs.json"):
        p = fixture / name
        if p.exists():
            p.unlink()
    mgr = VaultManager(fixture)
    assert mgr.generate_key()
    plain = {
        "shared": {
            "ALPHA_API_KEY": "alpha-secret-日本語",
            "BETA_TOKEN": "beta-token",
        },
        "alice": {
            "ALICE_KEY": "alice-secret",
        },
    }
    for section, entries in plain.items():
        for key, value in entries.items():
            mgr.store(section, key, value)
    meta = fixture / "vault_meta.json"
    if meta.exists():
        meta.unlink()
    write_json(fixture / "vectors.json", {
        "plain": plain,
        "sections": {section: sorted(entries) for section, entries in plain.items()},
        "key_bytes": len(base64.b64decode((fixture / "vault.key").read_text().strip())),
    })
    refs = {
        "credentials": {"anthropic": {"api_key": {"$vault": "ALPHA_API_KEY"}}},
        "nested": [{"$vault": "BETA_TOKEN"}, "plain", 3],
        "scalar": "keep",
    }
    write_json(fixture / "config_refs.json", refs)
    write_json(fixture / "resolved_refs.json", resolve_vault_references(refs, fixture))


def decrypt_dir(data_dir: Path) -> None:
    mgr = VaultManager(data_dir)
    data = mgr.load_vault()
    out = {}
    for section, entries in data.items():
        if isinstance(entries, dict):
            out[section] = {key: mgr.decrypt(value) for key, value in entries.items()}
    print(json.dumps(out, ensure_ascii=False, sort_keys=True))


def main() -> None:
    if len(sys.argv) >= 3 and sys.argv[1] == "generate":
        generate(Path(sys.argv[2]))
    elif len(sys.argv) >= 3 and sys.argv[1] == "decrypt":
        decrypt_dir(Path(sys.argv[2]))
    else:
        raise SystemExit("usage: vault.py generate <fixture-dir> | decrypt <data-dir>")


if __name__ == "__main__":
    main()
