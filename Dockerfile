FROM node:22-bookworm-slim AS web
WORKDIR /src
COPY scripts/web scripts/web
RUN cd scripts/web && npm ci --ignore-scripts && node node_modules/esbuild/install.js
COPY static static
RUN cd scripts/web && npm run build
FROM rust:slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs && cargo fetch --locked && ! command -v python3 && ! command -v python
COPY src src
COPY vendor vendor
COPY tests tests
COPY templates templates
COPY assets assets
COPY scripts scripts
COPY static static
RUN --mount=type=cache,target=/src/target cargo build --release --locked && cp target/release/animaworks-v2 target/release/aw-job /usr/local/bin/
# The tests drive stand-in workers written in Python; the product build above has none.
FROM build AS test
RUN apt-get update && apt-get install -y --no-install-recommends python3 git curl procps && useradd -m -u 1000 tester
# Model fallback only checks that the CLI is installed, so its tests get an empty one below.
RUN mkdir /opt/cli && printf '#!/bin/sh\nexit 0\n' > /opt/cli/claude && chmod 755 /opt/cli/claude
# Some tests rely on file permissions, which root would ignore.
USER tester
# Paths under /tmp count as outside the test data only when the data lives elsewhere.
ENV TMPDIR=/home/tester/t
RUN mkdir $TMPDIR
# The skipped tests compare against a v1 checkout or the machine that recorded the fixtures.
RUN --mount=type=cache,id=aw-test-target,target=/src/target,uid=1000 cargo build --locked && env CARGO_BIN_EXE_animaworks-v2=/src/target/debug/animaworks-v2 cargo test --locked -- \
  --skip mixed_v1_writes_rust_claims_finishes_v1_reads_back \
  --skip golden_sdk_argv_env_and_settings_parity \
  --skip golden_config_and_hooks_for_three_sandbox_variants \
  --skip engine_and_mcp_env_match_v1_golden \
  --skip golden_matches_v1_command_config_and_requests \
  --skip vault_golden_vectors_and_cross_compatibility \
  --skip v1_read_marker_parses_rust_written_file \
  --skip golden_web_api \
  --skip cycle_stream_chunks_match_v1_golden \
  --skip stream_disconnect_fallback_routable_cause_swaps_without_stream_retry \
  && PATH="/opt/cli:$PATH" cargo test --locked cycle_stream
FROM debian:bookworm-slim
COPY --from=build /usr/local/bin/animaworks-v2 /usr/local/bin/
COPY --from=build /usr/local/bin/aw-job /usr/local/bin/
COPY --from=web /src/static /opt/aw/static
ENV AW_V2_STATIC=/opt/aw/static
ENTRYPOINT ["animaworks-v2"]
