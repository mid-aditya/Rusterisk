# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder

WORKDIR /src

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        cmake \
        pkg-config \
        libssl-dev \
        libopus-dev \
        clang \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY patches ./patches
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p pbx-server \
    && cp target/release/pbx-server /tmp/pbx-server

FROM debian:bookworm-slim

ARG RUSTERISK_VERSION=0.1.0
LABEL org.opencontainers.image.title="Rusterisk" \
      org.opencontainers.image.description="Rust-native IP-PBX" \
      org.opencontainers.image.version="${RUSTERISK_VERSION}" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        libssl3 \
        libopus0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin rusterisk

COPY --from=builder /tmp/pbx-server /usr/local/bin/pbx-server
COPY config.toml.example /etc/rusterisk/config.toml

ENV RUSTERISK_CONFIG=/etc/rusterisk/config.toml

EXPOSE 5060/udp 5060/tcp 5061/tcp 8080/tcp 8443/tcp 8081/tcp 9090/tcp 3478/udp 20000-20100/udp
VOLUME ["/var/lib/rusterisk"]
STOPSIGNAL SIGINT
USER rusterisk

ENTRYPOINT ["pbx-server"]
