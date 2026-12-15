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

COPY Cargo.toml ./
COPY patches ./patches
COPY crates ./crates

RUN cargo build --release -p pbx-server

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        libssl3 \
        libopus0 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin rusterisk

COPY --from=builder /src/target/release/pbx-server /usr/local/bin/pbx-server
COPY config.toml.example /etc/rusterisk/config.toml

ENV RUSTERISK_CONFIG=/etc/rusterisk/config.toml

EXPOSE 5060/udp 5060/tcp 20000-20100/udp
STOPSIGNAL SIGINT
USER rusterisk

ENTRYPOINT ["pbx-server"]
