use super::*;
use crate::p2p::{PeerRegistry, NODE_COMPACT_FILTERS, NODE_FLUX_V2, NODE_NETWORK};
use crate::tests::{build_coinbase_tx, connect_regtest_block, p2pkh_script};
use crate::{
    ensure_genesis, ensure_secondary_index_versions, parse_args_from, rebuild_addressindex,
    rebuild_blockfilterindex, rebuild_spentindex, rebuild_txindex, CliAction,
};
use fluxd_chainstate::flatfiles::FlatFileStore;
use fluxd_chainstate::state::ChainStateOptions;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::params::{chain_params, Network};
use fluxd_storage::memory::MemoryStore;
use std::path::Path;

fn chain<S: KeyValueStore>(store: Arc<S>, dir: &Path, options: ChainStateOptions) -> ChainState<S> {
    let blocks = FlatFileStore::new(dir, 10_000_000).unwrap();
    let undo = FlatFileStore::new_with_prefix(dir, "undo", 10_000_000).unwrap();
    ChainState::new_with_utxo_cache_capacity_and_options(store, blocks, undo, 512, options)
}

fn explorer() -> ChainStateOptions {
    ChainStateOptions {
        block_filter_index: true,
        ..ChainStateOptions::full()
    }
}

fn genesis<S: KeyValueStore>(chain: &ChainState<S>) {
    ensure_genesis(
        chain,
        &chain_params(Network::Regtest),
        &ValidationFlags::default(),
        None,
        &Mutex::new(()),
    )
    .unwrap();
}

fn append(chain: &ChainState<MemoryStore>, height: i32, tag: u8) -> Hash256 {
    let params = chain_params(Network::Regtest);
    let coinbase = build_coinbase_tx(height, &params, p2pkh_script([tag; 20]));
    connect_regtest_block(chain, &params, height, vec![coinbase])
}

fn assert_all<S: KeyValueStore>(chain: &ChainState<S>, expected: bool) {
    for index in SecondaryIndex::ALL {
        assert_eq!(chain.index_ready(index), expected, "{index:?}");
    }
}

#[test]
fn reorg_keeps_contiguous_coverage_but_disabled_period_cannot_resurrect_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let open = |opts| chain(Arc::clone(&store), dir.path(), opts);
    let full = open(explorer());
    assert_all(&full, false);
    genesis(&full);
    assert_all(&full, true);
    let old = append(&full, 1, 1);
    let old_tip = full.best_block().unwrap().unwrap();
    assert_all(&full, true);
    full.commit_batch(full.disconnect_block(&old).unwrap())
        .unwrap();
    assert_all(&full, true);
    let new = append(&full, 1, 2);
    assert_ne!(old, new);
    assert_all(&full, true);
    assert!(full
        .address_outpoints(&p2pkh_script([1; 20]))
        .unwrap()
        .is_empty());
    assert_eq!(
        full.address_outpoints(&p2pkh_script([2; 20]))
            .unwrap()
            .len(),
        1
    );
    assert!(full
        .publish_rebuilt_index(SecondaryIndex::Address, &old_tip)
        .is_err());
    drop(full);

    let standard = open(ChainStateOptions::standard());
    assert_all(&standard, false);
    let next = append(&standard, 2, 3);
    drop(standard);
    let full = open(explorer());
    assert_all(&full, false);
    full.commit_batch(full.disconnect_block(&next).unwrap())
        .unwrap();
    assert_eq!(full.best_block().unwrap().unwrap().hash, new);
    assert_all(&full, false);
    append(&full, 2, 4);
    assert_all(&full, false);
}

