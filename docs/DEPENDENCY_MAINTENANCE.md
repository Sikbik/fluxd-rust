# Dependency maintenance

The [audit configuration](../.cargo/audit.toml) for 0.5.0 has no ignored IDs.
The [lockfile](../Cargo.lock) fixes the versions used for release builds.
Registry status can change. Review the audit job on every candidate.

## Dependency changes in 0.5.0

| Former exception or version | Resolution |
| --- | --- |
| `RUSTSEC-2026-0620` | Updated `curve25519-dalek` from 4.1.3 to 5.1.0 through the Ed25519 and X25519 3.x libraries. The [serial backend setting](../.cargo/config.toml) and [release build check](../scripts/check_release_backend.py) remain in place. |
| `RUSTSEC-2026-0105` | Removed `core2 0.3.3` from the resolved graph. |
| `RUSTSEC-2023-0089`, `RUSTSEC-2026-0574` through `RUSTSEC-2026-0582` | The graph no longer contains the FROST packages that brought in `atomic-polyfill` and `heapless`. |
| Previously yanked versions | Removed `core2 0.3.3`, updated `halo2_gadgets` from 0.3.1 to 0.6.0 and `orchard` from 0.11.0 to 0.16.0. |

The shielded transaction builder and proof libraries require newer randomness,
encryption and signing dependencies. The node retains its `rand 0.8`,
`chacha20poly1305 0.10` and `secp256k1 0.29` interfaces alongside those versions.
Review duplicate packages with `cargo tree --workspace --locked --duplicates` at
each upgrade. A custom `RUSTFLAGS` setting can replace the serial backend flag.
Run the release backend check with the flags you intend to ship.

## Compatibility checks

1. Review the manifest and lockfile changes together. Inspect affected features,
   the validator build and any changes to native dependencies.
2. Follow the [repository checks](../AGENTS.md). Confirm the serial backend in
   the native release build. Review any new exception separately, including
   the reason, affected builds and conditions for removal.
3. Check existing wallet files and the fixed [Sapling note vectors](../crates/node/src/wallet/sapling_compat.rs)
   before and after the proof library update. Preserve the expected address,
   value, memo, randomness and nullifier for both note encodings.
4. Run [release parity](RELEASE_PARITY.md) with the public proving parameters
   and the pinned C++ reference. Compare both historical validation modes at
   the same mainnet block, including the UTXO commitment and shielded pools.
