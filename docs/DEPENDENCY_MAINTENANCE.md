# Dependency maintenance

The [audit configuration](../.cargo/audit.toml) lists 12 ignored advisory IDs. The [lockfile](../Cargo.lock) includes three versions previously identified as yanked. These are open maintenance items. A passing audit with exclusions leaves those exceptions in place.

This inventory uses the workspace [manifest](../Cargo.toml), audit comments and lockfile for version 0.5.0. The lockfile records package versions and dependency edges. It cannot establish current registry status or which optional packages a particular binary includes.

## Audit exceptions

| Ignored IDs | Locked dependencies and current reason | Removal condition |
| --- | --- | --- |
| `RUSTSEC-2026-0620` | `curve25519-dalek 4.1.3` via `ed25519-dalek 2.2.0` and `x25519-dalek 2.0.1`. The workspace pins stable Rust and forces the serial backend in [Cargo configuration](../.cargo/config.toml). | Review the Zcash stack's prerelease `digest 0.11.0-pre.9` constraint and update the Dalek dependencies together when compatible. Remove the ignore once the selected version clears it. Review any change to the serial requirement separately. |
| `RUSTSEC-2026-0105` | `core2 0.3.3` is shared by multiple consensus dependencies. It also appears in the yanked list below. | Upgrade all remaining parents and remove the ignore when the lockfile drops the affected version. |
| `RUSTSEC-2023-0089`, `RUSTSEC-2026-0574`, `RUSTSEC-2026-0575`, `RUSTSEC-2026-0576`, `RUSTSEC-2026-0577`, `RUSTSEC-2026-0578`, `RUSTSEC-2026-0579`, `RUSTSEC-2026-0580`, `RUSTSEC-2026-0581`, `RUSTSEC-2026-0582` | The audit configuration groups these ten IDs under the disabled optional path from `frost-core 3.0.0` through `postcard 1.1.3`, `heapless 0.7.17` and `atomic-polyfill 1.0.3`. | Recheck feature selection after dependency or target changes. Reassess before shipping if the path becomes active. Retire each ignore as its affected version leaves the lockfile or is replaced. |

## Known yanked versions

| Package | Locked parents and upgrade work |
| --- | --- |
| `core2 0.3.3` | Follow compatible updates for `equihash`, `orchard`, `sapling-crypto`, `zcash_address`, `zcash_encoding`, `zcash_primitives`, `zcash_protocol` and `zcash_transparent`. Check all eight incoming edges. |
| `orchard 0.11.0` | Update through `zcash_primitives 0.26.4` with matching proof and transaction dependencies. |
| `halo2_gadgets 0.3.1` | Update through `orchard 0.11.0`. Check the replacement proof stack against the existing shielded vectors. |

## Review at each release and dependency change

1. Compare this list with the audit configuration and lockfile. Inspect the resolved graph with `cargo tree --workspace --locked --all-features --target all -i heapless` and repeat for `atomic-polyfill`. Record any newly enabled paths.
2. Keep the reviewed lockfile until a compatible upgrade is ready. Put breaking cryptographic or consensus changes in a dedicated review with the dependency diff, parity tests and shielded vectors.
3. Remove resolved exceptions, check the updated lockfile with the project's audit policy and run the [repository checks](../AGENTS.md). Verify the serial backend and native release tests. Update this inventory with the remaining IDs, versions and reasons in the same change.
