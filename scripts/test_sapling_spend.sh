#!/usr/bin/env bash
# Run the real wallet spend offline with just the two pre-provisioned public files.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
params="$(cd "${1:-${FLUXD_PARAMS_DIR:-$HOME/.zcash-params}}" && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/fluxd-sapling.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$work/home" TMPDIR="$work/tmp" FLUXD_PARAMS_DIR="$work/params"
export XDG_CONFIG_HOME="$HOME/.config" XDG_DATA_HOME="$HOME/.local/share" XDG_CACHE_HOME="$HOME/.cache"
mkdir -p "$HOME" "$TMPDIR" "$FLUXD_PARAMS_DIR"
for name in sapling-spend.params sapling-output.params; do
    [[ -f "$params/$name" ]] || { echo "Missing $params/$name" >&2; exit 1; }
    ln -s "$params/$name" "$FLUXD_PARAMS_DIR/$name"
done

cd "$root"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" RAYON_NUM_THREADS="${RAYON_NUM_THREADS:-2}"
for test_name in \
    proving::tests::retry_and_concurrent_initialization_share_one_verified_prover \
    rpc::tests::zsendmany_spends_sapling_note_to_transparent_output; do
    cargo test -p fluxd --locked --lib "$test_name" -- \
        --ignored --exact --test-threads=1 --format pretty --color never | tee "$work/result"
    # An exact filter with no matches also exits successfully.
    grep -Fq "test $test_name ... ok" "$work/result"
done
