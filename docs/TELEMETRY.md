# Telemetry and performance diagnostics

This document describes the runtime counters exposed by the dashboard `/stats` endpoint and how to
use them to debug sync throughput issues (headers and block indexing).

## `/metrics` (Prometheus)

When the dashboard is enabled, `fluxd` also serves `/metrics` in Prometheus text format.
It exports the same underlying counters as `/stats` (prefixed with `fluxd_`), which makes it easy
to build dashboards and alerts (e.g. using `rate(fluxd_commit_blocks_total[5m])`).

## `/stats` basics

`/stats` returns **cumulative counters** since process start. To get per-second rates or per-block
costs, take two snapshots and compute deltas.

The `upgrade_notice` status is `newer_peers`, `newer_block` or `null`. It carries the same advisory as the TUI without exposing any peer addresses. Older daemons omit it.

Helper script:

- `scripts/stats_delta.sh` fetches two snapshots and prints deltas plus ms/block breakdown. Example:
  - `./scripts/stats_delta.sh --stats-addr 127.0.0.1:18080 --window-secs 60`
- `scripts/p2p_mempool_probe.sh` connects to a P2P port, performs a minimal handshake, requests `mempool`,
  and fetches one tx via `getdata` (useful to validate inbound tx relay without RPC access).
  - `./scripts/p2p_mempool_probe.sh --addr 127.0.0.1:16125`

Useful pairs:

- `download_us` / `download_blocks` - time spent downloading blocks over P2P.
- `verify_us` / `verify_blocks` - time spent building/validating/connect-preparing blocks (CPU work).
- `commit_us` / `commit_blocks` - time spent committing the write batch to the DB.

Example (per-block):

- `verify_ms_per_block = (Δverify_us / 1000) / Δverify_blocks`
- `commit_ms_per_block = (Δcommit_us / 1000) / Δcommit_blocks`

## Mempool and tx relay

`/stats` includes both current mempool size and cumulative counters about transaction relay:

- Current state:
  - `mempool_size`, `mempool_bytes`, `mempool_max_bytes`
- RPC vs relay acceptance:
  - `mempool_rpc_accept`, `mempool_rpc_reject`
  - `mempool_relay_accept`, `mempool_relay_reject`
- Evictions:
  - `mempool_evicted`, `mempool_evicted_bytes`
- Persistence (`mempool.dat`):
  - `mempool_loaded`, `mempool_load_reject`
  - `mempool_persisted_writes`, `mempool_persisted_bytes`

## Connect-stage breakdown

Block connect is where we update UTXOs and indexes and generate undo data. `/stats` exposes
additional counters to explain why `verify_ms_per_block` changes over time:

- UTXO operations:
  - `utxo_get_us`, `utxo_get_ops` - time/ops for UTXO reads (cache + DB reads).
  - `utxo_put_us`, `utxo_put_ops` - time/ops for UTXO inserts (new outputs).
  - `utxo_delete_us`, `utxo_delete_ops` - time/ops for UTXO deletes (spent outputs).
  - `utxo_cache_hits`, `utxo_cache_misses` - read-cache effectiveness during sync.
- Index operation counts:
  - `spent_index_ops` - spent index inserts (one per transparent input).
  - `address_index_inserts`, `address_index_deletes` - address outpoint index updates.
  - `address_delta_inserts` - address delta rows written (spends + creates).
  - `tx_index_ops` - txindex rows written (one per tx).
  - `header_index_ops` - header/height tip updates written during block connect.
  - `timestamp_index_ops` - timestamp-related rows written during connect.
- Undo:
  - `undo_encode_us` - time spent encoding undo bytes (CPU).
  - `undo_bytes` - total undo bytes produced.
  - `undo_append_us` - time spent appending undo bytes to the undo flatfiles.
- Fluxnode / PoN / payout checks:
  - `fluxnode_tx_us`, `fluxnode_tx_count` - time/count for stateful fluxnode tx validation during connect (start/confirm rules, collateral checks).
  - `fluxnode_sig_us`, `fluxnode_sig_checks` - time/count for fluxnode signed-message verification (operator + benchmark).
  - `pon_sig_us`, `pon_sig_blocks` - time/blocks for PoN header signature verification.
  - `payout_us`, `payout_blocks` - time/blocks for deterministic fluxnode payout selection + coinbase payout matching.

