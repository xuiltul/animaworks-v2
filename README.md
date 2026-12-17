# AnimaWorks v2

A small Rust orchestrator for concurrent AI agents. Experimental. Developed on macOS and tested on Linux. The goal is to retain [AnimaWorks](https://github.com/xuiltul/animaworks) data compatibility while removing Python from the build, test and runtime paths.

**Status** — The server, scheduler, authorization checks and service adapters run in Rust. This repository includes the browser UI. Native mode does not use a v1 server. Production migration still requires verification of permissions, external jobs and provider capabilities. Do not run two schedulers against the same data.

- [Python依存をゼロにする移行計画](docs/python-free.md)
- [起動方法・データ移行・検証手順](docs/operations.md)
- [Rust の業務ツールと検証手順](docs/operation-tools.md)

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

The Unix socket grants local owner access. Keep the state directory private. Native mode can change existing data. Set `AW_V2_READ_ONLY=1` for an initial preview using a new state directory. Use an isolated test environment first.

## License

Apache-2.0. Derived from AnimaWorks. The [browser UI](static/) is adapted from the [upstream static tree](https://github.com/xuiltul/animaworks/tree/0840f51fe839873144caf30ae0225c7d85475148/server/static). See [third-party notices](NOTICE.md). Vendored [marked](vendor/marked/LICENSE.md) retains its own license.
