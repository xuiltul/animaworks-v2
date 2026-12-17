#!/usr/bin/env bash
set -euo pipefail
docker run --rm --network none --entrypoint /bin/sh "${1:-animaworks-v2:local}" -ec '
  for program in python python3 pip uv; do
    if command -v "$program"; then exit 1; fi
  done
  umask 077
  aw-job list | grep -qx freshness
  echo "{\"directory\":\"/tmp/data\"}" >/tmp/fresh.json
  aw-job freshness /tmp/fresh.json | grep -q "^MONITOR_STALE"
  chmod 644 /tmp/fresh.json
  if aw-job freshness /tmp/fresh.json 2>/dev/null; then exit 1; fi
  mkdir -p /tmp/data/animas/test
  echo "{\"model\":\"test\",\"enabled\":true}" >/tmp/data/animas/test/status.json
  animaworks-v2 /tmp/data /tmp/state 0 &
  pid=$!
  for i in $(seq 1 100); do
    test -S /tmp/state/api.sock && break
    sleep .1
  done
  animaworks-v2 client /tmp/state health
  kill -TERM "$pid"
  wait "$pid"
'
