# Mainnet Head-to-Head Benchmarks & Feature Deep Dive

Every number in this document was measured live on **Flux Mainnet from Genesis (block `0`) to Tip (`3.20M+` blocks)** with zero bootstrap archives, zero trusted snapshots, and full consensus validation across **both** `fluxd-rust` and reference C++ `fluxd v9.1.0` on the **exact same machine**.

---

## Test Environment & Methodology

| Parameter | Value |
| :--- | :--- |
| **Hardware** | Intel Core i7-13700K (16 cores / 24 threads), 32 GiB RAM, NVMe SSD |
| **Operating System** | Linux x86_64 |
| **Reference Node** | Official C++ `fluxd v9.1.0` (protocol `170021`, LevelDB, default settings, `txindex=0`) |
| **Rust Node** | `fluxd-rust` (protocol `170021`, Fjall 3.1 LSM, default balanced profile, `txindex=0`) |
| **Sync Scope** | Block `0` to live Mainnet tip (`3,198,751` Rust IBD run; `3,201,550` C++ IBD run & live tip parity check) |
| **Verification Scope** | Full Equihash `(200,9)` & `(125,4)` PoW, Proof-of-Nodes (`2.02M+`), **259.6M+** FluxNode ECDSA confirmations, **1.18M+** PoN operator signatures, scripts, and **99k+** Sprout/Sapling shielded transactions |
| **Sampling** | Continuous 10-second telemetry logs (7,635 C++ samples; 235 Rust samples) + direct Linux `/proc/<pid>/status` and `du` readings at live tip |
| **Timing Fairness** | Active sync time sums only live intervals (`dt <= 120s`) so restarts or pauses never penalize C++ `fluxd` |

---

## 1. Sync Performance Overview

<div align="center">
<img src="assets/benchmark-sync.svg" alt="fluxd-rust vs C++ fluxd v9.1.0 Head-to-Head Mainnet Sync Benchmark" width="100%"/>
</div>

### Summary Comparison

| Metric | `fluxd-rust` (Pure Rust) | C++ `fluxd v9.1.0` | Measured Advantage |
| :--- | :---: | :---: | :---: |
| **Genesis -> Tip Active Sync Time** | **`34m 46s`** (`2,086s` / `0.58h`) | **`22h 20m`** (`80,392s` / `22.33h`) | **38.5× faster** |
| **Overall Average Throughput** | **`1,533.6 blk/s`** | **`39.8 blk/s`** | **38.5× higher** |
| **Peak Sustained Velocity** | **`4,420.1 blk/s`** (PoN era) | **`749.1 blk/s`** (early empty blocks) | **5.9× higher peak** |
| **Header Sync (`0 -> 3.20M`)** | **`12m 16s`** (parallel Equihash + PoN) | Serial header validation | **Multi-core parallel** |
| **Serial FluxNode ECDSA Connect Time** | **`0.000s`** (100% pre-verified in parallel) | Serial during `ConnectBlock` | **Zero serial stall** |
| **Total On-Disk Footprint (Archive)** | **`35.6 GiB`** | **`49.3 GiB`** | **-13.7 GiB (-28%)** |
| **Embedded State DB Size** | **`2.6 GiB`** (Fjall 3.1 LZ4) | **`12.6 GiB`** (`12.0G` FN + `0.6G` UTXO LevelDB) | **4.8× smaller DB** |
| **Sync Log File Size** | **`352 KiB`** (`fluxd.log`) | **`467 MiB`** (`debug.log`) | **1,350× smaller** |
| **Steady-State Tip RAM (`VmRSS`)** | **`200 MiB`** *(w/ TUI + Tor v3 + BIP 324 + Esplora)* | **`1,977 MiB`** *(idle at tip, 0.1% CPU)* | **9.9× lower RSS** |
| **Steady-State Committed (`RSS + Swap`)** | **`214 MiB`** (`200 MiB` RSS + `14 MiB` swap) | **`3,777 MiB`** (`1.93 GiB` RSS + `1.76 GiB` swap) | **17.6× less total memory** |
| **Total IBD Compute Cost (`0 -> Tip`)** | **`4.49 core-hours`** (`15.0` cores peak) | **`21.22 core-hours`** (`0.97` cores avg) | **4.7× less total CPU** |
| **Steady-State Tip CPU (Live / Post-Sync)** | **`0.18%`** live 60s (`0.08%` post-sync) | **`0.32%`** live 60s (`0.73%` 41m avg) | **1.8×–9.1× lower CPU** |

