#!/usr/bin/env python3
"""Write the LaunchAgent plist that runs the Rust server in place of v1.

Usage:
  render_launchagent.py --v1-plist ~/Library/LaunchAgents/com.example.animaworks.plist \
      --binary /path/to/release/animaworks-v2 --data ~/.animaworks \
      --state ~/.animaworks-v2-runtime --port 18500 --v1-dir ~/dev/animaworks --out OUT.plist

It starts from the installed v1 plist, so the label, environment (HOME, LANG, PATH, ...), log
paths, KeepAlive and throttle stay what launchd runs today. It changes only:
- ProgramArguments: the Rust binary with DATA STATE PORT;
- WorkingDirectory: the binary's directory;
- ExitTimeOut: 720 s by default, so launchd lets the drain finish (the v1 plist has none, so
  launchd kills v1 20 s after SIGTERM; v1's systemd unit waits 720 s);
- EnvironmentVariables: adds AW_V2_RUNTIME=1, ANIMAWORKS_V1_DIR and AW_V2_STATIC
  (the v1 UI in <v1-dir>/server/static), and refuses AW_V2_READ_ONLY;
- AW_V2_HOST: the v1 plist's `--host` (v1's default 0.0.0.0 when it has none), so the Rust
  server listens where v1 did.

It installs nothing and prints no environment values. Rollback is the v1 plist itself: keep a
copy before replacing it.
"""

from __future__ import annotations

import argparse
import plistlib
import sys
from pathlib import Path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--v1-plist", required=True)
    ap.add_argument("--binary", required=True)
    ap.add_argument("--data", required=True)
    ap.add_argument("--state", required=True)
    ap.add_argument("--port", type=int, default=18500)
    ap.add_argument("--v1-dir", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument(
        "--exit-timeout",
        type=int,
        default=720,
        help="seconds launchd waits after SIGTERM before SIGKILL (launchd default 20); the Rust "
        "server drains for background_task.shutdown_drain_seconds (600 in production)",
    )
    args = ap.parse_args()

    binary = Path(args.binary).expanduser().resolve()
    data = Path(args.data).expanduser().resolve()
    state = Path(args.state).expanduser()
    v1_dir = Path(args.v1_dir).expanduser().resolve()
    if binary.name != "animaworks-v2":
        print("binary must be named animaworks-v2 (v1 recognises the server by name)", file=sys.stderr)
        return 2
    if state.resolve() == data:
        print("STATE must not be the DATA dir", file=sys.stderr)
        return 2

    with open(Path(args.v1_plist).expanduser(), "rb") as f:
        plist = plistlib.load(f)
    env = dict(plist.get("EnvironmentVariables") or {})
    if env.get("AW_V2_READ_ONLY"):
        print("the source plist sets AW_V2_READ_ONLY; use the v1 plist, not the preview's", file=sys.stderr)
        return 2
    env["AW_V2_RUNTIME"] = "1"
    env["ANIMAWORKS_V1_DIR"] = str(v1_dir)
    env["AW_V2_STATIC"] = str(v1_dir / "server" / "static")
    v1_args = list(plist.get("ProgramArguments") or [])
    host = "0.0.0.0"  # v1 cli/parser.py: `start --host` default
    for i, arg in enumerate(v1_args):
        if arg == "--host" and i + 1 < len(v1_args):
            host = v1_args[i + 1]
        elif arg.startswith("--host="):
            host = arg.split("=", 1)[1]
    env["AW_V2_HOST"] = host
    plist["EnvironmentVariables"] = env
    plist["ProgramArguments"] = [str(binary), str(data), str(state), str(args.port)]
    plist["WorkingDirectory"] = str(binary.parent)
    plist["ExitTimeOut"] = args.exit_timeout

    out = Path(args.out).expanduser()
    with open(out, "wb") as f:
        plistlib.dump(plist, f)
    print(f"wrote {out}: label {plist.get('Label')}, host {host}, env keys {sorted(env)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
