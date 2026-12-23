#!/usr/bin/env python3
"""Cutover gate 3: run the Rust server in runtime mode on a synthetic DATA with real engines.

One anima per production kind:
  - soak-claude  mode S  claude-opus-5-5 (Claude Code login)
  - soak-codex   mode C  codex/gpt-6.3-astra (Codex login)
  - soak-litellm mode A  openai/<model> on a local LiteLLM proxy (only when
    SOAK_LITELLM_API_KEY is set, e.g. through `opsa run`; the key is never printed)

Checks, per anima:
  - heartbeat and command cron fire;
  - an inbox message from `animaworks send` is processed;
  - a task from `animaworks task add` runs to its end;
  - a chat through POST /api/animas/{name}/chat/stream ends with a done event.
Then SIGTERM: the server must exit, remove server.pid, and release every anima lock.

The DATA is built here under --work; production DATA is never read. Slack and other
external channels stay disabled.

Usage:
  scripts/cutover/soak.py --binary <release>/animaworks-v2 --v1-dir ~/dev/animaworks \
      [--work ~/.cache/aw-soak/<ts>] [--port 18510] [--minutes 20]
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

KINDS = {
    "soak-claude": {
        "execution_mode": "S",
        "model": "claude-opus-5-5",
        "background_model": "claude-opus-5-5",
        "credential": "anthropic",
        "mode_s_auth": "max",
    },
    "soak-codex": {
        "execution_mode": "C",
        "model": "codex/gpt-6.3-astra",
        "background_model": "codex/gpt-6.3-astra",
        "credential": "openai",
    },
}
LITELLM = {
    "execution_mode": "A",
    "model": "openai/deepseek-v4.1-flash-1017",
    "background_model": "openai/deepseek-v4.1-flash-1017",
    "credential": "local-litellm",
}

CRON_MD = """# Cron: {name}

## soak command
schedule: */2 * * * *
type: command
command: /bin/echo soak-cron-{name}
"""


HEARTBEAT_MD = """# Heartbeat: {name}

## 活動時間
24時間（サーバー設定タイムゾーン）

## 目標
1. soak
   - 目的: 定期の heartbeat が動くことを確かめる
   - 出し方: 黙ってやる
