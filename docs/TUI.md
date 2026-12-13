# TUI (Terminal UI)

`fluxd-rust` includes an interactive mouse- and keyboard-driven terminal UI for monitoring sync, FluxNode & PoN state, storage health, peers, mempool, wallet, timelocked vaults and live logs.

## Launch

- **Default interactive TUI (recommended)**: run bare `fluxd-rust` in a terminal to launch the node directly in the TUI (or automatically attach to an already-running local daemon on loopback). Auto-attach verifies both that the data-directory `.lock` is held by a live process and that the local dashboard authenticates the per-run `0600` `dashboard.token` on `/healthz` via `X-Fluxd-Attach-Token` (returning `X-Fluxd-Attach-Verified: 1` without exposing the token). Explicit `fluxd-rust start` or `fluxd --tui [other flags...]` also launch in-process, while `--headless` / `--no-tui` / `-d` run without the TUI. Pass `--tui-privacy` to start with Privacy Mode enabled immediately.
- **Explicit local attach**: `fluxd-rust tui` (verifies the local data-directory lock and per-run `dashboard.token` before attaching)
- **Remote attach**: `fluxd-rust tui --attach <host[:port]>` (or `fluxd --tui-attach <host[:port]>`)
  - Polls `http://<host[:port]>/{stats,peers,nettotals,logs}` (plain HTTP only; the port defaults to `18080` when omitted; pass it explicitly if the dashboard listens elsewhere, for example `8080`, and use an SSH tunnel for remote hosts)
  - When the Pool view is open, it also polls `http://<host[:port]>/mempool`
  - Polling runs on a background thread (2 s connect, 3 s read timeouts), so the UI stays responsive when the daemon is slow or unreachable
  - Tor/proxy policy fails closed: if `flux.conf` cannot be read or parsed (or contains a malformed `proxy=`, `tor=`, or `torlisten=` entry), non-loopback `--tui-attach` endpoints are refused
  - Attach mode is read-only for wallet and vault operations (use the in-process TUI or authenticated RPC / `fluxd-cli` to mutate vaults)

## Startup

Press any key or click to skip the splash. The message below the logo shows what the node is doing. The moving light is decorative. Monitor shows measured sync progress once the node reports its first update.

## Terminal graphics

Local Foot sessions use SIXEL graphics when the terminal reports usable pixel dimensions. This applies to the startup artwork, live charts, progress bars, meters and small navigation icons. Wider layouts show icons alongside the tab names. Shortcuts and labels stay visible on smaller screens.

The TUI redraws only the graphics that change. Opening a dialog restores the character graphics behind it. Balances, addresses, QR codes and confirmation prompts stay in the terminal's text layer. SSH, tmux, GNU Screen, `NO_COLOR` and terminals with unknown pixel dimensions use character graphics throughout.

- To use character art on Foot, launch with `FLUXD_TUI_SIXEL=0 fluxd-rust`.
- To opt in on another local SIXEL terminal, use `FLUXD_TUI_SIXEL=1 fluxd-rust`.

## Layout

The header keeps the eight tabs in the same order as their number keys. At `80x24`, shorter names leave room for the network and sync status. The header also identifies attached sessions, Tor or SOCKS5 routing, and Privacy Mode. The footer shows global controls on the left and shortcuts for the current task on the right.

The side panel opens automatically at 116 columns and 24 rows. Wallet waits for 140 columns so that addresses and receive codes have more room. Press `b` to toggle the panel when there are at least 80 columns, or 116 in Wallet. On taller displays the panel adds network traffic, storage and validation times. Click a section to open its details.

The emerald and obsidian colors match the startup logo. The TUI supports truecolor, 256 colors and monochrome, and respects `NO_COLOR`. Temporary status messages clear after four seconds.

## Navigation

Click a tab or press its number.

