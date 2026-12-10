# TUI (Terminal UI)

`fluxd-rust` includes an interactive mouse- and keyboard-driven terminal UI for monitoring sync, FluxNode & PoN state, storage health, peers, mempool, wallet & Post Quantum Hash Vaults, and live logs.

## Launch

- **Default interactive TUI (recommended)**: run bare `fluxd-rust` in a terminal to launch the node directly in the TUI (or automatically attach to an already-running local daemon on loopback). Auto-attach verifies both that the data-directory `.lock` is held by a live process and that the local dashboard authenticates the per-run `0600` `dashboard.token` on `/healthz` via `X-Fluxd-Attach-Token` (returning `X-Fluxd-Attach-Verified: 1` without exposing the token). Explicit `fluxd-rust start` or `fluxd --tui [other flags...]` also launch in-process, while `--headless` / `--no-tui` / `-d` run without the TUI. Pass `--tui-privacy` to start with Privacy Mode enabled immediately.
- **Explicit local attach**: `fluxd-rust tui` (verifies the local data-directory lock and per-run `dashboard.token` before attaching)
- **Remote attach**: `fluxd-rust tui --attach <host[:port]>` (or `fluxd --tui-attach <host[:port]>`)
  - Polls `http://<host[:port]>/{stats,peers,nettotals,logs}` (plain HTTP only; the port defaults to `18080` when omitted; pass it explicitly if the dashboard listens elsewhere, for example `8080`, and use an SSH tunnel for remote hosts)
  - When the Pool view is open, it also polls `http://<host[:port]>/mempool`
  - Polling runs on a background thread (2 s connect, 3 s read timeouts), so the UI stays responsive when the daemon is slow or unreachable
  - Tor/proxy policy fails closed: if `flux.conf` cannot be read or parsed (or contains a malformed `proxy=`, `tor=`, or `torlisten=` entry), non-loopback `--tui-attach` endpoints are refused
  - Attach mode is read-only for wallet and vault operations (use the in-process TUI or authenticated RPC / `fluxd-cli` to mutate vaults)

## Layout

The shell adapts to the terminal width and stays usable at `80x24`:

- **Compact** (under 96 columns): tabs collapse to numbers, badges shorten, no telemetry rail.
- **Standard** (96 to 139 columns) and **Wide** (140+ columns): a clickable telemetry rail (node, meters & live sub-block pulse sparkline, network, FluxNode & PoN quick-action dock) sits beside the active tab. `b` toggles it.
- The Emerald-Obsidian palette matches the high-density 2x2 quadrant-rendered startup medallion, with 1/8th-block gradient gauges, zero-gap 2x2 sub-pixel truecolor waveforms, dual-row gradient bar charts, and hover-reactive tiles/pills. Colors degrade cleanly to 256-color and monochrome terminals, and `NO_COLOR` is respected.
- The header shows the network, sync state, process RAM, and a `TOR` badge whenever P2P traffic goes through a SOCKS5 proxy (in-process and attach mode).
- Status messages appear as toasts that clear after 4 seconds.

## Navigation

- `1` to `8`: jump directly to a tab:
  1. **Monitor**: sync progress gauge, AssumeUTXO background verification progress or crimson fail-closed mismatch banner, a 4-tile clickable KPI strip (PoN Pulse / Sync Rate, Network Mesh, Mempool, Footprint), zero-gap 2x2 sub-pixel block/header throughput waveforms during initial sync, high-density dual-row gradient block-cadence and tx-count charts with missed-slot amber highlights and a live tip card once near the tip (plus pipeline validation latency when Advanced mode is on), and a live activity feed
  2. **FluxNode**: FluxNode tier counts (Cumulus, Nimbus, Stratus), PoN validator readiness, FluxNode fleet watchtower & payout predictor cards, and benchmark/operator status
  3. **Peers**: connected P2P peers with direct clickable sort pills (`Height`, `RTT`, `Role`, `Client`, `Traffic`), a stacked outbound/inbound ratio bar, and `/FluxdRust:0.1.0/`, BIP 324 `v2`, and `.onion` peers highlighted
  4. **DB**: Fjall 3.1 telemetry (memory budget, journals, compactions, per-keyspace segments & sealed memtables), BIP 157/158 compact block filter index status and height, and AssumeUTXO background verification state
  5. **Pool**: mempool utilization with direct clickable sort pills (`FeeRate`, `Fee`, `Size`, `Age`), a `Dry-Run VM (m)` button for read-only transaction simulation, and a sortable transaction table
  6. **Wallet**: Standard (`t`/`z`) wallet with UTXO Coin Control & Collateral Lock Guard (`u`), **2-of-2 Mobile Multisig (SSP-Compatible)**, **Post Quantum Hash Vaults** (1-of-1, 2-of-2, and Time-Locked Inheritance/Clawback vaults via `k`), and the read-only Consensus VM Dry-Run Simulator (`m`)
  7. **Logs**: in-TUI log ring buffer (and live `/logs` streaming in attach mode) with level filter, pause/follow, and live search
  8. **Stats**: coin supply (Transparent, Sprout, Sapling), active local services (Electrum, Esplora, BIP 157/158 filters), a loopback-only clickable `Open Explorer` quick-launch pill, and validation latency by stage (header, script, shielded, connect, storage)
