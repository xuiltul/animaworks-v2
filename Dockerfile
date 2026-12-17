FROM rust:slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main(){}' > src/main.rs && cargo fetch --locked && ! command -v python3 && ! command -v python
COPY src src
COPY vendor vendor
COPY tests tests
COPY templates templates
COPY static static
RUN --mount=type=cache,target=/src/target cargo test --locked && cargo build --release --locked && cp target/release/animaworks-v2 target/release/aw-job /usr/local/bin/
FROM debian:bookworm-slim
COPY --from=build /usr/local/bin/animaworks-v2 /usr/local/bin/
COPY --from=build /usr/local/bin/aw-job /usr/local/bin/
COPY --from=build /src/static /opt/aw/static
ENV AW_V2_STATIC=/opt/aw/static
ENTRYPOINT ["animaworks-v2"]
