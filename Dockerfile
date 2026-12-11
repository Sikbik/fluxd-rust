# For reproducible production images, pin both base images to immutable `@sha256:...` digests
# (for example `rust:1-bookworm@sha256:<digest>` and `debian:bookworm-slim@sha256:<digest>`).
FROM rust:1-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    cmake \
    pkg-config \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Copy only the Rust workspace and Cargo build config to keep build context minimal.
# Note: `.cargo/config.toml` sets `--cfg curve25519_dalek_backend="serial"` to disable the
# AVX-512 SIMD path (RUSTSEC-2026-0620). Do NOT set a custom `RUSTFLAGS` env var without
# preserving `--cfg curve25519_dalek_backend="serial"`, because Cargo replaces rather than
# merges `.cargo/config.toml` rustflags when `RUSTFLAGS` is set.
COPY .cargo/config.toml ./.cargo/config.toml
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

RUN cargo build -p fluxd --release --locked --bins

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
  && rm -rf /var/lib/apt/lists/*

RUN useradd -r -u 10001 -m -d /home/fluxd fluxd \
  && mkdir -p /data \
  && chown fluxd:fluxd /data

COPY --from=builder /src/target/release/fluxd-rust /usr/local/bin/fluxd-rust
COPY --from=builder /src/target/release/fluxd /usr/local/bin/fluxd
COPY --from=builder /src/target/release/fluxd-cli /usr/local/bin/fluxd-cli

USER fluxd
WORKDIR /data

VOLUME ["/data"]

# P2P (mainnet/testnet/regtest), RPC, dashboard HTTP, and ZMQ ports.
EXPOSE 16125 26125 36125 16124 26124 36124 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD curl -sf http://127.0.0.1:8080/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/fluxd-rust"]
# Dashboard binds to loopback (`127.0.0.1:8080`) by default so the local HTTP dashboard is
# not exposed outside the container unless an operator explicitly overrides `--dashboard-addr`.
CMD ["--headless","--network","mainnet","--data-dir","/data","--params-dir","/data/params","--fetch-params","--rpc-addr","0.0.0.0:16124","--dashboard-addr","127.0.0.1:8080"]
