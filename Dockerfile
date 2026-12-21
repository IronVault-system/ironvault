# syntax=docker/dockerfile:1

# Base image with Rust toolchain and C compiler (needed by zstd-sys and ring).
FROM rust:1-slim-bookworm AS base
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY apps ./apps

# Run the workspace test suite: docker build --target test -t ironvault-test .
FROM base AS test
RUN cargo test --locked --workspace --no-run
CMD ["cargo", "test", "--locked", "--workspace"]

# Build release binaries.
FROM base AS build
RUN cargo build --release --locked --bins

# Minimal runtime image containing the server and CLI agent.
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --uid 10001 ironvault
COPY --from=build /src/target/release/ironvault-server /usr/local/bin/ironvault-server
COPY --from=build /src/target/release/ironvault-agent /usr/local/bin/ironvault-agent
USER ironvault
EXPOSE 8443
ENTRYPOINT ["ironvault-server"]
CMD ["run", "--config", "/etc/ironvault/server.toml"]
