# Operations Runbook

Read the [upgrade and recovery guide](UPGRADING.md) before changing versions. It covers signing halts, backup bundles and index coverage.

These procedures cover a test deployment. Use an isolated data directory and keep production keys and funds separate until validation, recovery and independent review are complete.

## Build from source

From the repository root:

```bash
cargo build -p fluxd --release --locked --bins
```

This produces `target/release/fluxd-rust`, `target/release/fluxd`, and `target/release/fluxd-cli`.

## Docker

Follow the [container guide](CONTAINERS.md) to prepare the data directory, start the service and check RPC and dashboard health from inside the container.

## Systemd service (recommended for long-running nodes)

A hardened example unit is provided at [`contrib/systemd/fluxd.service`](../contrib/systemd/fluxd.service):

```bash
sudo install -m 0755 target/release/fluxd-rust /usr/local/bin/fluxd-rust
sudo install -m 0755 target/release/fluxd /usr/local/bin/fluxd
sudo install -m 0755 target/release/fluxd-cli /usr/local/bin/fluxd-cli
sudo install -m 0644 contrib/systemd/fluxd.service /etc/systemd/system/fluxd.service
sudo systemctl daemon-reload
sudo systemctl enable --now fluxd
```

Defaults in the example unit:
- Data is stored under `/var/lib/fluxd` (`StateDirectory=fluxd`).
- RPC (`127.0.0.1:16124`) and dashboard (`127.0.0.1:18080`) bind to loopback by default. Keep the dashboard on loopback and tunnel over SSH if remote access is needed.

Follow logs via journald:

```bash
sudo journalctl -u fluxd -f
```

## Running with Tor privacy mode

With a local Tor daemon listening on `127.0.0.1:9050`:

```bash
fluxd-rust --tor
```

Or add `tor=1` to `flux.conf`. Tor mode is strictly fail-closed: it routes all outbound P2P connections over Tor with per-connection stream isolation, disables the clearnet P2P listener and OS DNS seeds, and refuses to fall back to clearnet if Tor is unreachable.

## Data directory layout

Inside `--data-dir` (default `~/.fluxd-rust`):

- `db/` — Fjall consensus state and secondary indexes.
- `blocks/` — block and undo flatfiles.
- `.lock` — exclusive file lock preventing two daemon instances from sharing a data directory.
- `flux.conf` — node configuration.
- `rpc.cookie` / `.cookie` — auto-generated HTTP Basic Auth cookie when explicit `rpcuser`/`rpcpassword` are not set.
- `peers.dat` / `banlist.dat` — cached peer book and active peer bans.
- `wallet.dat`, `pq_vault.json`, `ssp_vault.json` — **sensitive wallet and vault key material** (back these up before any data maintenance).

## Graceful shutdown

Send `SIGTERM` / `SIGINT` or invoke the RPC stop command:

```bash
fluxd-cli stop
```

## Logging & telemetry

- Default verbosity is `info` (`--log-level debug|trace` for deeper diagnostics).
- Structured JSON logs: `--log-format json`.
- Local dashboard & Prometheus metrics: `http://127.0.0.1:18080/stats`, `/metrics`, and `/healthz` (see [`TELEMETRY.md`](TELEMETRY.md)).
- Optional per-request block download tracing: `export FLUXD_LOG_BLOCK_REQUESTS=1`.

## Snapshots

Export a state snapshot from a synced node. Preserve the printed SHA-256 checksum separately.

```bash
fluxd-rust snapshot export /path/to/flux-snapshot.bin
```

Import a snapshot into an empty chain DB, verifying its SHA-256 digest in a single pass:

```bash
fluxd-rust snapshot import /path/to/flux-snapshot.bin --expected-checksum <sha256>
```

### Local snapshot import over RPC

Start the import listener on an empty persistent data directory before the node's first normal startup.

```bash
fluxd-rust snapshot serve --data-dir /path/to/new-node
```

In another terminal, use the same network, data directory and RPC port. Obtain the expected SHA-256 digest from a trusted source independent of the snapshot download.

```bash
fluxd-cli -datadir=/path/to/new-node loadtxoutset /path/to/flux-snapshot.bin "$EXPECTED_SHA256"
```

The listener accepts only authenticated `loadtxoutset` requests on loopback and exits after a successful import. It refuses a populated database. Start the node normally with the same data directory, then use `getchainstates` to monitor background verification, which is enabled by default for this RPC.