| Key | Tab | What you can do |
| --- | --- | --- |
| `1` | Monitor | Follow sync progress and snapshot verification. Near the tip, each chart averages its visible bars. The Block time tile matches the interval chart. On wide screens recent blocks appear beside the live log. |
| `2` | FluxNode | Check network tiers, PoN readiness, benchmark results and watched nodes. Press `g` to manage nodes in your wallet and `Esc` to return. |
| `3` | Peers | Check traffic, connection direction and transport. Click a sort control to change order. |
| `4` | Storage | Inspect database memory, journals, compactions, keyspaces and block filter indexing. |
| `5` | Mempool | Inspect pending transactions, sort by fee rate, fee, size or age, and test a transaction with `m`. |
| `6` | Wallet | Send and receive, manage addresses, set up mobile signing and vaults, or open FluxNodes & PA. |
| `7` | Logs | Search, pause or filter local and attached logs. |
| `8` | Stats | Check coin supply, services and validation time. Open the local explorer when available. |

**Block Interval** uses the timestamps in consecutive block headers on a local node. In attach mode it estimates intervals from observed tip changes. If several blocks arrive between updates, they share the elapsed time equally.

- `Tab` / `Shift+Tab` / `←` / `→`: cycle tabs
- Open the command palette with `/`, `:` or `Ctrl+K`. In Logs, `/` searches the log, so use `:` or `Ctrl+K` for commands. Type to filter, select with `↑` or `↓`, and press `Enter` or click to run. Press `Esc` to close. Try `/nodes`, `/simulate`, `/timelock` or `/explorer`.
- `?`, `h` or `F1`: toggle the help overlay (scrollable)
- `a`: toggle advanced metrics
- `b`: toggle the telemetry rail
- `Shift+P`: toggle **Privacy Mode** (also available via the clickable `Privacy:off` / `Privacy:on` footer pill, `/privacy` in the command palette, or `--tui-privacy` at launch). Turning Privacy Mode on immediately hides any revealed `.onion` address, SSP pairing QR, PQ backup seed, RPC password, or expanded QR popup, and masks wallet balances (`•••• FLUX`), transparent/Sapling/2-of-2/PQ/timelock addresses, txids, commit hashes, QR panels (replaced by a dimmed placeholder mosaic with a centered `[ Privacy Mode (P) ]` button), watched FluxNode identities (`node #N (hidden)`), Setup RPC username, and `$HOME` path prefixes (`~`) across Setup, Live Activity, and Logs.
- `s` or `F2`: open the setup wizard (on the Peers and Pool tabs `s` cycles the sort column, so use `F2` there)
- Press `q` or choose `/quit` to request shutdown. Confirm with `q` or `Enter`, or cancel with `Esc`. In an attached session this detaches immediately and leaves the node running. Inside text fields `q` is a letter.
- `Ctrl+C` twice within 2 seconds: graceful exit from anywhere, including modals
- Press `Esc` to close the active dialog or command palette.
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

## Address details and key export

In **Wallet → Standard**, select an address and press `D` or click **Details**. Check the full address and its type. Use `c` to copy the public address or `Enter` to show its receive QR code. The **Explorer** action opens public address history on mainnet and can disclose the address to the explorer.

1. Choose **Export private key** or **Export spending key** with `e`. Confirm the selected address before proceeding.
2. Enter the wallet passphrase, even if the wallet is already unlocked. An existing unlock keeps its original timer. If the wallet was locked, the daemon stays locked to other callers. Only the selected key is available in this dialog.
3. The key starts hidden. Press `r` to reveal it and again to hide it. To copy without revealing, press `c`, read the clipboard warning, then press `Enter`. Press `n` to cancel copying or `Esc` to close.

The authorization expires after 30 seconds or sooner if you lock the wallet. Resizing hides the key. On terminals that report focus changes, switching away clears a partially entered passphrase or closes an authorized export. Terminal recording, screenshots and clipboard managers can retain a key. Only export on a trusted device and clear clipboard history after use.