"""


def log(msg: str) -> None:
    print(f"[{dt.datetime.now().strftime('%H:%M:%S')}] {msg}", flush=True)


def run(cmd: list[str], env: dict[str, str], timeout: float = 300) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=timeout)


def write_json(path: Path, value) -> None:
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def port_free(port: int) -> bool:
    with socket.socket() as sock:
        return sock.connect_ex(("127.0.0.1", port)) != 0


def http(method: str, url: str, body=None, timeout: float = 30):
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(url, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.status, resp.read()


GITHUB_TEST_SECRET = "soak-github-webhook-secret"


def raw_post(url: str, body: bytes, headers: dict[str, str], timeout: float = 30):
    req = urllib.request.Request(url, data=body, method="POST")
    for key, value in headers.items():
        req.add_header(key, value)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as err:
        return err.code, err.read()


def gateway_checks(base: str) -> dict[str, object]:
    """Local webhook checks against the runtime server: no external sends, no dispatch."""
    import hashlib
    import hmac

    out: dict[str, object] = {}
    body = b'{"zen":"soak"}'
    sig = "sha256=" + hmac.new(GITHUB_TEST_SECRET.encode(), body, hashlib.sha256).hexdigest()
    status, text = raw_post(f"{base}/api/webhooks/github", body,
                            {"X-GitHub-Event": "ping", "X-Hub-Signature-256": sig,
                             "Content-Type": "application/json"})
    out["github_signed_ping"] = (status, json.loads(text or b"null")) == (200, {"ok": True})
    status, text = raw_post(f"{base}/api/webhooks/github", body,
                            {"X-GitHub-Event": "ping", "X-Hub-Signature-256": "sha256=00",
                             "Content-Type": "application/json"})
    out["github_bad_signature"] = (status, json.loads(text or b"null")) == (401, {"detail": "Invalid signature"})
    challenge = json.dumps({"type": "url_verification", "challenge": "soak-challenge"}).encode()
    status, text = raw_post(f"{base}/api/webhooks/slack/events", challenge,
                            {"Content-Type": "application/json"})
    out["slack_url_verification"] = (status, json.loads(text or b"null")) == (200, {"challenge": "soak-challenge"})
    status, text = raw_post(f"{base}/api/webhooks/twilio/voice", b"",
                            {"Content-Type": "application/x-www-form-urlencoded"})
    out["twilio_disabled_404"] = (status, json.loads(text or b"null")) == (404, {"detail": "Not found"})
    return out


def activity_types(data: Path, anima: str) -> list[str]:
    out: list[str] = []
    for path in sorted((data / "animas" / anima / "activity_log").glob("*.jsonl")):
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            try:
                out.append(json.loads(line).get("type", ""))
            except json.JSONDecodeError:
                continue
    return out


def build_data(args, data: Path, v1_env: dict[str, str], animas: dict[str, dict]) -> None:
    cli = str(args.v1_dir / ".venv" / "bin" / "animaworks")
    res = run([cli, "init", "--skip-anima"], v1_env)
    if res.returncode != 0:
        raise SystemExit(f"init failed: {res.stderr[-800:]}")
    for name in animas:
        # A template anima has its identity, so it is not held in interactive bootstrap
        # (a blank one waits for a first chat and runs no heartbeat, cron or inbox).
        res = run([cli, "anima", "create", "--template", "librarian", "--name", name], v1_env)
        if res.returncode != 0:
            raise SystemExit(f"anima create {name} failed: {res.stderr[-800:]}")
    config_path = data / "config.json"
    config = json.loads(config_path.read_text(encoding="utf-8"))
    creds = config.setdefault("credentials", {})
    creds["anthropic"] = {"type": "claude_code_login", "api_key": ""}
    creds["openai"] = {"type": "codex_login", "api_key": ""}
    if "soak-litellm" in animas:
        creds["local-litellm"] = {
            "type": "api_key",
            "api_key": os.environ["SOAK_LITELLM_API_KEY"],
            "base_url": args.litellm_base_url,
        }
    # Production DATA has finished setup; with setup_complete false the setup guard answers
    # every other /api/ route 503 "Setup not yet complete" (v1 setup_guard), chat included.
    config["setup_complete"] = True
    config.setdefault("heartbeat", {})["interval_minutes"] = args.heartbeat_minutes
    messaging = config.setdefault("external_messaging", {})
    for channel in ("slack", "chatwork", "discord"):
        if isinstance(messaging.get(channel), dict):
            messaging[channel]["enabled"] = False
    write_json(config_path, config)
    for name, fields in animas.items():
        anima_dir = data / "animas" / name
        status_path = anima_dir / "status.json"
        status = json.loads(status_path.read_text(encoding="utf-8")) if status_path.exists() else {}
        status.update(fields)
        status["enabled"] = True
        # The librarian template turns the periodic heartbeat off; the soak needs it.
        status["heartbeat_enabled"] = True
        write_json(status_path, status)
        (anima_dir / "cron.md").write_text(CRON_MD.format(name=name), encoding="utf-8")
        (anima_dir / "HEARTBEAT.md").write_text(HEARTBEAT_MD.format(name=name), encoding="utf-8")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", type=Path, required=True)
    ap.add_argument("--v1-dir", type=Path, required=True)
    ap.add_argument("--work", type=Path)
    ap.add_argument("--port", type=int, default=18510)
    ap.add_argument("--minutes", type=float, default=20.0)
    ap.add_argument("--heartbeat-minutes", type=int, default=5)
    ap.add_argument("--litellm-base-url", default="http://127.0.0.1:14000/v1")
    ap.add_argument(
        "--litellm-keyless",
        action="store_true",
        help="cover mode A with a placeholder key (the local proxy accepts requests without one)",
    )
    args = ap.parse_args()
    args.v1_dir = args.v1_dir.expanduser().resolve()
    binary = args.binary.expanduser().resolve()
    stamp = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
    work = (args.work or Path.home() / ".cache" / "aw-soak" / stamp).expanduser().resolve()
    if work.exists() and any(work.iterdir()):
        raise SystemExit(f"refusing: {work} is not empty")
    if work == (Path.home() / ".animaworks").resolve() or ".animaworks" in work.parts:
        raise SystemExit("refusing: work dir must not be a production DATA")
    if not port_free(args.port):
        raise SystemExit(f"port {args.port} is in use")
    data, state = work / "data", work / "state"
    data.mkdir(parents=True)
    # The server refuses a STATE that is not private (mode 0700, ours, outside DATA).
    state.mkdir(mode=0o700)
    state.chmod(0o700)
    animas = dict(KINDS)
    if args.litellm_keyless and not os.environ.get("SOAK_LITELLM_API_KEY"):
        os.environ["SOAK_LITELLM_API_KEY"] = "sk-soak-keyless"
    if os.environ.get("SOAK_LITELLM_API_KEY"):
        animas["soak-litellm"] = LITELLM
    else:
        log("WARN: SOAK_LITELLM_API_KEY not set; mode A is not covered")

    base_env = {k: v for k, v in os.environ.items() if k != "SOAK_LITELLM_API_KEY"}
    for key in ("ANIMAWORKS_DATA_DIR", "ANIMAWORKS_PROCESS_ROLE", "AW_V2_READ_ONLY", "AW_V2_RUNTIME"):
        base_env.pop(key, None)
    v1_env = dict(base_env, ANIMAWORKS_DATA_DIR=str(data))
    log(f"work={work}")
    build_data(args, data, v1_env, animas)
    log(f"DATA built: {sorted(animas)}")

    server_env = dict(
        base_env,
        AW_V2_RUNTIME="1",
        ANIMAWORKS_V1_DIR=str(args.v1_dir),
        AW_V2_STATIC=str(args.v1_dir / "server" / "static"),
        # A test secret in the server env wins over any v1 .env value (v1 order).
        GITHUB_WEBHOOK_SECRET=GITHUB_TEST_SECRET,
    )
    server_log = open(work / "server.log", "wb")
    proc = subprocess.Popen(
        [str(binary), str(data), str(state), str(args.port)],
        env=server_env,
        stdout=server_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    base = f"http://127.0.0.1:{args.port}"
    results: dict[str, dict[str, object]] = {name: {} for name in animas}
    checks: dict[str, object] = {}
    try:
        deadline = time.monotonic() + 90
        while True:
            if proc.poll() is not None:
                raise SystemExit(f"server exited early ({proc.returncode}); see {work/'server.log'}")
            try:
                status, body = http("GET", f"{base}/api/system/health", timeout=5)
                if status == 200:
                    break
            except (urllib.error.URLError, ConnectionError, TimeoutError):
                pass
            if time.monotonic() > deadline:
                raise SystemExit("server did not become healthy in 90 s")
            time.sleep(2)
        checks["health"] = True
        log("server healthy")
        checks["gateways"] = gateway_checks(base)
        log(f"gateway checks: {checks['gateways']}")

        cli = str(args.v1_dir / ".venv" / "bin" / "animaworks")
        for name in animas:
            res = run([cli, "send", "soak-human", name, f"soak: please reply with one short line ({name})"], v1_env)
            results[name]["send_rc"] = res.returncode
            if res.returncode:
                results[name]["send_err"] = res.stderr[-300:]
            # `task add` runs in an anima's tool context (the server sets ANIMAWORKS_ANIMA_DIR).
            res = run(
                [cli, "task", "add", "--source", "human", "--assignee", name,
                 "--instruction", "soak: reply with the single word OK and finish the task",
                 "--summary", f"soak task {name}"],
                dict(v1_env, ANIMAWORKS_ANIMA_DIR=str(data / "animas" / name)),
            )
            results[name]["task_add_rc"] = res.returncode
            if res.returncode:
                results[name]["task_add_err"] = (res.stderr or res.stdout)[-300:]
        log("inbox messages and tasks submitted")

        for name in animas:
            try:
                req = urllib.request.Request(
                    f"{base}/api/animas/{name}/chat/stream",
                    data=json.dumps({"message": "soak: say hello in one line", "thread_id": "soak"}).encode(),
                    method="POST",
                )
                req.add_header("Content-Type", "application/json")
                done = False
                with urllib.request.urlopen(req, timeout=600) as resp:
                    results[name]["chat_status"] = resp.status
                    for raw in resp:
                        line = raw.decode("utf-8", "replace").strip()
                        if line.startswith("event:") and line.split(":", 1)[1].strip() in ("done", "cycle_done"):
                            done = True
                        if '"type": "cycle_done"' in line or '"type":"cycle_done"' in line:
                            done = True
                results[name]["chat_done"] = done
            except Exception as exc:  # noqa: BLE001 - reported, not raised
                results[name]["chat_error"] = f"{type(exc).__name__}: {exc}"[:300]
            log(f"chat {name}: {results[name].get('chat_done')}")

        end = time.monotonic() + args.minutes * 60
        want = {
            "heartbeat": "heartbeat_end",
            "cron": "cron_executed",
            "inbox": "inbox_processing_end",
            "task": "task_exec_end",
        }
        while time.monotonic() < end:
            if proc.poll() is not None:
                raise SystemExit(f"server exited during soak ({proc.returncode})")
            pending = False
            for name in animas:
                types = activity_types(data, name)
                for label, kind in want.items():
                    results[name][label] = kind in types
                    pending = pending or kind not in types
            if not pending:
                break
            time.sleep(20)
        log("activity checked")
    finally:
        started = time.monotonic()
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=720)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
                checks["sigkill_needed"] = True
        checks["exit_code"] = proc.returncode
        checks["stop_seconds"] = round(time.monotonic() - started, 1)
        server_log.close()
    checks["server_pid_removed"] = not (data / "server.pid").exists()
    locks_free = True
    for lock in (data / "run" / "animas").glob("*.lock"):
        with open(lock, "a+b") as fh:
            try:
                import fcntl

                fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(fh, fcntl.LOCK_UN)
            except OSError:
                locks_free = False
    checks["locks_free"] = locks_free
    checks["port_free"] = port_free(args.port)

    ok = (
        checks.get("health") is True
        and checks.get("exit_code") == 0
        and checks["server_pid_removed"]
        and locks_free
        and all(v is True for v in checks.get("gateways", {}).values())
        and all(
            r.get(k) is True
            for r in results.values()
            for k in ("heartbeat", "cron", "inbox", "task", "chat_done")
        )
    )
    report = {"ok": ok, "work": str(work), "checks": checks, "animas": results,
              "litellm_covered": "soak-litellm" in animas}
    write_json(work / "report.json", report)
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