#[test]
fn selective_rebuild_requires_tx_coverage_and_publishes_only_after_full_replay() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let standard = chain(
        Arc::clone(&store),
        dir.path(),
        ChainStateOptions::standard(),
    );
    genesis(&standard);
    append(&standard, 1, 7);
    append(&standard, 2, 9);
    drop(standard);
    let full = chain(Arc::clone(&store), dir.path(), explorer());
    let lock = Mutex::new(());
    assert_all(&full, false);
    for rebuild in [rebuild_addressindex, rebuild_spentindex] {
        assert!(rebuild(&full, &lock)
            .unwrap_err()
            .contains("--reindex-txindex"));
    }

    // Fail after committing an earlier replay batch. A subsequent suffix and
    // rollback must not turn that prefix into a complete lookup index.
    let key = fluxd_chainstate::index::height_key(1);
    let hash = store.get(Column::HeightIndex, &key).unwrap().unwrap();
    store.delete(Column::HeightIndex, &key).unwrap();
    assert!(rebuild_txindex(&full, &lock).is_err());
    assert!(store.has_prefix(Column::TxIndex, &[]).unwrap());
    store.put(Column::HeightIndex, &key, &hash).unwrap();
    assert_all(&full, false);
    let cb = crate::build_genesis_block(&chain_params(Network::Regtest))
        .unwrap()
        .transactions[0]
        .txid()
        .unwrap();
    assert!(full.tx_location(&cb).unwrap().is_none());
    let next = append(&full, 3, 10);
    full.commit_batch(full.disconnect_block(&next).unwrap())
        .unwrap();
    assert_all(&full, false);
    store.delete(Column::TxIndex, &cb).unwrap();
    rebuild_txindex(&full, &lock).unwrap();
    assert!(full.tx_location(&cb).unwrap().is_some());
    assert!(!full.index_ready(SecondaryIndex::Address));
    rebuild_addressindex(&full, &lock).unwrap();
    assert_eq!(
        full.address_outpoints(&p2pkh_script([7; 20]))
            .unwrap()
            .len(),
        1
    );
    assert!(!full.index_ready(SecondaryIndex::Spent));
    rebuild_spentindex(&full, &lock).unwrap();
    rebuild_timestamps(&full, &lock).unwrap();
    assert_eq!(full.scan_timestamp_index().unwrap().len(), 3);
    rebuild_blockfilterindex(&full, &lock).unwrap();
    assert_all(&full, true);
    assert!(crate::verify_chain::verify_chain(&full, 5, 0)
        .unwrap()
        .skipped_indexes
        .is_empty());
}

