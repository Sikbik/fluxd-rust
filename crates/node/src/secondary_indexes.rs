//! Startup and selective replay of optional indexes. The process owns the data
//! directory lock throughout preflight, keyspace reset and replay.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fluxd_chainstate::flatfiles::FileLocation;
use fluxd_chainstate::index::{ChainIndex, ChainTip};
use fluxd_chainstate::index_readiness::{put_timestamp, IndexCoverage, SecondaryIndex};
use fluxd_chainstate::state::ChainState;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_storage::{Column, KeyValueStore, WriteBatch};

use crate::{ensure_db_schema_version, meta_u32, open_store, Backend, Config, NodeMode, Store};

pub(super) fn selected(config: &Config) -> Vec<SecondaryIndex> {
    [
        (config.reindex_txindex, SecondaryIndex::Tx),
        (config.reindex_spentindex, SecondaryIndex::Spent),
        (config.reindex_addressindex, SecondaryIndex::Address),
        (config.reindex_timestampindex, SecondaryIndex::Timestamp),
        (config.reindex_blockfilterindex, SecondaryIndex::BlockFilter),
    ]
    .into_iter()
    .filter_map(|(requested, index)| requested.then_some(index))
    .collect()
}

pub(super) fn open_for_rebuild(
    config: &Config,
    db_path: &PathBuf,
    selected: &[SecondaryIndex],
) -> Result<Store, String> {
    if selected.is_empty() {
        return open_store(config.backend, db_path, config, Vec::new());
    }
    if !matches!(config.node_mode, NodeMode::Full) {
        return Err("Selective reindex requires a full node with historical blocks".into());
    }
    if config.snapshot_action.is_some() {
        return Err("Run selective reindex separately from snapshot operations".into());
    }
    if matches!(config.backend, Backend::Memory) {
        return open_store(config.backend, db_path, config, Vec::new());
    }
    {
        // Fjall drops keyspaces during open. Flush the invalidation on a normal
        // open first, so a crash between any two drops cannot resurrect coverage.
        let store = Arc::new(open_store(config.backend, db_path, config, Vec::new())?);
        let schema = ensure_db_schema_version(&store, config.node_mode)?;
        fluxd_chainstate::snapshot::check_snapshot_import_complete(store.as_ref())
            .map_err(|e| e.to_string())?;
        if store
            .get(
                Column::Meta,
                fluxd_chainstate::snapshot::META_SNAPSHOT_IMPORTED_HEIGHT_KEY,
            )
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("Selective reindex requires complete block history from genesis. This database was imported from a snapshot.".into());
        }
        let chain = ChainIndex::new(Arc::clone(&store));
        let tip = chain.best_block().map_err(|e| e.to_string())?;
        if let Some(tip) = &tip {
            let tx = SecondaryIndex::Tx;
            if !selected.contains(&tx)
                && selected
                    .iter()
                    .any(|i| matches!(i, SecondaryIndex::Spent | SecondaryIndex::Address))
                && (meta_u32(&store, tx.version_key())? != Some(tx.version())
                    || !IndexCoverage::read_at(store.as_ref(), tip.height, &tip.hash)
                        .map_err(|e| e.to_string())?
                        .contains(tx))
            {
                return Err(NEED_TXINDEX.into());
            }
            crate::validate_reindex_allowed(
                config.node_mode,
                &db_path.with_file_name("blocks"),
                db_path,
            )?;
        } else if store
            .get(Column::Meta, b"best_block")
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("Cannot rebuild indexes without a valid active tip".into());
        }
        // Only fence downgrade after preflight, but before invalidating
        // coverage or dropping any keyspace. An old binary cannot interpret
        // the coverage marker if replay is interrupted.
        if schema == crate::LEGACY_DB_SCHEMA_VERSION {
            crate::upgrade_db_schema(&store)?;
        }
        if let Some(tip) = tip {
            IndexCoverage::invalidate(store.as_ref(), &tip, selected).map_err(|e| e.to_string())?;
        }
    }

    let columns = selected
        .iter()
        .flat_map(|i| i.columns().iter().copied())
        .collect();
    let store = open_store(config.backend, db_path, config, columns)?;
    let mut versions = WriteBatch::new();
    for &index in selected {
        versions.put(
            Column::Meta,
            index.version_key(),
            index.version().to_le_bytes(),
        );
    }
    store.write_batch(&versions).map_err(|e| e.to_string())?;
    Ok(store)
}

