FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p thor && cp target/release/thor /thor

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git jq \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /thor /usr/local/bin/thor
COPY testbed/run.sh testbed/thor.toml testbed/permissions.toml /testbed/
CMD ["/testbed/run.sh"]
