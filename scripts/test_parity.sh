#!/usr/bin/env bash
# Run in a Linux network namespace with only loopback enabled.
set -euo pipefail
if (( $# < 1 || $# > 2 )); then
    echo "Usage: $0 INPUT_DIR [LINUX_RELEASE_ARTIFACT_DIR]" >&2
    exit 2
fi
inputs=$(realpath "$1")
artifact=${2:+$(realpath "$2")}
cd "$(dirname "${BASH_SOURCE[0]}")/.."
python3 -B - <<'CHECK'
import socket
if {name for _, name in socket.if_nameindex()} != {"lo"}:
    raise SystemExit("Run parity checks in a Linux network namespace with only loopback enabled")
CHECK
scripts/parity_inputs.sh "$inputs"

work=$(mktemp -d "${TMPDIR:-/tmp}/flux-parity.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work/home" TMPDIR="$work/tmp"
export XDG_CONFIG_HOME="$HOME/.config" XDG_DATA_HOME="$HOME/.local/share" XDG_CACHE_HOME="$HOME/.cache"
unset FLUXD_DATA_DIR FLUXD_CONFIG FLUXD_CONF
export FLUX_CPP_BIN_DIR="$work/cpp" FLUX_CPP_UTXO_READER="$work/flux-utxo-reader"
export FLUXD_PARAMS_DIR="$inputs" FLUXD_VALIDATOR_BIN="$work/validator"
mkdir -p "$HOME" "$TMPDIR" "$FLUX_CPP_BIN_DIR"
tar --no-same-owner -xzf "$inputs/Flux-amd64-v9.1.0.tar.gz" -C "$FLUX_CPP_BIN_DIR" fluxd flux-cli
c++ -std=c++17 -O2 scripts/cpp_utxo_stream.cpp -lleveldb -pthread -o "$FLUX_CPP_UTXO_READER"

# Share dependencies with the operator and the Sapling tests. Save the
# validator before another build can replace the identically named binary.
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="${FLUXD_PARITY_TARGET_DIR:-$PWD/target/parity}" CARGO_PROFILE_DEV_DEBUG=0
cargo clippy --locked -p fluxd --no-default-features --all-targets -- \
    -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
python3 -B scripts/test_isolated.py cargo test --locked -p fluxd --no-default-features
cargo build --locked -p fluxd --bin fluxd-rust --no-default-features
cp "$CARGO_TARGET_DIR/debug/fluxd-rust" "$FLUXD_VALIDATOR_BIN"
python3 -B scripts/test_validator.py -v

if [[ -n $artifact ]]; then
    archive=fluxd-rust-linux-x86_64
    (cd "$artifact" && sha256sum --check "$archive.tar.gz.sha256")
    tar --no-same-owner -xzf "$artifact/$archive.tar.gz" -C "$work" "$archive/fluxd-rust" "$archive/fluxd-cli"
    export FLUXD_BIN_DIR="$work/$archive"
else
    cargo build --locked -p fluxd --bin fluxd-rust --bin fluxd-cli
    export FLUXD_BIN_DIR="$CARGO_TARGET_DIR/debug"
fi
# Standalone dispatches and external tags also exercise the two smoke checks.
python3 -B scripts/test_wallet_recovery.py -v
python3 -B scripts/test_cpp_utxo_commitment.py -v
python3 -B scripts/test_cpp_differential.py -v
scripts/test_sapling_spend.sh "$inputs"
