# Chainstate indexes

fluxd-rust maintains several on-disk indexes to support fast lookups and RPCs.
All indexes are stored in the selected backend (Fjall or memory). The columns
below correspond to `fluxd_storage::Column`.

## HeaderIndex

- Key: `block_hash` (32 bytes)
- Value: `HeaderEntry` encoded
  - `prev_hash` (32 bytes, LE)
  - `height` (i32)
  - `time` (u32)
  - `bits` (u32)
  - `chainwork` (32 bytes)
  - `status` (header, body, failure and authentication flags)

Used to:
- Track header chain, timestamps, and difficulty.
- Compute chainwork and best header selection.

## HeightIndex

- Key: `height` (4 bytes LE)
- Value: `block_hash` (32 bytes)

Maps main chain heights to block hashes.

## BlockIndex

- Key: `block_hash` (32 bytes)
- Value: `FileLocation` (16 bytes)
  - `file_id` (u32 LE)
  - `offset` (u64 LE)
  - `len` (u32 LE)

Points into `blocks/dataNNNNN.dat` flatfiles.

## BlockHeader

- Key: `block_hash` (32 bytes)
- Value: raw block header (consensus encoding)

Written when a header is accepted (header sync) and when a block is connected.
Used by `getblockheader` and header validation caches.
Note: Pre-PoN PoW headers include the Equihash solution (~1.3KB), so this column can contribute a few GB on mainnet.

## TxIndex

- Key: `txid` (32 bytes)
- Value: `TxLocation` (block location + tx index)

Allows `getrawtransaction` lookups without scanning blocks.

## Utxo

- Key: `OutPoint` (txid + vout)
- Value: `UtxoEntry` (value, script_pubkey, height, is_coinbase)

This is the authoritative UTXO set.

## SpentIndex

- Key: `OutPoint` (txid + vout)
- Value: `SpentIndexValue`
  - spending `txid` (32 bytes)
  - spending `vin` index (u32 LE)
  - spending `block_height` (u32 LE)

This enables `getspentinfo` without scanning blocks.

## AddressOutpoint

- Key: `sha256(script_pubkey)` (32 bytes) + `OutPoint` (36 bytes)
- Value: empty

This is a script-based address index. It is used for address-level queries and
is always maintained in the Rust daemon.

Notes:
- Only standard transparent addressable scripts are indexed (P2PKH/P2SH).
- P2PK outputs are normalized to their corresponding P2PKH address.

## AddressDelta

- Key: `sha256(script_pubkey)` (32 bytes) + `height` (4 bytes BE) + `tx_index` (4 bytes BE) + `txid` (32 bytes) + `index` (4 bytes LE) + `spending` (1 byte)
- Value: `satoshis` delta (8 bytes LE, signed)

This is an Insight-style address delta index used by:

- `getaddressbalance`
- `getaddressdeltas`
- `getaddresstxids`

Notes:
- Only standard transparent addressable scripts are indexed (P2PKH/P2SH).
- P2PK outputs are normalized to their corresponding P2PKH address.

## Fluxnode

- Key: collateral `OutPoint` (36 bytes)
- Value: `FluxnodeRecord` encoded

Populated by `apply_fluxnode_tx` and used by fluxnode RPCs.

## FluxnodeKey

- Key: `KeyId` bytes
- Value: raw key bytes

Maps stored key ids to actual key material for fluxnode records.

## TimestampIndex

- Key: `logical_timestamp` (4 bytes BE) + `block_hash` (32 bytes)
- Value: empty

This supports `getblockhashes` by time range. Logical timestamps are monotonic:
if a block time is less than or equal to the previous block logical time, it is
bumped to `prev + 1`.

## BlockTimestamp

- Key: `block_hash` (32 bytes)
- Value: `logical_timestamp` (4 bytes BE)

Allows reverse lookup from block hash to logical timestamp.

## BlockUndo

- Key: `block_hash` (32 bytes)
- Value: `BlockUndo` encoded (versioned)
  - previous sprout tree bytes
  - previous sapling tree bytes
  - spent UTXO entries (per input, in connect order)
  - fluxnode record snapshots (per fluxnode tx, in connect order)

This enables fast, correct block disconnect during reorgs by restoring the
pre-block chainstate (UTXO set, txindex, shielded trees, and fluxnode records).

Undo entries are pruned as the chain advances to retain only the most recent
`max_reorg_depth(height)` blocks (plus the current tip), based on consensus rules.

## Anchor and Nullifier sets

- `AnchorSprout` - serialized Sprout tree frontiers (required for JoinSplit anchor chaining).
- `AnchorSapling` - Sapling anchor roots (keys only; values are empty) for existence checks.
- `NullifierSprout`, `NullifierSapling` - spent nullifier sets.

## BlockFilter & BlockFilterHeader (BIP 157/158)

Optional index enabled via `--blockfilterindex` / `blockfilterindex=1` (or `--explorer`). Off by default; adding these columns does not alter `db_schema_version` for existing databases.

- `BlockFilter`:
  - Key: `block_hash` (32 bytes)
  - Value: raw BIP 158 basic Golomb-Rice compact block filter bytes (`CompactSize(N) || bitstream`)
- `BlockFilterHeader`:
  - Key: `block_hash` (32 bytes)
  - Value: 64 bytes (`filter_hash (32 bytes) || filter_header (32 bytes)`), where `filter_hash = sha256d(filter_bytes)` and `filter_header = sha256d(filter_hash || prev_filter_header)` (`prev_filter_header = [0u8; 32]` at genesis).

Maintained atomically in `connect_block` / rolled back in `disconnect_block`, served over P2P (`getcfilters`, `getcfheaders`, `getcfcheckpt`) and RPC (`getblockfilter`), and selectively rebuildable from flatfiles via `--reindex-blockfilterindex`.

## Meta

- `best_header` / `best_block` hashes
- sprout/sapling tree bytes (used to resume shielded state; updated only when the tree changes)
- UTXO set stats (`utxo_stats_v1`) for `gettxoutsetinfo` (txouts + total_amount)
- Shielded value pools (`value_pools_v1`) for Sprout/Sapling chain supply tracking

## Index lifecycle

Standard full nodes retain historical bodies but do not enable explorer indexes by default. Lite mode prunes history. `--explorer` enables all five optional indexes.

A single `secondary_index_coverage` metadata record carries the active height and hash, per-index schema versions and completion bits. It is published in the block connect or disconnect batch. A setting alone cannot establish coverage. Queries and compact filter service require current coverage. A snapshot does not import auxiliary index history.

A selective rebuild first invalidates its index and publishes completion only after replay reaches the expected tip. Address and spent rebuilds require complete transaction history via `txindex`. See [upgrade and rebuild instructions](UPGRADING.md#optional-indexes).
