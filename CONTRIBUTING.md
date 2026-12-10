# Contributing to `fluxd-rust`

Thank you for your interest in contributing to `fluxd-rust`! Because this is a full validating Flux consensus node and wallet, we prioritize correctness, consensus parity with C++ `fluxd`, strict privacy guarantees, and a minimal dependency footprint.

---

## Branching Workflow

`fluxd-rust` follows a two-branch integration model:

| Branch | Purpose |
| :--- | :--- |
| **`main`** | Protected, release-ready branch. Updated only via reviewed merges from `development` once CI is green. |
| **`development`** | Active integration branch. **All pull requests must target `development`.** |

### Opening a Pull Request

1. Fork the repository and clone your fork.
2. Create a topic branch off `development`:
   ```bash
   git fetch origin
   git checkout -b feat/your-change origin/development
   ```
3. Keep commits focused, atomic, and descriptive (e.g., `consensus: ...`, `p2p: ...`, `rpc: ...`, `tui: ...`, `security: ...`, `docs: ...`).
4. Update `VERSION` (if opening a new release ahead of `main`) and add a plain-English bullet to the top section of [CHANGELOG.md](CHANGELOG.md) following [docs/CHANGELOG.md](docs/CHANGELOG.md).
5. Open a PR targeting **`development`** (not `main`) and complete the [pull request checklist](.github/PULL_REQUEST_TEMPLATE.md).

---

## Local Development Setup

- **Rust toolchain:** Stable Rust `1.90+` (MSRV enforced in `Cargo.toml`; `rust-toolchain.toml` selects `stable` with `rustfmt` and `clippy`).
- **Build:**
  ```bash
  cargo build --workspace
  ```
- **Test safely off mainnet:** Use `--network regtest` or `--network testnet` with an isolated `--data-dir` so you never risk modifying a live mainnet data directory or wallet.

---

## Required Local Checks

Before pushing or opening a PR, run the exact same checks CI enforces:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant
cargo test --workspace --locked
cargo test -p fluxd-storage --features fjall --locked
```

If you have `cargo-audit` installed, also verify zero RustSec advisories:

```bash
cargo audit
```

---

## Engineering & Security Guidelines

### Consensus & Interop Parity
- Any change touching block/header validation, Script execution, PoW/PoN, FluxNode deterministic state, shielded verification, or P2P wire serialization **must** preserve exact consensus parity with C++ `fluxd` (`v9.1.0+`).
- Include regression tests covering both valid and adversarial/malformed inputs.

### Privacy & Wallet Safety
- **Fail-closed Tor/proxy mode:** Features making outbound network calls must respect `configured_p2p_proxy()` and never silently leak over clearnet or OS DNS when `--tor` / `--proxy` is active.
- **Secret handling:** Never log private keys, seeds, preimages, passphrases, or auth cookies. Keep secret types zeroized on drop and respect lock ordering (`pq_vault_lock` → `ssp_vault_lock` → wallet mutex).

### Minimal Dependency Policy
- As a cryptocurrency node, we intentionally keep the dependency tree small and auditable.
- Avoid adding new crates when standard library or existing workspace crates suffice.
- Automated Dependabot PRs target `development` for `minor` and `patch` updates only. Breaking `semver-major` upgrades to cryptographic or Zcash/Flux consensus crates are performed deliberately in dedicated, audited PRs.

---

## Reporting Security Issues

**Do not open a public GitHub issue for security vulnerabilities.** Follow the responsible disclosure process in [SECURITY.md](SECURITY.md).
