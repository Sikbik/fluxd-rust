# Upgrading to 0.5.1

## From 0.5.0

No database migration, reindex or automatic identity rotation is required.

- Leave the operator key unchanged when editing a deployed SSP node. The compatible identity remains available. For a new VPS, select a separate key in [Setup](TUI.md#wallet-modes-6wallet). Encrypt the wallet first and save a new [wallet recovery bundle](#wallet-backup-and-restore). A seed alone cannot recover a generated operator key.
- To switch an existing compatible node to a separate key, schedule a maintenance window. Preserve a backup, generate and save the new identity, back up the updated wallet bundle, and update the operator key on the VPS before the next START. Changing the local key does not update the running VPS. Keep the paired phone backup as well.
- Check scripts using [managed node setup and start](RPC.md#managed-fluxnodes). New SSP setups need an explicit key choice. With no locally saved delegates, omission now preserves current authorizations. An explicit empty array still clears them.
- Update both daemon and CLI before claiming Fusion rewards. [Custom servers require URL confirmation](RPC.md#fusion-claims). Checks and history remain read-only.
- Replace any ordinary Hash Vault creation or seed rotation commands. The wallet shows [Timelocked Vaults](#single-use-vaults) by default and retains recovery for existing deposits.

## From 0.4.0 or earlier

Use a separate staging directory and test recovery first. This release changes the database writer, index coverage, the wallet backup format and peer capability negotiation.

## Before the first start

1. Stop the previous daemon cleanly. Preserve a complete offline copy of the data directory including wallet history, sidecars, configuration, `pon_last_slot.json` and any external FluxNode configuration. Keep the old binary and record its network and version. Protect the copy as private key material.
2. Test the upgrade on a copy, with the original signing process stopped. Disable automatic minting with `--no-pon-minter`. Never run two signing instances for the same collateral.
3. Start with the original network and storage mode. A writable open upgrades a supported v2 database to schema 3. Newly written coins and undo records can contain transaction versions. A legacy database may need to reacquire unconnected headers above its applied tip. Watch startup logs for unavailable indexes.
4. Check `getblockchaininfo`, `gettxoutsetinfo`, and, on snapshot nodes, `getchainstates`. For an independent replay, start a fresh sync in a new directory. Add `--verify-all-scripts` to check historical transparent scripts as well. Starting a newer binary on an old database does not revalidate its history.
5. To roll back, stop the new process and restore the old binary and a consistent pre-upgrade copy together. Keep any newer wallet material and signing history. A pre-upgrade slot file can be stale if the node has signed since that backup. Keep minting disabled until the latest signing history is accounted for.

## Database and storage

The genesis block remains queryable. Its coinbase is excluded from the spendable set. Migration removes the known legacy genesis coin and corrects the count. A fresh regtest chain at height zero has zero transparent outputs. Existing coins without a recorded transaction version can use the original block if available. After pruning, an unknown version is reported as JSON `null` while the coin remains queryable.

Keep durable writes enabled. During IBD the node coalesces changes into batches. A block seen in memory can be newer than the last durable batch. Block and undo data must reach storage before the batch that references them. A failed flush can halt publication and trigger shutdown. Preserve the log and check disk space, filesystem health, permissions and the data directory before restarting. A process restart test does not measure power-loss guarantees of the underlying storage.

New databases keep UTXO, header and height lookup tables in memory outside the read cache. Existing databases retain their previous settings. Adopting the new settings is optional and requires a fresh sync or a full `--reindex` with all block files available. The `/stats` fields `db_pinned_filter_bytes` and `db_pinned_index_bytes` measure current memory use. Compaction can move tables to partitioned levels where the filter counter drops to zero while Bloom filters remain active. A zero reading alone cannot tell you which settings the database uses. See [Fjall tuning](CONFIGURATION.md#fjall-tuning).

### Optional indexes

Each optional index needs compatible coverage through the active hash and height. A previously enabled index without this metadata is unavailable until rebuilt. Address and spent indexes require complete transaction coverage. An interrupted selective rebuild leaves the affected index unavailable. Restart the rebuild from the beginning.

With all historical bodies present, stop the daemon and run the flags for the indexes you intend to maintain. For the full explorer set, use the following command and then start normally with `--explorer`.

```bash
fluxd-rust --data-dir /path/to/archive --reindex-txindex --reindex-addressindex \
  --reindex-spentindex --reindex-timestampindex --reindex-blockfilterindex
```

An archive with intact block files can also use `--reindex`. A snapshot or pruned database missing history needs a separate full sync. Do not clear a wallet directory to rebuild an index.

### Snapshots

Exports use FLUXSNAP v2. The importer also reads v1. New AssumeUTXO records use a V4 state commitment. The verifier preserves the V3 rules for legacy records, including the old genesis convention, and excludes optional transaction-version metadata from consensus comparisons. Treat the file digest and state commitment as distinct checks.

There are no built-in snapshot checkpoints. Pin an independently trusted file digest using `--expected-checksum` or a checkpoint via `--assumeutxo-checkpoint`. Request `--background-verify` on CLI import to compare the imported state against an independent replay from genesis. RPC `loadtxoutset` enables background verification by default. While verification is active, a serving node is still relying on the imported state. Check `getchainstates` and stop using the imported state if verification reports a mismatch.

## Wallet backup and restore

The RPC `backupwallet` still takes one destination and returns `null`. The destination now names a **new directory** on the daemon's filesystem. A wallet backup from the CLI, setup wizard or terminal UI uses the same bundle format. Update scripts that previously copied a single file.

```bash
fluxd-cli backupwallet /private/backups/node-01.bundle
```

Keep the complete directory. It contains `wallet.dat`, available coin control, FluxNode, hash vault, timelock and SSP files, matching backup history, a versioned `manifest.json` with SHA-256 digests, and a final `COMPLETE` marker. A missing marker or unexpected file prevents restore. The digests check integrity only. Trust the source, protect historical plaintext files and keep the passphrase and independent SSP Key backup separately. Back up external operator configuration and the **latest** signing state separately too.

Restore offline into a directory that does not exist, even as an empty directory. The network must match. For example, a **regtest** bundle can be checked as follows.

```bash
fluxd-rust wallet --network regtest --data-dir /private/recovery/new-node \
  restore-bundle /private/backups/regtest.bundle
```

Verify wallet unlock, receive addresses, imported keys, Sapling ownership, vault records and SSP pairing before retiring the original. Unlocking checks encrypted wallet material. A successful file restore alone cannot prove that every signing key or external cosigner is available. Recovering only a seed can omit imported keys and sidecars. Legacy single-file backups are not bundles.

### Sapling compatibility

The wallet keeps the same key derivation and note encodings. The updated Sapling
library rejects a key with a zero incoming viewing key, including on the internal
branch. If a ZIP-32 child cannot be derived, the wallet reports the error and
leaves the selected index unchanged. Keep the original wallet backup if a key
fails to load. Shielded sends still expire 40 blocks after the target height.

### Single-use vaults

HASH160 hides the P2SH redeem script at rest. The required preimage adds a spending condition, while ECDSA still authorizes the spend. This gives no post-quantum protection during spending. Once a signed transaction leaves the wallet, assume disclosure even if the transaction is rejected or reorganized out. Sweep all outputs and retire the address. A deterministic 2-of-2 hash vault derives both keys and both preimages from the same seed. It provides no separation between devices. SSP 2-of-2 uses a separate phone cosigner.

Version 0.5.1 retires ordinary 1-of-1 and local 2-of-2 Hash Vault creation. Upgrading leaves the original scripts, offline transaction tags, seeds and wallet files in place. Never delete `pq_vault.json` or `ssp_vault.json` as part of this upgrade.

1. Keep a [complete recovery bundle](#wallet-backup-and-restore). Records with independently generated keys or preimages need those files. A recovery phrase alone cannot restore them.
2. For missing deterministic records, use `fluxd-rust pq recover` with the original linked HD wallet or pass the original vault seed through `--seed-file <path>` or `--stdin`. Use `--count` to extend the search. Empty slots stay empty. Finding spent deposits on a clean wallet requires a complete address index. Check the [scan limits](RPC.md#single-use-vault-status). Do not enter seed words as command-line arguments.
3. Check `fluxd-rust pq list --all` after sync. In **Wallet > Timelocked Vaults**, press `k` for **Legacy sweep**, then `u` to include archived entries. Choose an existing vault, press `x` and review the destination, amount and fee before confirming. Keep your backup until you have verified the withdrawal.

An inheritance vault lets the owner spend immediately. The heir can spend once the lock expires, and the owner keeps the same right. No transfer happens automatically. A clawback vault lets the emergency branch spend unspent outputs immediately. The hot branch unlocks at a fixed height set when the vault was created. Later deposits do not reset the delay. Once a spend confirms, the emergency key cannot reverse it.

The listing RPCs report `preimageExposed` separately from `pendingSpendTxid`. The wallet can conservatively mark disclosure before submission. An absent UTXO alone cannot establish the spender or its confirmation height. Without active-chain spend evidence the wallet leaves the spend unconfirmed. A reorg can remove a confirmation while disclosure remains recorded.

After restore, let the node catch up before interpreting vault balances. `spendVerificationPending` means a prior confirmation still needs verification. The node can retry at the original height or near a recorded signing attempt. Each reconciliation checks at most 4,096 heights. Seed recovery checks at most 4,096 address deltas per vault. Older records without a locator or a ready index can fall outside the recent search. Treat `exposureUnknown` or a reuse warning as a reason to use a new address. The terminal hides deposit codes for vaults with a reuse warning.

## Recovery after an interrupted fork switch

Leave the block database and both block and undo files together. The node records the old tip with the first disconnect, keeps the files needed for either branch, then removes the recovery record after a winning branch or a return to the original tip. The minter waits while recovery is pending. A long trial can temporarily retain more disk space. After a restart, allow the node to recover before relying on observations of the active tip. Check the final block hash and mempool before resubmitting transactions.

## Minting halt

`getmininginfo` exposes `ponminter_halted` and `ponminter_halt_reason`. A halted minter cannot sign. The node can continue serving P2P and RPC. Check the terminal status, logs and telemetry. Preserve `pon_last_slot.json` and its containing directory. Do not delete or reset a record to clear an alarm.

Stop all processes signing for that collateral. Check the configured collateral, storage availability, ownership, permissions and the newest durable slot record. A different collateral requires its own state. Restore only a verified current record for the correct collateral. If the latest attempt is uncertain, leave minting disabled and reconcile signing history before restarting. After a restart verify the halt status and the configured identity before enabling production.

## Transport compatibility

The service bit for Flux v2 is now bit 40. Older peers advertising bit 11 alone may connect using plaintext v1 under the default policy. Use `--v2-only` if fallback is unacceptable. See [network settings](CONFIGURATION.md) for the distinction between `--tor` and a generic SOCKS5 proxy.