Tuning hint:

- If `utxo_cache_hits / (utxo_cache_hits + utxo_cache_misses)` is low and `utxo_get_us` dominates,
  increasing `--utxo-cache-entries` can help (memory permitting).

## When UTXO/index look cheap but `verify_us` is high

If `verify_ms_per_block` is high while `utxo_ms_per_block`, `index_ms_per_block`, and `undo_*`
remain low, the remaining time is typically CPU-bound validation not captured by UTXO/index timers.
Use the extra counters first:

- High `fluxnode_sig_us` ⇒ fluxnode signature verification dominates.
- High `pon_sig_us` ⇒ PoN header signature verification dominates (PoN era).
- High `payout_us` ⇒ deterministic payout selection/matching dominates (often only during cache warmup).

If those are low, the remainder is typically **signature-heavy CPU work**, e.g.:

- Script signature checks (ECDSA/secp256k1 via `verify_script`).
- Other signature-heavy checks not currently broken out.

In this case, CPU profiling is the fastest way to confirm the hotspot:

- `perf top` / `perf record` should show `rustsecp256k1_*` symbols near the top.

## Fjall (DB) health

When using the `fjall` backend, `/stats` includes `db_*` fields:

- Keyspace-level:
  - `db_block_cache_bytes` and `db_block_cache_capacity_bytes` report current use and the configured capacity of the Fjall read cache. Both are in bytes. [Resident lookup tables](CONFIGURATION.md#fjall-tuning), memtables and other allocations also contribute to process memory.
  - `db_pinned_filter_bytes` and `db_pinned_index_bytes` estimate the size of resident filters and index blocks across all open keyspaces. They count the current table versions and exclude allocator overhead and data blocks. On partitioned tables Fjall counts the top-level block index and omits the filter directory. The filter estimate can fall to zero after compaction even when the database still uses Bloom filters. These bytes sit outside the read cache. Process RSS already includes resident pages, so adding these counters to RSS would count some memory twice.
  - For a stopped node, `--db-info` reports the same estimates as `fjall.pinned_filter_bytes` and `fjall.pinned_index_bytes`. Cache usage after a fresh open can differ from that of a running node.
  - `db_write_buffer_bytes` reports the bytes charged to active and sealed memtables. Snapshots and older database versions can retain memory after a flush, even when this counter reaches zero.
  - `db_max_write_buffer_bytes` - configured max write buffer (after any startup clamping).
  - `db_journal_count` - journals currently on disk.
  - `db_journal_disk_space_bytes` - current journal file size on disk (write-ahead log).
  - `db_max_journal_bytes` - configured max journal size (after any startup clamping).
  - `db_flushes_completed` - completed memtable flushes.
  - `db_active_compactions` - compactions currently running.
  - `db_compactions_completed` - completed compactions.
  - `db_time_compacting_us` - total time spent compacting.
- Partition-level (selected hot partitions):
  - `db_tx_index_segments`, `db_utxo_segments`, `db_spent_index_segments`,
    `db_address_outpoint_segments`, `db_address_delta_segments`, `db_header_index_segments`, `db_height_index_segments`
  - `db_*_sealed_memtables` for the same partitions (`fluxd_db_*_sealed_memtables` in Prometheus)

Interpreting stalls:

- If block connect “pauses” while the process is alive, and `db_*_segments` grows quickly while
  `db_compactions_completed` grows slowly, compaction is likely the limiter.
- If `db_write_buffer_bytes` stays high, flush/compaction may be falling behind.
- If `db_journal_disk_space_bytes` grows toward `db_max_journal_bytes`, the DB can temporarily halt
  commits until flush + journal GC catch up. `fluxd` will proactively rotate memtables under journal
  pressure to keep the process moving.

See `docs/CONFIGURATION.md` for the primary tuning knobs:

- `--db-write-buffer-mb`, `--db-memtable-mb`
- `--db-compaction-workers`, `--db-flush-workers`
