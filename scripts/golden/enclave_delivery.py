#!/usr/bin/env python3
"""Generate the enclave delivery golden snapshot with the v1 implementation.

  cd /Users/user/dev/animaworks && PYTHONDONTWRITEBYTECODE=1 \
    .venv/bin/python \
    <worktree>/scripts/golden/enclave_delivery.py <out-dir>

The script builds a synthetic DATA tree in a short-lived temp dir, starts local
fake gateway servers on Unix sockets and runs v1 `deliver_undelivered_once`
against the loaded `enclave`/`enclaves` config sections.  The work tree is
removed after the snapshot is written and paths inside it are normalized to
`<DATA>/...`.
"""
from __future__ import annotations

import json
import os
import shutil
import socket
import sys
import tempfile
import threading
from datetime import datetime, timedelta, timezone
from pathlib import Path

V1_ROOT = Path(
    os.environ.get("ANIMAWORKS_V1_DIR", "/Users/user/dev/animaworks")
).resolve()
if str(V1_ROOT) not in sys.path:
    sys.path.insert(0, str(V1_ROOT))

FIXED = datetime(2026, 1, 2, 3, 4, 5, 123456, tzinfo=timezone(timedelta(hours=9)))


class FakeGateway:
    def __init__(
        self,
        path: Path,
        *,
        jobs: list[dict] | None = None,
        get_status: int = 200,
        ack_status: int = 200,
        ack_fail_target: str | None = None,
    ) -> None:
        self.jobs = jobs or []
        self.get_status = get_status
        self.ack_status = ack_status
        self.ack_fail_target = ack_fail_target
        self.requests: list[str] = []
        self._stop = threading.Event()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.bind(str(path))
        self._sock.listen(16)
        self._sock.settimeout(0.1)
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with conn:
                data = b""
                while b"\r\n\r\n" not in data:
                    chunk = conn.recv(4096)
                    if not chunk:
                        break
                    data += chunk
                if not data:
                    continue
                head = data.split(b"\r\n\r\n", 1)[0].decode("latin1")
                first_line = head.split("\r\n", 1)[0]
                parts = first_line.split(" ", 2)
                if len(parts) < 2:
                    continue
                method, target = parts[0], parts[1]
                self.requests.append(f"{method} {target}")
                if method == "GET":
                    status = self.get_status
                    body = (
                        json.dumps({"jobs": self.jobs}).encode("utf-8")
                        if status == 200
                        else b"{}"
                    )
                else:
                    status = (
                        500 if target == self.ack_fail_target else self.ack_status
                    )
                    body = b'{"ok": true}' if status == 200 else b"{}"
                reason = "OK" if 200 <= status < 300 else "ERR"
                header = (
                    f"HTTP/1.1 {status} {reason}\r\n"
                    "Content-Type: application/json\r\n"
                    f"Content-Length: {len(body)}\r\n"
                    "Connection: close\r\n\r\n"
                ).encode("ascii")
                conn.sendall(header + body)

    def close(self) -> None:
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=2)


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )


def patch_clock() -> None:
    import core.messaging.messenger as messenger_mod
    import core.schemas as schemas

    messenger_mod.now_local = lambda: FIXED
    schemas.now_local = lambda: FIXED
    schemas.Message.model_fields["id"].default_factory = (
        lambda: FIXED.strftime("%Y%m%d_%H%M%S_%f")
    )
    schemas.Message.model_fields["timestamp"].default_factory = lambda: FIXED
    schemas.Message.model_rebuild(force=True)


