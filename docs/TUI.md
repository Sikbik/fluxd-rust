# TUI (Terminal UI)

`fluxd-rust` includes an interactive mouse- and keyboard-driven terminal UI for monitoring sync, FluxNode & PoN state, storage health, peers, mempool, wallet & Post Quantum Hash Vaults, and live logs.

## Launch

- **In-process (recommended)**: `fluxd-rust start` (or `fluxd --tui [other flags...]`)
- **Auto-attach to a running local daemon**: `fluxd-rust tui` (probes `127.0.0.1:18080` automatically)
- **Remote attach**: `fluxd-rust tui --attach <host[:port]>` (or `fluxd --tui-attach <host[:port]>`)
  - Polls `http://<host[:port]>/{stats,peers,nettotals,logs}` (default port: `18080`, or `8080` when configured)
  - When `a` (advanced) is enabled and the Mempool view is open, it also polls `http://<host[:port]>/mempool`

## Navigation

- `q`: quit (requests graceful shutdown in in-process mode; ignored inside text-entry modals)
- `Esc`: close active modal or dismiss command palette
- `1`–`8`: jump directly to a tab:
  1. **Monitor** — sync progress, block/header throughput, live activity feed
  2. **FluxNode** — active FluxNode tier counts, PoN validator status, benchmark status
  3. **Peers** — connected P2P peers (`/FluxdRust:0.1.0/` and network peers), RTT, direction, heights
  4. **DB** — Fjall 3.1 telemetry (write buffer, journals, compactions, per-keyspace segments & sealed memtables)
  5. **Pool** — mempool size, transaction counts, fee/age breakdown (`a` for advanced)
  6. **Wallet** — Standard (`t`/`z`) wallet, **2-of-2 Mobile Multisig (SSP-Compatible)**, and **Post Quantum Hash Vaults** (1-of-1 & 2-of-2 P2SH)
  7. **Logs** — in-TUI log ring buffer (and live `/logs` streaming in attach mode) with level filter, pause/follow, and search
  8. **Stats** — coin supply breakdown (transparent + Sprout/Sapling pools) and chain validation metrics
- `Tab` / `Shift+Tab` / `←` / `→`: cycle tabs
- `/` or `Ctrl+K`: open command palette
- `?`: toggle help overlay
- `a`: toggle advanced metrics
- `s`: toggle setup wizard (configures `flux.conf`, including Tor privacy proxy settings)
- Shielded params: in-process TUI auto-downloads missing params (same as `--fetch-params`; disabled in Tor/proxy privacy mode so no clearnet downloads occur).

## Wallet Modes (`6:Wallet`)

Press `[` / `]` (or click the wallet mode tabs) to switch between:

- **Standard (`t`/`z`)**: Transparent & Sapling balance summaries, address list with receive QR, recent wallet transactions, watch-only import (`i`), and send modal (`x`).
- **2-of-2 Mobile Multisig (SSP-Compatible)**: BIP 48 `m/48'/19167'/0'/0'` 2-of-2 P2SH compatible with mobile SSP Key apps via the third-party public relay (`https://relay.sspwallet.io`) or the built-in self-hosted relay (`--ssp-relay-server`).
- **Post Quantum Hash Vaults**: Mainnet-compatible P2SH hashlock + ECDSA vaults (1-of-1 and 2-of-2) backed by a 24-word BIP-39 deterministic master seed, single-use auto-archiving after spend, and guarded seed rotation/recovery.

## Setup Wizard (`s`)

The setup wizard writes or updates `flux.conf` in the active `--data-dir` (preserving custom directives and backing up the previous file to `flux.conf.bak.<unix_ts>`):

- Configure network (`mainnet` / `testnet` / `regtest`), resource profile, header lead, RPC credentials, and optional **Tor Privacy** (`proxy=127.0.0.1:9050`).
- Changes apply on restart.
