#!/usr/bin/env bash
# Verify every input, including cache hits. Only --fetch permits downloads.
set -euo pipefail
fetch=false
if [[ ${1:-} == --fetch ]]; then
    fetch=true
    shift
fi
[[ $# == 1 ]] || { echo "Usage: $0 [--fetch] INPUT_DIR" >&2; exit 2; }
if $fetch; then
    mkdir -p "$1"
fi
cd "$1"

verify() {
    printf '%s  %s\n' "$1" "$2" | sha256sum --check -
}

prepare() {
    local file=$1 digest=$2 url
    shift 2
    if [[ -f $file ]] && verify "$digest" "$file"; then
        return
    fi
    if ! $fetch; then
        echo "Missing or invalid parity input: $file" >&2
        exit 1
    fi
    for url in "$@"; do
        curl -q --fail --silent --show-error --location --proto '=https' \
            --retry 3 --connect-timeout 15 --max-time 300 -o "$tmp/part" "$url"
        cat "$tmp/part" >> "$tmp/$file"
    done
    verify "$digest" "$tmp/$file"
    mv -T "$tmp/$file" "$file"
}

if $fetch; then
    tmp=$(mktemp -d .parity.XXXXXXXX)
    trap 'rm -rf "$tmp"' EXIT
fi
prepare Flux-amd64-v9.1.0.tar.gz 346416eb1678ea50c155b6373f3459a8645b2dfa71181a55365bef1f5e416321 \
    https://github.com/RunOnFlux/fluxd/releases/download/v9.1.0/Flux-amd64-v9.1.0.tar.gz

# Flux publishes each parameter in two parts. Check the joined file against
# the same digests as scripts/run_shielded_tests.sh. C++ also needs Sprout.
params=https://images.runonflux.io/fluxd/chain-params
prepare sapling-spend.params 8e48ffd23abb3a5fd9c5589204f32d9c31285a04b78096ba40a79b75677efc13 \
    "$params/sapling-spend.params.part."{1,2}
prepare sapling-output.params 2f0ebbcbb9bb0bcffe95a397e7eba89c29eb4dde6191c339db88570e3f3fb0e4 \
    "$params/sapling-output.params.part."{1,2}
prepare sprout-groth16.params b685d700c60328498fbde589c8c7c484c722b788b265b72af448a5bf0ee55b50 \
    "$params/sprout-groth16.params.part."{1,2}