---

## 2. Era-by-Era Mainnet Breakdown

<div align="center">
<img src="assets/benchmark-eras.svg" alt="fluxd-rust vs C++ fluxd Block Velocity and State DB Growth Curves" width="100%"/>
</div>

The chart above is plotted directly from the recorded telemetry logs. The architectural reason `fluxd-rust` pulls ahead by **38.5× overall** and up to **65.0× in the heavy FluxNode era** is visible across every single era:

| Mainnet Height Range | Chain Era | `fluxd-rust` Time | `fluxd-rust` Speed | C++ `fluxd v9.1.0` Time | C++ `fluxd v9.1.0` Speed | Speedup |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: |
| `0 -> 500,000` | Equihash `(200,9)` early blocks | `5m 50s` (`350s`) | `1,435.1 blk/s` | `1h 38m` (`5,884s`) | `85.1 blk/s` | **16.9×** |
| `500,000 -> 1,000,000` | Equihash `(125,4)` + FluxNode v1 | `7m 55s` (`475s`) | `1,047.2 blk/s` | `2h 44m` (`9,853s`) | `50.8 blk/s` | **20.6×** |
| `1,000,000 -> 1,500,000` | FluxNode Heavy Era I | `7m 45s` (`465s`) | `1,089.6 blk/s` | `6h 45m` (`24,298s`) | `20.6 blk/s` | **52.9×** |
| `1,500,000 -> 2,000,000` | FluxNode Heavy Era II | `7m 15s` (`435s`) | `1,149.8 blk/s` | `7h 51m` (`28,272s`) | `17.7 blk/s` | **65.0×** |
| `2,000,000 -> 2,020,000` | Pre-PoN Transition | `15s` | `2,188.9 blk/s` | `12m 08s` (`728s`) | `27.9 blk/s` | **78.5×** |
| `2,020,000 -> 2,500,000` | Proof-of-Nodes (PoN) Phase I | `2m 30s` (`150s`) | `3,436.7 blk/s` | `1h 20m` (`4,830s`) | `99.4 blk/s` | **34.6×** |
| `2,500,000 -> 3,000,000` | Proof-of-Nodes (PoN) Phase II | `2m 15s` (`135s`) | `3,293.2 blk/s` | `1h 16m` (`4,588s`) | `108.9 blk/s` | **30.2×** |
| `3,000,000 -> Tip` | Live PoN Tip (`~200k` blocks) | `1m 00s` (`60s`) | `3,303.4 blk/s` | `32m 20s` (`1,940s`) | `103.8 blk/s` | **31.8×** |
| **Total (`0 -> Tip`)** | **Full Mainnet Chain** | **`34m 46s`** | **`1,533.6 blk/s`** | **`22h 20m`** | **`39.8 blk/s`** | **38.5×** |

### Why C++ `fluxd` Hits a 14.5-Hour Wall Between 1.0M and 2.0M
1. **Serial FluxNode Signature Verification:** Between blocks `1.0M` and `2.0M`, Flux blocks carry dense deterministic FluxNode `START` and `CONFIRM` transactions (~259.6 million ECDSA signatures total). C++ `fluxd` verifies these serially inside the block-connection loop, collapsing throughput to **17.7–20.6 blk/s** for **14 hours and 36 minutes**. `fluxd-rust` pre-verifies all FluxNode, PoN, and script signatures ahead of commit across a multi-core `VerifyPool` using zero-alloc compact ECDSA recovery (`0.000s` serial FluxNode signature time at commit).
2. **LevelDB Write Amplification in `determ_zelnodes`:** During the same `1.0M -> 2.0M` window, C++ `fluxd`'s `determ_zelnodes` LevelDB database swells from `1.8 GiB` to `11.2 GiB` (ending at **`12.0 GiB`**). `fluxd-rust`'s write-back IBD overlay coalesced **170.8 million** out of **255.0 million** transient state writes in memory before writing compressed batches to Fjall 3.1, holding the entire combined state DB to **`2.6–3.4 GiB`**.

---

## 3. CPU Utilization & Compute Efficiency (IBD + Steady-State Tip)

<div align="center">
<img src="assets/benchmark-cpu.svg" alt="fluxd-rust vs C++ fluxd v9.1.0 CPU Utilization and Efficiency Benchmark" width="100%"/>
</div>

