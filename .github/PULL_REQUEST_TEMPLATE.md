## Summary

- What does this PR change and why?

## Consensus / Interop Impact

- [ ] No consensus or P2P wire changes
- [ ] Verified parity against C++ `fluxd` (v9.1.0+)

## Verification

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings -A clippy::too_many_arguments -A clippy::type_complexity -A clippy::large_enum_variant`
- [ ] `cargo test --workspace --locked`
- [ ] `cargo test -p fluxd-storage --features fjall --locked`
