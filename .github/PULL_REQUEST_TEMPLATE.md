> **Target branch:** Pull requests must target **`development`** (not `main`). See [CONTRIBUTING.md](../CONTRIBUTING.md).

## Summary

- What does this PR change and why?
- Related issue(s): `#`

## Branch & Scope

- [ ] Base branch is set to `development`
- [ ] Updated `VERSION` (if needed) and added a user-facing bullet in `CHANGELOG.md` ([guide](../docs/CHANGELOG.md))
- [ ] Changes are scoped, atomic, and include tests where applicable

## Consensus, Security & Privacy Impact

- [ ] No consensus or P2P wire changes (or verified exact parity against C++ `fluxd` v9.1.0+)
- [ ] No new clearnet/DNS leaks when `--tor` / `--proxy` privacy mode is enabled
- [ ] No unnecessary new upstream dependencies added

## Verification

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant`
- [ ] `cargo test --workspace --locked`
- [ ] `cargo test -p fluxd-storage --features fjall --locked`