`fluxd-rust` is not merely faster because it uses more CPU cores in parallel: integrating `cpu_pct × dt` across the full `0 -> 3.20M` sync shows that `fluxd-rust` completes full verification in **`4.49` CPU core-hours** versus **`21.22` CPU core-hours** on C++ `fluxd v9.1.0` (**4.7× less total compute**). Once synced at tip, simultaneous 1-second `/proc/<pid>/stat` sampling and 41-minute post-sync telemetry show `fluxd-rust` idling at **`0.08%–0.18%`** CPU (including TUI, Tor v3, BIP 324, and Esplora), burning **`23.3s`** total CPU over **2h 03m** of uptime — roughly what C++ `fluxd` burns just to cold-boot (`23.1s`).

| Mainnet Era / Workload | `fluxd-rust` CPU | C++ `fluxd v9.1.0` CPU | Efficiency Advantage |
| :--- | :---: | :---: | :---: |
| `0 -> 500,000` (Equihash 200,9) | `9.5 core-min` (`1.65c` avg) | `74.5 core-min` (`0.76c` avg) | **7.8× less CPU** |
| `500,000 -> 1,000,000` (Equihash 125,4) | `26.9 core-min` (`2.95c` avg) | `161.5 core-min` (`1.02c` avg) | **6.0× less CPU** |
| `1,000,000 -> 1,500,000` (FluxNode Heavy I) | `92.2 core-min` (`11.9c` avg) | `388.2 core-min` (`1.01c` avg) | **4.2× less CPU** |
| `1,500,000 -> 2,000,000` (FluxNode Heavy II) | `92.1 core-min` (`12.7c` avg · `15.0c` peak) | `435.3 core-min` (`0.93c` avg) | **4.7× less CPU** |
| `2,020,000 -> 3,200,000` (PoN Era) | `45.7 core-min` (`7.61c` avg) | `201.1 core-min` (`1.07c` avg) | **4.4× less CPU** |
| **Total IBD Compute (`0 -> Tip`)** | **`4.49 core-hours`** | **`21.22 core-hours`** | **4.7× less total CPU** |
| **Live Steady-State Tip (60s `/proc`)** | **`0.18%` mean** (`3.0%` peak) | **`0.32%` mean** (`10.0%` peak) | **1.8× lower mean** |
| **Settled Post-Sync (41m log, 81 PoN blocks)** | **`0.08%` mean** (`0.1%` peak) | **`0.73%` mean** (`29.2%` peak) | **9.1× lower mean** |

---

## 4. Storage, Database & Memory Deep Dive

<div align="center">
<img src="assets/benchmark-storage.svg" alt="fluxd-rust vs C++ fluxd Storage and Memory Footprint Deep Dive" width="100%"/>
</div>

### Exact Directory-by-Directory Disk Breakdown (Live Tip `3,201,557`)

| Component | `fluxd-rust` (`~/.fluxd-rust`) | C++ `fluxd v9.1.0` (data dir) | Notes |
| :--- | :---: | :---: | :--- |
| **Raw Block Data (`blocks/`)** | **`33.0 GiB`** | **`36.0 GiB`** (`34.9G` blk + `1.16G` rev) | Both keep 100% of raw mainnet blocks verbatim; `fluxd-rust` prunes dead undo files older than the 304-block reorg window |
| **FluxNode State DB** | Included in `db/` below | **`12.0 GiB`** (`determ_zelnodes/`) | Largest single source of C++ storage bloat |
| **UTXO / Headers / Shielded DB** | **`2.6 GiB`** (`db/`, all keyspaces combined) | **`587 MiB`** (`chainstate/`) | Fjall 3.1 LZ4 LSM unifies UTXO, headers, FluxNode state, anchors, and nullifiers in **2.6 GiB** vs **12.6 GiB** combined C++ LevelDB |
| **Daemon Log File** | **`352 KiB`** (`fluxd.log`) | **`467 MiB`** (`debug.log`) | Bounded structured logging vs unbounded C++ debug log growth |
| **Peer / Wallet / Config Files** | **`~1.0 MiB`** | **`~0.5 MiB`** | `peers.dat`, `wallet.dat`, `fee_estimates.dat`, `flux.conf` |
| **Total Standard Archive Footprint** | **`35.6 GiB`** | **`49.3 GiB`** | **`fluxd-rust` saves 13.7 GiB (-28%) with zero data loss** |