const NEED_TXINDEX: &str = "Rebuilding addressindex or spentindex requires a complete txindex. Include --reindex-txindex in the same command.";

pub(super) fn begin<S: KeyValueStore>(
    chain: &ChainState<S>,
    index: SecondaryIndex,
) -> Result<Option<ChainTip>, String> {
    let Some(tip) = chain.best_block().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if matches!(index, SecondaryIndex::Spent | SecondaryIndex::Address)
        && !chain.index_ready(SecondaryIndex::Tx)
    {
        return Err(NEED_TXINDEX.into());
    }
    chain.sync_flatfiles().map_err(|e| e.to_string())?;
    IndexCoverage::invalidate(chain.store(), &tip, &[index]).map_err(|e| e.to_string())?;
    for &column in index.columns() {
        if chain
            .store()
            .has_prefix(column, &[])
            .map_err(|e| e.to_string())?
        {
            return Err(format!(
                "{} must be reset before replaying {}",
                column.as_str(),
                index.name()
            ));
        }
    }
    Ok(Some(tip))
}

pub(super) fn read_block<S: KeyValueStore>(
    chain: &ChainState<S>,
    height: i32,
    previous: &mut Hash256,
) -> Result<(FileLocation, Block), String> {
    let hash = chain
        .height_hash(height)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("missing height index for height {height}"))?;
    let location = chain
        .block_location(&hash)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("missing block index entry for height {height}"))?;
    let bytes = chain.read_block(location).map_err(|e| e.to_string())?;
    let block =
        Block::consensus_decode(&bytes).map_err(|_| "invalid block encoding".to_string())?;
    if block.header.hash() != hash
        || block.header.prev_block != *previous
        || block.transactions.is_empty()
    {
        return Err(format!(
            "active chain mismatch during index rebuild at height {height}"
        ));
    }
    *previous = hash;
    Ok((location, block))
}

/// Index mutations are independent of block application and stay hidden
/// until the coverage marker is synced at the end. Bound each batch by
/// both height and operations to avoid one journal sync per block.
/// Commit genesis separately, then every 256 heights.
pub(super) fn flush_rebuild_batch<S: KeyValueStore>(
    chain: &ChainState<S>,
    batch: &mut WriteBatch,
    height: i32,
    last: i32,
) -> Result<(), String> {
    if (height == last || height % 256 == 0 || batch.len() >= 8192) && !batch.is_empty() {
        chain
            .commit_batch(std::mem::take(batch))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn rebuild_timestamps<S: KeyValueStore>(
    chain: &ChainState<S>,
    write_lock: &Mutex<()>,
) -> Result<(), String> {
    let _guard = write_lock.lock().map_err(|_| "write lock poisoned")?;
    let Some(tip) = begin(chain, SecondaryIndex::Timestamp)? else {
        return Ok(());
    };
    let mut previous = [0; 32];
    let mut logical_time = None;
    let mut batch = WriteBatch::new();
    for height in 0..=tip.height {
        let (_, block) = read_block(chain, height, &mut previous)?;
        logical_time = Some(put_timestamp(
            &mut batch,
            &previous,
            block.header.time,
            logical_time,
        ));
        flush_rebuild_batch(chain, &mut batch, height, tip.height)?;
    }
    chain
        .publish_rebuilt_index(SecondaryIndex::Timestamp, &tip)
        .map_err(|e| e.to_string())
}

pub(super) fn report_readiness<S: KeyValueStore>(chain: &ChainState<S>) -> Result<(), String> {
    let ready = chain.active_indexes().map_err(|e| e.to_string())?;
    for index in SecondaryIndex::ALL {
        if index.enabled(chain.options()) && !ready.contains(index) {
            let name = index.name();
            let dependency = if matches!(index, SecondaryIndex::Spent | SecondaryIndex::Address)
                && !ready.contains(SecondaryIndex::Tx)
            {
                " --reindex-txindex"
            } else {
                ""
            };
            log_warn!("{name} lacks complete active chain history and is unavailable. With all blocks from genesis, run --reindex-{name}{dependency}.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