#[test]
fn fjall_reset_is_durable_before_replay_and_preserves_unselected_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let config = match parse_args_from(
        [
            "start",
            "--headless",
            "--regtest",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--explorer",
            "--reindex-addressindex",
            "--reindex-timestampindex",
        ]
        .into_iter()
        .map(str::to_string),
        false,
    )
    .unwrap()
    {
        CliAction::Run(config) => config,
        _ => panic!("expected node config"),
    };
    let db = dir.path().join("db");
    let blocks = dir.path().join("blocks");
    let selected = selected(&config);
    assert_eq!(
        selected,
        vec![SecondaryIndex::Address, SecondaryIndex::Timestamp]
    );
    {
        let store = open_for_rebuild(&config, &db, &[]).unwrap();
        ensure_db_schema_version(&store, config.node_mode).unwrap();
        ensure_secondary_index_versions(&store, explorer()).unwrap();
        let full = chain(Arc::new(store), &blocks, explorer());
        genesis(&full);
        assert_all(&full, true);
        full.store()
            .put(Column::AddressOutpoint, b"old", b"")
            .unwrap();
        crate::set_meta_u32(
            full.store(),
            crate::DB_SCHEMA_VERSION_KEY,
            crate::LEGACY_DB_SCHEMA_VERSION,
        )
        .unwrap();
        full.sync().unwrap();
    }
    // A pruned directory cannot be replayed. Preserve the complete indexes.
    let pruned = blocks.join(".pruned");
    std::fs::write(&pruned, []).unwrap();
    assert!(open_for_rebuild(&config, &db, &selected)
        .err()
        .unwrap()
        .contains("pruned"));
    std::fs::remove_file(pruned).unwrap();
    {
        let store = open_for_rebuild(&config, &db, &[]).unwrap();
        assert_eq!(
            ensure_db_schema_version(&store, config.node_mode).unwrap(),
            crate::LEGACY_DB_SCHEMA_VERSION
        );
        let full = chain(Arc::new(store), &blocks, explorer());
        assert_all(&full, true);
        assert!(full
            .store()
            .has_prefix(Column::AddressOutpoint, b"old")
            .unwrap());
    }

    // Simulate losing the process immediately after the keyspace reset.
    drop(open_for_rebuild(&config, &db, &selected).unwrap());
    {
        let store = open_for_rebuild(&config, &db, &[]).unwrap();
        assert_eq!(
            ensure_db_schema_version(&store, config.node_mode).unwrap(),
            crate::DB_SCHEMA_VERSION
        );
        let full = chain(Arc::new(store), &blocks, explorer());
        for index in SecondaryIndex::ALL {
            assert_eq!(
                full.index_ready(index),
                !selected.contains(&index),
                "{index:?}"
            );
        }
        assert!(!full
            .store()
            .has_prefix(Column::AddressOutpoint, &[])
            .unwrap());
        assert!(!full
            .store()
            .has_prefix(Column::TimestampIndex, &[])
            .unwrap());
        assert!(matches!(
            full.scan_timestamp_index(),
            Err(fluxd_chainstate::state::ChainStateError::IndexUnavailable(
                SecondaryIndex::Timestamp
            ))
        ));
        let lock = Mutex::new(());
        rebuild_addressindex(&full, &lock).unwrap();
        rebuild_timestamps(&full, &lock).unwrap();
        assert_all(&full, true);
        IndexCoverage::invalidate(
            full.store(),
            &full.best_block().unwrap().unwrap(),
            &[SecondaryIndex::Tx],
        )
        .unwrap();
    }
    // Refuse unmet dependencies before resetting the other two good indexes.
    assert!(open_for_rebuild(&config, &db, &selected)
        .err()
        .unwrap()
        .contains("--reindex-txindex"));
    let store = open_for_rebuild(&config, &db, &[]).unwrap();
    let full = chain(Arc::new(store), &blocks, explorer());
    assert!(full.index_ready(SecondaryIndex::Address));
    assert!(full.index_ready(SecondaryIndex::Timestamp));
    assert!(!full.index_ready(SecondaryIndex::Tx));
}

#[test]
fn advertised_filter_service_follows_coverage_and_snapshot_restrictions() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Arc::new(chain(Arc::new(Store::memory()), dir.path(), explorer()));
    let base = NODE_NETWORK | NODE_FLUX_V2;
    let registry = PeerRegistry::new_with_services(base | NODE_COMPACT_FILTERS);
    assert_eq!(registry.local_services(), base);
    registry.track_filter_index(&chain);
    assert_eq!(registry.local_services(), base);
    use crate::IbdBatchControl;
    chain.store().enable_ibd_buffering().unwrap();
    genesis(&chain);
    assert_eq!(registry.local_services(), base | NODE_COMPACT_FILTERS);
    let tip = chain.best_block().unwrap().unwrap();
    let Store::Memory(overlay) = chain.store() else {
        unreachable!()
    };
    let persisted = || IndexCoverage::read_at(overlay.inner(), tip.height, &tip.hash).unwrap();
    assert_eq!(persisted(), IndexCoverage::default());
    chain.sync().unwrap();
    chain.store().disable_clean_ibd_buffer().unwrap();
    assert_eq!(persisted(), chain.active_indexes().unwrap());

    // A failed replay must stop advertising even if all the old filter rows survive.
    let key = fluxd_chainstate::index::height_key(0);
    chain.store().delete(Column::HeightIndex, &key).unwrap();
    assert!(chain.rebuild_block_filter_index(|_, _| {}).is_err());
    chain
        .store()
        .put(Column::HeightIndex, &key, &tip.hash)
        .unwrap();
    assert!(chain
        .store()
        .get(Column::BlockFilterHeader, &tip.hash)
        .unwrap()
        .is_some());
    assert!(chain.block_filter_header(&tip.hash).unwrap().is_none());
    assert!(chain.block_filter(&tip.hash).unwrap().is_none());
    assert_eq!(registry.local_services(), base);
    chain
        .rebuild_block_filter_index(|_, _| {
            assert_eq!(registry.local_services(), base);
        })
        .unwrap();
    assert_eq!(registry.local_services(), base | NODE_COMPACT_FILTERS);
    registry.restrict_snapshot_services(300);
    assert_eq!(registry.local_services() & NODE_COMPACT_FILTERS, 0);
}

