# Repository Guidelines (`fluxd-rust`)

`fluxd-rust` is a pure-Rust, full-validating Flux consensus node, wallet, and operator suite targeting exact consensus and protocol parity with C++ `fluxd` (`v9.1.0`, protocol `170021`, PoW / PoN / FluxNode / Shielded). Because this repository manages real funds and network consensus, correctness, zero-fork parity, fail-closed privacy, and a minimal dependency footprint take priority over everything else.

---

## 1. Repository Map

| Path | Responsibility |
| :--- | :--- |
| `crates/consensus` | Network parameters (Mainnet, Testnet, Regtest), checkpoints, upgrade heights, PoW/PoN schedules |
| `crates/primitives` | Consensus serialization for headers, blocks, transactions (v1-v5), FluxNode payloads, addresses |
| `crates/script` | Script VM, BIP 65/112/143/243 sighashes, low-S DER checks, compact ECDSA recovery |
| `crates/pow` | Equihash (200,9 / 125,4) verifier/solver and difficulty retargeting |
| `crates/pon` | Proof-of-Nodes slot validation, deterministic selection, emergency blocks, PoN block minting |
| `crates/fluxnode` | Deterministic FluxNode list, collateral rules, START/CONFIRM/DOS state transitions |
| `crates/shielded` | Sprout and Sapling commitment trees, nullifiers, Groth16 proof verification |
| `crates/storage` | `KeyValueStore` trait, Fjall 3.1 backend, write-back IBD overlay, flatfile block/undo store |
| `crates/chainstate` | UTXO set, block connect/disconnect, reorgs, snapshots, GCS block filters, secondary indexes |
| `crates/log` | Zero-dependency structured logger with bounded ring buffer for TUI and `/logs` |
| `crates/crypto` | Key derivation and system randomness |
| `crates/p2p` | Peer messages, Flux v2 transport, service negotiation and SOCKS5 |
| `crates/rpc` | Shared HTTP client and server framing |
| `crates/wallet` | HD keys and mnemonic handling |
| `crates/vaults` | Hash vaults, timelocks and SSP script and signing routines |
| `crates/cold` | Offline transaction review, signing and QR framing |
| `crates/lightserver` | Electrum and Esplora protocol helpers and request limits |
| `crates/tui` | Terminal graphics and chart rendering |
| `crates/node` | Chain sync, peer and mempool policy, service integration, wallet storage and command dispatch |
| `tools/changelog` | Zero-dependency Python release versioning, changelog validator, and GitHub Release publisher |

Keep new features modular: put substantive new logic in dedicated modules rather than growing `main.rs`, `rpc.rs`, or `tui.rs` unnecessarily.

---

## 2. Branching, Versioning, and `CHANGELOG.md`

- **Protected two-branch model:**
  - All feature, fix, security, and documentation PRs **must target `development`**.
  - `main` accepts pull requests **only from `development`** (enforced by `.github/workflows/main-source.yml` and branch protection).
  - Never force-push or push directly to `main`.
- **Versioning (`VERSION` + `CHANGELOG.md`):**
  - Follow [`docs/CHANGELOG.md`](docs/CHANGELOG.md).
  - Right after `development` merges to `main`, the first PR into `development` bumps `VERSION` (`patch` or `minor`) and opens a new release section at the top of `CHANGELOG.md`:
    ```bash
    python3 tools/changelog/changelog.py status
    python3 tools/changelog/changelog.py bump minor --title "Short Release Title"
    ```
  - Every subsequent PR into `development` adds or updates at least one plain-English bullet under that same top section. Promote an unreleased patch section (`0.1.1`) in place to minor (`0.2.0`) if a feature lands before release; never stack multiple unreleased headings above `main`.
  - Never edit already-shipped release sections present on `main`.
- **Release-note voice enforced by CI:**
  - Plain, direct operator-facing prose.
  - No em dashes (`—`), en dashes (`–`), or spaced `--` dashes.
  - No emojis, placeholders (`TODO`, `TBD`, `WIP`), marketing buzzwords (`seamless`, `streamline`, `empower`, `elevate`, `robust`, `cutting-edge`, `game-changing`, `supercharge`), or internal developer references (`PR #...`, commit hashes, internal crate names).
  - **No AI or model attribution** anywhere in code, comments, docs, commits, PR descriptions, or `CHANGELOG.md`.

---

## 3. Mandatory Local Verification