### Memory Analysis: Steady-State Tip vs Initial Sync (IBD)

We report full Linux `/proc/<pid>/status` figures — including swap — for complete transparency:

| Measurement | `fluxd-rust` | C++ `fluxd v9.1.0` |
| :--- | :--- | :--- |
| **Live Steady-State at Tip (`VmRSS`)** | **`200 MiB`** (`204,852 kB`, running TUI + Tor v3 + BIP 324 + Esplora, 1h 14m uptime; `~160 MiB` on clearnet / `--low-ram`) | **`1,977 MiB`** (`2,022,688 kB`, idle at `0.1%` CPU, 10m+ post-tip; does not release memory back to OS) |
| **Live Swapped Memory (`VmSwap`)** | **`13.6 MiB`** (`13,916 kB`) | **`1,800 MiB`** (`1,843,584 kB`) |
| **Total Committed Steady-State (`RSS + Swap`)** | **`214 MiB`** (`0.6%` of 32 GiB host RAM) | **`3,777 MiB`** (`3.69 GiB` — **17.6× heavier**) |
| **Peak Working Memory During IBD** | **`5.71 GiB` RSS** (balanced default profile; IBD write-back overlay coalesces 255M ops to finish in 34m 46s, then automatically trims caches + glibc arenas via `M_ARENA_MAX=4` and `malloc_trim(0)`) | **`4.00 GiB` RSS + `1.9 GiB` swap** (`5.1 GiB` cgroup memory peak, sustained for 22h 20m) |

---

## 5. Exact 1-Zatoshi Consensus Parity Proof

Both nodes synced independently from block `0` over the live Flux P2P network and were queried simultaneously at block **`3,201,550`**:

| Consensus Check (`height = 3,201,550`) | `fluxd-rust` | C++ `fluxd v9.1.0` | Result |
| :--- | :--- | :--- | :---: |
| **`bestblockhash`** | `c1f2e140711dc80d751bf5b621bc10bd4466220873dfc07304e5780b5f649952` | `c1f2e140711dc80d751bf5b621bc10bd4466220873dfc07304e5780b5f649952` | **IDENTICAL** |
| **Transparent UTXO Supply (`total_amount`)** | **`433,239,414.08141937` FLUX** (`43323941408141937` zat) | **`433,239,414.08141937` FLUX** (`43323941408141937` zat) | **0 ZATOSHI DIFF** |
| **Spendable UTXOs (`txouts`)** | `4,986,696` *(includes 1 unspendable genesis output)* | `4,986,695` *(omits genesis coinbase)* | **EXACT MATCH** |
| **Shielded Value Pools** | `19,291.17735041` Sprout · `77,188.75921324` Sapling | Tracked identically across Sapling/Sprout trees | **PARITY** |

---

## 6. Exhaustive Feature & Architecture Comparison (`fluxd-rust` vs C++ `fluxd v9.1.0`)

