<div align="center">

<img src="docs/assets/banner.png" alt="fluxd-rust — Pure-Rust Flux Blockchain Node" width="100%"/>

<br/>

[![CI](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-2563eb.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-Pure%20Rust-f97316.svg?logo=rust&logoColor=white)](Cargo.toml)
[![Consensus](https://img.shields.io/badge/Consensus-fluxd%20v9.1.0%20PoN-10b981.svg)](#side-by-side-comparison-fluxd-rust-vs-c-fluxd)
[![Storage](https://img.shields.io/badge/Storage-Fjall%203.1%20LSM-8b5cf6.svg)](#storage--memory-footprint)

**A clean-room, pure-Rust Flux full node with full PoW, PoN, FluxNode, and Shielded consensus parity — built for extreme sync speed, tiny disk & RAM footprints, and effortless day-one UX.**

[Quick Start](#quick-start) · [Comparison Grid](#side-by-side-comparison-fluxd-rust-vs-c-fluxd) · [Mainnet Benchmarks](#measured-mainnet-benchmarks) · [Upgrades](#major-upgrades-over-c-fluxd) · [FluxNode & Explorer](#node-modes-archive-fluxnode-explorer-lite) · [Docker & Systemd](#deployment-docker--systemd)

</div>

---

## Why `fluxd-rust`?

`fluxd-rust` is a from-scratch Rust re-implementation of the Flux daemon (`fluxd v9.1.0`, protocol `170021`, Proof-of-Useful-Work / Proof-of-Nodes consensus). It speaks the native Flux P2P, RPC, ZMQ, and Benchmark protocols while replacing legacy C++ bottlenecks with a modern multi-threaded Rust pipeline:

- **Zero-to-tip Mainnet sync in 34m 46s** across all **3.20M+ blocks** (1,534 blocks/sec average, peaking above 4,300 b/s in the PoN era) with full PoW, PoN, FluxNode, and Sapling/Sprout verification.
- **35.8 GiB full archive footprint** (`33.0 GiB` raw blocks + `2.8 GiB` compressed Fjall 3.1 state DB) — keeping 100% of historical blocks with zero data loss while eliminating ~29 GiB of dead historical undo bloat.
- **~288 MiB steady-state RAM at tip** (default profile, full mainnet + TUI + Tor + warm Fjall cache; `~160 MiB` cold / `--low-ram`, `~540 MiB` on `--fast`), with startup glibc arena capping (`M_ARENA_MAX = 4`) and automatic post-IBD cache/allocator trimming.
- **One-command UX** (`fluxd-rust start`, `fluxd-rust status`, `fluxd-rust tui`, `fluxd-rust stop`, plus `fluxd-cli` drop-in RPC) with a mouse-driven TUI, animated Flux startup logo, live `/logs` streaming, **2-of-2 Mobile Multisig (SSP-Compatible)**, **Post Quantum Hash Vaults**, and opt-in **Tor SOCKS5 privacy** (`--tor`).

---

## Quick Start

### 1. Build & Install (Pure Rust — no C++ LevelDB / OpenSSL / BerkeleyDB required)

```bash
git clone https://github.com/Sikbik/fluxd-rust.git
cd fluxd-rust
cargo install --path crates/node --bins --locked
```

> Prebuilt binaries for `linux-x86_64`, `linux-aarch64`, and `macos-arm64` are published automatically on tagged releases via [GitHub Releases](https://github.com/Sikbik/fluxd-rust/releases).

### 2. Everyday Commands

```bash
# Launch the node directly in the interactive mouse-enabled TUI (or auto-attach if already running)
fluxd-rust

# Start silently in the background (with local dashboard & TUI attach enabled)
fluxd-rust start -d

# Explicitly attach the live TUI to an already-running background daemon
fluxd-rust tui

# Check sync progress, peers, and health in the terminal
fluxd-rust status --watch

# Start full node in fail-closed Tor privacy mode (auto-detects local Tor SOCKS5 9050/9150)
fluxd-rust start --tor

# Pair your phone with 2-of-2 Mobile Multisig (SSP-Compatible)
fluxd-rust ssp init && fluxd-rust ssp pair

# Generate a Post Quantum Hash Vault address (P2SH, mainnet compatible today)
fluxd-rust pq new

# Drop-in C++ flux-cli compatible JSON-RPC client
fluxd-cli getblockchaininfo

# Gracefully stop the node
fluxd-rust stop
```

---

## Side-by-Side Comparison: `fluxd-rust` vs C++ `fluxd`

| Capability | `fluxd-rust` (Pure Rust) | Legacy C++ `fluxd` (`v9.1.0`) |
| :--- | :--- | :--- |
| **Full Mainnet Sync (0 → 3.20M)** | **34m 46s** (`1,534 b/s` avg, `4,300+ b/s` peak) | Multi-hour IBD (single-threaded script/FN bottlenecks) |
| **Header Sync (0 → 3.20M)** | **12m 16s** (parallel Equihash + compact PON headers) | Serial header processing |
| **Full Archive Disk Footprint** | **35.8 GiB** (`33.0 GiB` raw blocks + `2.8 GiB` Fjall DB) | **~47 GiB** (`rev*.dat` undo files never pruned + LevelDB) |
| **FluxNode Mode (`--txindex`)** | **~43 GiB** (compressed Fjall + selective indexer) | **~65 GiB** |
| **Full Insight Explorer Mode** | **~58 GiB** (add/remove indexes offline without resync) | **~125 GiB** (full `-reindex` required to add indexes) |
| **State Database Engine** | **Fjall 3.1 LSM** (pure Rust, LZ4, partitioned bloom/index) | **LevelDB** (C++, uncompressed/Snappy, high write amp) |
| **Steady-State RAM at Tip** | **~288 MiB** (warm default profile; `~160 MiB` `--low-ram`, `~540 MiB` `--fast`) | **~2.8–4.0 GiB** |
| **FluxNode & PoN Verification** | **Multi-core parallel** (`0.00s` serial FluxNode ECDSA) | Predominantly serial block connect loop |
| **P2P Transport & Privacy** | **Protocol `170021`** (`/FluxdRust:0.1.0/`), **BIP 152** compact blocks, **BIP 155 `addrv2`**, zero-dep **Tor SOCKS5 (`--tor` / `.onion` v3)** | Cleartext v1 P2P (`-proxy`) |
| **2-of-2 Mobile Multisig (SSP-Compatible)** | **Built-in** (third-party public `relay.sspwallet.io` OR built-in self-hosted relay) | External wallet only |
| **Post-Quantum Protection** | **Post Quantum Hash Vaults** (1-of-1 & 2-of-2 P2SH, works today) | Not included |
| **Operator Interface** | **Mouse + keyboard TUI**, live charts, `/logs`, HTTP dashboard, Prometheus `/metrics`, `fluxd-cli` drop-in | Headless `fluxd` + `flux-cli` only |
| **Memory Safety & Build** | **100% safe Rust core**, single `cargo build`, zero OpenSSL/BDB | C++ autotools + OpenSSL + BDB 4.8 + LevelDB |
| **FluxNode / ArcaneOS Interop** | **Wire-compatible** P2P (`170021`), JSON-RPC, ZMQ, `fluxbenchd`, `flux.conf` | Reference implementation |

---

## Measured Mainnet Benchmarks

All measurements below were captured live on **Flux Mainnet from Genesis (block 0) to tip (`3,198,751`)** with full consensus verification — **259,612,244 FluxNode ECDSA signatures**, **1,178,760 PoN operator signatures**, **159,001 post-checkpoint script blocks**, and **99,232 shielded transactions**.

<div align="center">
<img src="docs/assets/benchmark-sync.svg" alt="fluxd-rust Mainnet Full Sync Performance Benchmark" width="100%"/>
</div>

### Sync Telemetry Breakdown (`fluxd-rust` vs C++ `fluxd v9.1.0`)

| Metric (Genesis → `3,198,751`) | `fluxd-rust` (Measured Mainnet) | C++ `fluxd v9.1.0` (Typical) | Advantage |
| :--- | :---: | :---: | :---: |
| **Total Full Sync Time** | **`34m 46s`** (`0.58 hrs`) | `~6–18 hrs` (un-bootstrapped IBD) | **~10–20x faster** |
| **Average Block Throughput** | **`1,534 b/s`** (`4,300+ b/s` PoN peak) | `~50–150 b/s` | **~10–25x higher throughput** |
| **Header Sync (`0 → 3.20M`)** | **`12m 16s`** (parallel Equihash + PoN) | Serial header chain sync | **Multi-core parallel** |
| **Serial FluxNode ECDSA Time** | **`0.000s`** (`259.6M` sigs pre-verified in parallel) | Serial verification during connect | **Zero serial stall** |
| **Full Archive Disk Footprint** | **`35.87 GiB`** (`33.0 GiB` blocks + `2.8 GiB` Fjall) | `~47 GiB` (bare) / `~65 GiB` (`txindex`) / `~125 GiB` (explorer) | **-24% to -54% smaller** |
| **Steady-State RAM at Tip** | **`288 MiB`** (`0.28 GiB` warm default + TUI + Tor; `~160 MiB` cold/`--low-ram`) | `~2.8–4.0 GiB` | **~10–14x lower idle RAM** |

### Storage & Memory Footprint

<div align="center">
<img src="docs/assets/benchmark-storage.svg" alt="fluxd-rust vs C++ fluxd Storage and Memory Footprint" width="100%"/>
</div>

> **Does 35.8 GiB include the complete blockchain?**
> **Yes — 100% of raw mainnet blocks (`33.0 GiB`) are stored verbatim.** Every transaction, header, UTXO, shielded root, and FluxNode record since Genesis is intact. Space savings come from (1) **Fjall 3.1 LZ4 compression + sparse prefix indexing** (`2.8 GiB` vs `~15 GiB` LevelDB) and (2) **pruning dead historical `undo*.dat` files** older than the reorg window (`304` blocks). You can enable `--explorer` or rebuild any Insight index offline directly from the stored raw blocks at any time without re-downloading the chain.

---

## Major Upgrades Over C++ `fluxd`

### 1. High-Throughput Pure-Rust Storage & Auto-Memory Management
- **Fjall 3.1 LSM engine**: Native Rust storage with per-keyspace memtable budgets (small 1–4 MiB memtables for cold columns, larger buffers only for hot UTXO/index columns), partitioned bloom filters, LZ4 compression, and checksummed WAL durability.
- **Write-Back IBD Overlay**: Coalesces transient create+spend UTXO churn and repeated metadata updates in memory during IBD before committing atomic batches.
- **Automatic Post-IBD Memory Trimming**: Caps Linux glibc per-thread arena bloat (`M_ARENA_MAX`) at startup and automatically trims IBD UTXO/header/FluxNode caches plus calls `malloc_trim(0)` the moment sync reaches tip.

### 2. Multi-Core Consensus & Verification Pipeline
- **Dynamic Hardware Scaling**: Automatically detects CPU cores and RAM (`--low-ram` / default / `--fast`) to size P2P downloaders, `VerifyPool`, shielded Groth16 workers, and Fjall compaction threads.
- **Zero-Alloc Compact ECDSA Recovery**: Pre-verifies FluxNode START/CONFIRM/BENCHMARK signatures in parallel worker threads (`0.000s` serial connect overhead) using single-recovery multi-pubkey verification.
- **C++ v9.1.0 Compact Header (`cmpheaders`) Interop**: Full PoW Equihash + PoN compact header validation including checkpoint-straddling batches.

### 3. Next-Gen Interactive TUI & Simple CLI UX
- **Animated Flux Logo Splash** with smooth geometric transitions.
- **Full Mouse + Keyboard Control**: Clickable header tabs, action pills, interactive sparklines, peer inspector, DB telemetry, mempool monitor, FluxNode & PoN status, and expandable scannable QR modals.
- **Live Attach Mode (`fluxd-rust tui`)**: Automatically detects and attaches to a running local background daemon — streaming live `/logs`, peer stats, mempool details, and local **SSP 2-of-2 QR pairing** directly inside the TUI.

### 4. 2-of-2 Mobile Multisig (SSP-Compatible)
- **BIP 48 `m/48'/19167'/0'/0'` 2-of-2 P2SH** interoperable with mobile SSP Key apps on iOS & Android.
- **Public OR Self-Hosted Relay**: Connects to the third-party public relay (`https://relay.sspwallet.io`) out of the box, or flip one switch (`--ssp-relay-server 127.0.0.1:3080` or press `r` in TUI) to run your own zero-dependency built-in relay directly inside `fluxd-rust`.
- **One-Tap Auto-Pairing & Phone 2FA**: Scan the BTC pairing QR in the TUI or terminal (`fluxd-rust ssp pair`), approve Flux sync on your phone, and co-sign every outgoing spend with phone 2FA (plus offline QR fallback).
- *Disclaimer: `fluxd-rust` provides an independent clean-room Rust implementation compatible with the SSP wire protocol; it is not affiliated with or endorsed by InFlux Technologies Limited.*

### 5. Post Quantum Hash Vaults
- **Mainnet-Compatible Today (No Hard Fork Required)**: Uses standard P2SH hashlock + ECDSA scripts (`OP_SHA256 <commit> OP_EQUALVERIFY <pubkey> OP_CHECKSIG` for 1-of-1, and 2-of-2 quantum multisig variants).
- Protects cold storage funds behind a 256-bit quantum-resistant preimage commitment in addition to secp256k1, with single-seed 24-word BIP-39 deterministic recovery (`fluxd-rust pq seed` / `fluxd-rust pq recover --stdin`) — usable via `fluxd-rust pq new`, `fluxd-rust pq multisig`, `fluxd-rust pq list`, `fluxd-rust pq balance`, JSON-RPC, or `6:Wallet -> PQ Vaults` in the TUI.

### 6. Opt-In Tor Privacy (`--tor`) + Selective Offline Indexing
- **Zero-Dependency Pure-Rust Tor SOCKS5 (`--tor` / `--proxy`)**: Auto-detects local Tor (`127.0.0.1:9050` / `9150`), enforces per-peer RFC 1929 stream isolation, supports `.onion` v3 peers (`ATYP=0x03`), fails closed (never silently falls back to clearnet), blocks local DNS seed leaks, suppresses clearnet IP gossip, and blocks non-loopback SSP relay / shielded param clearnet fetches while in privacy mode. Also includes **BIP 152 Compact Blocks**, **BIP 155 `addrv2`**, and an experimental `bip324` cryptography module.
- **Selective Index Rebuilders**: Turn any synced archive node into a FluxNode (`--txindex`) or full Insight block explorer (`--explorer`) offline with targeted index rebuilds — no need to wipe the chain or re-download 33 GiB.

---

## Node Modes: Archive, FluxNode, Explorer, Lite

| Mode | Command | Disk (3.20M) | Best For |
| :--- | :--- | :---: | :--- |
| **Standard Archive** | `fluxd-rust start` | **~35.8 GiB** | Full consensus node, personal wallet, SSP 2-of-2, PQ vaults |
| **FluxNode / PoN Ready** | `fluxd-rust start --txindex --fluxnode` | **~43 GiB** | Cumulus / Nimbus / Stratus FluxNodes & PoN block production |
| **Full Insight Explorer** | `fluxd-rust start --explorer` | **~58 GiB** | Block explorers, indexers (`txindex` + `addressindex` + `spentindex` + `timestampindex`) |
| **Lite Pruned Mode** | `fluxd-rust lite` | **~5–8 GiB** | Low-disk VPSes and fast lightweight validation |

### Running with Existing C++ `flux.conf` / FluxNode Setup
`fluxd-rust` reads standard `flux.conf` directives (`rpcuser`, `rpcpassword`, `txindex`, `addressindex`, `spentindex`, `timestampindex`, `zmqpub*`, `fluxnode=1`, `fluxnodeprivkey`, `fluxnodeoutpoint`, `fluxnodeindex`, `arcane`) and exposes the full FluxNode & Benchmark RPC surface (`getfluxnodeinfo`, `getfluxnodestatus`, `listfluxnodes`, `viewdeterministicfluxnodelist`, `getbenchmarks`, `startfluxnode`, etc.).

> **Note:** On-disk state uses Fjall 3.1 (`~/.fluxd-rust` by default) and does **not** touch an existing C++ `~/.flux` directory unless you explicitly point `--data-dir` at it.

---

## Deployment: Docker & Systemd

### Docker Compose
```bash
docker compose up -d --build
```
The multi-stage [`Dockerfile`](Dockerfile) builds static-linked release binaries (`fluxd-rust`, `fluxd`, `fluxd-cli`) into a minimal `debian:bookworm-slim` image with built-in HTTP `/healthz` healthchecks and exposes P2P (`16125`), RPC (`16124`), Dashboard/Metrics (`18080`), and optional SSP Relay (`3080`).

### Systemd Service
Generate and install a hardened unit file in one command:
```bash
fluxd-rust install-service
```
Or use the template in [`contrib/systemd/fluxd.service`](contrib/systemd/fluxd.service).

### Observability
When `--dashboard-addr 127.0.0.1:18080` is active (enabled automatically by `fluxd-rust start -d`):
- `GET /` — Built-in live web telemetry dashboard
- `GET /stats` — Real-time JSON node, sync, cache, DB, and RSS telemetry
- `GET /metrics` — Prometheus-compatible metrics endpoint
- `GET /peers`, `GET /mempool`, `GET /logs`, `GET /healthz`

---

## Workspace Architecture

`fluxd-rust` is organized into 11 focused Rust crates inside [`crates/`](crates/):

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
| `fluxd-chainstate` | UTXO set, reorgs, parallel pre-verification, undo pruning, Insight & address indexes |
| `fluxd-log` | Zero-dependency structured text/JSON logger with lock-bounded in-memory ring buffer for TUI & `/logs` |
| `fluxd` (`crates/node`) | P2P (`170021`, Tor SOCKS5), mempool, JSON-RPC, wallet, 2-of-2 SSP-compatible multisig + relay, PQ vaults, TUI, `fluxd-cli` |

---

## Testing & Verification

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
cargo test --workspace --locked
cargo test -p fluxd-storage --features fjall --locked
```

---

## Security & Contributing

- **Pull requests**: Target the **`development`** branch (not `main`) and follow [CONTRIBUTING.md](CONTRIBUTING.md) and the [pull request checklist](.github/PULL_REQUEST_TEMPLATE.md).
- **Bug reports & features**: Use the GitHub [issue templates](.github/ISSUE_TEMPLATE).
- **Security disclosures**: See [SECURITY.md](SECURITY.md) for responsible disclosure guidelines — never report vulnerabilities in public issues.
- **License**: Released under the [MIT License](LICENSE).