Transparent keys use Wallet Import Format (WIF). A Sapling extended spending key may control several shielded addresses. Keep a separate backup of imported keys. For a complete wallet file backup, press `W` in Standard.

Export requires an encrypted local wallet with Privacy Mode off and no active integrity alert. Watch-only addresses have no spending key here. On a paired mobile multisig address, `D` explains recovery and `B` opens the existing backup screen. Both mobile signers need separate backups.

## Wallet Modes (`6:Wallet`)

Click a wallet mode or use `[` and `]` to switch.

The Standard view shows addresses, receive codes and recent wallet history before the balance check finishes. **Checking...** means the balance is still unknown. The first check can take longer on a node without a ready address index. You can navigate away during the check.

- **Standard** groups Send (`x`), Receive (`Enter`) and Coin Control (`u`) under Balances. Select an address to see its receive code. On a wide terminal, Copy address and Zoom sit above the code. Press `Esc` to leave Coin Control. Create a transparent address with `n` or a shielded address with `N`. Import a key with `K` or a watch-only address with `i`. Press `T` to switch between addresses and recent transactions. The optional Send memo is public on-chain and limited to 80 bytes.
- **Security & recovery** in Standard shows the wallet lock and backup status. Use `E` to encrypt or unlock, `L` to lock, `B` for the recovery phrase, `W` for a [wallet recovery bundle](UPGRADING.md#wallet-backup-and-restore) and `R` for recovery.
- **FluxNodes & PA** lists detected collateral. Select a node to see its status and use its owner address for rewards. Press `e` for setup, `V` for VPS information or `D` for delegates.
  - For a new SSP deployment, encrypt the wallet first. In Setup press `Ctrl+G` and save to generate a separate operator key. Back up the wallet bundle. The seed alone cannot restore the key. For an existing SSP-compatible VPS use `Ctrl+L` at first setup. This identity shares wallet key material, so give the host the same protection as the wallet. Editing saved metadata leaves the identity unchanged. A key change requires updating the VPS before START.
  - Use `S` for one node or `A` for Start All. Review the on-chain count. Leaving every box unchecked preserves existing delegates. Selecting keys replaces each affected list. Confirm a replacement with `Y`. To revoke all, uncheck every box, then press `C` and confirm with `Y`. Press `Esc` to cancel.
- **Fusion Parallel Assets** lets you check one address at a time, even with no listed nodes. Click the address or press `N` to choose from collateral owners, Standard receive and imported addresses, and paired SSP receive addresses. Use the arrow keys and `Enter`, click a row, or press `n` in the panel to cycle. For an SSP `t3` address, complete pairing and confirm the Flux address in the 2-of-2 Mobile Multisig tab first. Press `s` in the list to jump to the first SSP address. Browsing stays local. Press `F` to check the displayed address, then `C` to review an available claim. Check the complete address and server before pressing `Enter`. A claim signs a message supplied by the server. Use a dedicated address and keep FluxOS login separate. A paired SSP claim includes the FluxID. Privacy Mode and a clipped review prevent submission.
- **2-of-2 Mobile Multisig (SSP-Compatible)**: BIP 48 `m/48'/19167'/0'/0'` 2-of-2 P2SH compatible with mobile SSP Key apps via the third-party public relay (`https://relay.sspwallet.io`) or the built-in self-hosted relay (`--ssp-relay-server`). Private Step 1 and Step 2 pairing QRs and pairing identifiers (`Wallet ID` and `Paired key`) are hidden by default behind a greyed-out synthetic QR mosaic with a centered `[ Show Pairing QR (v) ]` button; click the button or press `v` to reveal (and `[ Hide (v) ]` or `v` to hide again). Pressing `Enter` while hidden refuses to open the full-size QR popup, and pairing QRs re-hide automatically when switching tabs, switching wallet modes, or enabling Privacy Mode.
- **Timelocked Vaults** opens the inheritance and clawback list. Use [the vault controls](#timelocked-vault-controls) to create, import or spend. Select a record to check its countdown, spending branch and alarms.
- **Legacy sweep** appears only if this wallet has older Hash Vault records. Press `k` to open or leave the withdrawal view. Press `u` to include archived records and `x` to review a sweep. There is no receive QR. Use [legacy recovery](UPGRADING.md#single-use-vaults) if you have only a backup.
- **Consensus VM Dry-Run Simulator (`m` or `/simulate`)**: Available from the Wallet and Pool tabs; paste raw transaction hex to execute read-only script VM, sigop, locktime, fee, and mempool policy checks without mutating chainstate or broadcasting.

In any local wallet view, click **E Unlock** or press `E` to unlock without switching views. Use `L` to lock again. An unencrypted wallet offers **E Encrypt**. Attached sessions are read-only.

Use `n` or `N` for a new Standard address, `x` to send or sweep, `m` to test a transaction and `k` to cycle SSP codes. Where a receive address is available, use `Enter` for the QR popup, `c` to copy and `o` for the explorer.

- **Legacy sweeps** stay locked to the vault selected when the form opened. Press `Enter` to review the source, destination, exact amount, fee and single-use warning. Press `y` or click **Broadcast sweep** to broadcast.
- **QR codes** keep a 4-module quiet zone and are only drawn when they fit completely. On a short terminal the pane shows the required size instead of a cropped code.
- If `ssp_vault.json` cannot be read, the wallet shows the error and leaves the file untouched.

### Timelocked vault controls

Open **Wallet → Timelocks** or type `/timelock` on the local node. Unlock with `E` if needed and turn off Privacy Mode to review addresses. Click a button or use its key. Move between fields with `Tab` and `Shift+Tab`. Press `Enter` to review, `Esc` to go back, or `Shift+Y` to confirm the displayed action.

Wait for the node to sync to a recent tip before creating a vault or withdrawing funds. If the full review does not fit, enlarge the terminal to enable confirmation. Locking the wallet or turning on Privacy Mode closes the dialog.

| Key | Action | What to enter |
| --- | --- | --- |
| `I` | Inheritance | A future block height or Unix time in seconds. The owner can spend immediately. The heir must wait. Leave the heir public key blank to generate and keep both keys in this wallet. |
| `C` | Clawback | A delay in blocks from the current tip and a compressed emergency public key from an offline wallet. The emergency key can spend immediately. The hot key must wait until the displayed height. |
| `r` | Import kit | The full path to a recovery kit JSON file. Check the address and locktime. Import adds public tracking information only. Keep the file for spending. |
| `x` | Spend | Select a vault, enter a different transparent destination, then click the branch selector or press `Ctrl+F` to switch branches. The optional minimum fee is in zatoshis. The review shows the actual fee. |

**Back up before depositing.** Choose an existing folder on encrypted offline storage. The wallet creates a new subfolder named after the vault address. It writes two **plaintext** files, `owner.json` and `heir.json` or `hot.json` and `emergency.json`. Separate the kits and store them offline. Keep any external private key and the original preimage for any external SHA-256 commitment. The hot wallet does not retain the emergency preimage.

For a withdrawal, leave the file fields blank when the wallet already holds the selected branch's secrets. Otherwise enter the full path to the matching kit file and supply any missing WIF or hex preimage by file path. Keep emergency signing on a trusted recovery machine. Changing branches clears the file fields.

The wallet checks confirmed inputs in the background. Press `Esc` to return to editing while it checks. Review the source, destination, amount, fee and branch. **Y Broadcast** sends the reviewed sweep. If the tip or inputs have changed, review the new amounts first. A partial sweep leaves additional outputs to recover. Spending exposes the branch preimage. Never reuse the vault address.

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


## Minting status

A halted minter displays its reason. P2P and RPC can remain available. Check `getmininginfo` and follow the [slot recovery procedure](UPGRADING.md#minting-halt) before restarting.