Run every applicable check locally before pushing or opening a pull request:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
cargo test --workspace --locked
cargo test -p fluxd-storage --features fjall --locked
cargo clippy -p fluxd --no-default-features --all-targets --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
python3 -B scripts/test_isolated.py cargo test -p fluxd --no-default-features --locked
cargo build --locked -p fluxd --bin fluxd-rust --no-default-features --target-dir target/validator
FLUXD_VALIDATOR_BIN="$PWD/target/validator/debug/fluxd-rust" python3 -B scripts/test_validator.py
python3 -B -m unittest discover -s tools/changelog -p "test_*.py"
python3 -B tools/changelog/changelog.py check --base-ref origin/development --notify-main-ref origin/main --require-entry
```

On Linux run the validator smoke test in a private loopback-only network namespace to include its unavailable-proxy checks. For example, use `unshare -Urn bash -ec 'ip link set lo up; FLUXD_VALIDATOR_BIN="$PWD/target/validator/debug/fluxd-rust" exec python3 -B scripts/test_validator.py'` where user namespaces are enabled.

If `Cargo.lock` or any dependency changes, also run:

```bash
cargo audit
```

Watch for newer stable Clippy lints (such as `clippy::needless_bool` on single `if cond { return false; } true` guards) and macOS path canonicalization (`/var` vs `/private/var` in temp-dir tests).

---

## 4. Consensus, Security, and Privacy Invariants

Do not weaken any of the following invariants:

### Consensus & Zero-Fork Parity
- Preserve exact mainnet consensus parity with C++ `fluxd v9.1.0+`. Never introduce consensus forks or relax script, PoW, PoN, shielded, or FluxNode validation rules.
- **Non-poisoning block errors:** Header and merkle-root checks must precede transaction-list-dependent checks so a peer cannot permanently poison a valid block hash with a stripped or malformed body.
- **Raw FluxNode bytes:** Store and compare FluxNode CONFIRM IP bytes losslessly (do not convert through lossy UTF-8 for consensus rules).
- **Mempool & PoN guards:** Enforce the 4,000 sigop standardness cap, collateral uniqueness, peek-before-charge free-relay limiting, and monotonic PoN slot guards.
- **Storage compatibility:** Adding new optional storage columns or indexes must never corrupt or force a resync on existing synced Fjall databases when the feature is disabled.

### Fail-Closed Tor & Network Privacy
- Every outbound network path (P2P, DNS, HTTP/HTTPS clients, relays, webhooks, param fetches, TUI remote attach) must check `configured_p2p_proxy()` and **fail closed** when `--tor` or `--proxy` is active. Never silently fall back to clearnet or OS DNS resolution.
- Never write `.onion` addresses to clearnet `peers.dat` or advertise them in v1 `addr` gossip. Never advertise a clearnet IP when Tor/proxy mode is active.
- Keep per-connection RFC 1929 SOCKS5 stream isolation intact.

### Wallet, Vaults & Secret Handling
- **Strict global lock order:** Always acquire locks in the order `pq_vault_lock` -> `ssp_vault_lock` -> wallet mutex. Never invert this order.
- **Unified encrypted storage:** Route all PQ and SSP vault reads, writes, rotations, and backups through wallet-aware helpers (`load_or_create_with_wallet`, `save_with_wallet`) and atomic `0600` private file writers.
- **Zeroization & secrecy:** Zeroize secret keys, seeds, preimages, cookies, and passphrases on drop. Never log secrets, never display `enc:v1:...` ciphertext as raw backup hex, and revalidate wallet unlock before every private-key export or signature.
- **Confirmation safety:** Preserve explicit TOFU identity confirmation for SSP pairing, funded-seed rotation guards, and exact pre-computed sweep plans before broadcasting.

### P2P, RPC & Terminal Hardening
- Bound inbound frame/payload sizes before allocating buffers, enforce I/O timeouts and connection semaphores, and score only context-free peer misconduct (never IP-ban honest peers for state-dependent rejections or loopback addresses including `::ffff:127.0.0.1`).
- Sanitize untrusted peer, relay, and log strings with `sanitize_terminal_text` before rendering in TUI, CLI, or logs.

---

## 5. Dependency Policy

- Keep the dependency tree minimal and auditable. Do not add new third-party crates when standard library or existing workspace crates suffice.
- Keep `Cargo.lock` clean and passing `cargo audit` with zero advisories.
- Automated Dependabot PRs target `development` for `minor` and `patch` updates only. Breaking `semver-major` upgrades to cryptographic or Zcash/Flux consensus crates require dedicated, audited PRs.

---

## 6. Operational Safety During Development

- Never stop, modify, or delete an operator's live running `fluxd-rust` or C++ `fluxd` daemon or production data directories (`~/.fluxd-rust`, `~/.flux`).
- Run all unit and integration tests exclusively against isolated temporary directories (`tempfile`) or `--network regtest`.
- Keep local build parallelism bounded (`CARGO_BUILD_JOBS=4..8`) when a live node is running on the same host.