#[test]
fn missing_predecessors_only_invalidate_the_affected_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let full = chain(Arc::clone(&store), dir.path(), explorer());
    genesis(&full);
    let first = append(&full, 1, 1);
    for column in [Column::BlockTimestamp, Column::BlockFilterHeader] {
        store.delete(column, &first).unwrap();
    }
    let check = || {
        let ready = full.active_indexes().unwrap();
        for index in SecondaryIndex::ALL {
            let expected = !matches!(
                index,
                SecondaryIndex::Timestamp | SecondaryIndex::BlockFilter
            );
            assert_eq!(ready.contains(index), expected);
            assert_eq!(full.index_ready(index), expected);
        }
    };
    check();
    let next = append(&full, 2, 2);
    check();
    full.commit_batch(full.disconnect_block(&next).unwrap())
        .unwrap();
    check();
    full.commit_batch(full.disconnect_block(&first).unwrap())
        .unwrap();
    check();
}

#[test]
fn selective_disable_is_cold_on_lite_and_only_retains_continuous_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let open = |opts| chain(Arc::clone(&store), dir.path(), opts);
    let full = open(explorer());
    genesis(&full);
    drop(full);
    assert_all(&open(ChainStateOptions::lite()), false);
    assert_all(&open(explorer()), true);
    let tx_only = open(ChainStateOptions {
        index_tx: true,
        ..ChainStateOptions::standard()
    });
    append(&tx_only, 1, 17);
    drop(tx_only);
    let full = open(explorer());
    for index in SecondaryIndex::ALL {
        assert_eq!(full.index_ready(index), index == SecondaryIndex::Tx);
    }
    append(&full, 2, 18);
    assert!(full.index_ready(SecondaryIndex::Tx));
    assert!(!full.index_ready(SecondaryIndex::Address));
}

#[test]
fn incompatible_index_schema_is_rejected_when_enabled() {
    let store = Store::memory();
    let index = SecondaryIndex::Timestamp;
    store
        .put(Column::Meta, index.version_key(), &99_u32.to_le_bytes())
        .unwrap();
    ensure_secondary_index_versions(&store, ChainStateOptions::standard()).unwrap();
    let error = ensure_secondary_index_versions(&store, explorer()).unwrap_err();
    assert!(error.contains("--reindex-timestampindex"), "{error}");
    assert_eq!(meta_u32(&store, index.version_key()).unwrap(), Some(99));
}

#[test]
fn incomplete_coverage_hides_stale_address_and_timestamp_rows() {
    use fluxd_chainstate::state::ChainStateError::IndexUnavailable;
    let dir = tempfile::tempdir().unwrap();
    let chain = chain(Arc::new(Store::memory()), dir.path(), explorer());
    genesis(&chain);
    let tip = chain.best_block().unwrap().unwrap();
    assert!(chain.block_logical_time(&tip.hash).unwrap().is_some());
    assert!(!chain.scan_timestamp_index().unwrap().is_empty());
    IndexCoverage::invalidate(
        chain.store(),
        &tip,
        &[SecondaryIndex::Timestamp, SecondaryIndex::Address],
    )
    .unwrap();
    assert!(chain.block_logical_time(&tip.hash).unwrap().is_none());
    assert!(matches!(
        chain.scan_timestamp_index(),
        Err(IndexUnavailable(SecondaryIndex::Timestamp))
    ));
    assert!(matches!(
        chain.address_outpoints(&[]),
        Err(IndexUnavailable(SecondaryIndex::Address))
    ));
    assert!(matches!(
        chain.address_deltas_by_script_hash(&[0; 32]),
        Err(IndexUnavailable(SecondaryIndex::Address))
    ));
    assert!(matches!(
        chain
            .for_each_address_delta_by_script_hash(&[0; 32], &mut |_| panic!("incomplete history")),
        Err(IndexUnavailable(SecondaryIndex::Address))
    ));
}