- **Telemetry Rail**: displays node state, AssumeUTXO progress/mismatch meter, redacted Tor v3 `.onion` address with an explicit `Show`/`Hide` toggle when `--tor-listen` is active, an `Adv:on` active-services summary, and a clickable loopback `↗ Exp` quick-launch pill
- `Tab` / `Shift+Tab` / `←` / `→`: cycle tabs
- `/`, `:` or `Ctrl+K`: open the command palette (on the Logs tab `/` starts a log search; use `:` or `Ctrl+K` there), including `/simulate`, `/timelock`, and `/explorer`. Type to fuzzy-filter, `↑` / `↓` to select, `Enter` or a single click to run, `Esc` to dismiss.
- `?`, `h` or `F1`: toggle the help overlay (scrollable)
- `a`: toggle advanced metrics
- `b`: toggle the telemetry rail
- `Shift+P`: toggle **Privacy Mode** (also available via the clickable `Privacy:off` / `Privacy:on` footer pill, `/privacy` in the command palette, or `--tui-privacy` at launch). Turning Privacy Mode on immediately hides any revealed `.onion` address, SSP pairing QR, PQ backup seed, RPC password, or expanded QR popup, and masks wallet balances (`•••• FLUX`), transparent/Sapling/2-of-2/PQ/timelock addresses, txids, commit hashes, QR panels (replaced by a dimmed placeholder mosaic with a centered `[ Privacy Mode (P) ]` button), watched FluxNode identities (`node #N (hidden)`), Setup RPC username, and `$HOME` path prefixes (`~`) across Setup, Live Activity, and Logs.
- `s` or `F2`: open the setup wizard (on the Peers and Pool tabs `s` cycles the sort column, so use `F2` there)
- `q`: quit, after a confirmation (requests graceful shutdown in in-process mode). Inside text-entry modals `q` is just a letter.
- `Ctrl+C` twice within 2 seconds: graceful exit from anywhere, including modals
- `Esc`: close the active modal, overlay, or command palette
- Mouse: click tabs, KPI tiles, right-rail cards, direct sort pills, footer pills, and table rows; hovering highlights only the exact control or row under the pointer; the wheel scrolls the pane under the cursor; right-click an address or txid to open it in the explorer. While a modal or overlay is open, clicks and wheel events never reach the view behind it.
- Shielded params: in-process TUI auto-downloads missing params (same as `--fetch-params`; disabled in Tor/proxy privacy mode so no clearnet downloads occur).

### Tables (Peers, Pool, Wallet)

- `↑` / `↓`, `PgUp` / `PgDn`, `Home` / `End`: move the selection
- `s`: cycle the sort column (Peers: Height, RTT, Role, Dir, Client), `S`: reverse the order

### Logs

- `f`: cycle the level filter, `Space`: pause / follow, `c`: clear (works for the in-process buffer and for attached logs)
- `/`: live search with highlighted matches; `Enter` keeps the filter, `Esc` clears it
- `↑` / `↓`, `PgUp` / `PgDn`, `Home`: scroll, `End`: follow the newest line

### Modals and Text Input

- Printable keys always go to the focused input (bare `q` and `f` included)
- `Tab` / `↑` / `↓`: next field, `Enter`: submit, `Esc`: close
- `Ctrl+F`: fee / max toggle, `Ctrl+U`: clear the field
- Paste is supported (bracketed paste). Line breaks never reach the field: they are dropped in address and amount inputs and become single spaces in a pasted seed phrase.