def snapshot_inbox_files(data: Path) -> list[dict[str, str]]:
    files: list[dict[str, str]] = []
    inbox = data / "shared" / "inbox"
    if not inbox.exists():
        return files
    for path in sorted(inbox.rglob("*")):
        if not path.is_file():
            continue
        relative = path.relative_to(data).as_posix()
        files.append(
            {
                "path": f"<DATA>/{relative}",
                "content": path.read_text(encoding="utf-8"),
            }
        )
    return files


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: enclave_delivery.py <out-dir>")
    out_dir = Path(sys.argv[1])
    work_root = Path(tempfile.mkdtemp(prefix="ed-"))
    gateways: list[FakeGateway] = []
    try:
        data = work_root / "data"
        sockets = work_root / "sockets"
        sockets.mkdir(parents=True)
        (data / "animas" / "worker").mkdir(parents=True)
        os.environ["ANIMAWORKS_DATA_DIR"] = str(data)

        patch_clock()
        from core.config.io import load_config
        from core.messaging.messenger import Messenger
        from server.enclave_delivery import (
            _delivery_id,
            deliver_undelivered_once,
        )

        data_jobs = [
            {
                "job_id": "job-1",
                "from_anima": "worker",
                "case_id": "case-1",
                "status": "done",
                "facts": [
                    {"fact": "Masked fact A", "evidence": ["record:1", "record:2"]},
                    {"fact": "Second fact without evidence"},
                ],
                "audit_id": "audit-1",
            },
            {
                "job_id": "job 2/特殊",
                "from_anima": "ghost",
                "case_id": "case-2",
                "status": "done",
                "facts": [],
            },
            {
                "job_id": "job-0",
                "from_anima": "worker",
                "case_id": "case-0",
                "status": "done",
                "facts": [{"fact": "Would overwrite existing delivery"}],
            },
            {
                "job_id": "job-1",
                "from_anima": "worker",
                "case_id": "case-1",
                "status": "done",
                "facts": [{"fact": "Duplicate delivery is idempotent"}],
            },
            {"from_anima": "worker", "status": "done"},
        ]
        ops_jobs = [
            {
                "job_id": "job-ops",
                "from_anima": "worker",
                "status": "",
                "facts": [{"fact": "Ops fact", "evidence": ["evidence:ops"]}],
                "error": "gateway failed",
            },
            {
                "job_id": "job-ops-unknown",
                "from_anima": "ghost",
                "case_id": "case-ops",
                "status": "done",
            },
        ]

        data_sock = sockets / "data.sock"
        ops_sock = sockets / "ops.sock"
        flaky_sock = sockets / "flaky.sock"
        missing_sock = sockets / "missing.sock"
        gateways.append(FakeGateway(data_sock, jobs=data_jobs))
        gateways.append(
            FakeGateway(
                ops_sock,
                jobs=ops_jobs,
                ack_fail_target="/v1/ask/job-ops-unknown/ack",
            )
        )
        gateways.append(FakeGateway(flaky_sock, get_status=500))

        config_value = {
            "locale": "ja",
            "enclave": {"enabled": False},
            "enclaves": {
                "data": {
                    "socket_path": str(data_sock),
                    "allowed_animas": ["worker", "ghost"],
                    "timeout_s": 900,
                },
                "Ops Team!": {
                    "socket_path": str(ops_sock),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900,
                },
                "flaky": {
                    "socket_path": str(flaky_sock),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900,
                },
                "missing": {
                    "socket_path": str(missing_sock),
                    "allowed_animas": ["worker"],
                    "timeout_s": 900,
                },
            },
        }
        write_json(data / "config.json", config_value)
        config = load_config(data / "config.json")

        # Seed an already-delivered / already-acked job before the batch runs.
        seed = Messenger(data / "shared", "enclave-data")
        seed.send(
            to="worker",
            content="already acked content",
            intent="report",
            source="human",
            delivery_id=_delivery_id("data", "job-0"),
        )

        anima_names = sorted(
            entry.name for entry in (data / "animas").iterdir() if entry.is_dir()
        )
        warnings: dict[str, str] = {}
        delivered_count = deliver_undelivered_once(
            config.enclaves,
            anima_names,
            data / "shared",
            warning_state=warnings,
        )

        gateways_by_name = {
            "data": gateways[0],
            "Ops Team!": gateways[1],
            "flaky": gateways[2],
        }
        snapshot = {
            "delivered_count": delivered_count,
            "warnings": [[key, state] for key, state in warnings.items()],
            "inbox_files": snapshot_inbox_files(data),
            "requests": [
                {
                    "enclave": name,
                    "requests": list(gateways_by_name[name].requests)
                    if name in gateways_by_name
                    else [],
                }
                for name in config.enclaves
            ],
        }
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "snapshot.json").write_text(
            json.dumps(snapshot, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
    finally:
        for gateway in gateways:
            gateway.close()
        shutil.rmtree(work_root, ignore_errors=True)


if __name__ == "__main__":
    main()
