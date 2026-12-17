# AnimaWorks v2

A small Rust orchestrator for concurrent AI agents. Experimental, built and tested on macOS. The goal is to retain [AnimaWorks](https://github.com/xuiltul/animaworks) data compatibility while removing Python from the build, test and runtime paths.

**Status** — The native CLI and queue run independently. The existing web UI, full worker permissions and several integrations still depend on a separate v1 checkout. Do not run two schedulers against the same data.

- [Python依存をゼロにする移行計画](docs/python-free.md)
- [起動方法・互換モード・検証手順](docs/operations.md)

## Local smoke test

Use stable Rust with Cargo. This test uses a disposable profile, starts no autonomous jobs and makes no model calls.

```sh
cargo test --locked
cargo build --locked
(
  set -eu
  umask 077
  d=$(mktemp -d)
  mkdir -p "$d/data/animas/example"
  printf '%s\n' '{"model":"test","enabled":true}' > "$d/data/animas/example/status.json"
  bin=target/debug/animaworks-v2
  "$bin" "$d/data" "$d/state" 0 &
  pid=$!
  trap 'kill -TERM "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
  for _ in $(seq 1 100); do
    test -S "$d/state/api.sock" && break
    sleep 0.1
  done
  "$bin" client "$d/state" health
  "$bin" client "$d/state" animas
)
```

The Unix socket grants local owner access. Keep the state directory private. The compatibility mode can change real v1 data. Use an isolated test environment first.

## License

Apache-2.0. Derived from AnimaWorks. Vendored [marked](vendor/marked/LICENSE.md) retains its own license.
