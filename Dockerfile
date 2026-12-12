# Pin the multi-platform indexes. See docs/CONTAINERS.md for refresh checks.
FROM docker.io/library/rust:1.99.1-bookworm@sha256:e6f2cff35d0f309acf8433b4f05878ed77092602c5065cc81801177da0bb3a9c AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    cmake \
    perl \
    pkg-config \
    python3 \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Use the compiler installed in the image without fetching rustfmt and Clippy.
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}
COPY Cargo.toml Cargo.lock rust-toolchain.toml VERSION ./
# Keep the serial curve backend flags. RUSTFLAGS can override them.
COPY .cargo/config.toml ./.cargo/config.toml
COPY scripts/check_release_backend.py ./scripts/
COPY crates/ ./crates/

# Propagate Cargo failures even if the curve build script already succeeded.
SHELL ["/bin/bash", "-o", "pipefail", "-c"]
ARG CARGO_BUILD_JOBS=2
RUN cargo build -p fluxd --release --locked --jobs "${CARGO_BUILD_JOBS:-2}" --bins --message-format=json-render-diagnostics | \
    python3 -B scripts/check_release_backend.py
RUN test "$(target/release/fluxd-rust --version)" = "fluxd-rust $(cat VERSION)"

FROM docker.io/library/debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
  && rm -rf /var/lib/apt/lists/*

RUN useradd -r -U -u 10001 -m -d /home/fluxd fluxd \
  && install -d -o fluxd -g fluxd -m 0700 /data

COPY --from=builder /src/target/release/fluxd-rust /usr/local/bin/fluxd-rust
COPY --from=builder /src/target/release/fluxd /usr/local/bin/fluxd
COPY --from=builder /src/target/release/fluxd-cli /usr/local/bin/fluxd-cli

USER fluxd
WORKDIR /data
# Check that all three binaries load with the runtime libraries as the service user.
RUN fluxd-rust --version && fluxd --version && fluxd-cli --version
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD ["curl", "--noproxy", "*", "-fsS", "http://127.0.0.1:18080/healthz"]

# Use docker exec for local RPC. Inbound P2P requires explicit opt-in.
ENTRYPOINT ["/usr/local/bin/fluxd-rust"]
CMD ["--headless", "--network", "mainnet", "--data-dir", "/data", "--params-dir", "/data/params", "--no-p2p-listen", "--rpc-addr", "127.0.0.1:16124", "--dashboard-addr", "127.0.0.1:18080"]