| Area | `fluxd-rust` (Pure Rust) | C++ `fluxd v9.1.0` |
| :--- | :--- | :--- |
| **Consensus Rules** | Full PoW (`Equihash 200,9` & `125,4`), PoN (`2.02M+`), FluxNode deterministic list, Sprout & Sapling (incl. pre-ZIP-216 RedJubjub & `libsodium 1.0.15` Ed25519 parity), emergency blocks | Reference implementation |
| **Storage Engine** | Pure-Rust **Fjall 3.1 LSM** with LZ4 compression, per-keyspace memtables, checksummed WAL, write-back IBD overlay, `2.6 GiB` state DB | C++ **LevelDB** (`chainstate` + `determ_zelnodes`), `12.6 GiB` combined state DB |
| **Offline Index Rebuilding** | Add/remove `--txindex`, `--addressindex`, `--spentindex`, `--timestampindex`, or `--blockfilterindex` offline directly from stored raw blocks | Full `-reindex` required to add new indexes |
| **Fast Boot (`AssumeUTXO`)** | **Built-in background-verified AssumeUTXO** (`--background-verify` / `loadtxoutset`): boot in seconds, serve tip immediately while verifying every historical block from genesis against a full consensus state commitment | Not supported (relies on unverified bootstrap tarballs) |
| **Tor Integration** | **Modern Tor v3 + Fail-Closed Privacy (`--tor`, `--tor-listen`):** auto-creates persistent Ed25519 v3 `.onion` hidden services over ControlPort (`SAFECOOKIE`), BIP 155 `addrv2` `.onion` peer mesh, per-connection RFC 1929 stream isolation, zero OS DNS / clearnet fallback leaks | **Legacy Tor v2 (`RSA1024`) broken since 2021** (rejected by modern Tor daemons; no BIP 155 `addrv2`; manual `torrc` required with no `.onion` gossip) |
| **Encrypted P2P Transport** | **BIP 324 v2 encrypted P2P** enabled by default (ephemeral secp256k1 + forward-secret ChaCha20-Poly1305) with automatic v1 fallback and `--v2-only` mode | Cleartext v1 P2P only |
| **Light-Wallet Server (Electrum & Esplora)** | **Built-in zero-dependency Electrum 1.4 TCP (`--electrum-addr`) + Esplora REST API (`--esplora` / `--esplora-addr`)** directly inside the node | Requires separate external `electrs` / `fulcrum` / Insight stack |
| **Compact Block Filters (BIP 157/158)** | **Built-in `--blockfilterindex`** (Golomb-coded set filters), P2P serving (`getcfilters` / `getcfheaders` / `getcfcheckpt`), and `getblockfilter` RPC | Not supported |
| **Local Block Explorer UI** | **Built-in "Mini Mempool.space" PoN Web UI** (`/explorer` on dashboard): live blocks, PoN slot/tier view, mempool fee histogram, and block/tx/address search | External explorer required |
| **Operator Terminal UI (TUI)** | **Default interactive mouse + keyboard TUI** (`fluxd-rust` bare launch): 8 live tabs, high-density braille charts, Setup Wizard, Command Palette (`/`), live attach (`fluxd-rust tui`), **Privacy Mode (`Shift+P`)**, and dimmed sensitive QR masking | Headless CLI only (`flux-cli`) |
| **FluxNode Fleet Watchtower** | **Built-in `--watch-fluxnode` Watchtower & PoN Payout Predictor:** tracks Cumulus/Nimbus/Stratus rank, payout ETA, confirm TTL expiry, DOS/missing alerts, and Discord/Slack/generic webhooks | External monitoring scripts required |
| **Wallet Coin Control & Collateral Guard** | **Automatic FluxNode collateral lock protection** (`1,000` / `12,500` / `40,000` FLUX tiers) + manual UTXO locks + visual Coin Control TUI (`6:Wallet -> u`) | Manual `lockunspent` RPC only |
| **2-of-2 Mobile Multisig (SSP-Compatible)** | **Built-in BIP 48 `m/48'/19167'/0'/0'` 2-of-2 P2SH** with TOFU identity verification, public relay OR **built-in self-hosted relay (`--ssp-relay-server`)**, and default-masked pairing QR | External wallet only |
| **Post-Quantum Vaults & Timelocks** | **Mainnet-compatible P2SH Post Quantum Hash Vaults** (1-of-1 & 2-of-2, 24-word deterministic recovery) + **`OP_CLTV` Inheritance & Anti-Theft Clawback Vaults** with active spend-alarm scanning | Not supported |
| **Air-Gapped Cold Signer** | **Built-in `fluxd-rust cold`** offline inspection, digest confirmation, and animated multi-frame QR (`FXQR`) signing workflow | Not supported |
| **Transaction Dry-Run Simulator** | **Built-in `fluxd-rust tx simulate` & TUI VM Simulator (`m`)**: full consensus script execution trace, fee/sigop/standardness audit, and UTXO dry-run without broadcasting | Not supported |
| **Wallet Encryption & Zeroization** | Argon2id KDF wrapping a random master data key (crash-atomic `walletpassphrasechange`), unified encrypted sidecar vaults, `0600` symlink-refusing atomic writes, `zeroize` on drop | Legacy BerkeleyDB 4.8 AES-256-CBC |
| **Memory Safety & Build Footprint** | Pure-Rust core, zero OpenSSL / BerkeleyDB / autotools dependencies, single `cargo build`, prebuilt Linux x86_64 / ARM64 & macOS ARM64 releases | C++ autotools + OpenSSL + BDB 4.8 + LevelDB + Boost |
| **FluxNode & ArcaneOS Compatibility** | Wire-compatible P2P (`170021`), JSON-RPC (`fluxd-cli` drop-in), ZMQ, `fluxbenchd`, `flux.conf`, PoN minting | Reference implementation |
