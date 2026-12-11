<div align="center">

<img src="docs/assets/banner.png" alt="fluxd-rust — Pure-Rust Flux Blockchain Node" width="100%"/>

<br/>

[![CI](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/Sikbik/fluxd-rust/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-2563eb.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-Pure%20Rust-2eeaa6.svg?logo=rust&logoColor=05100e)](Cargo.toml)
[![Consensus](https://img.shields.io/badge/Consensus-fluxd%20v9.1.0%20PoN-38d6e8.svg)](#side-by-side-comparison-fluxd-rust-vs-c-fluxd)
[![Storage](https://img.shields.io/badge/Storage-Fjall%203.1%20LSM-a88bfa.svg)](#storage--memory-footprint)

**A clean-room, pure-Rust Flux full node with exact 1-zatoshi PoW, PoN, FluxNode, and Shielded consensus parity — 38.5× faster full sync, 10–18× lower steady-state RAM, native Tor v3 + BIP 324, built-in Electrum/Esplora/Explorer, Post-Quantum Vaults, and an interactive terminal UI out of the box.**

[Quick Start](#quick-start) · [Head-to-Head Benchmarks](#measured-mainnet-benchmarks) · [Full Comparison](#side-by-side-comparison-fluxd-rust-vs-c-fluxd) · [Next-Gen Features](#major-upgrades-over-c-fluxd) · [Node Modes](#node-modes-archive-fluxnode-explorer-lite) · [Docker & Systemd](#deployment-docker--systemd)

</div>

---

## Why `fluxd-rust`?

`fluxd-rust` is a from-scratch pure-Rust implementation of the Flux consensus node (`fluxd v9.1.0`, protocol `170021`, Proof-of-Work / Proof-of-Nodes / FluxNode / Shielded). It maintains exact wire and consensus parity with the C++ network while replacing legacy single-threaded bottlenecks with a modern multi-core Rust architecture:

- **38.5× faster full Mainnet sync (`34m 46s` vs `22h 20m`):** Measured head-to-head from block `0` to `3.20M` on the exact same machine with zero bootstrap archives (`1,534 b/s` avg, `4,420 b/s` peak, and up to **65× faster** through the heavy FluxNode era `1.5M -> 2.0M`).
- **Exact 1-zatoshi consensus parity:** Independently synced to block `3,201,550` with identical tip hash (`c1f2e140...5f649952`) and identical transparent supply (`433,239,414.08141937 FLUX` — zero zatoshi difference).
- **200 MiB steady-state RAM at tip (10–18× less than C++):** Measured live at `200 MiB` RSS + `14 MiB` swap (`214 MiB` total) while running the interactive TUI, Tor v3 hidden service, BIP 324, and Esplora (`~160 MiB` on clearnet / `--low-ram`) — compared to C++ `fluxd v9.1.0` holding **`1,977 MiB` RSS + `1,800 MiB` swap (`3.69 GiB`)** idle at tip.
- **35.6 GiB full archive footprint (13.7 GiB smaller than C++):** Keeps 100% of raw mainnet blocks verbatim (`33.0 GiB`) while shrinking the entire embedded state DB from C++'s **`12.6 GiB`** LevelDB (`12.0 GiB` in `determ_zelnodes` alone) down to **`2.6 GiB`** in compressed Fjall 3.1.
- **All-in-one operator & wallet suite:** Bare `fluxd-rust` boots straight into the interactive mouse-enabled TUI (with **Privacy Mode `Shift+P`** and dimmed pairing QRs), plus **Auto Tor v3 (`--tor-listen`)**, **BIP 324 encrypted P2P**, **Electrum 1.4 & Esplora**, **BIP 157/158 filters**, **Background-Verified AssumeUTXO**, **FluxNode Fleet Watchtower**, **Collateral Lock Guard**, **2-of-2 Mobile Multisig**, **Post Quantum Hash & CLTV Timelock Vaults**, **Local PoN Explorer**, **VM Dry-Run Simulator**, and **Air-Gapped QR Cold Signer**.

---

## Measured Mainnet Benchmarks

All charts and tables below come directly from **same-machine head-to-head Mainnet syncs** (Intel Core i7-13700K 16C/24T, 32 GiB RAM, NVMe, Linux, zero bootstrap archives, full PoW/PoN/FluxNode/Shielded verification). See [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) for the complete era-by-era logs, hardware methodology, and parity proofs.

<div align="center">
<img src="docs/assets/benchmark-sync.svg" alt="fluxd-rust vs C++ fluxd v9.1.0 Head-to-Head Mainnet Sync Benchmark" width="100%"/>
</div>

### Same-Machine Head-to-Head Results (`0 -> 3.20M` Blocks)

| Metric | `fluxd-rust` (Measured) | C++ `fluxd v9.1.0` (Measured) | Advantage |
| :--- | :---: | :---: | :---: |
| **Total Active Sync Time (`0 -> Tip`)** | **`34m 46s`** (`0.58h`) | **`22h 20m`** (`22.33h`) | **38.5× faster** |
| **Average Block Throughput** | **`1,533.6 b/s`** (`4,420 b/s` peak) | **`39.8 b/s`** (`749 b/s` early peak) | **38.5× higher** |
| **Heavy FluxNode Era (`1.5M -> 2.0M`)** | **`7m 15s`** (`1,150 b/s`) | **`7h 51m`** (`17.7 b/s`) | **65.0× faster** |
| **PoN Era (`2.02M -> 3.20M`)** | **`5m 45s`** (`~3,360 b/s`) | **`3h 09m`** (`~104 b/s`) | **32.3× faster** |
| **Embedded State DB (`db/` vs LevelDB)** | **`2.6 GiB`** (Fjall 3.1 LZ4) | **`12.6 GiB`** (`12.0G` FN + `0.6G` UTXO) | **4.8× smaller DB** |
| **Full Archive Disk Footprint** | **`35.6 GiB`** (100% raw blocks intact) | **`49.3 GiB`** (`+467 MiB` `debug.log`) | **-13.7 GiB (-28%)** |
| **Steady-State Tip RAM (`VmRSS`)** | **`200 MiB`** *(w/ TUI + Tor + Esplora; `~160 MiB` `--low-ram`)* | **`1,977 MiB`** *(idle @ tip, 0.1% CPU)* | **9.9× lower RSS** |
| **Steady-State Committed (`RSS + Swap`)** | **`214 MiB`** (`200M` RSS + `14M` swap) | **`3,777 MiB`** (`1.93G` RSS + `1.76G` swap) | **17.6× less memory** |
| **Total IBD CPU Cost (`0 -> Tip`)** | **`4.49 core-h`** (`15.0` cores peak) | **`21.22 core-h`** (`~1.0` core avg) | **4.7× less total CPU** |
| **Steady-State Tip CPU** | **`0.18%`** live 60s (`0.08%` post-sync) | **`0.32%`** live 60s (`0.73%` 41m avg) | **1.8×–9.1× lower CPU** |
| **Tip Hash & Supply Parity (`3,201,550`)** | **`433,239,414.08141937 FLUX`** | **`433,239,414.08141937 FLUX`** | **Exact (0 zat diff)** |

### Velocity & State DB Growth Across Chain Eras

<div align="center">
<img src="docs/assets/benchmark-eras.svg" alt="fluxd-rust vs C++ fluxd Block Velocity and State DB Growth Curves" width="100%"/>
</div>

### CPU Utilization & Efficiency (IBD + Live Tip)

<div align="center">
<img src="docs/assets/benchmark-cpu.svg" alt="fluxd-rust vs C++ fluxd v9.1.0 CPU Utilization and Efficiency Benchmark" width="100%"/>
</div>

### Storage & Memory Footprint

<div align="center">
<img src="docs/assets/benchmark-storage.svg" alt="fluxd-rust vs C++ fluxd Storage and Memory Footprint Deep Dive" width="100%"/>
</div>

> **Does 35.6 GiB include the entire blockchain?**
> **Yes — 100% of raw mainnet blocks (`33.0 GiB`) are preserved verbatim.** Every header, transaction, UTXO, shielded anchor/nullifier, and FluxNode record since Genesis is intact. Savings come from (1) **Fjall 3.1 LZ4 compression + write-back coalescing** (`2.6 GiB` unified DB vs `12.0 GiB determ_zelnodes` + `0.6 GiB chainstate` in C++ LevelDB), (2) **pruning dead historical `undo*.dat` files** older than the 304-block reorg window, and (3) **bounded logging** (`352 KiB` vs `467 MiB`). You can enable `--txindex`, `--blockfilterindex`, or `--explorer` offline from your stored raw blocks at any time without re-downloading the chain.

---

## Quick Start

### 1. Install Prebuilt Binary or Build From Source (Pure Rust — zero OpenSSL / BerkeleyDB / LevelDB)

Download a prebuilt archive (`linux-x86_64`, `linux-aarch64`, `macos-arm64`) from [GitHub Releases](https://github.com/Sikbik/fluxd-rust/releases), or build locally:

```bash
git clone https://github.com/Sikbik/fluxd-rust.git
cd fluxd-rust
cargo install --path crates/node --bins --locked
```

### 2. Everyday Commands

```bash
# Launch straight into the interactive mouse-enabled TUI (auto-attaches if daemon is running)
fluxd-rust

# Launch in Privacy / Streamer Mode (masks balances, addresses, QRs, and home paths)
fluxd-rust --tui-privacy

# Start silently in the background (with local dashboard & verified TUI attach)
fluxd-rust start -d

# Full fail-closed Tor privacy mode (outbound SOCKS5 + automatic Tor v3 .onion hidden service)
fluxd-rust --tor --tor-listen

# Boot in seconds from an AssumeUTXO snapshot with full trustless genesis verification in background
fluxd-rust --background-verify

# Enable built-in Electrum 1.4 TCP, Esplora REST API, BIP 157/158 filters & local PoN Explorer UI
fluxd-rust --txindex --addressindex --blockfilterindex --electrum-addr 127.0.0.1:50001 --esplora-addr 127.0.0.1:3002 --dashboard-addr 127.0.0.1:8080

# Watch your FluxNode fleet & predict PoN payouts
fluxd-rust --watch-fluxnode <txid:vout|ip|addr>

# Pair 2-of-2 Mobile Multisig (SSP-Compatible) or create a Post Quantum Hash / CLTV Vault
fluxd-rust ssp init && fluxd-rust ssp pair
fluxd-rust pq new

# Dry-run any raw transaction through the consensus Script VM before broadcasting
fluxd-rust tx simulate <raw_tx_hex>

# Air-gapped offline inspection & animated QR signing
fluxd-rust cold inspect --file unsigned.json
fluxd-rust cold sign --network mainnet --file unsigned.json --wif-file cold.wif

# Drop-in C++ flux-cli compatible JSON-RPC client
fluxd-cli getblockchaininfo

# Gracefully stop the node
fluxd-rust stop
```

---

## Side-by-Side Comparison: `fluxd-rust` vs C++ `fluxd`

| Capability | `fluxd-rust` (Pure Rust) | Legacy C++ `fluxd` (`v9.1.0`) |
| :--- | :--- | :--- |
| **Full Mainnet Sync (`0 -> 3.20M`)** | **34m 46s** (`1,534 b/s` avg, `4,420 b/s` peak) | **22h 20m** (`39.8 b/s` avg, `17.7 b/s` in FN era) |
| **Full Archive Disk Footprint** | **35.6 GiB** (`33.0G` blocks + `2.6G` Fjall DB) | **49.3 GiB** (`36.0G` blocks+undo + `12.6G` LevelDB + `0.47G` log) |
| **FluxNode / Full Explorer Disk** | **~43 GiB** / **~58 GiB** (offline index rebuilds) | **~65 GiB** / **~125 GiB** (full `-reindex` required) |
| **Steady-State RAM at Tip** | **200 MiB** RSS (`214 MiB` w/ swap, Tor+TUI+Esplora; `~160 MiB` `--low-ram`) | **1,977 MiB** RSS + **1,800 MiB** swap (**3.69 GiB** committed) |
| **State Database Engine** | **Fjall 3.1 LSM** (pure Rust, LZ4, partitioned bloom/index) | **LevelDB** (`chainstate` + `12 GiB determ_zelnodes`) |
| **Fast Boot (`AssumeUTXO`)** | **Built-in background-verified AssumeUTXO** (`loadtxoutset`) | Not supported |
| **Tor Privacy & Hidden Services** | **Auto Tor v3 (`--tor-listen`) + BIP 155 `addrv2` `.onion` mesh**, fail-closed SOCKS5 stream isolation | **Legacy Tor v2 (`RSA1024`) broken since 2021**; no `addrv2` `.onion` gossip |
| **Encrypted P2P Transport** | **BIP 324 v2 encrypted P2P** by default (with v1 fallback & `--v2-only`) | Cleartext v1 P2P only |
| **Light-Wallet Backend** | **Built-in Electrum 1.4 TCP + Esplora REST + BIP 157/158 filters** | Requires external `electrs` / `fulcrum` / Insight server |
| **Local Block Explorer** | **Built-in Mini Mempool.space PoN Web UI** (`/explorer`) | External explorer required |
| **FluxNode Watchtower** | **Built-in Fleet Watchtower, PoN Payout Predictor & Webhooks** | External monitoring scripts required |
| **Collateral Protection & Coin Control** | **Auto-locks 1k / 12.5k / 40k FLUX collaterals** + visual Coin Control TUI | Manual `lockunspent` RPC only |
| **Post-Quantum Protection** | **1-of-1 & 2-of-2 PQ Hash Vaults + `OP_CLTV` Inheritance & Clawback Vaults** (mainnet-compatible today) | Not included |
| **2-of-2 Mobile Multisig** | **Built-in SSP-compatible 2-of-2 P2SH** (public OR built-in self-hosted relay + TOFU verification) | External wallet only |
| **Cold Signing & VM Simulator** | **Air-gapped animated QR Cold Signer (`cold`) + Consensus VM Dry-Run (`tx simulate`)** | Not included |
| **Operator Interface** | **Default interactive TUI** (8 tabs, braille charts, Setup Wizard, Privacy Mode `Shift+P`, dimmed QRs) + HTTP dashboard + Prometheus + `fluxd-cli` | Headless `fluxd` + `flux-cli` only |
| **Memory Safety & Build** | **Pure Rust core**, single `cargo build`, zero OpenSSL/BDB | C++ autotools + OpenSSL + BDB 4.8 + LevelDB + Boost |
| **FluxNode / ArcaneOS Interop** | **Wire-compatible** P2P (`170021`), JSON-RPC, ZMQ, `fluxbenchd`, `flux.conf` | Reference implementation |

*See [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) for the complete 20-category comparison matrix and live parity breakdown.*

---

## Major Upgrades Over C++ `fluxd`

### 1. Multi-Core Consensus Pipeline & Pure-Rust Fjall 3.1 Storage
- **Parallel Verification (`VerifyPool`):** Pre-verifies FluxNode `START`/`CONFIRM`/`BENCHMARK` ECDSA signatures (`0.000s` serial connect overhead), PoN headers, scripts, and Sapling/Sprout Groth16 proofs across all available cores.
- **Fjall 3.1 LSM + Write-Back IBD Overlay:** Coalesces 170M+ transient UTXO/FluxNode updates in memory before atomic compressed commits, then automatically trims IBD caches and caps Linux glibc arenas (`M_ARENA_MAX = 4`) at tip for ~200 MiB steady-state RAM.
- **Background-Verified AssumeUTXO:** Boot immediately from an authenticated state snapshot (`--background-verify` / `loadtxoutset`) while an isolated background validator replays every block from Genesis to verify the full consensus state commitment trustlessly.

### 2. Modern Privacy Networking: Auto Tor v3 + BIP 324 Encrypted P2P
- **Auto Tor v3 Hidden Service (`--tor-listen`) + `addrv2` `.onion` Mesh:** Automatically authenticates to Tor's ControlPort (`SAFECOOKIE`), creates a persistent Ed25519 v3 `.onion` service, and discovers/gossips `.onion` peers over BIP 155 `addrv2` without ever touching clearnet `peers.dat` or OS DNS.
- **Fail-Closed Privacy (`--tor` / `--proxy`):** Enforces per-connection RFC 1929 SOCKS5 stream isolation, blocks DNS seed leaks, refuses non-loopback service binds by default, and fails closed across P2P, RPC/CLI, webhooks, relays, and remote TUI attach.
- **BIP 324 Opportunistic Encrypted Transport:** Encrypts P2P traffic by default using ephemeral secp256k1 key exchange and forward-secret ChaCha20-Poly1305 framing with automatic v1 fallback for C++ nodes (`--v2-only` available).

### 3. Built-In Light-Wallet Stack & Local PoN Web Explorer
- **Electrum 1.4 TCP (`--electrum-addr`) & Esplora REST (`--esplora` / `--esplora-addr`):** Connect desktop/mobile wallets and scripts directly to your own node with zero external indexers.
- **BIP 157/158 Compact Block Filters (`--blockfilterindex`):** Private Neutrino-style light-client filtering served over P2P and `getblockfilter`.
- **Mini Mempool.space Web UI (`/explorer`):** Built-in single-page Flux PoN block explorer showing recent blocks, live PoN slot/tier status, mempool fee histogram, and instant search — zero external CDN assets and strict CSP.

### 4. Interactive Terminal UI with Privacy Mode & Setup Wizard
- **Default Interactive TUI:** Typing `fluxd-rust` launches straight into the 8-tab mouse + keyboard TUI (`Monitor`, `FluxNode`, `Peers`, `DB`, `Pool`, `Wallet`, `Logs`, `Stats`) with high-density braille charts, Command Palette (`/`), and verified local auto-attach (`fluxd-rust tui`).
- **Privacy Mode (`Shift+P` / `--tui-privacy`) & Dimmed Sensitive QRs:** Masks balances, addresses, txids, watched FluxNodes, RPC users, and home paths in one click, while keeping `.onion` addresses, PQ backup seeds, and private 2-of-2 pairing QRs hidden behind explicit `Show` buttons by default.

### 5. Next-Gen Wallet Custody: PQ Vaults, Timelocks, 2-of-2 Multisig, Coin Control & Cold Signer
- **Post Quantum Hash Vaults & `OP_CLTV` Timelocks:** Standard mainnet-compatible P2SH hash-locked vaults (1-of-1 & 2-of-2 with 24-word deterministic recovery) plus time-locked **Inheritance** and **Anti-Theft Clawback** vaults with active spend-alarm scanning.
- **2-of-2 Mobile Multisig (SSP-Compatible):** BIP 48 `m/48'/19167'/0'/0'` P2SH with TOFU identity verification and either the public relay (`relay.sspwallet.io`) or the zero-dependency built-in self-hosted relay (`--ssp-relay-server`).
- **Collateral Lock Guard & Coin Control:** Automatically protects Cumulus (`1,000`), Nimbus (`12,500`), and Stratus (`40,000`) FLUX collateral UTXOs from accidental spends, with interactive UTXO selection in the TUI.
- **Air-Gapped Cold Signer (`fluxd-rust cold`) & VM Dry-Run (`fluxd-rust tx simulate`):** Inspect and sign offline transactions over animated `FXQR` codes with digest verification, or dry-run any transaction through the consensus Script VM before broadcasting.
- **FluxNode Fleet Watchtower:** Monitor any set of FluxNodes (`--watch-fluxnode`) for tier rank, PoN payout ETA, confirmation expiry warnings, and DOS/missing webhook alerts.

*Disclaimer: `fluxd-rust` provides an independent clean-room Rust implementation compatible with the Flux and SSP wire protocols; it is not affiliated with or endorsed by InFlux Technologies Limited.*

---

## Node Modes: Archive, FluxNode, Explorer, Lite

| Mode | Command | Disk (`3.20M`) | Best For |
| :--- | :--- | :---: | :--- |
| **Standard Archive** | `fluxd-rust` or `fluxd-rust start` | **35.6 GiB** | Full consensus node, personal wallet, Tor v3, SSP 2-of-2, PQ vaults |
| **FluxNode / PoN Ready** | `fluxd-rust start --txindex --fluxnode` | **~43 GiB** | Cumulus / Nimbus / Stratus FluxNodes & PoN block production |
| **Full Insight Explorer** | `fluxd-rust start --explorer` | **~58 GiB** | Block explorers, Electrum/Esplora (`tx` + `addr` + `spent` + `ts` indexes) |
| **Lite Pruned Mode** | `fluxd-rust lite` | **~5–8 GiB** | Low-disk VPSes and compact full validation |

### Running with Existing C++ `flux.conf` / FluxNode Setup
`fluxd-rust` reads standard `flux.conf` directives (`rpcuser`, `rpcpassword`, `txindex`, `addressindex`, `spentindex`, `timestampindex`, `zmqpub*`, `fluxnode=1`, `fluxnodeprivkey`, `fluxnodeoutpoint`, `fluxnodeindex`, `arcane`) and exposes the full FluxNode & Benchmark RPC surface (`getfluxnodeinfo`, `getfluxnodestatus`, `listfluxnodes`, `viewdeterministicfluxnodelist`, `getbenchmarks`, `startfluxnode`, etc.).

> **Note:** On-disk state uses Fjall 3.1 (`~/.fluxd-rust` by default) and does **not** touch an existing C++ `~/.flux` directory unless you explicitly point `--data-dir` at it.

---

## Deployment: Docker & Systemd

### Docker Compose
```bash
docker compose up -d --build
```
The multi-stage [`Dockerfile`](Dockerfile) builds release binaries (`fluxd-rust`, `fluxd`, `fluxd-cli`) into a minimal `debian:bookworm-slim` image with `/healthz` healthchecks and exposes P2P (`16125`), RPC (`16124`), Dashboard/Metrics (`18080`), and optional SSP Relay (`3080`).

### Systemd Service
Generate and install a hardened unit file in one command:
```bash
fluxd-rust install-service
```
Or use the template in [`contrib/systemd/fluxd.service`](contrib/systemd/fluxd.service).

### Observability
When `--dashboard-addr 127.0.0.1:18080` is active (enabled automatically by `fluxd-rust start -d`):
- `GET /` & `GET /explorer` — Live web telemetry dashboard & Mini Mempool.space PoN Explorer
- `GET /stats` — Real-time JSON node, sync, cache, DB, and RSS telemetry
- `GET /metrics` — Prometheus-compatible metrics endpoint
- `GET /peers`, `GET /mempool`, `GET /logs`, `GET /healthz`, and opt-in `/esplora/...`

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
| `fluxd-chainstate` | UTXO set, reorgs, parallel pre-verification, undo pruning, AssumeUTXO, GCS filters, Insight indexes |
| `fluxd-log` | Zero-dependency structured text/JSON logger with lock-bounded in-memory ring buffer for TUI & `/logs` |
| `fluxd` (`crates/node`) | P2P (`170021`, BIP 324, Tor v3), Electrum/Esplora, Explorer UI, mempool, JSON-RPC, wallet, SSP 2-of-2, PQ & CLTV vaults, Watchtower, Cold Signer, VM Simulator, TUI, `fluxd-cli` |

---

## Documentation & Verification

See [`docs/README.md`](docs/README.md) for the full documentation index, including [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md), [`docs/CONFIGURATION.md`](docs/CONFIGURATION.md), [`docs/TUI.md`](docs/TUI.md), [`docs/RPC.md`](docs/RPC.md), and [`docs/OPERATIONS.md`](docs/OPERATIONS.md).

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
