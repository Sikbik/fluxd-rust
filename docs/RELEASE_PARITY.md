# Release parity checks

The regular test job checks the comparison script and dashboard metrics.
The existing CI release build checks wallet restore and C++ UTXO commitment
vectors on pushes to main, pull requests to main and manual CI runs.
The draft release waits for one Linux job to check the packaged daemon against
Flux v9.1.0, run Clippy and tests without default features, sync a
validator and spend a Sapling note. Manual **Release parity** runs and independent `v*` tag pushes
exercise the same checks with a locally built operator.

The regtest comparison follows both daemons through a competing branch.
They must accept a split coinbase at height 5 and reject that split when
deterministic payments start at height 100. Rust then signs a transparent
payment using its local UTXO. Both daemons must accept the transaction.
Rust must remove it from the mempool after mining and report the exact change.
The C++ wallet must confirm the same transaction and amount. Both ledgers
must agree at height 106, including an independent read of the stopped C++
database. Restarting Rust with a selective rebuild checks all five indexes
against the payment and its chain history.

On Linux, the validator test snapshots the network namespace's TCP listeners
before startup and checks again at the target height. Existing peer listeners
are allowed. A new listener fails the test even when the validator protects
its file descriptors. Run the test in a dedicated loopback namespace.

The comparison also checks Sprout and Sapling address fields, Sapling wallet
ownership and the decoded fields of a synthetic Sapling v4 transaction.
The Sapling spend runs separately with real proving parameters. The stock
v9.1.0 regtest network keeps the Acadia upgrade disabled, so this test
cannot demonstrate cross-wallet Sapling receipt.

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

## Extended storage check

Run this Unix test locally to keep three readers active while the writer
disconnects and reconnects a regtest block 4,096 times. The usual test suite
uses 32 rounds. The test compares each snapshot with both complete chain
states, checks individual coin reads during stable periods and verifies the
final state after reopening the temporary Fjall database.

```bash
FLUXD_TEST_PUBLICATION_ROUNDS=4096 python3 -B scripts/test_isolated.py \
  cargo test --locked -p fluxd --lib fjall_readers_see_complete_tips
```

## Full-disk recovery on Linux

This optional drill requires a non-root user, unprivileged user and mount
namespaces, and 4 KiB pages. Use the verified inputs from the offline
check above. Run from the project root with release binaries available.

```bash
(
  set -euo pipefail
  scripts/parity_inputs.sh target/parity-inputs
  export FLUXD_PARAMS_DIR="$PWD/target/parity-inputs"
  export FLUXD_BIN_DIR="$PWD/target/release"
  FLUX_CPP_BIN_DIR="$(mktemp -d)"
  export FLUX_CPP_BIN_DIR
  trap 'rm -rf -- "$FLUX_CPP_BIN_DIR"' EXIT
  tar -xzf "$FLUXD_PARAMS_DIR/Flux-amd64-v9.1.0.tar.gz" -C "$FLUX_CPP_BIN_DIR" fluxd flux-cli
  unshare -Urnm bash -ec '
    ip link set lo up
    mount --make-rprivate /
    exec python3 -B scripts/test_disk_recovery.py -v
  '
)
```

The drill limits each temporary block directory to an 8 KiB tmpfs. It
requires a real out-of-space error and a failed daemon exit during both
RPC block submission and initial sync. After restoring space in place,
each database must reopen at a committed state, pass `verifychain` and
rejoin the same tip with identical UTXO commitments. This measures process
recovery with a full filesystem. Physical power failure needs a separate
hardware test.

## Upgrade from 0.4.0

With both releases available locally, run the following on Linux. Each binary
directory must contain `fluxd-rust` and `fluxd-cli`. The test creates its own
temporary regtest data and uses loopback only.

```bash
FLUXD_OLD_BIN_DIR=/path/to/0.4.0 FLUXD_BIN_DIR="$PWD/target/release" \
  unshare -Urn bash -ec 'ip link set lo up; exec python3 -B scripts/test_upgrade.py'
```

The drill checks that old indexes stay unavailable until a rebuild. It queries
all five indexes before the rebuild, after the rebuild and after a restart.
It also checks the offline database counters, resumes a pending V3 state verification and
imports the same legacy snapshot with both the file checksum and the old
state commitment pinned. These checks use regtest genesis. A historical
database also needs a separate replay.
