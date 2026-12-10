# Changelog

## [0.1.0] - 2026-12-10 - Pure-Rust Flux Full Node

Version 0.1.0 introduces the pure-Rust Flux full node with Proof-of-Work, Proof-of-Nodes, FluxNode, and Shielded consensus parity alongside a compact storage engine, interactive terminal UI, Post Quantum Hash Vaults, and fail-closed Tor privacy mode.

### Added

- **Full Mainnet Sync and Storage:** Sync Flux mainnet from genesis to tip with full consensus verification using an embedded pure-Rust LSM database and compact archival flatfiles.
- **Interactive Terminal UI:** Monitor sync progress, FluxNode status, peers, database metrics, mempool activity, wallet balances, and live logs from the terminal or attached to a background daemon.
- **Tor Privacy Mode:** Route all outbound peer connections through a local Tor SOCKS5 proxy with per-connection stream isolation, Tor v3 onion support, and strict fail-closed DNS and clearnet leak protections.
- **Automatic Tor Hidden Services and Onion Mesh:** Add `--tor-listen` to automatically mint a persistent Tor v3 onion service over the Tor control port and discover other onion nodes over BIP 155 addrv2 without leaking addresses to clearnet.
- **Post Quantum Hash Vaults:** Create, recover, and spend standard mainnet-compatible P2SH hash-locked vaults backed by a 24-word recovery seed.
- **2-of-2 Mobile Multisig:** Pair with compatible mobile multisig signers using either the public relay or the built-in self-hosted relay server.
- **Drop-In CLI and Telemetry:** Control the node with a drop-in JSON-RPC command-line client, local HTTP dashboard, Prometheus metrics, and ZMQ notifications.
- **Contributor and Safety Guidelines:** Document consensus parity, fail-closed Tor privacy, wallet lock-ordering, verification commands, and release-note rules in repository guidelines.
- **Built-In Electrum and Esplora Server:** Run an embedded Electrum 1.4 TCP server and Esplora REST API directly from the node for lightweight wallet and explorer queries.
- **Compact Block Filters (BIP 157 and BIP 158):** Enable optional `--blockfilterindex` storage, peer serving for light clients, offline index rebuilding, and the `getblockfilter` RPC.
- **Background-Verified AssumeUTXO Snapshots:** Boot from an authenticated state snapshot with `--background-verify` or `loadtxoutset`, serve tip blocks and RPCs right away, verify every historical block from genesis in an isolated background validator against a deterministic UTXO and FluxNode state commitment, and monitor progress via `getchainstates` and node stats.
- **Encrypted P2P Transport (BIP 324):** Encrypt peer connections by default using ephemeral secp256k1 key exchange and forward-secret ChaCha20-Poly1305 framing, with automatic v1 cleartext detection and fallback for legacy Flux nodes, configurable via `--v2transport` and `--v2-only`.
- **FluxNode Fleet Watchtower and Payout Predictor:** Monitor FluxNode fleets directly from local chainstate with deterministic payout queue rank, payout time estimates, confirmation expiry tracking, JSON-RPC management, terminal UI status cards, and fail-closed webhook alerts.
- **FluxNode Collateral Lock Guard and Coin Control:** Automatically protect active FluxNode collaterals and exact 1,000, 12,500, and 40,000 FLUX collateral UTXOs from accidental spending across wallet sends and funding RPCs, persist coin locks in `coin_control.json`, add `getcoincontrol` and `setautolockcollaterals` RPCs, and add an interactive UTXO Coin Control view inside the TUI Wallet tab.
- **Post Quantum Time-Locked Inheritance and Clawback Vaults:** Create, track, alarm on, and spend mainnet-compatible P2SH inheritance and anti-theft clawback vaults enforced with BIP 65 time locks, offline recovery kits, and wallet-encrypted storage.
- **Transaction Dry-Run Simulator:** Dry-run raw transactions through the real consensus script interpreter, sigop accounting, coinbase maturity, locktime, and mempool policy checks without mutating chainstate or broadcasting, via the `simulatetransaction` JSON-RPC method and `fluxd-rust tx simulate` (with offline prevout override support).
- **Air-Gapped Animated QR Cold Signer:** Inspect, sign, and finalize standard P2PKH, Post Quantum Hash Vault, and 2-of-2 P2SH transactions offline via `fluxd-rust cold` using multi-part CRC-32 verified `FXQR` codes, paired with `exportunsignedtx` and `importsignedqr` RPCs and animated multi-frame QR playback in the terminal UI.
- **Built-In Local PoN Explorer and Mempool Visualizer:** Upgrade the local HTTP dashboard into a self-contained offline block explorer featuring a live Proof-of-Nodes slot countdown ring, clickable block train, FluxNode tier and locked collateral breakdown, mempool fee-rate histogram, local search for heights, hashes, and transparent addresses, and strict Content-Security-Policy hardening with zero external requests.

### Updated

- **Project Branding and Documentation:** Replace the repository README banner with a custom emerald medallion Flux logo, add standalone logo and social preview assets, and refresh the banner steady-state RAM metric to 288 MiB.
- **Emerald Medallion TUI Startup Splash:** Replace the startup splash with a 30 FPS half-block emerald medallion renderer featuring brushed dark-titanium bezel lighting, dual-arc emerald ring ignition, staggered 3D beveled crystal Flux shards, diagonal specular sweep, fixed-width wordmark reveal, and a sub-cell emerald gradient progress bar.
- **Tor, Transport, Watchtower, and Release Hardening:** Enforce loopback-only Tor control ports, opt-in NULL authentication, and password file support; block non-loopback dashboard, Electrum, and Esplora binds under Tor or proxy mode unless overridden; omit hidden service addresses from unauthenticated `/stats` output; require literal loopback IP addresses for watchtower webhooks under Tor or proxy mode; add TTL and oldest-entry eviction to the v2 transport hint cache alongside full key buffer zeroization; and pin all release workflow actions to commit hashes with build provenance attestations.
- **Electrum, Esplora, Explorer, and Checkpoint Hardening:** Enforce per-request history and UTXO caps, per-IP connection and cost budgets, indexed mempool scripthash lookups, targeted debounced subscription notifications, opt-in dashboard Esplora mounting via `--esplora` or `esplora=1`, UTF-8 char-boundary-safe explorer query truncation, lock-free transaction simulation after snapshotting mempool prevouts, and bounded caches for compact block filter checkpoints and Electrum header merkle proofs.
