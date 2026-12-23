"""v1's hub app on its own, for the Rust server's `/hub` bridge (`src/hub_bridge.rs`).

v1's server mounts `core/hub/mcp_app.py` at `/hub` and, when the hub is enabled, runs
`core.hub.silence.silence_alert_loop` (v1 `server/app.py` 1536-1540 and its lifespan). The
Rust server does not have them yet, so this serves exactly that, from the v1 release, on
127.0.0.1 only; the Rust server forwards `/hub/*` here when `AW_V2_HUB_UPSTREAM` is set.

Run with the v1 release on PYTHONPATH and v1's venv:
    ANIMAWORKS_DATA_DIR=~/.animaworks python hub_sidecar.py --port 18503
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import logging
import threading
from pathlib import Path

import uvicorn
from starlette.applications import Starlette
from starlette.routing import Mount

from core.config.models import load_config
from core.hub.mcp_app import build_hub_mcp_app
from core.paths import get_shared_dir


def build_app() -> Starlette:
    shared_dir = Path(get_shared_dir())
    hub_app, session_manager = build_hub_mcp_app(lambda: shared_dir)

    @contextlib.asynccontextmanager
    async def lifespan(_app: Starlette):
        async with session_manager.run():
            stop = threading.Event()
            task = None
            if load_config().hub.enabled:
                from core.hub.silence import silence_alert_loop

                task = asyncio.create_task(silence_alert_loop(shared_dir, stop), name="hub-silence-alerts")
                logging.getLogger(__name__).info("Hub silence alerts started")
            try:
                yield
            finally:
                stop.set()
                if task is not None:
                    task.cancel()
                    with contextlib.suppress(asyncio.CancelledError, Exception):
                        await task

    return Starlette(routes=[Mount("/hub", app=hub_app)], lifespan=lifespan)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--port", type=int, default=18503)
    args = parser.parse_args()
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s %(message)s")
    # 127.0.0.1 only: members reach it through the Rust server's `/hub`.
    uvicorn.run(build_app(), host="127.0.0.1", port=args.port, log_level="info")


if __name__ == "__main__":
    main()