## Wallet Modes (`6:Wallet`)

Press `[` / `]` (or click the wallet mode pills) to switch between:

- **Standard (`t`/`z`)**: Transparent & Sapling balance summaries, address list with receive QR, recent wallet transactions (`T` moves the focus to them), watch-only import (`i`, Standard mode only), and send modal (`x`).
- **2-of-2 Mobile Multisig (SSP-Compatible)**: BIP 48 `m/48'/19167'/0'/0'` 2-of-2 P2SH compatible with mobile SSP Key apps via the third-party public relay (`https://relay.sspwallet.io`) or the built-in self-hosted relay (`--ssp-relay-server`). Private Step 1 and Step 2 pairing QRs and pairing identifiers (`Wallet ID` and `Paired key`) are hidden by default behind a greyed-out synthetic QR mosaic with a centered `[ Show Pairing QR (v) ]` button; click the button or press `v` to reveal (and `[ Hide (v) ]` or `v` to hide again). Pressing `Enter` while hidden refuses to open the full-size QR popup, and pairing QRs re-hide automatically when switching tabs, switching wallet modes, or enabling Privacy Mode.
- **Post Quantum Hash Vaults**: Mainnet-compatible P2SH hashlock + ECDSA vaults (1-of-1 and 2-of-2) backed by a 24-word BIP-39 deterministic master seed, single-use auto-archiving after spend, guarded seed rotation/recovery (with zeroized recovery seed input and automatic drop/re-seal of cached unsealed vault state when leaving the Wallet tab or when the wallet locks), and a dedicated **Time-Locked Vaults (`k`)** view tracking Inheritance and Clawback BIP 65 countdowns, expired-vault deposit warnings, live mempool spend alarms, and secret-safe CLI spend hints.
- **Consensus VM Dry-Run Simulator (`m` or `/simulate`)**: Available from the Wallet and Pool tabs; paste raw transaction hex to execute read-only script VM, sigop, locktime, fee, and mempool policy checks without mutating chainstate or broadcasting.

Common keys: `n` / `N` new address or vault, `x` send or sweep, `m` VM dry-run simulator, `k` timelock vaults (in PQ mode) or cycle QR (in SSP mode), `Enter` QR popup, `c` copy, `o` open in the explorer.

- **Vault sweeps** are locked to the vault that was selected when the form opened. `Enter` moves from the form to a review step that shows the source vault, destination, exact amount, fee, and the single-use burn warning; only `y` (or the `Broadcast sweep` pill) broadcasts.
- **QR codes** keep a 4-module quiet zone and are only drawn when they fit completely. On a short terminal the pane shows the required size instead of a cropped code.
- If `ssp_vault.json` cannot be read, the wallet shows the error and leaves the file untouched.

## Setup Wizard (`s` / `F2`)

The setup wizard writes or updates `flux.conf` in the selected data dir (preserving custom directives and comments, and backing up the previous file to `flux.conf.bak.<unix_ts>`). Every control is a clickable pill with a matching key:

- `↑` / `↓`: pick a data dir, `Enter`: use it, `N`: create a new one, `r`: rescan
- `n`: network (`mainnet` / `testnet` / `regtest`), `p`: resource profile, `l` and `[` / `]`: header lead, `g` / `v`: regenerate / show RPC credentials
- `t`: **Tor Privacy**, `Off` or `Tor (127.0.0.1:9050)`. Turning it on writes `tor=1`; turning it off removes the `tor=` line. The wizard reports whether a local Tor SOCKS5 proxy is reachable and shows install commands when it is not. An existing `proxy=` directive is kept and takes precedence.
- `o`: **Tor Hidden Service (`--tor-listen`)**, toggling `torlisten=1` so the node automatically mints a persistent Tor v3 `.onion` service over the Tor control port.
- `f`: **BIP 157/158 Compact Block Filters (`--blockfilterindex`)**, toggling `blockfilterindex=1` for private light-client filter serving.
- `w`: write `flux.conf`, `b`: back up the wallet
- `d`: delete a data dir. The wizard only lists and permits deletion of directories that contain a real Flux data-directory marker (`db/`, `flux.conf`, or `.lock`), asks you to type the directory name to confirm, and refuses to delete the data dir of any running node.
- Changes apply on restart.
