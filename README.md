<div align="center">

<img src="docs/assets/logo.png" alt="" width="84"/>

# fluxd-rust

**A Flux node, wallet and operator toolkit written in Rust**

[![CI](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml)
[![License MIT](https://img.shields.io/badge/License-MIT-2563eb.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.99.1-2eeaa6.svg?logo=rust&logoColor=05100e)](rust-toolchain.toml)

[Quick start](#quick-start) · [Validation](#validation-and-trust) · [Benchmarks](docs/BENCHMARKS.md) · [Node modes](#node-modes) · [Upgrading](docs/UPGRADING.md) · [Documentation](docs/README.md)

</div>

`fluxd-rust` targets the Flux protocol implemented by C++ `fluxd` v9.1.0 (protocol 170021). It validates Proof of Work, Proof of Nodes, deterministic FluxNode state and shielded transactions. The node parallelizes verification and batches storage writes during initial block download (IBD). It can run headless or with a terminal interface.

> **Experimental software.** Use a separate data directory for testing. Keep funds, production signing keys and unattended minting on independently verified infrastructure. Review the [upgrade and recovery notes](docs/UPGRADING.md) before opening an existing database.

## Validation and trust

- **Default sync** checks block bodies and uses authenticated checkpoint ancestry to skip eligible historical transparent scripts. Shielded verification remains enabled. Compact PoW history is bound to locally pinned segment digests. The node retains undo relative to its applied tip.
- **Full script replay** starts with an empty data directory and `--verify-all-scripts`. Changing the flag on an existing node affects future validation only.
- **Snapshots** have no built-in AssumeUTXO trust anchors. Obtain the checksum and any checkpoint from a trusted, independent source. A checksum supplied alongside a file can detect accidental corruption but cannot establish provenance. A node serving an imported state may still be verifying its history. Check `getchainstates` before relying on its results.
- **Index availability** depends on recorded coverage at the current tip. A configured but incomplete index cannot answer authoritative requests. See [index maintenance](docs/INDEXES.md).

### Performance

The [historical benchmark](docs/BENCHMARKS.md) reports **34m 46s** to sync about 3.2 million blocks and **200 MiB RSS** plus **13.6 MiB swap** in a separate steady-state sample. The older default skipped some historical checks and undo writes. These figures are a baseline for measuring the changes in 0.5.0. Disk latency, CPU, peer availability, validation mode and indexes all affect results.

## Quick start

Prebuilt archives are published on [GitHub Releases](https://github.com/Sikbik/fluxd-rust/releases). For a source build, install rustup, a C/C++ toolchain, a linker, make, Perl and CMake. Cargo uses the repository's pinned Rust toolchain. Native code includes `secp256k1-sys` and `aws-lc-sys`.

```bash
git clone https://github.com/Sikbik/fluxd-rust.git
cd fluxd-rust
cargo install --path crates/node --bins --locked
```

Start a disposable regtest instance bound to loopback and inspect its tip from another terminal. Replace the directory in the second command with the one printed by the first.

```bash
dir="$(mktemp -d)"
echo "$dir"
fluxd-rust start --regtest --headless --no-p2p-listen --data-dir "$dir" --rpc-addr 127.0.0.1:26124
```

```bash
fluxd-cli -regtest -datadir=/path/to/temporary-directory -rpcport=26124 getblockchaininfo
fluxd-cli -regtest -datadir=/path/to/temporary-directory -rpcport=26124 stop
```

See the [quick start](docs/QUICKSTART.md) for service setup, node synchronization and command examples.

### Validator-only build

To sync and validate without the embedded wallet or operator services, build the
daemon in a separate target directory. The standard installation above keeps all
services available.

```bash
cargo build --locked --release -p fluxd --bin fluxd-rust --no-default-features --target-dir target/validator
target/validator/release/fluxd-rust --regtest --data-dir "$(mktemp -d)" --no-p2p-listen
```

This binary runs in the foreground. Stop it with Ctrl+C or SIGTERM. Use
`--db-integrity` on the stopped database to check the tip and local records.
See the [configuration reference](docs/CONFIGURATION.md#validator-only-build)
for supported operations and limitations.

## Node modes

| Use | Example | What changes |
| :--- | :--- | :--- |
| Standard archive | `fluxd-rust start` | Stores historical blocks. Optional explorer indexes start disabled. |
| FluxNode | `fluxd-rust start --txindex --fluxnode --no-pon-minter` | Requires a configured operator identity and collateral. This example disables minting. |
| Explorer | `fluxd-rust start --explorer` | Enables transaction, address, spent, timestamp and compact filter indexes. |
| Pruned node | `fluxd-rust start --lite` | Limits historical block storage. A later switch to a full archive requires the missing history. |

The node reads compatible directives from `flux.conf`. By default data lives under `~/.fluxd-rust`. Keep this separate from an existing C++ `~/.flux` directory. The database formats differ.

## Networking and operator tools

- **Experimental Flux v2** uses a dedicated service bit and Flux-specific framing. It is inspired by BIP 324 and incompatible with Bitcoin v2. The default allows fallback to plaintext v1. Use `--v2-only` to require encryption. Encryption alone does not authenticate the remote operator.
- **Tor** uses per-connection SOCKS5 authentication with `--tor`. The generic `--proxy` mode can negotiate no authentication and log a warning. Select `--tor` when stream isolation is required. See [configuration](docs/CONFIGURATION.md).
- **Services** include JSON-RPC, Electrum, Esplora, compact filters, a dashboard and Prometheus metrics. Enable only the services you need. Keep administrative interfaces on loopback. The [operator guide](docs/OPERATIONS.md) covers health checks, recovery and index maintenance.
- **Terminal UI** shows sync progress, peers, storage, the mempool and wallet state. `--tui-privacy` masks selected display fields. It does not change network behavior or encrypt stored data.

## Wallet and recovery

`backupwallet` creates a [versioned recovery directory](docs/UPGRADING.md#wallet-backup-and-restore). Keep the whole directory private, including the history files. Restore to an empty location and check recovery before retiring the original.

**Single-use hash-locked P2SH vaults** hide the redeem script at rest behind a 160-bit hash. Spending still relies on ECDSA and provides no post-quantum signature protection. Broadcasting a spend reveals the redeem script, public keys and any required preimage, even if the transaction is never confirmed. Never reuse the address. Both keys of a deterministic 2-of-2 hash vault come from one seed. SSP mobile 2-of-2 instead has an independent cosigner and requires a separate phone backup. Legacy command and RPC names retain the `pq` prefix for compatibility.

This project is independent of InFlux Technologies Limited.

## Deployment

See [Docker and systemd setup](docs/OPERATIONS.md), the [Dockerfile](Dockerfile) and the [sample systemd service](contrib/systemd/fluxd.service). With `--dashboard-addr 127.0.0.1:18080`, query `/healthz`, `/stats` and `/metrics` locally.

## Workspace Architecture

`fluxd-rust` uses a Rust workspace in [`crates/`](crates/):

| Crate | Responsibility |
| :--- | :--- |
| `fluxd-consensus` | Network params (Mainnet/Testnet/Regtest), PoW/PoN rules, checkpoints, monetary schedule |
| `fluxd-primitives` | Consensus serialization for headers, blocks, v1–v5 transactions, FluxNode payloads |
| `fluxd-script` | Full Bitcoin/Flux Script VM, sighash (legacy + ZIP-143/243), zero-alloc compact ECDSA recovery |
| `fluxd-pow` | Equihash (200,9 / 125,4) solver/verifier & LWMA/Digishield difficulty retargeting |
| `fluxd-pon` | Proof-of-Nodes slot validation, deterministic selection, emergency blocks, PoN block minting |
| `fluxd-fluxnode` | Deterministic FluxNode list, tier collateral rules, START/CONFIRM/DOS tracking |
| `fluxd-shielded` | Sprout & Sapling note commitment trees, nullifiers, Groth16 & Bellperson verification |
| `fluxd-storage` | `KeyValueStore` trait, Fjall 3.1 backend, write-back IBD overlay, flatfile block/undo store |
| `fluxd-chainstate` | UTXO set, reorgs, parallel pre-verification, undo pruning, AssumeUTXO, GCS filters, Insight indexes |
| `fluxd-log` | Zero-dependency structured text/JSON logger with lock-bounded in-memory ring buffer for TUI & `/logs` |
| `fluxd-crypto` | Key derivation and system randomness |
| `fluxd-p2p` | Peer messages, Flux v2 transport, service negotiation and SOCKS5 |
| `fluxd-rpc` | Shared HTTP client and server framing |
| `fluxd-wallet` | HD keys and mnemonic handling |
| `fluxd-vaults` | Hash vaults, timelocks and SSP script and signing routines |
| `fluxd-cold` | Offline transaction review, signing and QR framing |
| `fluxd-lightserver` | Electrum and Esplora protocol helpers and request limits |
| `fluxd-tui` | Terminal graphics and chart rendering |
| `fluxd` (`crates/node`) | Chain sync, peer and mempool policy, service integration, wallet storage and command dispatch |

---

## Documentation & Verification

See [`docs/README.md`](docs/README.md) for the full documentation index, including [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md), [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md), [`docs/TUI.md`](docs/TUI.md), [`docs/RPC.md`](docs/RPC.md), and [`docs/OPERATIONS.md`](docs/OPERATIONS.md).

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
python3 -B scripts/test_isolated.py cargo test --workspace --locked
cargo test -p fluxd-storage --features fjall --locked
```

---

## Security and contributing

Target pull requests at `development` and follow the [contribution guide](CONTRIBUTING.md) and [PR checklist](.github/PULL_REQUEST_TEMPLATE.md). For private disclosures, follow the [security policy](SECURITY.md). The [MIT license](LICENSE) applies.
