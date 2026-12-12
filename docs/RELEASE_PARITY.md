# Release parity checks

The existing CI release build checks wallet restore and C++ UTXO commitment
vectors on pushes to main, pull requests to main and manual CI runs.
The draft release waits for one Linux job to check the packaged daemon against
Flux v9.1.0, run Clippy and tests without default features, sync a
validator and spend a Sapling note. Manual **Release parity** runs and independent `v*` tag pushes
exercise the same checks with a locally built operator.

The draft workflow waits for this check before attesting or attaching the archives.
Rerunning it for an already published version skips the builds and uploads. The public
inputs use a separate cache keyed on the input script. Each run verifies the checksums
even on a cache hit.

## Offline reproduction

Use x86-64 Linux with the pinned Rust toolchain and Clippy, cached Cargo dependencies,
Python 3, a C++17 compiler, LevelDB headers and library (`libleveldb-dev`),
`ip` and `unshare`. From the repository root, put `Flux-amd64-v9.1.0.tar.gz`,
`sapling-spend.params`, `sapling-output.params` and `sprout-groth16.params`
in `target/parity-inputs/`. C++ needs Sprout at startup.

For a cold cache, use these two commands while connected. Skip both offline.

```bash
scripts/parity_inputs.sh --fetch target/parity-inputs
cargo fetch --locked --target "$(rustc -vV | awk '/^host:/ {print $2}')"
```

Run the checks with only loopback enabled. The runner checks all four SHA-256
digests before extraction, uses temporary node data and shares Cargo output
under `target/parity/`. A missing or corrupt input fails the run.

```bash
unshare -Urn bash -ec '
  ip link set lo up
  exec scripts/test_parity.sh target/parity-inputs
'
```

To check a packaged operator, pass the directory containing
`fluxd-rust-linux-x86_64.tar.gz` and its `.sha256` file as the second
argument to `scripts/test_parity.sh`.