Snapshot nodes retain the imported headers and state. Historical block bodies through the snapshot height are unavailable. The node checks the imported base on startup and refuses reorgs that would disconnect it. A full historical replay requires a separate sync from genesis.

## Reindex & resync

If `blocks/` is intact and only `db/` or secondary indexes need rebuilding (e.g., after a schema version bump), reindex from local flatfiles without redownloading the chain:

```bash
fluxd-rust --reindex
```

Selective secondary-index rebuilds:

```bash
fluxd-rust --reindex-txindex --reindex-spentindex --reindex-addressindex
```

For a fresh sync, prefer a new data directory. `--resync` discards the local chainstate and block files. Before using it, stop the node and keep an offline copy of the complete directory including configuration, wallet history and signing state. See the [wallet bundle procedure](UPGRADING.md#wallet-backup-and-restore).

## Smoke tests & shielded proof tests

- Shielded proof verification tests (`#[ignore]` by default because they require Sapling/Sprout parameters):
  ```bash
  ./scripts/run_shielded_tests.sh
  # Or with pre-staged parameters:
  ./scripts/run_shielded_tests.sh --params-dir /path/to/zcash-params --no-fetch
  ```
- Regtest shielded wallet smoke test:
  ```bash
  ./scripts/shielded_wallet_smoke_test.sh --network regtest
  ```
- P2P inbound mempool probe:
  ```bash
  ./scripts/p2p_mempool_probe.sh --addr 127.0.0.1:16125
  ```

## Compare the two regtest daemons

C++ v9.1.0 mines PoN at height 1 on regtest and counts difficulty and reward intervals from the configured height of -1. The transaction branch ID and FluxNode expiration rules still follow the regtest upgrade table. Use `--regtest --regtest-pon` in a fresh test directory to reproduce this behavior. The option is unavailable on mainnet and testnet. Regular Rust regtest keeps its PoW schedule. The two regtest modes use different directories and cannot reopen each other's history.

The integration test starts temporary local nodes. Supply a verified C++ v9.1.0 release, its public proving parameters, and the LevelDB reader built below. Run in an isolated network namespace with loopback enabled. The test compares genesis, a rejected target, a competing branch, the first retarget, the first subsidy reduction, a restart and both UTXO commitments.

```sh
export FLUXD_BIN_DIR="$PWD/target/release"
export FLUX_CPP_BIN_DIR="$CPP_COPY/bin"
export FLUX_CPP_UTXO_READER="$CPP_COPY/flux-utxo-reader"
export FLUXD_PARAMS_DIR="$PARAMETER_COPY"
unshare -Urn sh -ec 'ip link set lo up && exec python3 -B scripts/test_cpp_differential.py'
```

## Compare an offline C++ UTXO snapshot

The C++ v9.1.0 RPC does not emit `utxo_commitment_v1`. Use `scripts/shadow_sync_compare.py --check-utxo` for shared live RPC fields. Its stricter `--require-utxo-commitment` option needs V1 support on both sides.

For an independent V1 comparison, first record the raw `gettxoutsetinfo` JSON from each node at the same height and block hash. Stop the test nodes cleanly. Keep the C++ `chainstate` directory with its corresponding JSON. Use an offline test copy on a POSIX filesystem with room for one more copy. Never point this tool at a running node.

Build the small test reader using a C++17 compiler and LevelDB development headers. These are only needed for the comparison. Run from the repository root.

```sh
c++ -std=c++17 -O2 scripts/cpp_utxo_stream.cpp -lleveldb -pthread -o "$CPP_COPY/flux-utxo-reader"
python3 -B scripts/cpp_utxo_commitment.py \
  --reader "$CPP_COPY/flux-utxo-reader" --chainstate "$CPP_COPY/chainstate" \
  --cpp-info "$CPP_COPY/gettxoutsetinfo.json" --rust-info "$RUST_COPY/gettxoutsetinfo.json"
```

The wrapper takes the C++ database lock, copies its table, journal and manifest files into a private temporary directory, then releases the lock. LevelDB opens only that temporary copy. The reader streams the database tip and compressed transaction rows. The wrapper reconstructs outpoints, amounts, scripts, creation heights and coinbase flags, checks the counts and integer total against C++, and compares its V1 digest to Rust. A mismatch or incomplete input exits with an error. Verify shielded pools and FluxNode state separately.
